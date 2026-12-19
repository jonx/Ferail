//! Build a [`DiskUsageLayoutNode`] tree from a [`DiskUsageTree`] DAG by
//! walking from a focus root, summing intrinsic sizes upward, and
//! sorting each level by descending size. Cycle-safe via a per-walk
//! visited set, so future scopes that graft additional containers don't
//! risk infinite recursion.

use std::collections::HashSet;

use ferail_core::NodeId;

use crate::model::{DiskUsageLayoutNode, DiskUsageTree, NodeKind, SizeMode};

/// Build the layout subtree rooted at `root`. `max_depth` limits
/// recursion; depth-0 returns just the root with no children.
/// Defaults to apparent size, for the allocated mode use
/// [`build_layout_node_with_mode`].
pub fn build_layout_node(
    tree: &DiskUsageTree,
    root: NodeId,
    max_depth: u32,
) -> DiskUsageLayoutNode {
    build_layout_node_with_mode(tree, root, max_depth, SizeMode::Apparent)
}

pub fn build_layout_node_with_mode(
    tree: &DiskUsageTree,
    root: NodeId,
    max_depth: u32,
    mode: SizeMode,
) -> DiskUsageLayoutNode {
    build_layout_node_with_detail(tree, root, max_depth, mode, LayoutDetail::EXACT)
}

/// How much of a subtree is worth collecting for a map of a given size.
/// A screen shows only so much: a folder of a hundred thousand files a few
/// kilobytes each has no tile to give most of them, and collecting and
/// sorting them all on every refresh is work nobody can see.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayoutDetail {
    /// A child whose whole subtree is smaller than this is left out: its
    /// tile could not reach the detail floor. Its bytes still count in its
    /// parent, so the room it would have taken stays the parent's.
    pub min_tile_bytes: u64,
    /// A child smaller than this is kept as one tile: no child of its own
    /// could be drawn inside it.
    pub min_expand_bytes: u64,
}

impl LayoutDetail {
    /// Every node down to the depth limit: exports and tests.
    pub const EXACT: Self = Self {
        min_tile_bytes: 0,
        min_expand_bytes: 0,
    };

    /// The detail a `width` x `height` pixel map of `total_bytes` can show
    /// with tiles no thinner than `min_side` pixels. Areas only shrink on
    /// the way down (borders, label strips), so a subtree ruled out here is
    /// ruled out by the layout too.
    pub fn for_screen(total_bytes: u64, width: f32, height: f32, min_side: f32) -> Self {
        let area = f64::from(width.max(0.0)) * f64::from(height.max(0.0));
        if total_bytes == 0 || area <= 0.0 || min_side <= 1.0 {
            return Self::EXACT;
        }
        let bytes_per_px = total_bytes as f64 / area;
        let tile = f64::from(min_side) * f64::from(min_side);
        // A folder shows a child only past a 1px border on each side.
        let expand = f64::from(min_side + 2.0) * f64::from(min_side + 2.0);
        Self {
            min_tile_bytes: (tile * bytes_per_px) as u64,
            min_expand_bytes: (expand * bytes_per_px) as u64,
        }
    }
}

/// [`build_layout_node_with_mode`] limited to what `detail` says a map can
/// show. Sizes stay exact at every level: only the nodes that could not be
/// drawn are missing.
pub fn build_layout_node_with_detail(
    tree: &DiskUsageTree,
    root: NodeId,
    max_depth: u32,
    mode: SizeMode,
    detail: LayoutDetail,
) -> DiskUsageLayoutNode {
    let mut visited = HashSet::new();
    let mut node = build_inner(tree, root, max_depth, mode, detail, &mut visited);
    node.sort_children_by_size();
    node
}

/// A node's size with everything below it, from the totals the tree keeps
/// as facts arrive: no walk.
pub fn subtree_bytes(tree: &DiskUsageTree, id: NodeId, mode: SizeMode) -> u64 {
    tree.nodes.get(&id).map_or(0, |node| match mode {
        SizeMode::Apparent => node.size_bytes.saturating_add(node.descendant_size_bytes),
        SizeMode::Allocated => {
            let own = if node.allocated_bytes > 0 {
                node.allocated_bytes
            } else {
                node.size_bytes
            };
            own.saturating_add(node.descendant_effective_allocated_bytes)
        }
    })
}

/// Build a treemap projection containing only nodes accepted by `matches` and
/// the container chain needed to reach them. A matching container is treated
/// as one complete result (its ordinary depth-limited subtree is retained),
/// while a non-matching container contributes only matching descendants.
///
/// Unlike the normal builder this may inspect the whole scanned tree even
/// though `max_depth` is small: a match below the visible depth still has to
/// contribute its bytes to the collapsed ancestor tile. Callers should run it
/// off the UI thread. `cancelled` is checked throughout the walk so an
/// interactive filter can abandon a superseded query promptly.
pub fn build_filtered_layout_node_with_mode<M, C>(
    tree: &DiskUsageTree,
    root: NodeId,
    max_depth: u32,
    mode: SizeMode,
    matches: M,
    cancelled: C,
) -> Option<DiskUsageLayoutNode>
where
    M: Fn(&crate::model::DiskUsageNode) -> bool,
    C: Fn() -> bool,
{
    let mut visited = HashSet::new();
    let mut node = build_filtered_inner(
        tree,
        root,
        max_depth,
        mode,
        &matches,
        &cancelled,
        &mut visited,
        true,
    )?;
    if cancelled() {
        return None;
    }
    node.sort_children_by_size();
    Some(node)
}

#[allow(clippy::too_many_arguments)]
fn build_filtered_inner<M, C>(
    tree: &DiskUsageTree,
    id: NodeId,
    remaining_depth: u32,
    mode: SizeMode,
    matches: &M,
    cancelled: &C,
    visited: &mut HashSet<NodeId>,
    structural_root: bool,
) -> Option<DiskUsageLayoutNode>
where
    M: Fn(&crate::model::DiskUsageNode) -> bool,
    C: Fn() -> bool,
{
    if cancelled() || !visited.insert(id) {
        return None;
    }
    let source = tree.nodes.get(&id)?;
    let mut scan_state = source.scan_state;
    if tree.complete && source.kind == NodeKind::Container {
        scan_state = crate::model::ScanState::Complete;
    }
    let intrinsic = node_size(source, mode);

    // The focus root is structural rather than a search result. Otherwise a
    // `kind:folder` query would match it and immediately restore the complete
    // unfiltered tree.
    let direct_match = !structural_root && matches(source);
    if direct_match && source.kind == NodeKind::Container {
        let mut subtree = build_inner(tree, id, remaining_depth, mode, LayoutDetail::EXACT, &mut HashSet::new());
        subtree.sort_children_by_size();
        return Some(subtree);
    }
    if source.kind != NodeKind::Container {
        return direct_match.then(|| {
            DiskUsageLayoutNode::with_mtime(
                id,
                intrinsic,
                scan_state,
                source.kind,
                source.file_category,
                source.mtime,
                vec![],
            )
        });
    }

    let mut visible_children = Vec::new();
    let mut filtered_total = 0u64;
    if let Some(member_ids) = tree.containers.get(&id) {
        if remaining_depth > 0 {
            visible_children.reserve(member_ids.len().min(256));
        }
        for &child_id in member_ids {
            if cancelled() {
                return None;
            }
            let Some(child) = build_filtered_inner(
                tree,
                child_id,
                remaining_depth.saturating_sub(1),
                mode,
                matches,
                cancelled,
                visited,
                false,
            ) else {
                continue;
            };
            filtered_total = filtered_total.saturating_add(child.size_bytes);
            if remaining_depth > 0 {
                visible_children.push(child);
            }
        }
    }
    if filtered_total == 0 && visible_children.is_empty() {
        return None;
    }
    let mut node = DiskUsageLayoutNode::with_mtime(
        id,
        filtered_total,
        scan_state,
        source.kind,
        source.file_category,
        source.mtime,
        visible_children,
    );
    node.sort_children_by_size();
    Some(node)
}

fn node_size(node: &crate::model::DiskUsageNode, mode: SizeMode) -> u64 {
    match mode {
        SizeMode::Apparent => node.size_bytes,
        SizeMode::Allocated => {
            if node.allocated_bytes > 0 {
                node.allocated_bytes
            } else {
                node.size_bytes
            }
        }
    }
}

fn build_inner(
    tree: &DiskUsageTree,
    id: NodeId,
    remaining_depth: u32,
    mode: SizeMode,
    detail: LayoutDetail,
    visited: &mut HashSet<NodeId>,
) -> DiskUsageLayoutNode {
    let (intrinsic, mut scan_state, kind, file_category, mtime) = match tree.nodes.get(&id) {
        Some(n) => {
            let size = match mode {
                SizeMode::Apparent => n.size_bytes,
                // Fall back to apparent when allocated wasn't reported
                // (non-macOS or pre-iter-7 fact streams).
                SizeMode::Allocated => {
                    if n.allocated_bytes > 0 {
                        n.allocated_bytes
                    } else {
                        n.size_bytes
                    }
                }
            };
            (size, n.scan_state, n.kind, n.file_category, n.mtime)
        }
        None => (
            0,
            crate::model::ScanState::Unknown,
            NodeKind::Container,
            crate::file_category::FileCategory::Other,
            None,
        ),
    };
    // Fast NTFS streams directory starts but deliberately avoids a completion
    // fact for every directory. Once the whole snapshot is complete, rendering
    // can derive that state here instead of mutating millions of nodes on the
    // UI thread in one terminal scan tick.
    if tree.complete && kind == NodeKind::Container {
        scan_state = crate::model::ScanState::Complete;
    }

    if !visited.insert(id) {
        // Already visited via another container: record as a leaf so the
        // user sees it but don't recurse again.
        return DiskUsageLayoutNode::with_mtime(
            id,
            intrinsic,
            scan_state,
            kind,
            file_category,
            mtime,
            vec![],
        );
    }

    if remaining_depth == 0 {
        let descendants = tree.nodes.get(&id).map_or(0, |node| match mode {
            SizeMode::Apparent => node.descendant_size_bytes,
            SizeMode::Allocated => node.descendant_effective_allocated_bytes,
        });
        return DiskUsageLayoutNode::with_mtime(
            id,
            intrinsic.saturating_add(descendants),
            scan_state,
            kind,
            file_category,
            mtime,
            vec![],
        );
    }

    let mut children = Vec::new();
    let mut children_sum: u64 = 0;
    if let Some(member_ids) = tree.containers.get(&id) {
        children.reserve(member_ids.len());
        for &child_id in member_ids {
            let mut child_depth = remaining_depth - 1;
            if detail.min_expand_bytes > 0 {
                let child_bytes = subtree_bytes(tree, child_id, mode);
                if child_bytes < detail.min_tile_bytes {
                    children_sum = children_sum.saturating_add(child_bytes);
                    continue;
                }
                if child_bytes < detail.min_expand_bytes {
                    child_depth = 0;
                }
            }
            let child = build_inner(tree, child_id, child_depth, mode, detail, visited);
            children_sum = children_sum.saturating_add(child.size_bytes);
            children.push(child);
        }
    }

    let total = intrinsic.saturating_add(children_sum);
    DiskUsageLayoutNode::with_mtime(id, total, scan_state, kind, file_category, mtime, children)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::DiskUsageFact;
    use crate::file_category::FileCategory;

    fn nid(raw: u64) -> NodeId {
        NodeId::from_raw(raw).expect("nonzero")
    }

    fn seed(tree: &mut DiskUsageTree, id: NodeId, kind: NodeKind, size: u64) {
        tree.apply_fact(&DiskUsageFact::NodeDiscovered {
            node: id,
            kind,
            file_category: FileCategory::Other,
            mtime: None,
            name: format!("n{}", id.as_raw()),
            is_cloud: false,
        });
        if size > 0 {
            tree.apply_fact(&DiskUsageFact::NodeSizeAdded {
                node: id,
                size_bytes: size,
            });
        }
    }

    fn link(tree: &mut DiskUsageTree, c: NodeId, n: NodeId) {
        tree.apply_fact(&DiskUsageFact::NodeLinked {
            container: c,
            node: n,
        });
    }

    #[test]
    fn aggregates_two_levels_and_sorts_descending() {
        // root -> [a, b]; a -> [a1, a2]; sizes: a1=10, a2=30, b=50.
        let mut t = DiskUsageTree::new(nid(1));
        seed(&mut t, nid(2), NodeKind::Container, 0); // a
        seed(&mut t, nid(3), NodeKind::File, 50); // b
        seed(&mut t, nid(4), NodeKind::File, 10); // a1
        seed(&mut t, nid(5), NodeKind::File, 30); // a2
        link(&mut t, nid(1), nid(2));
        link(&mut t, nid(1), nid(3));
        link(&mut t, nid(2), nid(4));
        link(&mut t, nid(2), nid(5));

        let layout = build_layout_node(&t, nid(1), 4);
        // a aggregates to 40, b is 50, root is 90.
        assert_eq!(layout.size_bytes, 90);
        // Children sorted descending: b (50), a (40).
        assert_eq!(layout.children[0].node_id, nid(3));
        assert_eq!(layout.children[1].node_id, nid(2));
        // a's children sorted: a2 (30), a1 (10).
        assert_eq!(layout.children[1].children[0].node_id, nid(5));
        assert_eq!(layout.children[1].children[1].node_id, nid(4));
    }

    #[test]
    fn dag_with_cycle_terminates() {
        let mut t = DiskUsageTree::new(nid(1));
        seed(&mut t, nid(2), NodeKind::Container, 0);
        seed(&mut t, nid(3), NodeKind::File, 5);
        link(&mut t, nid(1), nid(2));
        link(&mut t, nid(2), nid(1)); // cycle: 1 -> 2 -> 1
        link(&mut t, nid(2), nid(3));
        let layout = build_layout_node(&t, nid(1), 8);
        // Just assert it returns; the visited set prevents infinite loop.
        assert!(!layout.children.is_empty());
    }

    #[test]
    fn depth_zero_returns_root_with_aggregated_total_no_children() {
        let mut t = DiskUsageTree::new(nid(1));
        seed(&mut t, nid(2), NodeKind::File, 7);
        seed(&mut t, nid(3), NodeKind::File, 11);
        link(&mut t, nid(1), nid(2));
        link(&mut t, nid(1), nid(3));
        let layout = build_layout_node(&t, nid(1), 0);
        assert_eq!(layout.size_bytes, 18);
        assert!(layout.children.is_empty());
    }

    #[test]
    fn completed_tree_derives_container_state_without_rewriting_nodes() {
        let mut tree = DiskUsageTree::new(nid(1));
        seed(&mut tree, nid(2), NodeKind::Container, 0);
        link(&mut tree, nid(1), nid(2));
        tree.complete = true;

        let layout = build_layout_node(&tree, nid(1), 2);
        assert_eq!(layout.scan_state, crate::model::ScanState::Complete);
        assert_eq!(
            layout.children[0].scan_state,
            crate::model::ScanState::Complete
        );
        assert_eq!(
            tree.nodes[&nid(2)].scan_state,
            crate::model::ScanState::Unknown
        );
    }

    #[test]
    fn filtered_layout_keeps_ancestors_and_only_matching_file_bytes() {
        let mut tree = DiskUsageTree::new(nid(1));
        seed(&mut tree, nid(2), NodeKind::Container, 0);
        seed(&mut tree, nid(3), NodeKind::File, 10);
        seed(&mut tree, nid(4), NodeKind::File, 30);
        link(&mut tree, nid(1), nid(2));
        link(&mut tree, nid(2), nid(3));
        link(&mut tree, nid(2), nid(4));

        let layout = build_filtered_layout_node_with_mode(
            &tree,
            nid(1),
            4,
            SizeMode::Apparent,
            |node| node.id == nid(4),
            || false,
        )
        .unwrap();
        assert_eq!(layout.size_bytes, 30);
        assert_eq!(layout.children.len(), 1);
        assert_eq!(layout.children[0].node_id, nid(2));
        assert_eq!(layout.children[0].size_bytes, 30);
        assert_eq!(layout.children[0].children[0].node_id, nid(4));
    }

    #[test]
    fn matching_folder_keeps_its_complete_subtree() {
        let mut tree = DiskUsageTree::new(nid(1));
        seed(&mut tree, nid(2), NodeKind::Container, 0);
        seed(&mut tree, nid(3), NodeKind::File, 12);
        link(&mut tree, nid(1), nid(2));
        link(&mut tree, nid(2), nid(3));

        let layout = build_filtered_layout_node_with_mode(
            &tree,
            nid(1),
            4,
            SizeMode::Apparent,
            |node| node.id == nid(2),
            || false,
        )
        .unwrap();
        assert_eq!(layout.size_bytes, 12);
        assert_eq!(layout.children[0].children[0].node_id, nid(3));
    }

    #[test]
    fn cancelled_filtered_layout_stops_without_a_projection() {
        let mut tree = DiskUsageTree::new(nid(1));
        seed(&mut tree, nid(2), NodeKind::File, 10);
        link(&mut tree, nid(1), nid(2));
        assert!(build_filtered_layout_node_with_mode(
            &tree,
            nid(1),
            4,
            SizeMode::Apparent,
            |_| true,
            || true,
        )
        .is_none());
    }

    /// A wide, skewed tree: a few large folders, each with a long tail of
    /// files far too small for a tile.
    fn skewed_tree() -> DiskUsageTree {
        let mut tree = DiskUsageTree::new(nid(1));
        let mut next = 2u64;
        for folder in 0..6u64 {
            let folder_id = nid(next);
            next += 1;
            seed(&mut tree, folder_id, NodeKind::Container, 0);
            link(&mut tree, nid(1), folder_id);
            for sub in 0..5u64 {
                let sub_id = nid(next);
                next += 1;
                seed(&mut tree, sub_id, NodeKind::Container, 0);
                link(&mut tree, folder_id, sub_id);
                for file in 0..120u64 {
                    let file_id = nid(next);
                    next += 1;
                    // Sizes fall off steeply, and differ between folders.
                    let size = 1 + (4_000_000 >> (file / 4).min(20)) / (1 + folder + sub);
                    seed(&mut tree, file_id, NodeKind::File, size);
                    link(&mut tree, sub_id, file_id);
                }
            }
        }
        tree
    }

    #[test]
    fn a_pruned_layout_draws_the_same_tiles_as_the_whole_one() {
        use crate::layout::{compute_treemap_with_floor, SCREEN_MIN_TILE_SIDE};
        let tree = skewed_tree();
        let (w, h) = (900.0, 600.0);
        let whole = build_layout_node_with_mode(&tree, nid(1), 4, SizeMode::Apparent);
        let detail = LayoutDetail::for_screen(whole.size_bytes, w, h, SCREEN_MIN_TILE_SIDE);
        let pruned = build_layout_node_with_detail(&tree, nid(1), 4, SizeMode::Apparent, detail);

        fn count(node: &DiskUsageLayoutNode) -> usize {
            1 + node.children.iter().map(count).sum::<usize>()
        }
        // Sizes are exact even though most nodes are gone.
        assert_eq!(pruned.size_bytes, whole.size_bytes);
        assert_eq!(subtree_bytes(&tree, nid(1), SizeMode::Apparent), whole.size_bytes);
        assert!(
            count(&pruned) * 2 < count(&whole),
            "pruning kept {} of {} nodes",
            count(&pruned),
            count(&whole)
        );

        let tiles = |layout: &DiskUsageLayoutNode| -> Vec<(u64, i32, i32, i32, i32)> {
            compute_treemap_with_floor(layout, (0.0, 0.0, w, h), 4, SCREEN_MIN_TILE_SIDE)
                .iter()
                .map(|r| {
                    (
                        r.node_id.as_raw(),
                        (r.x * 100.0) as i32,
                        (r.y * 100.0) as i32,
                        (r.width * 100.0) as i32,
                        (r.height * 100.0) as i32,
                    )
                })
                .collect()
        };
        assert_eq!(tiles(&pruned), tiles(&whole));
    }

    #[test]
    fn exact_detail_keeps_every_node() {
        let tree = skewed_tree();
        let whole = build_layout_node_with_mode(&tree, nid(1), 4, SizeMode::Apparent);
        let same = build_layout_node_with_detail(
            &tree,
            nid(1),
            4,
            SizeMode::Apparent,
            LayoutDetail::for_screen(whole.size_bytes, 900.0, 600.0, 1.0),
        );
        assert_eq!(same.children.len(), whole.children.len());
        assert_eq!(
            same.children[0].children.len(),
            whole.children[0].children.len()
        );
    }
}

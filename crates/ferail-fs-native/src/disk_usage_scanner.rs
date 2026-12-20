//! Disk-usage worker. Walks a directory tree depth-first via `std::fs`,
//! emits a stream of [`DiskUsageFact`]s in batches, and reports progress
//! at a throttled cadence. Pure-function: returns `Some(error)` only on
//! hard failure of the top-level `read_dir`; per-subdir permission errors
//! are absorbed so the scan reports a partial-but-complete tree.
//!
//! Mirrors the shape of [`NativeFs::enumerate_streaming`], same cancel
//! flag, same batching cadence, same callback model. The host
//! application owns the thread spawn + event-loop dispatch.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Instant, SystemTime};

use ferail_core::EnumerationError;
use ferail_disk_usage::{classify_path, DiskUsageFact, DiskUsageStats, FileCategory, NodeKind};

use crate::{map_io_error, NativeFs};

/// Default fact-batch size, mirroring `DEFAULT_ENUMERATION_BATCH`.
pub const DEFAULT_DU_BATCH: usize = 256;
/// Minimum gap between progress callbacks.
const PROGRESS_THROTTLE_MS: u128 = 250;

struct DuDirectory {
    path: PathBuf,
    id: ferail_core::NodeId,
    device: Option<u64>,
}

impl crate::directory_reader::DirectoryContext for DuDirectory {
    fn directory_path(&self) -> &Path {
        &self.path
    }
}

impl NativeFs {
    /// Recursive depth-first scan of `root`. Emits [`DiskUsageFact`]s in
    /// batches of up to `batch_size`, calling `on_batch` whenever the
    /// buffer fills or the scan finishes. `on_progress` is invoked at
    /// most once per ~250 ms with running totals.
    ///
    /// `cancel` is checked between dirents and at each level boundary;
    /// when set, the in-flight buffer is flushed and the scan returns
    /// without touching the rest of the tree.
    ///
    /// `descend_packages` controls whether macOS package directories
    /// (`*.app`, `*.bundle`, `*.framework`, etc.) are treated as opaque
    /// leaves (default, `false`) or descended into. The leaf path
    /// classifies them as [`FileCategory::Executable`] / `Other` and
    /// reports their immediate-`metadata` size only: proper bundle
    /// totals via a child-only sum land in iter-6.4.
    ///
    /// Symlinks: walked via `symlink_metadata`, never followed; counted
    /// as 0-byte leaves to keep the walk cycle-safe.
    ///
    /// Counting correctness (Unix):
    /// - **Filesystem boundaries** are not crossed: a directory whose
    ///   `st_dev` differs from its parent's is a mount point and is
    ///   emitted as a 0-byte stub instead of walked (`du -x`
    ///   semantics). Without this, scanning `/` rolled every disk
    ///   under `/Volumes` (and network mounts: hang-prone) into the
    ///   boot-disk number. macOS **firmlinks** (`/Users`,
    ///   `/Applications`, … per `/usr/share/firmlinks`) are the one
    ///   sanctioned crossing: they're how the merged system/data view
    ///   works, and users expect them counted. Their
    ///   `/System/Volumes/Data/...` twins then land on the boundary
    ///   rule, so nothing is walked twice.
    /// - **Hardlinks** (`st_nlink > 1`) are counted once via a
    ///   `(dev, ino)` set: `cp -al` backups and Homebrew Cellars
    ///   otherwise report N× their real size.
    pub fn scan_disk_usage(
        &self,
        root: &Path,
        batch_size: usize,
        cancel: &AtomicBool,
        descend_packages: bool,
        on_batch: impl FnMut(Vec<DiskUsageFact>),
        on_progress: impl FnMut(DiskUsageStats),
    ) -> Option<EnumerationError> {
        self.scan_disk_usage_with_identity(
            root,
            batch_size,
            cancel,
            descend_packages,
            |path| self.id_for_path(path),
            on_batch,
            on_progress,
        )
    }

    /// Scan with identities owned by the caller rather than inserting every
    /// discovered path into [`NativeFs`]'s process-lifetime path maps.
    ///
    /// `id_base + 1` is the root and every subsequent discovery increments the
    /// low part of that scan-local namespace. The consumer can therefore keep
    /// a compact parent-index arena and release the entire scan when its result
    /// surface closes. `id_base` must come from a namespace disjoint from
    /// ordinary `NativeFs` ids (the GPUI Disk Usage surface reserves bit 62).
    #[allow(clippy::too_many_arguments)]
    pub fn scan_disk_usage_local(
        &self,
        root: &Path,
        batch_size: usize,
        cancel: &AtomicBool,
        descend_packages: bool,
        id_base: u64,
        on_batch: impl FnMut(Vec<DiskUsageFact>),
        on_progress: impl FnMut(DiskUsageStats),
    ) -> Option<EnumerationError> {
        let mut next_raw = id_base.saturating_add(1);
        self.scan_disk_usage_with_identity(
            root,
            batch_size,
            cancel,
            descend_packages,
            move |_path| {
                let id = ferail_core::NodeId::from_raw(next_raw)
                    .expect("disk-usage scan-local ids are nonzero");
                next_raw = next_raw
                    .checked_add(1)
                    .expect("disk-usage scan-local identity space exhausted");
                id
            },
            on_batch,
            on_progress,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_disk_usage_with_identity(
        &self,
        root: &Path,
        batch_size: usize,
        cancel: &AtomicBool,
        descend_packages: bool,
        mut id_for_path: impl FnMut(&Path) -> ferail_core::NodeId,
        mut on_batch: impl FnMut(Vec<DiskUsageFact>),
        mut on_progress: impl FnMut(DiskUsageStats),
    ) -> Option<EnumerationError> {
        ferail_core::path_guard::assert_off_ui_thread("NativeFs::scan_disk_usage");
        // Canonicalize so firmlink twins and `..`-laden roots land on one
        // identity, but fall back to the path as given where the platform
        // can't (AROS's std stubs `canonicalize` as Unsupported; killing
        // the scan here made Disk Usage report "0 files" for every root).
        // A genuinely unreadable root is still caught by the read_dir
        // probe just below.
        let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        // Up-front check that the root is a directory we can read; mirrors
        // enumerate_streaming so callers see the same error class.
        match fs::read_dir(&canonical_root) {
            Ok(rd) => drop(rd),
            Err(e) => return Some(map_io_error(&e)),
        }

        let root_id = id_for_path(&canonical_root);
        let mut buffer: Vec<DiskUsageFact> = Vec::with_capacity(batch_size);
        let mut stats = DiskUsageStats::default();
        let mut last_progress = Instant::now();

        // Discover the root container itself so the tree has a kind/name.
        let root_name = canonical_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned();
        let root_meta = fs::symlink_metadata(&canonical_root).ok();
        let root_mtime = root_meta.as_ref().and_then(|m| m.modified().ok());
        let root_dev = root_meta
            .as_ref()
            .and_then(file_identity)
            .map(|(dev, _, _)| dev);
        let icloud_root = icloud_root();
        let root_is_cloud = is_icloud_path_with_root(&canonical_root, icloud_root.as_deref());
        buffer.push(DiskUsageFact::NodeDiscovered {
            node: root_id,
            kind: NodeKind::Container,
            file_category: FileCategory::Other,
            mtime: root_mtime,
            name: root_name,
            is_cloud: root_is_cloud,
        });

        // Firmlink targets are the one sanctioned device crossing (see
        // the method docs). Read once per scan; empty off macOS.
        let firmlinks = firmlink_targets();
        // Directories already walked, keyed (dev, ino): insurance
        // against any remaining aliased-directory path (firmlink twins
        // are normally stopped by the boundary rule first).
        let mut seen_dirs: HashSet<(u64, u64)> = HashSet::new();
        // Hardlinked files already counted, keyed (dev, ino).
        let mut seen_links: HashSet<(u64, u64)> = HashSet::new();

        let workers = crate::directory_reader::recommended_recursive_workers(&canonical_root);
        crate::directory_reader::walk(
            DuDirectory {
                path: canonical_root,
                id: root_id,
                device: root_dev,
            },
            cancel,
            workers,
            |event| {
                use crate::directory_reader::DirectoryWalkEvent;
                let mut children = Vec::new();
                match event {
                    DirectoryWalkEvent::Started(directory) => {
                        buffer.push(DiskUsageFact::ContainerScanStarted {
                            container: directory.id,
                        });
                        stats.dirs_scanned = stats.dirs_scanned.saturating_add(1);
                    }
                    DirectoryWalkEvent::Batch(directory, entries) => {
                        for entry in entries {
                            let is_symlink = entry.is_symlink();
                            let is_dir = entry.is_dir() && !is_symlink;
                            let mtime = entry.mtime;
                            let identity = entry.identity;
                            let entry_size = entry.size;
                            let entry_allocated = entry.allocated;
                            let is_mount_point = entry.mount_point;
                            let child_path = entry.path;
                            let name = entry.name;
                            let child_id = id_for_path(&child_path);

                            let mut boundary_stub = is_mount_point;
                            if is_dir {
                                if let (Some((dev, ino, _)), Some(parent_dev)) =
                                    (identity, directory.device)
                                {
                                    let crosses = dev != parent_dev;
                                    let sanctioned =
                                        !crosses || firmlinks.iter().any(|f| f == &child_path);
                                    if !sanctioned || !seen_dirs.insert((dev, ino)) {
                                        boundary_stub = true;
                                    }
                                }
                            }

                            let mac_pkg = is_mac_package(&child_path);
                            let treat_as_leaf =
                                !is_dir || boundary_stub || (mac_pkg && !descend_packages);
                            let already_counted = if is_dir {
                                false
                            } else {
                                match identity {
                                    Some((dev, ino, nlink)) if nlink > 1 => {
                                        !seen_links.insert((dev, ino))
                                    }
                                    _ => false,
                                }
                            };

                            let (kind, file_category, size, allocated) = if treat_as_leaf {
                                let category = if boundary_stub {
                                    FileCategory::Other
                                } else if mac_pkg {
                                    FileCategory::Executable
                                } else {
                                    classify_path(&child_path)
                                };
                                let sizes = if is_symlink || boundary_stub || already_counted {
                                    (0, 0)
                                } else if mac_pkg && !descend_packages && is_dir {
                                    // The outer scan already owns the APFS I/O
                                    // pool. Keep this nested, opaque-package
                                    // rollup serial while still using native
                                    // bulk directory records; spawning another
                                    // pool here would oversubscribe the disk.
                                    let totals =
                                        recursive_totals_with_workers(&child_path, cancel, 1);
                                    (totals.apparent, totals.allocated)
                                } else {
                                    (entry_size, entry_allocated)
                                };
                                (NodeKind::File, category, sizes.0, sizes.1)
                            } else {
                                (NodeKind::Container, FileCategory::Other, 0, entry_allocated)
                            };

                            let child_is_cloud = root_is_cloud
                                || is_icloud_path_with_root(&child_path, icloud_root.as_deref());
                            buffer.push(DiskUsageFact::NodeDiscovered {
                                node: child_id,
                                kind,
                                file_category,
                                mtime,
                                name,
                                is_cloud: child_is_cloud,
                            });
                            buffer.push(DiskUsageFact::NodeLinked {
                                container: directory.id,
                                node: child_id,
                            });
                            if size > 0 {
                                buffer.push(DiskUsageFact::NodeSizeAdded {
                                    node: child_id,
                                    size_bytes: size,
                                });
                            }
                            // A file's allocation is reported even when
                            // zero: a sparse file with nothing written takes
                            // no room, and the map must not fill it in with
                            // its apparent size.
                            if allocated > 0 || matches!(kind, NodeKind::File) {
                                buffer.push(DiskUsageFact::NodeAllocatedAdded {
                                    node: child_id,
                                    bytes: allocated,
                                });
                            }

                            if matches!(kind, NodeKind::File) {
                                stats.files_scanned = stats.files_scanned.saturating_add(1);
                                stats.bytes_scanned = stats.bytes_scanned.saturating_add(size);
                            } else {
                                children.push(DuDirectory {
                                    path: child_path,
                                    id: child_id,
                                    device: identity.map(|(dev, _, _)| dev),
                                });
                            }
                        }
                    }
                    DirectoryWalkEvent::Done(directory, error) => {
                        if let Some(error) = error {
                            stats.dirs_skipped = stats.dirs_skipped.saturating_add(1);
                            if error.kind() == std::io::ErrorKind::PermissionDenied {
                                stats.permission_denied_dirs =
                                    stats.permission_denied_dirs.saturating_add(1);
                            }
                        }
                        buffer.push(DiskUsageFact::ContainerScanCompleted {
                            container: directory.id,
                        });
                    }
                }

                if buffer.len() >= batch_size {
                    on_batch(std::mem::take(&mut buffer));
                    buffer.reserve(batch_size);
                }
                if last_progress.elapsed().as_millis() >= PROGRESS_THROTTLE_MS {
                    on_progress(stats);
                    last_progress = Instant::now();
                }
                children
            },
        );

        if !buffer.is_empty() {
            on_batch(buffer);
        }
        on_progress(stats);
        None
    }
}

/// Sum every regular file under `root`: logical bytes
/// (`metadata.len()`), the same semantic Finder's "Size" column uses.
/// Serves two callers: bundle rolled-up sizes inside the disk-usage
/// scan, and the file-list folder-size worker in `ferail-gpui`.
///
/// Iterative DFS, `symlink_metadata` only (no follow), absorbs
/// per-subdir read failures (returns whatever was summed before the
/// failure). `cancel` is checked between dirents; on cancel returns
/// the partial sum, which callers must treat as invalid (don't cache).
pub fn recursive_size(root: &Path, cancel: &AtomicBool) -> u64 {
    recursive_totals(root, cancel).apparent
}

/// Recursive rollup of a directory subtree in a single walk: byte
/// totals on both size axes **plus** item counts. `files` and `dirs`
/// are recursive (the whole subtree) and exclude `root` itself: every
/// regular file and every entered sub-directory found underneath.
/// Symlinks are excluded from every field (never followed); hardlinked
/// files count once; directories on a different device than `root`
/// (mount points) are neither entered nor counted, matching the size
/// axes exactly so a folder's counts and bytes always describe the same
/// set of entries. On cancel, returns whatever was tallied before the
/// stop: callers must treat a cancelled result as invalid (don't
/// cache, don't display).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubtreeTotals {
    /// Sum of `metadata.len()` over every counted file: Finder "Size".
    pub apparent: u64,
    /// Sum of allocated (block) sizes: the "on disk" axis.
    pub allocated: u64,
    /// Regular files underneath (recursive).
    pub files: u64,
    /// Entered sub-directories underneath (recursive).
    pub dirs: u64,
}

/// One-walk rollup behind [`recursive_size`] and the file list's folder-size
/// worker (which also wants item counts for the Description column). See
/// [`SubtreeTotals`] for the field semantics and the cancel contract.
pub fn recursive_totals(root: &Path, cancel: &AtomicBool) -> SubtreeTotals {
    let workers = crate::directory_reader::recommended_recursive_workers(root);
    recursive_totals_with_workers(root, cancel, workers)
}

fn recursive_totals_with_workers(
    root: &Path,
    cancel: &AtomicBool,
    workers: usize,
) -> SubtreeTotals {
    let mut t = SubtreeTotals::default();
    let root_dev = fs::symlink_metadata(root)
        .ok()
        .as_ref()
        .and_then(file_identity)
        .map(|(dev, _, _)| dev);
    let mut seen_links: HashSet<(u64, u64)> = HashSet::new();
    crate::directory_reader::walk(root.to_path_buf(), cancel, workers, |event| {
        use crate::directory_reader::DirectoryWalkEvent;

        let DirectoryWalkEvent::Batch(_directory, entries) = event else {
            return Vec::new();
        };
        let mut children = Vec::new();
        for entry in entries {
            if entry.is_symlink() {
                continue;
            }
            if entry.is_dir() {
                // Don't cross onto another filesystem (a mount point inside
                // the walk would roll a whole other volume into this folder's
                // number). Uncounted as well as unentered, so counts and bytes
                // describe the same subtree.
                if entry.mount_point
                    || matches!((entry.identity, root_dev), (Some((dev, _, _)), Some(root_dev)) if dev != root_dev)
                {
                    continue;
                }
                t.dirs = t.dirs.saturating_add(1);
                children.push(entry.path);
            } else {
                // Hardlinks count once (cp -al trees, Homebrew Cellar).
                if let Some((dev, ino, nlink)) = entry.identity {
                    if nlink > 1 && !seen_links.insert((dev, ino)) {
                        continue;
                    }
                }
                t.files = t.files.saturating_add(1);
                t.apparent = t.apparent.saturating_add(entry.size);
                t.allocated = t.allocated.saturating_add(entry.allocated);
            }
        }
        children
    });
    t
}

/// An exact subtotal already known for a directory, offered to
/// [`recursive_totals_incremental`] so it need not read that subtree again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownSubtotal {
    pub totals: SubtreeTotals,
    /// When it was measured (Unix seconds). A total built on it is only as
    /// fresh as its oldest part.
    pub computed_at_unix: i64,
}

/// The subtotal of one directory inside a walked subtree, worth caching so
/// that opening the directory later answers without a walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectorySubtotal {
    pub path: PathBuf,
    /// The directory's own mtime as its parent listed it, in Unix seconds:
    /// the key a later visit validates the subtotal against.
    pub mtime_unix: i64,
    pub totals: SubtreeTotals,
}

/// Looks up the exact subtotal of the directory at a path, measured while
/// the directory had the given mtime (Unix seconds).
pub type KnownSubtotalLookup<'a> = &'a dyn Fn(&Path, i64) -> Option<KnownSubtotal>;

/// How [`recursive_totals_incremental`] should walk.
pub struct SubtreeWalkOptions<'a> {
    /// Ambient work nobody is waiting on: at most two readers, below
    /// interactive priority. `false` reads as fast as the volume allows.
    pub background: bool,
    /// How many directory levels below the root get a subtotal of their
    /// own. Deeper directories are summed into their ancestor at this
    /// depth, which bounds the walk's bookkeeping whatever the tree's size.
    pub subtotal_depth: u8,
    /// A subtotal is reported only for a directory holding at least this
    /// many items (files and folders, recursively): a smaller one is read
    /// again faster than a cache row is worth.
    pub subtotal_min_items: u64,
    /// The exact subtotal of the directory at this path, if one measured
    /// while the directory had this mtime (Unix seconds) is known and
    /// still trusted. Asked once per directory within `subtotal_depth`;
    /// a hit is used as is and the directory is not read.
    pub known: Option<KnownSubtotalLookup<'a>>,
}

/// What [`recursive_totals_incremental`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtreeWalk {
    /// The whole subtree was read. `false` when the walk was cancelled
    /// first: `totals` is then partial and must be discarded, while
    /// `subtotals` still lists only directories read to the end.
    pub complete: bool,
    /// The root's totals, exactly what [`recursive_totals`] returns.
    pub totals: SubtreeTotals,
    /// No file with several hard links lies underneath, so these totals can
    /// stand for the subtree inside a larger walk without counting a file
    /// twice. A subtree holding such files is exact on its own only.
    pub composable: bool,
    /// The oldest measurement among reused subtotals, `None` when every
    /// byte was read by this walk.
    pub oldest_reused_unix: Option<i64>,
    /// How many directories were answered by `known` instead of read.
    pub reused: u64,
    /// Subtotals of directories below the root, per the options. Each is
    /// exact and composable, and belongs to a directory whose subtree was
    /// read to the end, so the list is worth keeping even from a cancelled
    /// walk. Reused directories are not repeated here.
    pub subtotals: Vec<DirectorySubtotal>,
}

/// Whether a directory listing says how many hard links each file has.
///
/// A subtotal is only safe to reuse inside a larger walk when no file under
/// it has a second link somewhere else, and that takes the link count. Unix
/// listings carry it. The Windows listing (one query per directory) carries
/// the file identity but not the count, so every file there is treated as
/// possibly linked: totals stay exact, no walk is `composable`, and no
/// subtotal is reported.
pub const LINK_COUNTS_KNOWN: bool = !cfg!(windows);

/// One directory waiting to be read, with the subtotal slot its contents
/// are summed into.
struct SubtotalDir {
    path: PathBuf,
    slot: u32,
    depth: u8,
}

impl crate::directory_reader::DirectoryContext for SubtotalDir {
    fn directory_path(&self) -> &Path {
        &self.path
    }
}

/// A subtotal slot: the root (slot 0) or a directory within
/// `subtotal_depth` of it.
struct SubtotalSlot {
    parent: u32,
    /// Leaf name, to rebuild the path of the few slots worth reporting.
    name: std::ffi::OsString,
    mtime_unix: Option<i64>,
    totals: SubtreeTotals,
    /// A file with several hard links lies underneath.
    has_links: bool,
    /// Answered by `known`: already cached, never reported again.
    reused: bool,
    /// What is still unread below: directories summed into this slot plus
    /// child slots, each counted until it is read to the end. Zero means
    /// the slot's total is final.
    open: u32,
}

/// [`recursive_totals`] that also yields the subtotals of the directories
/// it passes through and skips the ones whose subtotal is already known.
/// The root's totals are identical to a plain walk's: a known subtotal is
/// accepted only from a caller that vouches it is exact and composable, and
/// a subtotal is reported only when no hard-linked file could make it differ
/// from walking that directory alone.
pub fn recursive_totals_incremental(
    root: &Path,
    cancel: &AtomicBool,
    options: &SubtreeWalkOptions<'_>,
) -> SubtreeWalk {
    use crate::directory_reader::WalkPriority;

    let (workers, priority) = if options.background {
        (
            crate::directory_reader::background_recursive_workers(root),
            WalkPriority::Background,
        )
    } else {
        (
            crate::directory_reader::recommended_recursive_workers(root),
            WalkPriority::User,
        )
    };
    incremental_walk(root, cancel, options, workers, priority)
}

fn incremental_walk(
    root: &Path,
    cancel: &AtomicBool,
    options: &SubtreeWalkOptions<'_>,
    workers: usize,
    priority: crate::directory_reader::WalkPriority,
) -> SubtreeWalk {
    use crate::directory_reader::DirectoryWalkEvent;

    let root_dev = fs::symlink_metadata(root)
        .ok()
        .as_ref()
        .and_then(file_identity)
        .map(|(dev, _, _)| dev);
    let mut seen_links: HashSet<(u64, u64)> = HashSet::new();
    let mut slots = vec![SubtotalSlot {
        parent: u32::MAX,
        name: std::ffi::OsString::new(),
        mtime_unix: None,
        totals: SubtreeTotals::default(),
        has_links: false,
        reused: false,
        open: 1,
    }];
    let mut oldest_reused: Option<i64> = None;
    let mut reused = 0u64;
    let initial = SubtotalDir {
        path: root.to_path_buf(),
        slot: 0,
        depth: 0,
    };
    crate::directory_reader::walk_at(initial, cancel, workers, priority, |event| {
        let (directory, entries) = match event {
            DirectoryWalkEvent::Batch(directory, entries) => (directory, entries),
            DirectoryWalkEvent::Done(directory, _) => {
                // A directory read to the end closes its share of the slot,
                // and a slot with nothing left open closes its share of its
                // parent. Once `cancel` is set a reader may have stopped
                // partway through and still reports Done, so nothing closes
                // from then on: what stays open is simply not reported.
                if !cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut index = directory.slot as usize;
                    loop {
                        slots[index].open = slots[index].open.saturating_sub(1);
                        if slots[index].open != 0 || index == 0 {
                            break;
                        }
                        index = slots[index].parent as usize;
                    }
                }
                return Vec::new();
            }
            DirectoryWalkEvent::Started(_) => return Vec::new(),
        };
        let slot = directory.slot as usize;
        let mut children = Vec::new();
        for entry in entries {
            if entry.is_symlink() {
                continue;
            }
            if entry.is_dir() {
                // Same rule as `recursive_totals`: never onto another
                // filesystem, uncounted as well as unentered.
                if entry.mount_point
                    || matches!((entry.identity, root_dev), (Some((dev, _, _)), Some(root_dev)) if dev != root_dev)
                {
                    continue;
                }
                slots[slot].totals.dirs = slots[slot].totals.dirs.saturating_add(1);
                if directory.depth >= options.subtotal_depth || slots.len() >= u32::MAX as usize {
                    slots[slot].open += 1;
                    children.push(SubtotalDir {
                        path: entry.path,
                        slot: directory.slot,
                        depth: directory.depth,
                    });
                    continue;
                }
                let mtime_unix = entry
                    .mtime
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64);
                let known = mtime_unix
                    .zip(options.known)
                    .and_then(|(mtime, known)| known(&entry.path, mtime));
                let child_slot = slots.len() as u32;
                slots.push(SubtotalSlot {
                    parent: directory.slot,
                    name: entry.path.file_name().unwrap_or_default().to_os_string(),
                    mtime_unix,
                    totals: known.map(|k| k.totals).unwrap_or_default(),
                    has_links: false,
                    reused: known.is_some(),
                    // Its own directory, unless the cache answered for it.
                    open: u32::from(known.is_none()),
                });
                match known {
                    Some(known) => {
                        reused += 1;
                        oldest_reused = Some(
                            oldest_reused
                                .map_or(known.computed_at_unix, |o| o.min(known.computed_at_unix)),
                        );
                    }
                    None => {
                        slots[slot].open += 1;
                        children.push(SubtotalDir {
                            path: entry.path,
                            slot: child_slot,
                            depth: directory.depth + 1,
                        });
                    }
                }
            } else {
                // Hardlinks count once (cp -al trees, Homebrew Cellar).
                if let Some((dev, ino, nlink)) = entry.identity {
                    if nlink > 1 {
                        slots[slot].has_links = true;
                        if !seen_links.insert((dev, ino)) {
                            continue;
                        }
                    }
                }
                let totals = &mut slots[slot].totals;
                totals.files = totals.files.saturating_add(1);
                totals.apparent = totals.apparent.saturating_add(entry.size);
                totals.allocated = totals.allocated.saturating_add(entry.allocated);
            }
        }
        children
    });

    // Fold every slot into its parent. A child's slot is always created
    // after its parent's, so one reverse pass sees children first.
    for index in (1..slots.len()).rev() {
        let (totals, has_links, parent) = {
            let slot = &slots[index];
            (slot.totals, slot.has_links, slot.parent as usize)
        };
        let into = &mut slots[parent];
        into.totals.apparent = into.totals.apparent.saturating_add(totals.apparent);
        into.totals.allocated = into.totals.allocated.saturating_add(totals.allocated);
        into.totals.files = into.totals.files.saturating_add(totals.files);
        into.totals.dirs = into.totals.dirs.saturating_add(totals.dirs);
        into.has_links |= has_links;
    }

    let mut subtotals = Vec::new();
    for index in 1..slots.len() {
        let slot = &slots[index];
        let Some(mtime_unix) = slot.mtime_unix else {
            continue;
        };
        if slot.open != 0
            || slot.reused
            || slot.has_links
            || slot.totals.files.saturating_add(slot.totals.dirs) < options.subtotal_min_items
        {
            continue;
        }
        let mut names = vec![slot.name.as_os_str()];
        let mut up = slot.parent as usize;
        while up != 0 {
            names.push(slots[up].name.as_os_str());
            up = slots[up].parent as usize;
        }
        let mut path = root.to_path_buf();
        path.extend(names.into_iter().rev());
        subtotals.push(DirectorySubtotal {
            path,
            mtime_unix,
            totals: slot.totals,
        });
    }
    SubtreeWalk {
        complete: slots[0].open == 0,
        totals: slots[0].totals,
        composable: !slots[0].has_links,
        oldest_reused_unix: oldest_reused,
        reused,
        subtotals,
    }
}

/// `(st_dev, st_ino, st_nlink)` on Unix; `None` where the identity
/// triple isn't exposed (Windows would need `BY_HANDLE_FILE_INFORMATION`
///, opening a handle per file, which the OneDrive-hydration rule
/// forbids on the scan path).
#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> Option<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino(), meta.nlink()))
}
#[cfg(not(unix))]
fn file_identity(_meta: &fs::Metadata) -> Option<(u64, u64, u64)> {
    None
}

/// The system→data crossings macOS sanctions for its merged volume
/// view, read from `/usr/share/firmlinks` (tab-separated, left column
/// is the system-volume path, e.g. `/Users`). Empty off macOS or if
/// the file is unreadable: the scan then simply refuses all device
/// crossings.
fn firmlink_targets() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        fs::read_to_string("/usr/share/firmlinks")
            .map(|s| {
                s.lines()
                    .filter_map(|line| line.split('\t').next())
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Coarse iCloud-detection by path prefix: macOS stores all
/// ubiquity-managed files under `~/Library/Mobile Documents/`. Cheap
/// (a string starts_with), no NSURL call per file. Doesn't tell us
/// whether a given file is a downloaded copy vs a placeholder; the
/// renderer just paints a cloud glyph either way.
pub(crate) fn icloud_root() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join("Library/Mobile Documents"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub(crate) fn is_icloud_path_with_root(path: &Path, root: Option<&Path>) -> bool {
    root.is_some_and(|root| path.starts_with(root))
}

/// macOS package detection by extension. Stays in sync with the
/// classify_extension list so categorization and descent agree.
pub(crate) fn is_mac_package(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ["app", "bundle", "framework", "plugin", "kext", "xcodeproj"]
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Filter helper for callers that want a single mtime as `SystemTime`
/// without taking a dep on `ferail-disk-usage` directly.
#[allow(dead_code)]
pub fn mtime_of(meta: &fs::Metadata) -> Option<SystemTime> {
    meta.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    /// Build a small fixture: tmp/{a.txt(10B), sub/{b.txt(20B), c.png(30B)}}
    fn fixture() -> tempdir_lite::TempDir {
        let tmp = tempdir_lite::TempDir::new("dufix").expect("tmpdir");
        let root = tmp.path();
        let mut f = File::create(root.join("a.txt")).unwrap();
        f.write_all(&[0u8; 10]).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        let mut f = File::create(root.join("sub").join("b.txt")).unwrap();
        f.write_all(&[0u8; 20]).unwrap();
        let mut f = File::create(root.join("sub").join("c.png")).unwrap();
        f.write_all(&[0u8; 30]).unwrap();
        tmp
    }

    #[test]
    fn scan_emits_facts_and_aggregates_via_apply() {
        let tmp = fixture();
        let fs_native = NativeFs::new();
        let cancel = AtomicBool::new(false);
        let mut all = Vec::new();
        let err = fs_native.scan_disk_usage(
            tmp.path(),
            DEFAULT_DU_BATCH,
            &cancel,
            false,
            |batch| all.extend(batch),
            |_| {},
        );
        assert!(err.is_none());

        let canonical = fs::canonicalize(tmp.path()).unwrap();
        let root_id = fs_native.id_for_path(&canonical);
        let mut tree = ferail_disk_usage::DiskUsageTree::new(root_id);
        tree.apply_facts(&all);

        let layout = ferail_disk_usage::build_layout_node(&tree, root_id, 4);
        // 10 + 20 + 30 = 60 bytes total.
        assert_eq!(layout.size_bytes, 60);
        // Children: a.txt (10) + sub (50). Sorted descending → sub first.
        assert_eq!(layout.children.len(), 2);
        assert_eq!(layout.children[0].size_bytes, 50);
        assert_eq!(layout.children[0].kind, NodeKind::Container);
    }

    #[test]
    fn local_scan_ids_do_not_enter_process_path_map() {
        let tmp = fixture();
        let fs_native = NativeFs::new();
        let cancel = AtomicBool::new(false);
        let id_base = 1_u64 << 62;
        let mut all = Vec::new();
        let err = fs_native.scan_disk_usage_local(
            tmp.path(),
            DEFAULT_DU_BATCH,
            &cancel,
            false,
            id_base,
            |batch| all.extend(batch),
            |_| {},
        );
        assert!(err.is_none());

        let ids: Vec<_> = all
            .iter()
            .filter_map(|fact| match fact {
                DiskUsageFact::NodeDiscovered { node, .. } => Some(*node),
                _ => None,
            })
            .collect();
        assert_eq!(ids.first().map(|id| id.as_raw()), Some(id_base + 1));
        assert!(ids.iter().all(|id| fs_native.path_for(*id).is_none()));
    }

    #[test]
    fn recursive_size_sums_all_files() {
        let tmp = fixture();
        let cancel = AtomicBool::new(false);
        assert_eq!(recursive_size(tmp.path(), &cancel), 60);
    }

    #[test]
    fn recursive_totals_counts_files_and_dirs() {
        // fixture: a.txt + sub/{b.txt, c.png} → 3 files, 1 sub-dir,
        // 60 bytes. Counts are recursive and exclude the root itself.
        let tmp = fixture();
        let cancel = AtomicBool::new(false);
        let t = recursive_totals(tmp.path(), &cancel);
        assert_eq!(t.apparent, 60);
        assert_eq!(t.files, 3);
        assert_eq!(t.dirs, 1);
    }

    #[cfg(unix)]
    #[test]
    fn recursive_totals_hardlink_counts_once() {
        // A second name for a.txt must not inflate the file count or
        // the byte total, same dedup that protects the size axis.
        let tmp = fixture();
        let root = tmp.path();
        fs::hard_link(root.join("a.txt"), root.join("a-link.txt")).unwrap();
        let cancel = AtomicBool::new(false);
        let t = recursive_totals(root, &cancel);
        assert_eq!(t.apparent, 60);
        assert_eq!(t.files, 3);
        assert_eq!(t.dirs, 1);
    }

    #[test]
    fn recursive_totals_cancel_returns_early() {
        let tmp = fixture();
        let cancel = AtomicBool::new(true);
        let t = recursive_totals(tmp.path(), &cancel);
        assert_eq!(t, SubtreeTotals::default());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn hardlinked_files_count_once() {
        let tmp = fixture();
        let root = tmp.path();
        // a.txt (10 B) gains a second name: the bytes must not
        // count twice, in either the plain sum or the fact stream.
        fs::hard_link(root.join("a.txt"), root.join("a-link.txt")).unwrap();
        let cancel = AtomicBool::new(false);
        // The small synchronous helper still uses portable `std::fs`
        // metadata on Windows. The production scan below uses the native
        // batched reader, whose file IDs make hard-link accounting exact.
        #[cfg(unix)]
        assert_eq!(recursive_size(root, &cancel), 60);

        let fs_native = NativeFs::new();
        let mut all = Vec::new();
        let err = fs_native.scan_disk_usage(
            root,
            DEFAULT_DU_BATCH,
            &cancel,
            false,
            |batch| all.extend(batch),
            |_| {},
        );
        assert!(err.is_none());
        let canonical = fs::canonicalize(root).unwrap();
        let root_id = fs_native.id_for_path(&canonical);
        let mut tree = ferail_disk_usage::DiskUsageTree::new(root_id);
        tree.apply_facts(&all);
        let layout = ferail_disk_usage::build_layout_node(&tree, root_id, 4);
        assert_eq!(layout.size_bytes, 60);
    }

    fn incremental(
        root: &Path,
        background: bool,
        depth: u8,
        min_items: u64,
        known: Option<KnownSubtotalLookup<'_>>,
    ) -> SubtreeWalk {
        recursive_totals_incremental(
            root,
            &AtomicBool::new(false),
            &SubtreeWalkOptions {
                background,
                subtotal_depth: depth,
                subtotal_min_items: min_items,
                known,
            },
        )
    }

    fn dir_mtime(path: &Path) -> i64 {
        fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[test]
    fn incremental_matches_the_plain_walk_and_reports_subtotals() {
        let tmp = fixture();
        let root = tmp.path();
        let plain = recursive_totals(root, &AtomicBool::new(false));
        // Both priorities read the same tree to the same totals.
        for background in [false, true] {
            let walk = incremental(root, background, 4, 1, None);
            assert!(walk.complete);
            assert_eq!(walk.totals, plain);
            assert_eq!(walk.composable, LINK_COUNTS_KNOWN);
            assert_eq!(walk.reused, 0);
            assert_eq!(walk.oldest_reused_unix, None);
            if !LINK_COUNTS_KNOWN {
                assert!(walk.subtotals.is_empty());
                continue;
            }
            assert_eq!(
                walk.subtotals,
                vec![DirectorySubtotal {
                    path: root.join("sub"),
                    mtime_unix: dir_mtime(&root.join("sub")),
                    totals: SubtreeTotals {
                        apparent: 50,
                        allocated: walk.subtotals[0].totals.allocated,
                        files: 2,
                        dirs: 0,
                    },
                }]
            );
        }
        // Below the size worth a cache row, or with no subtotal depth,
        // the totals are unchanged and nothing is reported.
        assert!(incremental(root, false, 4, 3, None).subtotals.is_empty());
        let flat = incremental(root, false, 0, 1, None);
        assert_eq!(flat.totals, plain);
        assert!(flat.subtotals.is_empty());
    }

    #[test]
    fn incremental_uses_a_known_subtotal_instead_of_reading() {
        let tmp = fixture();
        let root = tmp.path();
        let sub = root.join("sub");
        let sub_mtime = dir_mtime(&sub);
        // Deliberately not what is on disk: proof the directory was not read.
        let vouched = SubtreeTotals {
            apparent: 1_000,
            allocated: 4_096,
            files: 7,
            dirs: 2,
        };
        let known = |path: &Path, mtime: i64| {
            (path == sub && mtime == sub_mtime).then_some(KnownSubtotal {
                totals: vouched,
                computed_at_unix: 42,
            })
        };
        let walk = incremental(root, false, 4, 1, Some(&known));
        assert_eq!(walk.totals.apparent, 10 + 1_000);
        assert_eq!(walk.totals.files, 1 + 7);
        assert_eq!(walk.totals.dirs, 1 + 2);
        assert_eq!(walk.reused, 1);
        assert_eq!(walk.oldest_reused_unix, Some(42));
        assert!(walk.subtotals.is_empty(), "a reused subtotal is already cached");
    }

    #[test]
    fn incremental_folds_directories_past_the_depth_into_their_ancestor() {
        let tmp = tempdir_lite::TempDir::new("dudepth").expect("tmpdir");
        let root = tmp.path();
        fs::create_dir_all(root.join("x/y/z")).unwrap();
        File::create(root.join("x/y/z/deep.bin"))
            .unwrap()
            .write_all(&[0u8; 7])
            .unwrap();
        let walk = incremental(root, false, 1, 1, None);
        assert_eq!((walk.totals.apparent, walk.totals.files, walk.totals.dirs), (7, 1, 3));
        if !LINK_COUNTS_KNOWN {
            assert!(walk.subtotals.is_empty());
            return;
        }
        assert_eq!(walk.subtotals.len(), 1);
        assert_eq!(walk.subtotals[0].path, root.join("x"));
        let x = walk.subtotals[0].totals;
        assert_eq!((x.apparent, x.files, x.dirs), (7, 1, 2));
        // Two levels: `x` and `x/y`, each with its own exact subtotal.
        let paths: Vec<PathBuf> = incremental(root, false, 2, 1, None)
            .subtotals
            .into_iter()
            .map(|s| s.path)
            .collect();
        assert_eq!(paths, vec![root.join("x"), root.join("x/y")]);
    }

    /// A cancelled walk keeps the subtotals of the directories it read to
    /// the end and nothing else. Read on the calling thread, breadth
    /// first, the order is fixed: `done` is read in full on the level
    /// before `trigger` is discovered, and discovering it cancels.
    #[test]
    fn a_cancelled_walk_keeps_only_subtotals_read_to_the_end() {
        let tmp = tempdir_lite::TempDir::new("ducancel").expect("tmpdir");
        let root = tmp.path();
        fs::create_dir_all(root.join("done")).unwrap();
        fs::create_dir_all(root.join("slow/mid/trigger")).unwrap();
        for (file, len) in [("done/d.bin", 5), ("slow/s.bin", 7), ("slow/mid/trigger/t.bin", 9)] {
            File::create(root.join(file))
                .unwrap()
                .write_all(&vec![0u8; len])
                .unwrap();
        }
        let cancel = AtomicBool::new(false);
        let trigger = root.join("slow/mid/trigger");
        let cancel_at_trigger = |path: &Path, _mtime: i64| {
            if path == trigger {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            None
        };
        let walk = incremental_walk(
            root,
            &cancel,
            &SubtreeWalkOptions {
                background: false,
                subtotal_depth: 4,
                subtotal_min_items: 1,
                known: Some(&cancel_at_trigger),
            },
            1,
            crate::directory_reader::WalkPriority::User,
        );
        assert!(!walk.complete);
        let kept: Vec<(PathBuf, u64)> = walk
            .subtotals
            .iter()
            .map(|s| (s.path.clone(), s.totals.apparent))
            .collect();
        let expected = if LINK_COUNTS_KNOWN {
            vec![(root.join("done"), 5)]
        } else {
            Vec::new()
        };
        assert_eq!(kept, expected);
    }

    /// The same promise on the threaded, depth-first background walk,
    /// whatever order its readers take: every subtotal a cancelled walk
    /// reports is what walking that directory alone gives.
    #[test]
    fn a_cancelled_background_walk_reports_only_exact_subtotals() {
        let tmp = tempdir_lite::TempDir::new("dubgcancel").expect("tmpdir");
        let root = tmp.path();
        for branch in 0..6 {
            for leaf in 0..4 {
                let dir = root.join(format!("b{branch}/l{leaf}"));
                fs::create_dir_all(&dir).unwrap();
                for file in 0..3 {
                    File::create(dir.join(format!("f{file}")))
                        .unwrap()
                        .write_all(&[0u8; 11])
                        .unwrap();
                }
            }
        }
        for stop_after in [1usize, 5, 12, 20] {
            let cancel = AtomicBool::new(false);
            let asked = std::cell::Cell::new(0usize);
            let cancel_later = |_path: &Path, _mtime: i64| {
                asked.set(asked.get() + 1);
                if asked.get() >= stop_after {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                None
            };
            let walk = recursive_totals_incremental(
                root,
                &cancel,
                &SubtreeWalkOptions {
                    background: true,
                    subtotal_depth: 4,
                    subtotal_min_items: 1,
                    known: Some(&cancel_later),
                },
            );
            assert!(!walk.complete);
            for sub in &walk.subtotals {
                assert_eq!(
                    sub.totals,
                    recursive_totals(&sub.path, &AtomicBool::new(false)),
                    "{} after {stop_after} lookups",
                    sub.path.display()
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn incremental_never_reports_a_subtotal_a_hard_link_could_skew() {
        // The same file under two directories counts once in the root, so
        // one of the two directories is summed short of what walking it
        // alone would give. Neither may be cached as a subtotal, and the
        // root is exact but not reusable inside a larger walk.
        let tmp = fixture();
        let root = tmp.path();
        fs::create_dir(root.join("other")).unwrap();
        fs::hard_link(root.join("sub/b.txt"), root.join("other/b-link.txt")).unwrap();
        fs::create_dir(root.join("plain")).unwrap();
        File::create(root.join("plain/p.bin"))
            .unwrap()
            .write_all(&[0u8; 5])
            .unwrap();
        let walk = incremental(root, false, 4, 1, None);
        assert_eq!(walk.totals, recursive_totals(root, &AtomicBool::new(false)));
        assert_eq!(walk.totals.apparent, 65);
        assert!(!walk.composable);
        let paths: Vec<PathBuf> = walk.subtotals.iter().map(|s| s.path.clone()).collect();
        assert_eq!(paths, vec![root.join("plain")]);
    }

    #[test]
    fn recursive_size_cancel_returns_early() {
        let tmp = fixture();
        let cancel = AtomicBool::new(true);
        // Cancelled before entering the root: nothing summed.
        assert_eq!(recursive_size(tmp.path(), &cancel), 0);
    }

    #[test]
    fn scan_top_level_missing_returns_error() {
        let fs_native = NativeFs::new();
        let cancel = AtomicBool::new(false);
        let err = fs_native.scan_disk_usage(
            Path::new("/this/path/does/not/exist/we/hope"),
            DEFAULT_DU_BATCH,
            &cancel,
            false,
            |_| {},
            |_| {},
        );
        assert!(matches!(
            err,
            Some(EnumerationError::NotFound) | Some(EnumerationError::Other(_))
        ));
    }

    #[test]
    fn scan_respects_cancel_mid_walk() {
        let tmp = fixture();
        let fs_native = NativeFs::new();
        let cancel = AtomicBool::new(true);
        let mut batches = 0usize;
        let err = fs_native.scan_disk_usage(
            tmp.path(),
            DEFAULT_DU_BATCH,
            &cancel,
            false,
            |_| batches += 1,
            |_| {},
        );
        assert!(err.is_none());
        // Cancelled before entering: at most a small partial flush.
        assert!(batches <= 1);
    }
}

/// Tiny in-process tempdir helper so we don't add `tempfile` to the dep
/// list just for unit tests. Drops the directory on `Drop`.
#[cfg(test)]
mod tempdir_lite {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        pub fn new(prefix: &str) -> io::Result<Self> {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("ferail-{prefix}-{pid}-{nanos}-{n}"));
            fs::create_dir(&path)?;
            Ok(Self { path })
        }

        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

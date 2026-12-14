//! Duplicate-finder funnel ([docs/features/DUPLICATES.md]).
//!
//! The progressive funnel every serious dedup tool converges on, because
//! it minimizes I/O:
//!
//! 1. **Walk + group by size**: a unique size cannot be a duplicate, so
//!    it is dropped with zero hashing.
//! 2. **Partial hash** (first 64 KB, xxh3) on size-collision groups only.
//! 3. **Full hash** (BLAKE3) on partial-hash-collision groups only, or,
//!    with `paranoid`, a byte-for-byte confirm that removes any
//!    hash-collision doubt.
//! 4. **Group by full hash** and emit.
//!
//! Duplicate finding is I/O-bound, not CPU-bound: hashing runs at
//! multi-GB/s, the disk is the bottleneck. The two levers that matter are
//! therefore (a) reading as little as possible, the funnel, and (b) not
//! re-reading across runs: the optional [`DupeHashCache`], which the
//! GPUI layer backs with the `files` table so a rescan skips full hashing
//! entirely.
//!
//! Mac-safe, matching the disk-usage walker: dataless iCloud placeholders
//! are skipped (never downloaded to hash), packages are opaque by
//! default, symlinks are never followed, per-dir read errors are
//! absorbed. Hard links (and, later, APFS clones) are flagged because
//! they share storage: they are duplicate *file IDs*, not duplicate
//! *bytes*, and reclaim no space if deleted.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ferail_core::{EnumerationError, NodeId};

use crate::disk_usage_scanner::is_mac_package;
use crate::{map_io_error, NativeFs};

/// Bytes hashed for the partial-hash filter stage.
pub const PARTIAL_HASH_BYTES: usize = 64 * 1024;
/// Default fact-batch size.
pub const DEFAULT_DUPE_BATCH: usize = 64;
const PROGRESS_THROTTLE_MS: u128 = 250;
const SIMILAR_THUMBNAIL_PX: u32 = 128;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DupeMode {
    #[default]
    Exact,
    Similar,
}

/// Scan options.
#[derive(Clone, Debug)]
pub struct DupeOpts {
    pub mode: DupeMode,
    /// Verify byte-for-byte within each full-hash group, splitting off any
    /// member that doesn't actually match. Removes hash-collision risk at
    /// the cost of re-reading confirmed groups.
    pub paranoid: bool,
    /// Hash undownloaded iCloud placeholders too (forces a download).
    /// Off by default: the prime directive forbids surprise downloads.
    pub scan_cloud: bool,
    /// Descend into macOS packages (`*.app`, `*.bundle`, …) and compare
    /// their inner files. Off by default: packages are opaque leaves and
    /// are not themselves compared (whole-bundle comparison is future).
    pub follow_packages: bool,
    /// Ignore files smaller than this. 0-byte files are always ignored.
    pub min_size: u64,
}

impl Default for DupeOpts {
    fn default() -> Self {
        Self {
            mode: DupeMode::Exact,
            paranoid: false,
            scan_cloud: false,
            follow_packages: false,
            min_size: 1,
        }
    }
}

/// One member of a duplicate group.
#[derive(Clone, Debug)]
pub struct DupeMember {
    pub node: NodeId,
    pub path: PathBuf,
    /// Last-modified time (Unix seconds), so the UI can offer
    /// "keep newest" without re-stat-ing each row.
    pub mtime_unix: i64,
    /// Logical file bytes. Exact groups all share one size; similar-image
    /// groups do not.
    pub bytes: u64,
    /// `(dev, inode)` identity. Members sharing this are hard links to the
    /// same bytes, one occupant of disk, several names.
    pub file_id: Option<(u64, u64)>,
    /// This member's `(dev, inode)` already appeared earlier in the
    /// group: it is a hard link, so deleting it reclaims nothing.
    pub is_hardlink: bool,
    /// This member is a distinct inode that nonetheless shares physical
    /// storage with an earlier member via an APFS clone (`clonefile`):
    /// deleting it reclaims nothing either. Always `false` off macOS.
    pub is_clone: bool,
    /// Present only for Similar Images results. Kept in memory and dropped
    /// with the result surface; never written to the metadata database.
    pub image: Option<SimilarImageInfo>,
}

#[derive(Clone, Debug)]
pub struct SimilarImageInfo {
    pub width: u32,
    pub height: u32,
    pub dhash_distance: u32,
    pub phash_distance: u32,
    pub thumbnail: Option<crate::perceptual::PerceptualThumbnail>,
    pub is_best: bool,
}

/// Compact, scan-local source for interactive Similar Images regrouping.
/// It is emitted once after decoding and is never persisted or registered in
/// a process-wide path store. Only images that have at least one neighbour at
/// the widest supported criteria are retained, because stricter criteria can
/// never bring any other image into a group.
#[derive(Clone, Debug)]
pub struct SimilarImageIndexEntry {
    pub node: NodeId,
    pub path: PathBuf,
    pub mtime_unix: i64,
    pub bytes: u64,
    pub file_id: Option<(u64, u64)>,
    /// `(device, physical offset of logical block 0)` on macOS/APFS. Equal
    /// keys identify clone-shared storage without doing I/O during regrouping.
    pub clone_key: Option<(u64, i64)>,
    pub signature: crate::perceptual::PerceptualSignature,
    pub thumbnail: Option<crate::perceptual::PerceptualThumbnail>,
}

impl DupeMember {
    /// True for a member that occupies no storage of its own: a hard
    /// link or a clone of an earlier member. The reclaimable total
    /// counts only the others.
    pub fn shares_storage(&self) -> bool {
        self.is_hardlink || self.is_clone
    }
}

/// Streamed result of the funnel.
#[derive(Clone, Debug)]
pub enum DupeFact {
    /// A confirmed group of ≥2 byte-identical files.
    Group {
        mode: DupeMode,
        /// BLAKE3 hex of the content (empty in `paranoid` mode, where
        /// grouping is by byte-equality rather than a digest).
        full_hash: String,
        /// Logical bytes of each member.
        bytes_each: u64,
        members: Vec<DupeMember>,
        /// Distinct on-disk occupants: the number of unique `file_id`s.
        /// `members.len() - distinct_occupants` names are hard links that
        /// reclaim nothing if removed.
        distinct_occupants: usize,
    },
    /// One memory-only perceptual index plus its recommended/default grouping.
    /// Changing UI criteria reruns grouping against `images` without touching
    /// the filesystem or persistent cache.
    SimilarIndex {
        images: Vec<SimilarImageIndexEntry>,
        clusters: Vec<crate::perceptual::SimilarityCluster>,
    },
}

/// Running totals for the status bar.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DupePhase {
    #[default]
    Enumerating,
    Analyzing,
    Grouping,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DupeStats {
    pub phase: DupePhase,
    pub folders_scanned: u64,
    pub files_scanned: u64,
    pub images_discovered: u64,
    pub images_analyzed: u64,
    pub images_total: u64,
    pub bytes_hashed: u64,
    pub groups_found: u64,
}

/// Persistent hash cache, keyed on `(path, size, mtime)`. The GPUI layer
/// implements this over the `files` table so a second scan of a tree
/// reuses prior full hashes and skips the expensive read. `None` (no
/// cache) is always correct, just slower on rescans.
pub trait DupeHashCache {
    /// Cached BLAKE3 hex for this exact `(path, size, mtime)`, if any.
    fn get_full(&self, path: &Path, size: u64, mtime_unix: i64) -> Option<String>;
    /// Record a freshly computed BLAKE3 hex.
    fn put_full(&self, path: &Path, size: u64, mtime_unix: i64, hash: &str);
    /// The stored hash for `path` together with the size and mtime it was
    /// recorded against, whatever they are now. Verify Integrity needs the
    /// key as well as the hash: a different hash under an unchanged key is
    /// corruption, under a changed key an ordinary edit. `None` when nothing
    /// is stored (the default for caches that cannot answer).
    fn get_record(&self, _path: &Path) -> Option<CachedHash> {
        None
    }
    /// Whether a hash for `path` would be kept at all. `false` under a
    /// location the privacy settings exclude, where [`Self::put_full`] is a
    /// no-op.
    fn records(&self, _path: &Path) -> bool {
        true
    }
    /// [`Self::put_full`] keyed down to the nanosecond of the mtime, for
    /// Verify Integrity's same-second rewrite check. Caches that keep
    /// seconds only store it as `put_full` would.
    fn put_full_keyed(
        &self,
        path: &Path,
        size: u64,
        mtime_unix: i64,
        mtime_nanos: Option<u32>,
        hash: &str,
    ) {
        let _ = mtime_nanos;
        self.put_full(path, size, mtime_unix, hash);
    }
}

/// A stored content hash with the key it was recorded under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedHash {
    pub size: u64,
    pub mtime_unix: i64,
    /// The sub-second part of the mtime, when it was recorded.
    pub mtime_nanos: Option<u32>,
    /// BLAKE3 hex.
    pub hash: String,
}

/// A candidate file gathered during the walk.
#[derive(Clone)]
struct Candidate {
    node: NodeId,
    path: PathBuf,
    size: u64,
    mtime_unix: i64,
    file_id: Option<(u64, u64)>,
}

impl NativeFs {
    /// Run the duplicate-finder funnel over `root`. Emits a [`DupeFact`]
    /// per confirmed group through `on_batch`; reports throttled progress
    /// through `on_progress`. `cancel` is honored at every stage.
    ///
    /// `cache`, when supplied, is consulted before full-hashing and
    /// written through on miss.
    // The duplicate-finder funnel genuinely needs each of these inputs.
    #[allow(clippy::too_many_arguments)]
    pub fn find_duplicates(
        &self,
        root: &Path,
        opts: &DupeOpts,
        cache: Option<&dyn DupeHashCache>,
        batch_size: usize,
        cancel: &AtomicBool,
        mut on_batch: impl FnMut(Vec<DupeFact>),
        mut on_progress: impl FnMut(DupeStats),
    ) -> Option<EnumerationError> {
        ferail_core::path_guard::assert_off_ui_thread("find_duplicates");
        let canonical_root = match fs::canonicalize(root) {
            Ok(p) => p,
            Err(e) => return Some(map_io_error(&e)),
        };
        match fs::read_dir(&canonical_root) {
            Ok(rd) => drop(rd),
            Err(e) => return Some(map_io_error(&e)),
        }

        let mut stats = DupeStats::default();
        let mut last_progress = Instant::now();

        // Shared stage: one privacy-preserving local walk. Exact mode buckets
        // by size immediately; Similar mode keeps only supported image paths
        // and performs all decoding after the walk.
        let mut by_size: HashMap<u64, Vec<Candidate>> = HashMap::new();
        let mut similar_candidates: Vec<Candidate> = Vec::new();
        // Similar-result ids are tab-local handles. Keep them out of
        // NativeFs's process-wide NodeId→path registry so private photo paths
        // disappear when the active result surface is dropped.
        let mut similar_node_raw = 1u64 << 63;
        let mut stack: Vec<PathBuf> = vec![canonical_root];
        while let Some(dir) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let read_dir = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(_) => continue,
            };
            stats.folders_scanned = stats.folders_scanned.saturating_add(1);
            for dirent in read_dir.flatten() {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let path = dirent.path();
                let meta = match fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                let ft = meta.file_type();
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    let pkg = is_mac_package(&path);
                    if pkg && !opts.follow_packages {
                        continue; // opaque leaf, not compared
                    }
                    stack.push(path);
                    continue;
                }
                // Regular file.
                if !opts.scan_cloud && is_dataless(&meta) {
                    continue;
                }
                let size = meta.len();
                if size == 0 || size < opts.min_size {
                    continue;
                }
                stats.files_scanned = stats.files_scanned.saturating_add(1);
                let node = match opts.mode {
                    DupeMode::Exact => self.root(), // replaced only for confirmed members below
                    DupeMode::Similar => {
                        let node = NodeId::from_raw(similar_node_raw).expect("nonzero similar id");
                        similar_node_raw = similar_node_raw.wrapping_add(1).max(1u64 << 63);
                        node
                    }
                };
                let candidate = Candidate {
                    node,
                    path,
                    size,
                    mtime_unix: mtime_unix(&meta),
                    file_id: file_id(&meta),
                };
                match opts.mode {
                    DupeMode::Exact => by_size.entry(size).or_default().push(candidate),
                    DupeMode::Similar
                        if crate::perceptual::is_supported_image_path(&candidate.path) =>
                    {
                        stats.images_discovered = stats.images_discovered.saturating_add(1);
                        similar_candidates.push(candidate)
                    }
                    DupeMode::Similar => {}
                }
            }
            if last_progress.elapsed().as_millis() >= PROGRESS_THROTTLE_MS {
                on_progress(stats);
                last_progress = Instant::now();
            }
        }

        if opts.mode == DupeMode::Similar {
            stats.phase = DupePhase::Analyzing;
            stats.images_total = similar_candidates.len() as u64;
            on_progress(stats);
            find_similar_images(
                similar_candidates,
                batch_size,
                cancel,
                &mut stats,
                &mut on_batch,
                &mut on_progress,
            );
            return None;
        }

        // Stage 2 + 3: within each size collision, partial-hash, then
        // full-hash the partial collisions, then group + emit.
        if exact_funnel(
            by_size,
            opts,
            cache,
            batch_size,
            cancel,
            &mut stats,
            &mut |mut facts| {
                for fact in &mut facts {
                    if let DupeFact::Group { members, .. } = fact {
                        for member in members {
                            member.node = self.id_for_path(&member.path);
                        }
                    }
                }
                on_batch(facts);
            },
        ) {
            on_progress(stats);
        }
        None
    }
}

/// A file the caller already enumerated (a Disk Usage scan): its identity
/// in the caller's tree, its absolute path, and the size the walk saw.
#[derive(Clone, Debug)]
pub struct KnownFile {
    pub node: NodeId,
    pub path: PathBuf,
    pub size: u64,
}

/// Run the exact funnel over files the caller already knows instead of
/// walking a root again. Sizes from the caller's walk bucket the files
/// with zero I/O; only members of a size collision are then stat-ed (live
/// size, mtime, `(dev, inode)`, dataless flag), so a file that changed
/// since the walk is judged by what is on disk now. Directories (opaque
/// packages), symlinks and, unless `opts.scan_cloud`, cloud placeholders
/// are skipped exactly as [`NativeFs::find_duplicates`] skips them, and
/// the same hard-link / clone flags keep `distinct_occupants` honest.
/// Member `node`s are the caller's ids. `cancel` is honoured throughout.
pub fn find_duplicates_among(
    files: Vec<KnownFile>,
    opts: &DupeOpts,
    cache: Option<&dyn DupeHashCache>,
    batch_size: usize,
    cancel: &AtomicBool,
    mut on_batch: impl FnMut(Vec<DupeFact>),
    mut on_progress: impl FnMut(DupeStats),
) {
    ferail_core::path_guard::assert_off_ui_thread("find_duplicates_among");
    let mut stats = DupeStats::default();
    let mut by_known_size: HashMap<u64, Vec<KnownFile>> = HashMap::new();
    for file in files {
        if file.size == 0 || file.size < opts.min_size {
            continue;
        }
        by_known_size.entry(file.size).or_default().push(file);
    }
    let mut by_size: HashMap<u64, Vec<Candidate>> = HashMap::new();
    let mut last_progress = Instant::now();
    for (_, group) in by_known_size {
        if group.len() < 2 {
            continue;
        }
        for file in group {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let Ok(meta) = fs::symlink_metadata(&file.path) else {
                continue;
            };
            if !meta.file_type().is_file() || (!opts.scan_cloud && is_dataless(&meta)) {
                continue;
            }
            let size = meta.len();
            if size == 0 || size < opts.min_size {
                continue;
            }
            stats.files_scanned = stats.files_scanned.saturating_add(1);
            by_size.entry(size).or_default().push(Candidate {
                node: file.node,
                path: file.path,
                size,
                mtime_unix: mtime_unix(&meta),
                file_id: file_id(&meta),
            });
            if last_progress.elapsed().as_millis() >= PROGRESS_THROTTLE_MS {
                on_progress(stats);
                last_progress = Instant::now();
            }
        }
    }
    stats.phase = DupePhase::Analyzing;
    on_progress(stats);
    if exact_funnel(
        by_size,
        opts,
        cache,
        batch_size,
        cancel,
        &mut stats,
        &mut on_batch,
    ) {
        on_progress(stats);
    }
}

/// Stages 2 to 4 of the exact funnel over size-bucketed candidates:
/// partial hash, cache-aware full hash (optionally byte-verified), group
/// and emit. Returns `false` early, flushing what it has, when `cancel` is
/// raised.
fn exact_funnel(
    by_size: HashMap<u64, Vec<Candidate>>,
    opts: &DupeOpts,
    cache: Option<&dyn DupeHashCache>,
    batch_size: usize,
    cancel: &AtomicBool,
    stats: &mut DupeStats,
    on_batch: &mut impl FnMut(Vec<DupeFact>),
) -> bool {
    let mut buffer: Vec<DupeFact> = Vec::with_capacity(batch_size);
    for (size, cands) in by_size {
        if cands.len() < 2 {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            if !buffer.is_empty() {
                on_batch(std::mem::take(&mut buffer));
            }
            return false;
        }

        // Partial-hash filter.
        let mut by_partial: HashMap<u64, Vec<Candidate>> = HashMap::new();
        for c in cands {
            if cancel.load(Ordering::Relaxed) {
                if !buffer.is_empty() {
                    on_batch(std::mem::take(&mut buffer));
                }
                return false;
            }
            let Some(ph) = partial_hash(&c.path) else {
                continue;
            };
            stats.bytes_hashed = stats
                .bytes_hashed
                .saturating_add(size.min(PARTIAL_HASH_BYTES as u64));
            by_partial.entry(ph).or_default().push(c);
        }

        for (_ph, group) in by_partial {
            if group.len() < 2 {
                continue;
            }
            if cancel.load(Ordering::Relaxed) {
                if !buffer.is_empty() {
                    on_batch(std::mem::take(&mut buffer));
                }
                return false;
            }

            // Full-hash (cache-aware) the partial collision.
            let mut by_full: HashMap<String, Vec<Candidate>> = HashMap::new();
            for c in group {
                let full = match cache.and_then(|cc| cc.get_full(&c.path, c.size, c.mtime_unix)) {
                    Some(h) => h,
                    None => {
                        let Some(h) =
                            file_content_hash(&c.path, c.size, c.mtime_unix, None, cancel)
                        else {
                            continue;
                        };
                        stats.bytes_hashed = stats.bytes_hashed.saturating_add(size);
                        if let Some(cc) = cache {
                            cc.put_full(&c.path, c.size, c.mtime_unix, &h);
                        }
                        h
                    }
                };
                by_full.entry(full).or_default().push(c);
            }

            for (full_hash_hex, members) in by_full {
                if members.len() < 2 {
                    continue;
                }
                let groups = if opts.paranoid {
                    byte_verify_split(members)
                } else {
                    vec![members]
                };
                for grp in groups {
                    if grp.len() < 2 {
                        continue;
                    }
                    let members = build_members(grp);
                    // Distinct on-disk occupants = members that own
                    // their storage (neither a hard link nor a clone
                    // of an earlier member). Reclaim counts the rest.
                    let distinct_occupants = members.iter().filter(|m| !m.shares_storage()).count();
                    stats.groups_found = stats.groups_found.saturating_add(1);
                    buffer.push(DupeFact::Group {
                        mode: DupeMode::Exact,
                        full_hash: if opts.paranoid {
                            String::new()
                        } else {
                            full_hash_hex.clone()
                        },
                        bytes_each: size,
                        distinct_occupants,
                        members,
                    });
                    if buffer.len() >= batch_size {
                        on_batch(std::mem::take(&mut buffer));
                        buffer.reserve(batch_size);
                    }
                }
            }
        }
    }

    if !buffer.is_empty() {
        on_batch(buffer);
    }
    true
}

struct IndexedCandidate {
    candidate: Candidate,
    signature: crate::perceptual::PerceptualSignature,
}

/// Similar-image branch. Every signature and thumbnail is process memory only;
/// the exact duplicate cache is intentionally not accepted by this function.
fn find_similar_images(
    candidates: Vec<Candidate>,
    _batch_size: usize,
    cancel: &AtomicBool,
    stats: &mut DupeStats,
    on_batch: &mut impl FnMut(Vec<DupeFact>),
    on_progress: &mut impl FnMut(DupeStats),
) {
    let mut indexed = Vec::with_capacity(candidates.len());
    let mut last_progress = Instant::now();
    for candidate in candidates {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let signature = crate::perceptual::signature_path(&candidate.path);
        stats.images_analyzed = stats.images_analyzed.saturating_add(1);
        if last_progress.elapsed().as_millis() >= PROGRESS_THROTTLE_MS {
            on_progress(*stats);
            last_progress = Instant::now();
        }
        let Ok(signature) = signature else { continue };
        stats.bytes_hashed = stats.bytes_hashed.saturating_add(candidate.size);
        indexed.push(IndexedCandidate {
            candidate,
            signature,
        });
    }

    let signatures: Vec<_> = indexed.iter().map(|item| item.signature).collect();
    stats.phase = DupePhase::Grouping;
    on_progress(*stats);
    let (active, mut clusters) =
        crate::perceptual::grouped(&signatures, Default::default(), cancel);
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let mut remap = vec![0; signatures.len()];
    for (to, &from) in active.iter().enumerate() {
        remap[from] = to;
    }
    for cluster in &mut clusters {
        cluster.medoid = remap[cluster.medoid];
        for i in &mut cluster.members {
            *i = remap[*i];
        }
    }
    let mut images = Vec::with_capacity(active.len());
    for index in active.iter().copied() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let item = &indexed[index];
        let thumbnail =
            crate::perceptual::thumbnail_path(&item.candidate.path, SIMILAR_THUMBNAIL_PX).ok();
        images.push(SimilarImageIndexEntry {
            node: item.candidate.node,
            path: item.candidate.path.clone(),
            mtime_unix: item.candidate.mtime_unix,
            bytes: item.candidate.size,
            file_id: item.candidate.file_id,
            clone_key: candidate_clone_key(&item.candidate),
            signature: item.signature,
            thumbnail,
        });
    }

    stats.groups_found = clusters.len() as u64;
    on_batch(vec![DupeFact::SimilarIndex { images, clusters }]);
    on_progress(*stats);
}

#[cfg(target_os = "macos")]
fn candidate_clone_key(candidate: &Candidate) -> Option<(u64, i64)> {
    let (device, _) = candidate.file_id?;
    clone_detect::storage_key(&candidate.path, device)
}

#[cfg(not(target_os = "macos"))]
fn candidate_clone_key(_candidate: &Candidate) -> Option<(u64, i64)> {
    None
}

/// Turn confirmed candidates into [`DupeMember`]s, flagging storage
/// sharing. A member is a **hard link** when its `(dev, inode)` already
/// appeared earlier in the group (several names, one inode). It is a
/// **clone** when it is a fresh inode that nonetheless shares physical
/// blocks with an earlier member (APFS `clonefile`); clone detection is
/// macOS-only and runs in [`mark_clones`]. Members with no `file_id`
/// (non-Unix) are each their own occupant.
fn build_members(group: Vec<Candidate>) -> Vec<DupeMember> {
    let mut seen_ids = std::collections::HashSet::new();
    let mut members: Vec<DupeMember> = group
        .into_iter()
        .map(|c| {
            let is_hardlink = match c.file_id {
                Some(id) => !seen_ids.insert(id),
                None => false,
            };
            DupeMember {
                node: c.node,
                path: c.path,
                mtime_unix: c.mtime_unix,
                bytes: c.size,
                file_id: c.file_id,
                is_hardlink,
                is_clone: false,
                image: None,
            }
        })
        .collect();
    mark_clones(&mut members);
    members
}

/// Flag members that share physical storage with an earlier member via
/// an APFS clone. Off macOS (and for the non-macOS test build) this is a
/// no-op: clones leave no portable signal, so nothing is reclaimed
/// incorrectly. The macOS body lives in [`clone_detect`].
fn mark_clones(members: &mut [DupeMember]) {
    #[cfg(target_os = "macos")]
    clone_detect::mark(members);
    #[cfg(not(target_os = "macos"))]
    let _ = members;
}

/// Stage the clone beside the victim. A scan is only a hint: the paths
/// may have changed since confirmation. Verify the actual staged bytes.
#[cfg(target_os = "macos")]
pub fn clone_dedup(keeper: &Path, victim: &Path) -> Result<(), String> {
    ferail_core::path_guard::assert_off_ui_thread("clone_dedup");
    clone_checked(keeper, victim).map_err(|e| format!("{}: {e}", victim.display()))
}

#[cfg(target_os = "macos")]
fn clone_checked(keeper: &Path, victim: &Path) -> std::io::Result<()> {
    use crate::guarded::Stamp;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let a = fs::symlink_metadata(keeper)?;
    let b = fs::symlink_metadata(victim)?;
    if !a.is_file()
        || !b.is_file()
        || a.len() != b.len()
        || a.dev() != b.dev()
        || a.ino() == b.ino()
        || b.nlink() != 1
    {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let keeper_state = Stamp::from_meta(keeper, &a)?;
    let victim_state = Stamp::from_meta(victim, &b)?;
    let stage = crate::file_ops::Stage::new(victim)?;
    let tmp = stage.0.join("clone");
    let source = CString::new(keeper.as_os_str().as_bytes())?;
    let original = CString::new(victim.as_os_str().as_bytes())?;
    let dest = CString::new(tmp.as_os_str().as_bytes())?;
    // SAFETY: all three strings are live and nul terminated. The destination
    // is a new leaf owned by stage. Keep the victim's metadata, including ACLs.
    if unsafe {
        libc::clonefile(
            source.as_ptr(),
            dest.as_ptr(),
            0x0001, /* CLONE_NOFOLLOW */
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if !files_equal_streaming(&tmp, victim)? {
        return Err(std::io::Error::other("duplicate contents changed"));
    }
    if unsafe {
        libc::copyfile(
            original.as_ptr(),
            dest.as_ptr(),
            std::ptr::null_mut(),
            libc::COPYFILE_METADATA | libc::COPYFILE_NOFOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    keeper_state.check(keeper)?;
    victim_state.check(victim)?;
    fs::rename(tmp, victim)
}

#[cfg(not(target_os = "macos"))]
pub fn clone_dedup(_keeper: &Path, _victim: &Path) -> Result<(), String> {
    Err("clone dedup is available only on macOS / APFS".into())
}

/// Paranoid mode: split a same-hash group into byte-equal clusters,
/// guarding against the (astronomically unlikely) hash collision.
/// Streams each comparison in fixed 256 KB chunks against each
/// cluster's representative: `fs::read`-ing whole members held one
/// full copy per cluster simultaneously, which OOM'd on groups of
/// multi-GB videos.
fn byte_verify_split(members: Vec<Candidate>) -> Vec<Vec<Candidate>> {
    let mut clusters: Vec<Vec<Candidate>> = Vec::new();
    'outer: for c in members {
        for group in clusters.iter_mut() {
            let rep = &group[0];
            if matches!(files_equal_streaming(&rep.path, &c.path), Ok(true)) {
                group.push(c);
                continue 'outer;
            }
        }
        clusters.push(vec![c]);
    }
    clusters
}

/// Byte-equality of two files via two 256 KB buffers: constant
/// memory regardless of file size. `Err` on any read failure (the
/// caller treats the pair as unequal).
fn files_equal_streaming(a: &Path, b: &Path) -> std::io::Result<bool> {
    const CHUNK: usize = 256 * 1024;
    let mut fa = fs::File::open(a)?;
    let mut fb = fs::File::open(b)?;
    let mut ba = vec![0u8; CHUNK];
    let mut bb = vec![0u8; CHUNK];
    loop {
        let na = read_full(&mut fa, &mut ba)?;
        let nb = read_full(&mut fb, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

/// Fill `buf` as far as the stream allows; returns bytes read (0 at
/// EOF). Plain `read` may return short counts mid-file, which would
/// desync the two streams' chunk boundaries.
fn read_full(file: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// xxh3 of the first [`PARTIAL_HASH_BYTES`] of the file. `None` on read
/// error.
fn partial_hash(path: &Path) -> Option<u64> {
    let mut file = fs::File::open(path).ok()?;
    let mut buf = vec![0u8; PARTIAL_HASH_BYTES];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    Some(xxhash_rust::xxh3::xxh3_64(&buf[..filled]))
}

/// BLAKE3 hex of one file through the duplicate finder's hash cache: the
/// entry point for callers outside the funnel (Compare Folders). A cache hit
/// for this exact `(path, size, mtime)` skips the read; a miss hashes the
/// file and writes the result through. `None` when the file cannot be read
/// or `cancel` was raised mid-read.
pub fn file_content_hash(
    path: &Path,
    size: u64,
    mtime_unix: i64,
    cache: Option<&dyn DupeHashCache>,
    cancel: &AtomicBool,
) -> Option<String> {
    ferail_core::path_guard::assert_off_ui_thread("file_content_hash");
    if let Some(hash) = cache.and_then(|c| c.get_full(path, size, mtime_unix)) {
        return Some(hash);
    }
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
            }
            Err(_) => return None,
        }
    }
    let hash = hasher.finalize().to_hex().to_string();
    if let Some(c) = cache {
        c.put_full(path, size, mtime_unix, &hash);
    }
    Some(hash)
}

/// The sub-second part of `meta`'s mtime. A filesystem that keeps whole
/// seconds reports 0, which compares equal and changes nothing.
pub(crate) fn mtime_nanos(meta: &fs::Metadata) -> Option<u32> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.subsec_nanos())
}

pub(crate) fn mtime_unix(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `(dev, inode)` so hard links to one inode collapse to one occupant.
#[cfg(unix)]
fn file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Undownloaded cloud placeholder (APFS `SF_DATALESS`), reading it would
/// trigger a network download.
#[cfg(target_os = "macos")]
pub(crate) fn is_dataless(meta: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    const SF_DATALESS: u32 = 0x4000_0000;
    (meta.st_flags() & SF_DATALESS) != 0
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn is_dataless(_meta: &fs::Metadata) -> bool {
    false
}

/// APFS clone detection (macOS only).
///
/// Members of a confirmed full-hash group already have identical content;
/// what distinguishes a *clone* (`clonefile`) from an independent copy is
/// that the clone shares the same physical blocks. We probe the device
/// offset of each member's first logical byte with `fcntl(F_LOG2PHYS_EXT)`
///, two storage-owning members on the same device that map block 0 to
/// the same physical offset are clones of one another, so all but the
/// first reclaim nothing and must be excluded from the reclaim total,
/// exactly like hard links.
#[cfg(target_os = "macos")]
mod clone_detect {
    use std::collections::hash_map::Entry;
    use std::collections::HashMap;
    use std::fs::File;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    use super::DupeMember;

    /// Flag members that share physical storage with an earlier,
    /// storage-owning member via an APFS clone.
    pub(super) fn mark(members: &mut [DupeMember]) {
        // (device, physical byte offset of logical block 0) → first
        // member that claimed it. A later member hitting the same key is
        // a clone of that one.
        let mut seen: HashMap<(u64, i64), usize> = HashMap::new();
        for (i, member) in members.iter_mut().enumerate() {
            // Hard links are already collapsed by inode; their physical
            // offset would (correctly) collide with their inode-sibling
            // but we don't want to double-count them as clones.
            if member.is_hardlink {
                continue;
            }
            let Some((dev, _)) = member.file_id else {
                continue;
            };
            let Some(phys) = first_block_phys(&member.path) else {
                continue;
            };
            match seen.entry((dev, phys)) {
                Entry::Occupied(_) => member.is_clone = true,
                Entry::Vacant(v) => {
                    v.insert(i);
                }
            }
        }
    }

    pub(super) fn storage_key(path: &Path, device: u64) -> Option<(u64, i64)> {
        first_block_phys(path).map(|physical| (device, physical))
    }

    /// Physical device byte offset backing logical offset 0, or `None`
    /// when it can't be determined (open/fcntl failure, or a sparse /
    /// unmapped / compressed extent that reports no real block: treated
    /// conservatively as "not provably a clone").
    fn first_block_phys(path: &Path) -> Option<i64> {
        let file = File::open(path).ok()?;
        // F_LOG2PHYS_EXT reads the query range from the struct: map one
        // byte at logical offset 0. On success `l2p_devoffset` holds the
        // physical byte offset on the backing device.
        let mut l2p = libc::log2phys {
            l2p_flags: 0,
            l2p_contigbytes: 1,
            l2p_devoffset: 0,
        };
        let rc = unsafe {
            libc::fcntl(
                file.as_raw_fd(),
                libc::F_LOG2PHYS_EXT,
                &mut l2p as *mut libc::log2phys,
            )
        };
        if rc != 0 || l2p.l2p_devoffset <= 0 {
            return None;
        }
        Some(l2p.l2p_devoffset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageBuffer, Rgba};
    use std::io::Write;
    use std::sync::atomic::AtomicU32;

    struct Fixture {
        root: PathBuf,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    impl Fixture {
        fn path(&self) -> &Path {
            &self.root
        }
        fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let p = self.root.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::File::create(&p).unwrap().write_all(bytes).unwrap();
            p
        }
    }

    fn fixture() -> Fixture {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("ferail-dupefix-{}-{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Fixture { root }
    }

    fn run(root: &Path, opts: DupeOpts) -> Vec<DupeFact> {
        let fs = NativeFs::new();
        let cancel = AtomicBool::new(false);
        let mut facts = Vec::new();
        fs.find_duplicates(root, &opts, None, 8, &cancel, |b| facts.extend(b), |_| {});
        facts
    }

    struct RejectingCache;

    impl DupeHashCache for RejectingCache {
        fn get_full(&self, _path: &Path, _size: u64, _mtime_unix: i64) -> Option<String> {
            panic!("similar-image scans must not read the persistent hash cache")
        }

        fn put_full(&self, _path: &Path, _size: u64, _mtime_unix: i64, _hash: &str) {
            panic!("similar-image scans must not write the persistent hash cache")
        }
    }

    fn photo_fixture(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgba8(ImageBuffer::from_fn(width, height, |x, y| {
            let checker = (((x / 12 + y / 17) % 2) * 52) as u8;
            Rgba([
                (x as u8).wrapping_add(checker),
                (y as u8).wrapping_mul(2),
                (x as u8 ^ y as u8).wrapping_add(checker),
                255,
            ])
        }))
    }

    #[test]
    fn similar_mode_finds_a_photo_and_thumbnail_without_using_persistent_cache() {
        let fx = fixture();
        let original = photo_fixture(640, 480);
        original.save(fx.path().join("original.png")).unwrap();
        original
            .resize_exact(160, 120, image::imageops::FilterType::Lanczos3)
            .save(fx.path().join("thumbnail.png"))
            .unwrap();

        let fs = NativeFs::new();
        let cancel = AtomicBool::new(false);
        let mut facts = Vec::new();
        let mut progress = Vec::new();
        let opts = DupeOpts {
            mode: DupeMode::Similar,
            ..DupeOpts::default()
        };
        fs.find_duplicates(
            fx.path(),
            &opts,
            Some(&RejectingCache),
            8,
            &cancel,
            |batch| facts.extend(batch),
            |stats| progress.push(stats),
        );

        assert_eq!(facts.len(), 1);
        let DupeFact::SimilarIndex { images, clusters } = &facts[0] else {
            panic!("similar scans emit a session index")
        };
        assert_eq!(images.len(), 2);
        assert_eq!(clusters.len(), 1);
        assert!(images
            .iter()
            .any(|image| { (image.signature.width, image.signature.height) == (640, 480) }));
        assert!(images.iter().all(|image| image.thumbnail.is_some()));
        assert!(progress.iter().any(|stats| {
            stats.phase == DupePhase::Analyzing
                && stats.images_total == 2
                && stats.images_discovered == 2
        }));
        let final_progress = progress.last().expect("final grouping progress");
        assert_eq!(final_progress.phase, DupePhase::Grouping);
        assert_eq!(final_progress.folders_scanned, 1);
        assert_eq!(final_progress.images_analyzed, 2);
        assert_eq!(final_progress.images_total, 2);
        assert!(
            images.iter().all(|image| fs.path_for(image.node).is_none()),
            "similar-image paths must not enter NativeFs's process-wide registry"
        );
    }

    #[test]
    fn finds_identical_content_across_dirs() {
        let fx = fixture();
        fx.write("a.bin", b"hello world duplicate content here");
        fx.write("sub/b.bin", b"hello world duplicate content here");
        fx.write("unique.bin", b"i am a completely different file ok");
        let facts = run(fx.path(), DupeOpts::default());
        assert_eq!(facts.len(), 1, "exactly one duplicate group");
        let DupeFact::Group {
            members,
            distinct_occupants,
            ..
        } = &facts[0]
        else {
            panic!("expected exact group")
        };
        assert_eq!(members.len(), 2);
        assert_eq!(*distinct_occupants, 2, "two separate inodes");
    }

    #[test]
    fn same_size_different_content_is_not_a_dupe() {
        let fx = fixture();
        // Same length, different bytes: survives size grouping, killed by
        // hashing.
        fx.write("a.bin", b"AAAAAAAAAAAAAAAA");
        fx.write("b.bin", b"BBBBBBBBBBBBBBBB");
        let facts = run(fx.path(), DupeOpts::default());
        assert!(facts.is_empty());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn failed_clone_preserves_the_original() {
        let root = std::env::temp_dir().join(format!("ferail-clone-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let keeper = root.join("a");
        let victim = root.join("b");
        fs::write(&victim, b"good").unwrap();
        assert!(clone_dedup(&keeper, &victim).is_err());
        fs::write(&keeper, b"diff").unwrap();
        assert!(clone_dedup(&keeper, &victim).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"good");
        fs::write(&keeper, b"good").unwrap();
        clone_dedup(&keeper, &victim).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"good");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unique_sizes_are_dropped_without_hashing() {
        let fx = fixture();
        fx.write("a.bin", b"short");
        fx.write("b.bin", b"a much longer file body");
        let facts = run(fx.path(), DupeOpts::default());
        assert!(facts.is_empty());
    }

    #[test]
    fn hard_links_collapse_to_one_occupant() {
        let fx = fixture();
        let a = fx.write("a.bin", b"linked identical bytes for the test");
        let b = fx.root.join("b.bin");
        #[cfg(unix)]
        std::fs::hard_link(&a, &b).unwrap();
        #[cfg(not(unix))]
        {
            let _ = &a;
            fs::write(&b, b"linked identical bytes for the test").unwrap();
        }
        let facts = run(fx.path(), DupeOpts::default());
        assert_eq!(facts.len(), 1);
        let DupeFact::Group {
            members,
            distinct_occupants,
            ..
        } = &facts[0]
        else {
            panic!("expected exact group")
        };
        assert_eq!(members.len(), 2, "both names reported");
        #[cfg(unix)]
        assert_eq!(*distinct_occupants, 1, "hard links share one inode");
        #[cfg(not(unix))]
        assert_eq!(
            *distinct_occupants, 2,
            "no file identity off-unix, two names are two occupants"
        );
    }

    #[test]
    fn cache_supplies_full_hash_and_skips_read() {
        // A cache that claims every file hashes to the same value should
        // force a single group without the worker reading content.
        struct AllSame;
        impl DupeHashCache for AllSame {
            fn get_full(&self, _p: &Path, _s: u64, _m: i64) -> Option<String> {
                Some("CACHED".to_string())
            }
            fn put_full(&self, _p: &Path, _s: u64, _m: i64, _h: &str) {}
        }
        let fx = fixture();
        // Same size so they reach the full-hash stage; partial hashes
        // match because content is identical up to the cache override.
        fx.write("a.bin", b"1234567890123456");
        fx.write("b.bin", b"1234567890123456");
        let fs = NativeFs::new();
        let cancel = AtomicBool::new(false);
        let cache = AllSame;
        let mut facts = Vec::new();
        fs.find_duplicates(
            fx.path(),
            &DupeOpts::default(),
            Some(&cache),
            8,
            &cancel,
            |b| facts.extend(b),
            |_| {},
        );
        assert_eq!(facts.len(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_clone_is_flagged_and_excluded_from_reclaim() {
        let fx = fixture();
        let a = fx.write("a.bin", b"clone me clone me clone me clone");
        let b = fx.write("b.bin", b"clone me clone me clone me clone");
        // Turn b into an APFS clone of a so they share physical storage.
        // Skips gracefully if the temp dir isn't on an APFS volume.
        if clone_dedup(&a, &b).is_err() {
            return;
        }
        let facts = run(fx.path(), DupeOpts::default());
        assert_eq!(facts.len(), 1);
        let DupeFact::Group {
            members,
            distinct_occupants,
            ..
        } = &facts[0]
        else {
            panic!("expected exact group")
        };
        assert_eq!(members.len(), 2, "both names still reported");
        assert_eq!(
            members.iter().filter(|m| m.is_clone).count(),
            1,
            "exactly one member detected as a clone"
        );
        assert_eq!(
            *distinct_occupants, 1,
            "clone shares storage → one occupant"
        );
    }

    #[test]
    fn paranoid_still_groups_true_duplicates() {
        let fx = fixture();
        fx.write("a.bin", b"paranoid mode identical bytes content");
        fx.write("b.bin", b"paranoid mode identical bytes content");
        let facts = run(
            fx.path(),
            DupeOpts {
                paranoid: true,
                ..DupeOpts::default()
            },
        );
        assert_eq!(facts.len(), 1);
        let DupeFact::Group {
            members, full_hash, ..
        } = &facts[0]
        else {
            panic!("expected exact group")
        };
        assert_eq!(members.len(), 2);
        assert!(full_hash.is_empty(), "paranoid groups carry no digest");
    }

    #[test]
    fn cancel_before_emit_yields_nothing() {
        let fx = fixture();
        fx.write("a.bin", b"identical identical identical xx");
        fx.write("b.bin", b"identical identical identical xx");
        let fs = NativeFs::new();
        let cancel = AtomicBool::new(true);
        let mut facts = Vec::new();
        let err = fs.find_duplicates(
            fx.path(),
            &DupeOpts::default(),
            None,
            8,
            &cancel,
            |b| facts.extend(b),
            |_| {},
        );
        assert!(err.is_none());
        assert!(facts.is_empty());
    }

    #[test]
    fn known_files_run_the_same_funnel_with_the_callers_ids() {
        let fx = fixture();
        let a = fx.write("a/one.bin", &[7u8; 5000]);
        let b = fx.write("b/two.bin", &[7u8; 5000]);
        let c = fx.write("c/three.bin", &[8u8; 5000]); // same size, other bytes
        let d = fx.write("d/lonely.bin", &[7u8; 4000]); // unique size: never opened
        let link = fx.root.join("a/link.bin");
        fs::hard_link(&a, &link).unwrap();
        let id = |raw: u64| NodeId::from_raw((1 << 62) | raw).unwrap();
        let files = vec![
            KnownFile {
                node: id(1),
                path: a,
                size: 5000,
            },
            KnownFile {
                node: id(2),
                path: b,
                size: 5000,
            },
            KnownFile {
                node: id(3),
                path: c,
                size: 5000,
            },
            KnownFile {
                node: id(4),
                path: d,
                size: 4000,
            },
            KnownFile {
                node: id(5),
                path: link,
                size: 5000,
            },
            // An opaque package directory reaches the funnel as a "file".
            KnownFile {
                node: id(6),
                path: fx.root.join("a"),
                size: 5000,
            },
        ];
        let cancel = AtomicBool::new(false);
        let mut facts = Vec::new();
        find_duplicates_among(
            files,
            &DupeOpts::default(),
            None,
            8,
            &cancel,
            |batch| facts.extend(batch),
            |_| {},
        );
        assert_eq!(facts.len(), 1);
        let DupeFact::Group {
            members,
            distinct_occupants,
            bytes_each,
            ..
        } = &facts[0]
        else {
            panic!("exact group expected")
        };
        assert_eq!(*bytes_each, 5000);
        let mut nodes: Vec<_> = members.iter().map(|m| m.node).collect();
        nodes.sort();
        assert_eq!(nodes, vec![id(1), id(2), id(5)]);
        // The hard link shares storage: two occupants, one reclaimable copy.
        // Off unix `file_id` yields no identity, so a hard link counts as its
        // own occupant there (same rule as `hard_links_collapse_to_one_occupant`).
        assert_eq!(*distinct_occupants, if cfg!(unix) { 2 } else { 3 });

        cancel.store(true, Ordering::Relaxed);
        let mut cancelled = Vec::new();
        find_duplicates_among(
            vec![
                KnownFile {
                    node: id(1),
                    path: fx.root.join("a/one.bin"),
                    size: 5000,
                },
                KnownFile {
                    node: id(2),
                    path: fx.root.join("b/two.bin"),
                    size: 5000,
                },
            ],
            &DupeOpts::default(),
            None,
            8,
            &cancel,
            |batch| cancelled.extend(batch),
            |_| {},
        );
        assert!(cancelled.is_empty());
    }
}

//! Favorite shortcut data model: pure data, no UI, no filesystem.
//!
//! A favorite is the user's pinned reference to a location: folder,
//! volume, application bundle, saved search or tag. Identity is a
//! stable UUID that survives renames, moves, and "Locate..." repointing. Ordering is fractional so a single
//! reorder writes one row instead of the whole list. Persistence is
//! handled by `ferail-meta`; in-memory observation and the §5
//! favorites index live in `ferail-gpui::favorites`.

use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Stable identity of a favorite. Persisted across launches.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FavoriteId(pub Uuid);

impl FavoriteId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::str::FromStr for FavoriteId {
    type Err = uuid::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(Self)
    }
}

impl Default for FavoriteId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for FavoriteId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FavoriteKind {
    Folder,
    Volume,
    Application,
    /// A saved search: a query, its root and its options, run on demand.
    SavedSearch,
    /// A Finder tag: opening it lists the items carrying that tag.
    Tag,
}

impl FavoriteKind {
    pub fn as_db_code(self) -> i64 {
        match self {
            Self::Folder => 1,
            Self::Volume => 2,
            Self::Application => 3,
            Self::SavedSearch => 4,
            Self::Tag => 5,
        }
    }
    pub fn from_db_code(code: i64) -> Option<Self> {
        match code {
            1 => Some(Self::Folder),
            2 => Some(Self::Volume),
            3 => Some(Self::Application),
            4 => Some(Self::SavedSearch),
            5 => Some(Self::Tag),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FavoriteTarget {
    /// Canonical (symlink-resolved) absolute path. Resolved at add-time;
    /// subsequent on-disk renames do not re-canonicalize, so the favorite
    /// can detect Missing state by comparing against this stored path.
    Path(PathBuf),
    /// A saved search, as the JSON [`SavedSearch::to_value`] writes. Kept
    /// as text so a value written by a newer version survives a round
    /// trip through this one untouched.
    SavedSearch(String),
    /// Reserved: Finder tag identifier.
    Tag(String),
}

impl FavoriteTarget {
    pub fn to_db(&self) -> (&'static str, String) {
        match self {
            Self::Path(p) => ("path", p.to_string_lossy().into_owned()),
            Self::SavedSearch(q) => ("search", q.clone()),
            Self::Tag(t) => ("tag", t.clone()),
        }
    }
    pub fn from_db(tag: &str, value: &str) -> Option<Self> {
        match tag {
            "path" => Some(Self::Path(PathBuf::from(value))),
            "search" => Some(Self::SavedSearch(value.to_string())),
            "tag" => Some(Self::Tag(value.to_string())),
            _ => None,
        }
    }
    pub fn as_path(&self) -> Option<&Path> {
        match self {
            Self::Path(p) => Some(p.as_path()),
            _ => None,
        }
    }
    /// The saved search this target stores, when it is one and this
    /// version can read it.
    pub fn saved_search(&self) -> Option<SavedSearch> {
        match self {
            Self::SavedSearch(value) => SavedSearch::parse(value),
            _ => None,
        }
    }
}

/// What a saved-search favorite stores: everything needed to run the
/// search again, and nothing of what it found. Results are never
/// persisted: opening the favorite runs the query against the disk as
/// it is.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedSearch {
    /// Format version, [`SavedSearch::VERSION`] when written here.
    pub v: u32,
    /// Folder the search runs below.
    pub root: String,
    /// The query as typed, structured tokens included.
    pub query: String,
    /// Match the path below the root instead of the name alone.
    #[serde(default)]
    pub match_path: bool,
    /// Search hidden items too.
    #[serde(default)]
    pub include_hidden: bool,
    /// Engine preference in force when the search was saved (`auto`,
    /// `spotlight` or `walker`), so the saved search keeps answering the
    /// way it did when the global preference changes later.
    #[serde(default)]
    pub engine: String,
}

impl SavedSearch {
    pub const VERSION: u32 = 1;

    pub fn new(
        root: &Path,
        query: &str,
        match_path: bool,
        include_hidden: bool,
        engine: &str,
    ) -> Self {
        Self {
            v: Self::VERSION,
            root: root.to_string_lossy().into_owned(),
            query: query.trim().to_string(),
            match_path,
            include_hidden,
            engine: engine.to_string(),
        }
    }

    /// Read a stored value. `None` for anything this version cannot run:
    /// text that is not the JSON shape, a newer format, an empty query or
    /// a root that is not absolute.
    pub fn parse(value: &str) -> Option<Self> {
        let search: Self = serde_json::from_str(value).ok()?;
        let runnable = search.v >= 1
            && search.v <= Self::VERSION
            && !search.query.trim().is_empty()
            && Path::new(&search.root).is_absolute();
        runnable.then_some(search)
    }

    pub fn to_value(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn root_path(&self) -> PathBuf {
        PathBuf::from(&self.root)
    }

    /// The same search below another folder (Locate, after the root moved).
    pub fn with_root(&self, root: &Path) -> Self {
        Self {
            root: root.to_string_lossy().into_owned(),
            ..self.clone()
        }
    }

    /// Whether `other` is the same search: same root, query and options.
    /// The engine is how the answer is fetched, not what is asked, so it
    /// does not make two searches different.
    pub fn same_search(&self, other: &Self) -> bool {
        self.root == other.root
            && self.query == other.query
            && self.match_path == other.match_path
            && self.include_hidden == other.include_hidden
    }
}

/// User-overridable icon. `None` on a favorite means "default for kind +
/// target": folder icon, NSWorkspace volume icon, application bundle icon.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FavoriteIcon {
    /// Named glyph from the bundled icon library, stored as the asset
    /// sub-path (e.g. "star", "nav/folder"). Resolved as `icons/<name>.svg`.
    Lucide(String),
}

impl FavoriteIcon {
    pub fn to_db(&self) -> String {
        match self {
            Self::Lucide(name) => format!("lucide:{name}"),
        }
    }
    pub fn from_db(s: &str) -> Option<Self> {
        // Legacy `tint:` rows (the removed `TintedFolder` variant) parse to
        // `None`, so the favorite falls back to its kind+target default icon.
        s.strip_prefix("lucide:")
            .map(|name| Self::Lucide(name.to_string()))
    }
}

/// Runtime availability state of a favorite. Derived from the filesystem
/// and volume mount notifications; never persisted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FavoriteState {
    Available,
    Unmounted,
    Missing,
}

#[derive(Clone, Debug)]
pub struct Favorite {
    pub id: FavoriteId,
    pub kind: FavoriteKind,
    pub target: FavoriteTarget,
    pub display_name: Option<String>,
    pub custom_icon: Option<FavoriteIcon>,
    pub sort_index: f64,
    pub date_added: i64,
}

impl Favorite {
    pub fn folder(target: PathBuf, sort_index: f64, now_unix: i64) -> Self {
        Self {
            id: FavoriteId::new(),
            kind: FavoriteKind::Folder,
            target: FavoriteTarget::Path(target),
            display_name: None,
            custom_icon: None,
            sort_index,
            date_added: now_unix,
        }
    }

    /// Effective label: custom name if set, else basename of the target
    /// path. Volume / saved-search / tag favorites with no custom name
    /// fall back to the raw string the caller passed at add-time:
    /// the runtime layer is responsible for substituting the volume's
    /// localized name before render.
    pub fn effective_label(&self) -> String {
        if let Some(name) = &self.display_name {
            return name.clone();
        }
        match &self.target {
            FavoriteTarget::Path(p) => p
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| p.to_string_lossy().into_owned()),
            FavoriteTarget::SavedSearch(value) => SavedSearch::parse(value)
                .map(|search| search.query)
                .unwrap_or_else(|| value.clone()),
            FavoriteTarget::Tag(t) => t.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FavoriteSort {
    NameAsc,
    DateAddedNewest,
    DateAddedOldest,
    Kind,
}

/// Pick a `sort_index` strictly between `a` and `b`. `f64::NEG_INFINITY`
/// stands for "no left neighbor"; `f64::INFINITY` for "no right neighbor".
/// On a fully empty list both bounds are infinite and the result is 0.0.
pub fn fractional_between(a: f64, b: f64) -> f64 {
    match (a.is_finite(), b.is_finite()) {
        (false, false) => 0.0,
        (false, true) => b - 1024.0,
        (true, false) => a + 1024.0,
        (true, true) => {
            let mid = (a + b) / 2.0;
            if mid <= a || mid >= b {
                // Precision exhausted in this slot: caller should
                // schedule a renormalize pass. Returning a value
                // equal to `a` keeps the entry from being lost.
                a
            } else {
                mid
            }
        }
    }
}

/// Compute the `(before, after)` sort_index bounds for moving the entry
/// at `pos` by `by` slots within a list whose sort_indices are `indices`
/// (in list order). The runtime keyboard-reorder (`Favorites::shift`,
/// §4.4) feeds these bounds to [`fractional_between`]. `NEG_INFINITY` /
/// `INFINITY` mark the open ends. Returns `None` for a no-op move,
/// already at the relevant edge, `pos` out of range, or a zero step.
pub fn reorder_bounds(indices: &[f64], pos: usize, by: isize) -> Option<(f64, f64)> {
    if pos >= indices.len() {
        return None;
    }
    let last = indices.len() as isize - 1;
    let target = (pos as isize + by).clamp(0, last) as usize;
    if target == pos {
        return None;
    }
    let bounds = match by.signum() {
        -1 if target == 0 => (f64::NEG_INFINITY, indices[target]),
        -1 => (indices[target - 1], indices[target]),
        1 if target == indices.len() - 1 => (indices[target], f64::INFINITY),
        1 => (indices[target], indices[target + 1]),
        _ => return None,
    };
    Some(bounds)
}

/// Rewrite `(id, sort_index)` pairs in place with clean 0/1024/2048…
/// values, preserving sort order. Used by the background renormalize
/// pass and by one-shot section sorts.
pub fn renormalize_sort_indices(values: &mut [(FavoriteId, f64)]) {
    values.sort_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal));
    for (i, (_, idx)) in values.iter_mut().enumerate() {
        *idx = (i as f64) * 1024.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_open_list_anchors_at_zero() {
        assert_eq!(fractional_between(f64::NEG_INFINITY, f64::INFINITY), 0.0);
    }

    #[test]
    fn fractional_at_start_steps_left() {
        assert!(fractional_between(f64::NEG_INFINITY, 0.0) < 0.0);
    }

    #[test]
    fn fractional_at_end_steps_right() {
        assert!(fractional_between(0.0, f64::INFINITY) > 0.0);
    }

    #[test]
    fn fractional_between_two_picks_midpoint() {
        assert_eq!(fractional_between(0.0, 1024.0), 512.0);
    }

    #[test]
    fn fractional_subdivides() {
        let (mut a, b) = (0.0_f64, 1.0_f64);
        for _ in 0..40 {
            let mid = fractional_between(a, b);
            assert!(mid > a && mid < b, "mid {mid} not in ({a}, {b})");
            a = mid;
        }
    }

    #[test]
    fn reorder_bounds_moves_down_between_neighbors() {
        // [0, 1024, 2048, 3072]; move index 0 down one → lands between
        // the entries now at indices 1 and 2 (1024 and 2048).
        let idx = [0.0, 1024.0, 2048.0, 3072.0];
        let (a, b) = reorder_bounds(&idx, 0, 1).unwrap();
        assert_eq!((a, b), (1024.0, 2048.0));
        // fractional_between picks the midpoint, so the moved row sorts
        // strictly after its new left neighbor and before the right.
        let mid = fractional_between(a, b);
        assert!(mid > 1024.0 && mid < 2048.0);
    }

    #[test]
    fn reorder_bounds_moves_up_to_top_uses_open_left() {
        let idx = [0.0, 1024.0, 2048.0];
        let (a, b) = reorder_bounds(&idx, 1, -1).unwrap();
        assert_eq!(a, f64::NEG_INFINITY);
        assert_eq!(b, 0.0);
        assert!(fractional_between(a, b) < 0.0);
    }

    #[test]
    fn reorder_bounds_moves_down_to_bottom_uses_open_right() {
        let idx = [0.0, 1024.0, 2048.0];
        let (a, b) = reorder_bounds(&idx, 1, 1).unwrap();
        assert_eq!(a, 2048.0);
        assert_eq!(b, f64::INFINITY);
        assert!(fractional_between(a, b) > 2048.0);
    }

    #[test]
    fn reorder_bounds_clamps_at_edges_to_noop() {
        let idx = [0.0, 1024.0, 2048.0];
        // Already at the top moving up, or bottom moving down → no-op.
        assert_eq!(reorder_bounds(&idx, 0, -1), None);
        assert_eq!(reorder_bounds(&idx, 2, 1), None);
        // Out-of-range position → no-op.
        assert_eq!(reorder_bounds(&idx, 9, 1), None);
        // Zero step → no-op.
        assert_eq!(reorder_bounds(&idx, 1, 0), None);
    }

    #[test]
    fn renormalize_sorts_and_steps_evenly() {
        let a = FavoriteId::new();
        let b = FavoriteId::new();
        let c = FavoriteId::new();
        // Arbitrary mid value, NOT 3.14, which trips the deny-level
        // clippy::approx_constant and fails `cargo clippy --all-targets`.
        let mut v = vec![(a, 2.5), (b, -1.0), (c, 999.0)];
        renormalize_sort_indices(&mut v);
        assert_eq!(v[0], (b, 0.0));
        assert_eq!(v[1], (a, 1024.0));
        assert_eq!(v[2], (c, 2048.0));
    }

    #[test]
    fn kind_db_round_trip() {
        for k in [
            FavoriteKind::Folder,
            FavoriteKind::Volume,
            FavoriteKind::Application,
            FavoriteKind::SavedSearch,
            FavoriteKind::Tag,
        ] {
            assert_eq!(FavoriteKind::from_db_code(k.as_db_code()), Some(k));
        }
        assert!(FavoriteKind::from_db_code(99).is_none());
    }

    #[test]
    fn icon_db_round_trip() {
        let lucide = FavoriteIcon::Lucide("star".into());
        assert_eq!(FavoriteIcon::from_db(&lucide.to_db()), Some(lucide));
        assert!(FavoriteIcon::from_db("nonsense").is_none());
        // Legacy tint: rows degrade to the default icon (None).
        assert!(FavoriteIcon::from_db("tint:red").is_none());
    }

    #[test]
    fn target_db_round_trip() {
        let p = FavoriteTarget::Path(PathBuf::from("/Users/me/Code"));
        let (k, v) = p.to_db();
        assert_eq!(FavoriteTarget::from_db(k, &v), Some(p));
        let s = FavoriteTarget::SavedSearch("kind:pdf".into());
        let (k, v) = s.to_db();
        assert_eq!(FavoriteTarget::from_db(k, &v), Some(s));
    }

    #[test]
    fn a_saved_search_round_trips_through_its_stored_value() {
        let search = SavedSearch::new(Path::new("/Users/x/Docs"), "  report size:>1mb ", true, false, "auto");
        assert_eq!(search.query, "report size:>1mb");
        let target = FavoriteTarget::SavedSearch(search.to_value());
        let (kind, value) = target.to_db();
        let read = FavoriteTarget::from_db(kind, &value).and_then(|t| t.saved_search());
        assert_eq!(read, Some(search));
    }

    #[test]
    fn a_saved_search_this_version_cannot_run_is_not_parsed() {
        // The pre-JSON reserved shape: a bare query with no root.
        assert_eq!(SavedSearch::parse("kind:pdf"), None);
        // A newer format keeps its text but does not run here.
        assert_eq!(
            SavedSearch::parse(r#"{"v":99,"root":"/a","query":"x"}"#),
            None
        );
        assert_eq!(SavedSearch::parse(r#"{"v":1,"root":"/a","query":"  "}"#), None);
        assert_eq!(SavedSearch::parse(r#"{"v":1,"root":"a/b","query":"x"}"#), None);
        // Options a later version adds default instead of failing the read.
        let minimal = SavedSearch::parse(r#"{"v":1,"root":"/a","query":"x"}"#).unwrap();
        assert!(!minimal.match_path && !minimal.include_hidden);
        assert_eq!(minimal.engine, "");
    }

    #[test]
    fn the_same_search_under_another_engine_is_still_the_same_search() {
        let a = SavedSearch::new(Path::new("/a"), "x", false, false, "auto");
        let b = SavedSearch::new(Path::new("/a"), "x", false, false, "walker");
        assert!(a.same_search(&b));
        assert!(!a.same_search(&a.with_root(Path::new("/b"))));
    }

    #[test]
    fn a_saved_search_without_a_name_is_labelled_by_its_query() {
        let search = SavedSearch::new(Path::new("/a"), "invoice", false, false, "auto");
        let fav = Favorite {
            id: FavoriteId::new(),
            kind: FavoriteKind::SavedSearch,
            target: FavoriteTarget::SavedSearch(search.to_value()),
            display_name: None,
            custom_icon: None,
            sort_index: 0.0,
            date_added: 0,
        };
        assert_eq!(fav.effective_label(), "invoice");
    }

    #[test]
    fn id_string_round_trip() {
        let id = FavoriteId::new();
        let s = id.to_string();
        assert_eq!(s.parse::<FavoriteId>().ok(), Some(id));
        assert!("not-a-uuid".parse::<FavoriteId>().is_err());
    }

    #[test]
    fn effective_label_prefers_custom_name() {
        let f = Favorite {
            id: FavoriteId::new(),
            kind: FavoriteKind::Folder,
            target: FavoriteTarget::Path(PathBuf::from("/a/b/Projects")),
            display_name: Some("Work".into()),
            custom_icon: None,
            sort_index: 0.0,
            date_added: 0,
        };
        assert_eq!(f.effective_label(), "Work");
    }

    #[test]
    fn effective_label_falls_back_to_basename() {
        let f = Favorite::folder(PathBuf::from("/a/b/Projects"), 0.0, 0);
        assert_eq!(f.effective_label(), "Projects");
    }
}

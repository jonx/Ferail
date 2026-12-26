//! Persisted UI state for the GPUI shell: last directory, show-
//! hidden, etc. A simple `key=value` text file.
//!
//! File: `~/Library/Application Support/Ferail/gpui-state.txt`
//! on macOS, `$XDG_CONFIG_HOME/ferail/gpui-state.txt` elsewhere.
//! Unknown keys are ignored so future additions don't break older
//! builds.
//!
//! ## Caching contract (Prime Directive)
//!
//! [`load`] serves from an in-memory cache after the first disk read,
//! and [`save`] updates the cache synchronously then hands the disk
//! write to a coalescing writer thread. Callers may therefore use
//! `load()`/`save()` freely from click handlers and render-time value
//! getters: the previous implementation re-read the file (and
//! stat'ed `last_dir`, hanging on dead network mounts) on every call,
//! which turned sidebar clicks, splitter drags, new tabs, and the
//! settings window's getters into filesystem I/O on the UI thread.
//! The on-disk file is written atomically (temp + rename) so a crash
//! mid-write can't destroy all settings.

use std::path::PathBuf;

/// Privacy-sensitive defaults are named once so Settings, startup, update
/// scheduling, tests, and the public policy cannot silently drift apart.
pub const DEFAULT_REDACT_DIAGNOSTICS: bool = true;
pub const DEFAULT_UPDATE_CHECK: bool = false;
pub const DEFAULT_RETENTION_DAYS: u32 = 90;
/// Upper bound on restored tabs: a corrupt or hand-edited state file must
/// not open hundreds of directory loads at launch.
pub const MAX_SESSION_TABS: usize = 32;
#[cfg(not(target_os = "aros"))]
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Mutex, OnceLock};

const FILENAME: &str = "gpui-state.txt";

/// Process-wide cache of the last loaded/saved state. `None` until
/// the first [`load`].
fn cache() -> &'static Mutex<Option<AppState>> {
    static CACHE: OnceLock<Mutex<Option<AppState>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Lazily-spawned writer thread. Bursts of saves (splitter drags)
/// coalesce: the thread drains the queue and writes only the newest
/// serialization.
#[cfg(not(target_os = "aros"))]
fn writer() -> &'static SyncSender<Option<std::sync::mpsc::Sender<()>>> {
    type Signal = Option<std::sync::mpsc::Sender<()>>;
    static WRITER: OnceLock<SyncSender<Signal>> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (tx, rx) = sync_channel::<Signal>(1);
        let _ = std::thread::Builder::new()
            .name("app-state-writer".into())
            .spawn(move || {
                while let Ok(signal) = rx.recv() {
                    if let Some(ack) = signal {
                        let _ = ack.send(());
                    } else {
                        let state = load();
                        write_atomic(&serialize(&state));
                    }
                }
            });
        tx
    })
}

/// Drain the last save only after the GPUI event loop has exited.
#[cfg(not(target_os = "aros"))]
pub(crate) struct WriterSession;
#[cfg(not(target_os = "aros"))]
impl Drop for WriterSession {
    fn drop(&mut self) {
        if save_generation() == 0 {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        if writer().send(Some(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
}

#[cfg(target_os = "aros")]
#[path = "state_writer.rs"]
mod state_writer;

#[cfg(target_os = "aros")]
fn native_writer() -> &'static state_writer::StateWriter {
    static WRITER: OnceLock<state_writer::StateWriter> = OnceLock::new();
    WRITER.get_or_init(state_writer::StateWriter::new)
}

/// Declared before the GUI app so its drop follows GUI/quit observers and the
/// final state saves. No writer can remain executing when run_gui returns.
#[cfg(target_os = "aros")]
pub(crate) struct NativeWriterSession(std::marker::PhantomData<std::rc::Rc<()>>);
#[cfg(target_os = "aros")]
impl NativeWriterSession {
    pub(crate) fn new() -> Self {
        native_writer(); // establish main-thread ownership before any save
        Self(std::marker::PhantomData)
    }
}
#[cfg(target_os = "aros")]
impl Drop for NativeWriterSession {
    fn drop(&mut self) {
        if let Err(error) = native_writer().shutdown() {
            crate::obs::line("error", format_args!("state writer shutdown: {error}"));
        }
    }
}

fn write_atomic(contents: &str) {
    let Some(dir) = config_dir() else { return };
    // Component-wise mkdir: plain create_dir_all can't create
    // `SYS:/.config/ferail` on AROS (emul-handler missing-parent IoErr
    // bug, UPSTREAM-NOTES item 40), which silently disabled ALL settings
    // persistence there (column widths, theme, toggles reset every run).
    if !dir.exists() && ferail_meta::create_dir_all_compat(&dir).is_err() {
        return;
    }
    // Temp + rename: a crash mid-write leaves either the old file or
    // the new one, never a truncated half.
    use std::io::Write;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{FILENAME}.{}-{id}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut file) = opts.open(&tmp) {
        let written = file
            .write_all(contents.as_bytes())
            .and_then(|_| file.sync_all());
        drop(file);
        if written
            .and_then(|_| std::fs::rename(&tmp, dir.join(FILENAME)))
            .is_err()
        {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

/// Full path to the settings file (config dir + filename), or `None` when the
/// platform's config directory can't be resolved. Exposed for the diagnostics
/// health check.
pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join(FILENAME))
}

#[derive(Clone, Debug, Default)]
pub struct AppState {
    pub last_dir: Option<PathBuf>,
    pub show_hidden: Option<bool>,
    pub select_first_item: Option<bool>,
    /// "Verify copies": read every copied file back and compare it with the
    /// source (docs/features/INTEGRITY.md). `None` == never set (off).
    pub verify_copies: Option<bool>,
    /// Git awareness: the file list's Git column and the status bar's
    /// branch label (docs/features/GIT_STATUS.md). `None` == never set (on).
    pub git_status: Option<bool>,
    /// Whether the file list paints real Quick Look thumbnails instead
    /// of generic type icons. `None` == never set (defaults to `true`,
    /// thumbnails on).
    pub show_thumbnails: Option<bool>,
    /// Default file-pane view mode for newly opened tabs: "list" or
    /// "grid". `None` == never set (defaults to list). View mode is
    /// per-tab at runtime; this is just the seed for new tabs.
    pub view_mode: Option<String>,
    /// Grid icon display size in logical px (longest edge). `None` ==
    /// never set (defaults to [`crate::grid::DEFAULT_ICON_SIZE`]).
    pub icon_size: Option<u32>,
    /// Grid selection-gutter size in logical px. `None` == never set
    /// (defaults to [`crate::grid::DEFAULT_CELL_GAP`]).
    pub cell_gap: Option<f32>,
    /// How grid thumbnails fill their icon slot: "best", "fill",
    /// "width", "height" or "stretch". `None` == never set (defaults to
    /// [`crate::grid::ThumbFit::Best`], the pre-setting behaviour).
    pub thumb_fit: Option<String>,
    /// Whether the background folder-size walker runs (Performance).
    /// `None` == never set (defaults to `true`, sizing on).
    pub folder_sizing: Option<bool>,
    /// Minutes a measured folder size is trusted before a visit measures
    /// it again (Performance). `None` ==
    /// [`crate::folder_sizes::DEFAULT_TTL_MINUTES`].
    pub folder_size_ttl_minutes: Option<u32>,
    /// Whether per-row magic sniffing + Finder-tag reads run
    /// (Performance). `None` == never set (defaults to `true`, on).
    pub file_detail_scan: Option<bool>,
    /// Disk Usage scanner preference on Windows: "portable" or
    /// "fast-ntfs". Fast still starts only when a Disk Usage surface opens;
    /// this stores the user's prior explicit choice, never an elevation token.
    pub disk_usage_engine: Option<String>,
    /// File-table column order + widths + visibility, as
    /// `key:width:vis` tuples in display order (e.g.
    /// `name:360:1,size:100:1,format:220:0,...`). `vis` is `1` visible /
    /// `0` hidden; a legacy `key:width` token is read as visible. One key
    /// covers drag-reorder, drag-resize, and header show/hide. `None` ==
    /// defaults. Unknown/missing column keys are reconciled at load by
    /// [`crate::file_list::split_persisted_columns`], so schema drift
    /// can't wedge the table.
    pub list_columns: Option<String>,
    /// Context-menu entries the user turned off, as
    /// `surface:id,id;surface:id` (e.g.
    /// `file.row:file.make_alias,file.duplicate`). `None` == nothing hidden,
    /// which is also what an unparseable value degrades to. Unknown surfaces
    /// and ids are ignored at load and entries the spec never names stay
    /// visible, so a spec written by another build cannot hide a command this
    /// one has never heard of. Parsed once by
    /// [`crate::menu_plan::prefs`], never at menu-open time.
    pub menu_hidden: Option<String>,
    /// The order the user arranged those menus in, plus the separators they
    /// placed, as `surface:token,token;surface:token` where a token is a
    /// command id or `-`. `None` == the built-in order. A saved arrangement is
    /// an override anchored to the built-in one, never a replacement: an entry
    /// it does not name is reinserted beside its built-in neighbour by
    /// [`crate::menu_plan::layout::merge`], so a command added in a later
    /// version cannot end up buried at the bottom of a customized menu.
    pub menu_layout: Option<String>,
    /// "light", "dark", or "system". `None` = follow the system
    /// detection done at startup (Stage 9.a default).
    pub theme_pref: Option<String>,
    /// Selection / lead-highlight accent, as a `#RRGGBB(AA)` hex string
    /// (the format gpui-component's color picker speaks). `None` ==
    /// never set, in which case the file list and grid fall back to the
    /// theme's blue. See [`crate::selection_colors`].
    pub selection_color: Option<String>,
    /// User UI zoom factor (Cmd+= / Cmd+- / Cmd+0). Clamped at
    /// load to the same `[0.6, 2.0]` range Shell uses.
    pub ui_scale: Option<f32>,
    /// Sidebar width in DIPs (next-level Phase 5). Clamped at load
    /// to the resizable_panel's accepted range so a stale value
    /// can't force the splitter outside its min/max.
    pub sidebar_width: Option<f32>,
    /// Preview pane width in DIPs. Same clamp story.
    pub preview_width: Option<f32>,
    /// Height of the preview pane's thumbnail box in DIPs, set by
    /// dragging the resize grip under the image. Same clamp story.
    pub preview_thumb_height: Option<f32>,
    /// Whether the preview pane was shown when the user last toggled it.
    /// None == never toggled (the pane starts hidden).
    pub preview_visible: Option<bool>,
    /// Whether the sidebar is collapsed to icons-only. None == the
    /// user has never expressed a preference (defaults to expanded).
    pub sidebar_collapsed: Option<bool>,
    /// Legacy three-state sidebar preference. Parsed so older settings remain
    /// readable, then omitted the next time current code saves the state.
    pub sidebar_compact: Option<bool>,
    /// Stable comma-separated sidebar section IDs in user order.
    pub sidebar_section_order: Option<String>,
    /// Stable comma-separated IDs of collapsed sidebar sections.
    pub sidebar_collapsed_sections: Option<String>,
    pub browse_enabled: Option<bool>,
    pub favorites_enabled: Option<bool>,
    /// Viewer slideshow auto-advance interval in seconds
    /// (docs/features/VIEWER.md). Clamped at load to [1, 60].
    pub viewer_slideshow_interval: Option<u64>,
    /// Viewer "Media only" toggle: the playlist skips files that are not
    /// images, video or audio. `None` == never set (off).
    pub viewer_media_only: Option<bool>,
    /// Viewer "keep the screen awake" switch: hold a display-sleep guard
    /// while a video plays or a slideshow runs (docs/features/POWER.md).
    /// `None` == never set (defaults to `true`).
    pub viewer_keep_awake: Option<bool>,
    /// Where the Mini Mode window was last left
    /// (docs/features/MINI_MODE.md): its origin as `x,y` in the
    /// coordinates `Window::bounds` reports, and the display it was on.
    /// `None` == never moved (opens in the top-right corner of the main
    /// display). A position that no longer falls on a display is clamped
    /// back on screen when the window opens.
    pub mini_origin: Option<(f32, f32)>,
    pub mini_display: Option<u64>,
    /// Mini Mode "Stay on Top". `None` == never set (off).
    pub mini_on_top: Option<bool>,
    /// Mini Mode text size, as a share of the interface's. `None` ==
    /// never set (the interface's own size).
    pub mini_text_scale: Option<f32>,
    /// The folders dropped on the Mini Mode window, in the order shown.
    pub mini_shortcuts: Vec<PathBuf>,
    /// The Stash: paths set aside for a later action, in the order added.
    pub stash: Vec<PathBuf>,
    /// Whether the Recents feature is on at all. `None` == never set
    /// (defaults to `true`). Off hides the sidebar section and stops
    /// pushing folders into the recents cache; the Ant Trail keeps its
    /// own visit log either way (they share `folder_usage`). See
    /// [`crate::recents_section`].
    pub recents_enabled: Option<bool>,
    /// Recents sidebar section disclosure state. None == never set
    /// (defaults to expanded).
    pub recents_collapsed: Option<bool>,
    /// Whether the Ant Trail heat tint is painted at all. `None` ==
    /// never set (defaults to `true`). Off hides the tint but still
    /// records visits, so Recents keeps working. See [`crate::ant_trail`].
    pub ant_trail_enabled: Option<bool>,
    /// Ant Trail base tint, as a `#RRGGBB(AA)` hex string (same format
    /// as `selection_color`). `None` == never set, in which case the
    /// list and grid fall back to the original warm orange. The alpha
    /// is ignored: heat drives the tint's translucency. See
    /// [`crate::ant_trail`].
    pub ant_trail_color: Option<String>,
    /// When `true` (the default), reaching a folder by clicking its
    /// favorite is *not* recorded as a visit: it neither bumps the
    /// Ant Trail heat nor pushes the folder into Recents. `None` ==
    /// never set (defaults to `true`). See [`crate::ant_trail`].
    pub exclude_favorites_from_tracking: Option<bool>,

    // ---- Search (docs/features/SEARCH.md) ----
    /// Global-search engine preference: "auto" (Spotlight when
    /// available, else the built-in walker), "spotlight", or "walker".
    /// `None` == auto.
    pub search_engine: Option<String>,
    /// Match the relative path, not just the file name.
    pub search_match_path: Option<bool>,
    /// Include hidden / dot files in search results.
    pub search_include_hidden: Option<bool>,
    /// Typing in the filter field searches the current folder and its
    /// subfolders (after a short pause) instead of filtering the visible
    /// listing. `None` == never set (off).
    pub search_as_you_type: Option<bool>,
    /// The activity calendar is shown above folder listings. `None` ==
    /// never set (off).
    pub activity_calendar: Option<bool>,

    // ---- Duplicate finder (docs/features/DUPLICATES.md) ----
    /// How duplicate results are presented: "grouped" (grouped rows in
    /// a results tab) or "panel" (dedicated grouped panel). `None` ==
    /// grouped.
    pub dupe_presentation: Option<String>,
    /// Ignore files smaller than this many MB (0 = compare every
    /// non-empty file). Clamped at load to [0, 4096].
    pub dupe_min_size_mb: Option<u64>,
    /// Skip undownloaded iCloud placeholders (don't trigger a download
    /// to hash). Defaults true.
    pub dupe_skip_cloud: Option<bool>,
    /// Descend into macOS packages (`*.app`, `*.bundle`) and compare
    /// their inner files. Defaults false (packages opaque).
    pub dupe_include_packages: Option<bool>,
    /// Byte-for-byte verify each full-hash group (removes any
    /// hash-collision doubt at the cost of re-reading). Defaults false.
    pub dupe_paranoid: Option<bool>,

    // ---- Viewer (docs/features/VIEWER.md) ----
    /// Zoom a viewer window opens with (and returns to on zoom reset):
    /// "fit" (fill the window, upscaling small media), "fit-down" (fit
    /// without enlarging past 100 %), or "actual" (1:1). `None` == fit.
    pub viewer_default_zoom: Option<String>,

    // ---- Plugins (docs/features/VIEWER.md) ----
    /// Video player provider: "builtin" (AVFoundation) or "mpv". `None` ==
    /// builtin. mpv only takes effect in a build with the `mpv` feature.
    pub video_backend: Option<String>,
    /// Path the mpv provider loads libmpv from (the dylib, a directory, or
    /// `mpv.app`). `None` == the platform default (Homebrew on macOS).
    pub mpv_path: Option<String>,

    // ---- Terminal (docs/features/CONTEXT_MENU.md, "Open Terminal Here") ----
    /// Terminal program the "Open Terminal Here" command launches: an
    /// absolute path, a `.app` bundle (macOS), or a bare `PATH` command.
    /// `None` == the platform default (Terminal.app / `wt.exe` / the
    /// Linux detection chain).
    pub terminal_path: Option<String>,
    /// Extra launch arguments, one params string (split shell-style at
    /// use; `{dir}` expands to the target folder). `None` == the default
    /// arguments for the chosen terminal.
    pub terminal_args: Option<String>,
    /// "standard" or "admin" (elevated: UAC on Windows, a sudo root
    /// shell on macOS/Linux). `None` == standard.
    pub terminal_mode: Option<String>,

    // ---- Diagnostics privacy (docs/features/DIAGNOSTICS.md) ----
    /// When `true` (the default), the diagnostics bundle, "Copy report", and the
    /// in-app activity trail replace every file/folder name with `…` so a shared
    /// report reveals nothing about the user's files. `None` == never set
    /// (defaults to `true`). See [`crate::redact`].
    pub redact_diagnostics: Option<bool>,

    // ---- Language (docs/features/LOCALIZATION.md) ----
    /// UI language: `"system"` (follow the OS), `"en"`, or a language-pack
    /// code (`"fr"`, `"pt-BR"`). `None` == never set == system.
    pub language: Option<String>,

    // ---- Updates ----
    /// Opt-in automatic update check: once a day, ask GitHub Releases
    /// whether a newer Ferail exists (docs/features/UPDATES.md). `None` ==
    /// never set, which means **off**: no background network traffic
    /// unless the user asked for it. The menu's manual Check for
    /// Updates… works regardless of this flag.
    pub update_check: Option<bool>,

    // ---- Sidebar Locations (Windows / OneDrive) ----
    /// Which root the sidebar's special folders resolve against when
    /// OneDrive has moved them: "auto" (shell default), "local"
    /// (`%USERPROFILE%`), or "onedrive". `None` == auto. Windows-only;
    /// ignored elsewhere. See [`ferail_fs_native::paths::SpecialFolderMode`].
    pub special_folder_mode: Option<String>,
    /// Show the dynamic Linux/WSL section in the Windows sidebar. `None` is
    /// deliberately off: WSL discovery and activation remain opt-in rather
    /// than probing a subsystem most users never browse from Ferail.
    pub show_linux_locations: Option<bool>,

    // ---- Privacy (docs/features/PRIVACY_SETTINGS.md) ----
    /// Master switch: while `true`, nothing about what the user browses is
    /// written to disk (visits, file and folder caches, put-back records,
    /// the session) and the system thumbnail service is bypassed. `None`
    /// == never set (off). See [`crate::privacy`].
    pub remember_nothing: Option<bool>,
    /// Reopen the tabs of the last session at launch. `None` == never set
    /// (defaults to `true`). Off starts in the home folder and stops
    /// saving `last_dir` and the tab list.
    pub restore_session: Option<bool>,
    /// Folders of the tabs open in the window that was last used, in tab
    /// order. Tool tabs (search, duplicates, archives) are not sessions
    /// and are left out. Empty == a single tab at `last_dir`.
    pub session_tabs: Vec<PathBuf>,
    /// Index into `session_tabs` of the tab that was in front.
    pub session_active: Option<usize>,
    /// Whether visited folders are recorded at all. `None` == never set
    /// (defaults to `true`). Off starves both Recents and the Ant Trail.
    pub record_visits: Option<bool>,
    /// Folders nothing is recorded under.
    pub privacy_excluded: Vec<PathBuf>,
    /// Also record nothing on removable, network and disk-image volumes.
    /// `None` == never set (off).
    pub privacy_exclude_volumes: Option<bool>,
    /// Days a stored visit or cache row survives without being refreshed.
    /// `None` == [`DEFAULT_RETENTION_DAYS`].
    pub retention_days: Option<u32>,
    /// Days a crash or freeze report is kept. `None` or 0 == forever.
    pub report_retention_days: Option<u32>,
    /// How long Paste from History keeps an entry: `off`, `quit`, or
    /// minutes. `None` == `clipboard_history::DEFAULT_RETENTION`.
    pub clipboard_history_retention: Option<String>,
    /// Whether thumbnails and previews may come from the operating
    /// system's thumbnail service, which keeps its own on-disk cache.
    /// `None` == never set (defaults to `true`).
    pub system_thumbnails: Option<bool>,
}

#[cfg(target_os = "macos")]
pub fn config_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let mut p = PathBuf::from(home);
    p.push("Library/Application Support/Ferail");
    Some(p)
}

#[cfg(target_os = "windows")]
pub fn config_dir() -> Option<PathBuf> {
    // Windows has no $HOME, per-user app config lives under %APPDATA%
    // (Roaming). Without this the whole settings store silently no-ops:
    // save() bails when config_dir() is None and load() returns defaults, so
    // every toggle/dropdown "snaps back" because nothing is ever persisted.
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let mut p = PathBuf::from(appdata);
        p.push("Ferail");
        return Some(p);
    }
    let profile = std::env::var_os("USERPROFILE")?;
    let mut p = PathBuf::from(profile);
    p.push("AppData");
    p.push("Roaming");
    p.push("Ferail");
    Some(p)
}

/// AROS keeps per-user files under the `HOME:` assign, the user's home
/// (`USERS:<name>` on the data volume, never `SYS:`, which a system update
/// replaces as a whole): preferences as `HOME:Settings/<Name>/`. The assign
/// is the whole contract; no environment variable and no fallback to `SYS:`
/// or `RAM:`. Without `HOME:` nothing is persisted, and `save()` says so.
#[cfg(target_os = "aros")]
pub fn config_dir() -> Option<PathBuf> {
    static HAS_HOME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    HAS_HOME
        .get_or_init(|| std::path::Path::new("HOME:").is_dir())
        .then(|| PathBuf::from("HOME:Settings/Ferail"))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "aros")))]
pub fn config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let mut p = PathBuf::from(xdg);
        p.push("ferail");
        return Some(p);
    }
    let home = std::env::var_os("HOME")?;
    let mut p = PathBuf::from(home);
    p.push(".config/ferail");
    Some(p)
}

/// Current state, from the in-memory cache after the first call
/// (see the module docs' caching contract). Cheap enough for click
/// handlers and render-time getters.
pub fn load() -> AppState {
    if let Some(cached) = cache().lock().ok().and_then(|guard| guard.clone()) {
        return cached;
    }
    let loaded = load_from_disk();
    if let Ok(mut guard) = cache().lock() {
        return guard.get_or_insert(loaded).clone();
    }
    loaded
}

fn load_from_disk() -> AppState {
    let Some(dir) = config_dir() else {
        return AppState::default();
    };
    let Ok(text) = std::fs::read_to_string(dir.join(FILENAME)) else {
        return AppState::default();
    };
    let mut state = parse(&text);
    crate::privacy::Policy::from_state(&state).filter_session(&mut state);
    state
}

// Versioned native paths keep line breaks, trailing spaces, Unix bytes
// and unpaired UTF-16 code units out of the line-oriented settings syntax.
fn encode_path(path: &std::path::Path) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        for b in path.as_os_str().as_bytes() {
            let _ = write!(out, "{b:02x}");
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for w in path.as_os_str().encode_wide() {
            let _ = write!(out, "{w:04x}");
        }
    }
    out
}

fn decode_path(value: &str) -> Option<PathBuf> {
    if value.is_empty() || !value.is_ascii() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        if !value.len().is_multiple_of(2) {
            return None;
        }
        let bytes = (0..value.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&value[i..i + 2], 16))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        Some(std::ffi::OsString::from_vec(bytes).into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        if !value.len().is_multiple_of(4) {
            return None;
        }
        let units = (0..value.len())
            .step_by(4)
            .map(|i| u16::from_str_radix(&value[i..i + 4], 16))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        Some(std::ffi::OsString::from_wide(&units).into())
    }
}

fn parse(text: &str) -> AppState {
    let mut out = AppState::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "last_dir_v2" => out.last_dir = decode_path(val),
            "tab_v2" if out.session_tabs.len() < MAX_SESSION_TABS => {
                out.session_tabs.extend(decode_path(val))
            }
            "mini_shortcut" => out.mini_shortcuts.extend(decode_path(val)),
            "stash" => out.stash.extend(decode_path(val)),
            "privacy_exclude_v2" => {
                if let Some(path) = decode_path(val) {
                    out.privacy_excluded.push(path);
                } else {
                    out.remember_nothing = Some(true);
                }
            }
            "last_dir" => {
                // Stored raw. Validation (is_dir) + canonicalization
                // happen at the single startup consumer (Shell::new),
                // stat'ing here made EVERY load() a filesystem touch,
                // and a dead network mount in last_dir hung the UI on
                // each one.
                out.last_dir = Some(PathBuf::from(v));
            }
            "show_hidden" => {
                out.show_hidden = parse_bool(val);
            }
            "select_first_item" => {
                out.select_first_item = parse_bool(val);
            }
            "verify_copies" => {
                out.verify_copies = parse_bool(val);
            }
            "git_status" => {
                out.git_status = parse_bool(val);
            }
            "show_thumbnails" => {
                out.show_thumbnails = parse_bool(val);
            }
            "view_mode" => {
                out.view_mode = Some(val.trim().to_string());
            }
            "icon_size" => {
                out.icon_size = val.trim().parse::<u32>().ok();
            }
            "cell_gap" => {
                out.cell_gap = val.trim().parse::<f32>().ok();
            }
            "thumb_fit" => {
                out.thumb_fit = Some(val.trim().to_string());
            }
            "folder_size_ttl_minutes" => {
                out.folder_size_ttl_minutes = val.parse::<u32>().ok().filter(|m| *m > 0);
            }
            "folder_sizing" => {
                out.folder_sizing = parse_bool(val);
            }
            "file_detail_scan" => {
                out.file_detail_scan = parse_bool(val);
            }
            "disk_usage_engine" => {
                let value = val.trim().to_lowercase();
                if matches!(value.as_str(), "portable" | "fast-ntfs") {
                    out.disk_usage_engine = Some(value);
                }
            }
            "menu_hidden" if !val.trim().is_empty() => {
                out.menu_hidden = Some(val.trim().to_string());
            }
            "menu_layout" if !val.trim().is_empty() => {
                out.menu_layout = Some(val.trim().to_string());
            }
            "list_columns" if !val.trim().is_empty() => {
                out.list_columns = Some(val.trim().to_string());
            }
            "language" => {
                let v = val.trim();
                if !v.is_empty() {
                    out.language = Some(v.to_string());
                }
            }
            "theme_pref" => {
                let v = val.trim().to_lowercase();
                if matches!(v.as_str(), "light" | "dark" | "system") {
                    out.theme_pref = Some(v);
                }
            }
            "selection_color" => {
                // Accept only a `#RRGGBB` / `#RRGGBBAA` hex so a garbage
                // value can't poison the live accent global at startup.
                let v = val.trim();
                let body = v.strip_prefix('#').unwrap_or("");
                if matches!(body.len(), 6 | 8) && body.bytes().all(|b| b.is_ascii_hexdigit()) {
                    out.selection_color = Some(format!("#{}", body.to_lowercase()));
                }
            }
            "ui_scale" => {
                out.ui_scale = val.trim().parse::<f32>().ok().map(|n| n.clamp(0.6, 2.0));
            }
            "sidebar_width" => {
                out.sidebar_width = val
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .map(|n| n.clamp(180.0, 520.0));
            }
            "preview_width" => {
                out.preview_width = val
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .map(|n| n.clamp(220.0, 520.0));
            }
            "preview_thumb_height" => {
                out.preview_thumb_height = val
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .map(|n| n.clamp(120.0, 600.0));
            }
            "sidebar_collapsed" => {
                out.sidebar_collapsed = parse_bool(val);
            }
            "preview_visible" => {
                out.preview_visible = parse_bool(val);
            }
            "sidebar_compact" => {
                out.sidebar_compact = parse_bool(val);
            }
            "sidebar_section_order" if !val.trim().is_empty() => {
                out.sidebar_section_order = Some(val.trim().to_string());
            }
            "sidebar_collapsed_sections" => {
                out.sidebar_collapsed_sections = Some(val.trim().to_string());
            }
            "viewer_slideshow_interval" => {
                out.viewer_slideshow_interval =
                    val.trim().parse::<u64>().ok().map(|n| n.clamp(1, 60));
            }
            "viewer_media_only" => {
                out.viewer_media_only = parse_bool(val);
            }
            "viewer_keep_awake" => {
                out.viewer_keep_awake = parse_bool(val);
            }
            "mini_origin" => {
                out.mini_origin = val.trim().split_once(',').and_then(|(x, y)| {
                    let x = x.trim().parse::<f32>().ok()?;
                    let y = y.trim().parse::<f32>().ok()?;
                    (x.is_finite() && y.is_finite()).then_some((x, y))
                });
            }
            "mini_display" => {
                out.mini_display = val.trim().parse::<u64>().ok();
            }
            "mini_text_scale" => {
                out.mini_text_scale = val.trim().parse::<f32>().ok().map(|n| n.clamp(0.6, 1.5));
            }
            "mini_on_top" => {
                out.mini_on_top = parse_bool(val);
            }
            "browse_enabled" => out.browse_enabled = parse_bool(val),
            "favorites_enabled" => out.favorites_enabled = parse_bool(val),
            "recents_enabled" => {
                out.recents_enabled = parse_bool(val);
            }
            "recents_collapsed" => {
                out.recents_collapsed = parse_bool(val);
            }
            "ant_trail_enabled" => {
                out.ant_trail_enabled = parse_bool(val);
            }
            "ant_trail_color" => {
                // Same hex guard as `selection_color` so a garbage value
                // can't poison the live tint global at startup.
                let v = val.trim();
                let body = v.strip_prefix('#').unwrap_or("");
                if matches!(body.len(), 6 | 8) && body.bytes().all(|b| b.is_ascii_hexdigit()) {
                    out.ant_trail_color = Some(format!("#{}", body.to_lowercase()));
                }
            }
            "exclude_favorites_from_tracking" => {
                out.exclude_favorites_from_tracking = parse_bool(val);
            }
            "search_engine" => {
                let v = val.trim().to_lowercase();
                if matches!(v.as_str(), "auto" | "spotlight" | "walker") {
                    out.search_engine = Some(v);
                }
            }
            "search_match_path" => {
                out.search_match_path = parse_bool(val);
            }
            "search_include_hidden" => {
                out.search_include_hidden = parse_bool(val);
            }
            "search_as_you_type" => {
                out.search_as_you_type = parse_bool(val);
            }
            "activity_calendar" => {
                out.activity_calendar = parse_bool(val);
            }
            "dupe_presentation" => {
                let v = val.trim().to_lowercase();
                if matches!(v.as_str(), "grouped" | "panel") {
                    out.dupe_presentation = Some(v);
                }
            }
            "dupe_min_size_mb" => {
                out.dupe_min_size_mb = val.trim().parse::<u64>().ok().map(|n| n.min(4096));
            }
            "dupe_skip_cloud" => {
                out.dupe_skip_cloud = parse_bool(val);
            }
            "dupe_include_packages" => {
                out.dupe_include_packages = parse_bool(val);
            }
            "dupe_paranoid" => {
                out.dupe_paranoid = parse_bool(val);
            }
            "viewer_default_zoom" => {
                let v = val.trim().to_lowercase();
                if matches!(v.as_str(), "fit" | "fit-down" | "actual") {
                    out.viewer_default_zoom = Some(v);
                }
            }
            "video_backend" => {
                let v = val.trim().to_lowercase();
                if matches!(v.as_str(), "builtin" | "mpv") {
                    out.video_backend = Some(v);
                }
            }
            "mpv_path" if !val.trim().is_empty() => {
                out.mpv_path = Some(val.trim().to_string());
            }
            "terminal_path" if !val.trim().is_empty() => {
                out.terminal_path = Some(val.trim().to_string());
            }
            "terminal_args" if !val.trim().is_empty() => {
                out.terminal_args = Some(val.trim().to_string());
            }
            "terminal_mode" => {
                let v = val.trim().to_lowercase();
                if matches!(v.as_str(), "standard" | "admin") {
                    out.terminal_mode = Some(v);
                }
            }
            "redact_diagnostics" => {
                out.redact_diagnostics = parse_bool(val);
            }
            "update_check" => {
                out.update_check = parse_bool(val);
            }
            "special_folder_mode" => {
                let v = val.trim().to_lowercase();
                if matches!(v.as_str(), "auto" | "local" | "onedrive") {
                    out.special_folder_mode = Some(v);
                }
            }
            "show_linux_locations" => {
                out.show_linux_locations = parse_bool(val);
            }
            "remember_nothing" => {
                out.remember_nothing = parse_bool(val);
            }
            "restore_session" => {
                out.restore_session = parse_bool(val);
            }
            // One line per open tab, in tab order. Stored raw like
            // `last_dir`: the startup consumer validates off-thread.
            "tab" if !val.is_empty() && out.session_tabs.len() < MAX_SESSION_TABS => {
                out.session_tabs.push(PathBuf::from(v));
            }
            "tab_active" => {
                out.session_active = val.parse::<usize>().ok();
            }
            "record_visits" => {
                out.record_visits = parse_bool(val);
            }
            "privacy_exclude" if !val.is_empty() => {
                out.privacy_excluded.push(PathBuf::from(v));
            }
            "privacy_exclude_volumes" => {
                out.privacy_exclude_volumes = parse_bool(val);
            }
            "retention_days" => {
                out.retention_days = val.parse::<u32>().ok().filter(|days| *days > 0);
            }
            "clipboard_history_retention" => {
                out.clipboard_history_retention = Some(val.to_string());
            }
            "report_retention_days" => {
                out.report_retention_days = val.parse::<u32>().ok();
            }
            "system_thumbnails" => {
                out.system_thumbnails = parse_bool(val);
            }
            _ => {}
        }
    }
    out
}

/// Bumped by every [`save`], so a surface can tell that something was
/// saved without being told which setting it was.
static SAVE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many saves have happened in this process. A plain atomic read, so
/// render paths may call it.
pub fn save_generation() -> u64 {
    SAVE_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

/// Update the cache immediately and queue an atomic disk write on
/// the coalescing writer thread (see the module docs).
pub fn save(state: &AppState) {
    let mut latest = state.clone();
    crate::privacy::Policy::from_state(&latest).filter_session(&mut latest);
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(latest);
    SAVE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(target_os = "aros")]
    if let Err(error) = native_writer().send(serialize(guard.as_ref().unwrap()), write_atomic) {
        crate::obs::line("error", format_args!("state save rejected: {error}"));
    }
    #[cfg(not(target_os = "aros"))]
    if let Err(TrySendError::Disconnected(_)) = writer().try_send(None) {
        crate::obs::line("error", format_args!("state writer unavailable"));
    }
}

fn serialize(state: &AppState) -> String {
    let mut s = String::new();
    if let Some(p) = &state.last_dir {
        s.push_str(&format!("last_dir_v2={}\n", encode_path(p)));
    }
    if let Some(b) = state.show_hidden {
        s.push_str(&format!("show_hidden={b}\n"));
    }
    if let Some(b) = state.select_first_item {
        s.push_str(&format!("select_first_item={b}\n"));
    }
    if let Some(b) = state.verify_copies {
        s.push_str(&format!("verify_copies={b}\n"));
    }
    if let Some(b) = state.git_status {
        s.push_str(&format!("git_status={b}\n"));
    }
    if let Some(b) = state.show_thumbnails {
        s.push_str(&format!("show_thumbnails={b}\n"));
    }
    if let Some(v) = &state.view_mode {
        s.push_str(&format!("view_mode={v}\n"));
    }
    if let Some(n) = state.icon_size {
        s.push_str(&format!("icon_size={n}\n"));
    }
    if let Some(g) = state.cell_gap {
        s.push_str(&format!("cell_gap={g}\n"));
    }
    if let Some(f) = &state.thumb_fit {
        s.push_str(&format!("thumb_fit={f}\n"));
    }
    if let Some(m) = state.folder_size_ttl_minutes {
        s.push_str(&format!("folder_size_ttl_minutes={m}\n"));
    }
    if let Some(b) = state.folder_sizing {
        s.push_str(&format!("folder_sizing={b}\n"));
    }
    if let Some(b) = state.file_detail_scan {
        s.push_str(&format!("file_detail_scan={b}\n"));
    }
    if let Some(engine) = &state.disk_usage_engine {
        s.push_str(&format!("disk_usage_engine={engine}\n"));
    }
    if let Some(m) = &state.menu_hidden {
        s.push_str(&format!("menu_hidden={m}\n"));
    }
    if let Some(m) = &state.menu_layout {
        s.push_str(&format!("menu_layout={m}\n"));
    }
    if let Some(c) = &state.list_columns {
        s.push_str(&format!("list_columns={c}\n"));
    }
    if let Some(p) = &state.theme_pref {
        s.push_str(&format!("theme_pref={p}\n"));
    }
    if let Some(l) = &state.language {
        s.push_str(&format!("language={l}\n"));
    }
    if let Some(c) = &state.selection_color {
        s.push_str(&format!("selection_color={c}\n"));
    }
    if let Some(z) = state.ui_scale {
        s.push_str(&format!("ui_scale={z}\n"));
    }
    if let Some(w) = state.sidebar_width {
        s.push_str(&format!("sidebar_width={w}\n"));
    }
    if let Some(w) = state.preview_width {
        s.push_str(&format!("preview_width={w}\n"));
    }
    if let Some(h) = state.preview_thumb_height {
        s.push_str(&format!("preview_thumb_height={h}\n"));
    }
    if let Some(b) = state.sidebar_collapsed {
        s.push_str(&format!("sidebar_collapsed={b}\n"));
    }
    if let Some(b) = state.preview_visible {
        s.push_str(&format!("preview_visible={b}\n"));
    }
    if let Some(value) = &state.sidebar_section_order {
        s.push_str(&format!("sidebar_section_order={value}\n"));
    }
    if let Some(value) = &state.sidebar_collapsed_sections {
        s.push_str(&format!("sidebar_collapsed_sections={value}\n"));
    }
    if let Some(n) = state.viewer_slideshow_interval {
        s.push_str(&format!("viewer_slideshow_interval={n}\n"));
    }
    if let Some(b) = state.viewer_media_only {
        s.push_str(&format!("viewer_media_only={b}\n"));
    }
    if let Some(b) = state.viewer_keep_awake {
        s.push_str(&format!("viewer_keep_awake={b}\n"));
    }
    if let Some((x, y)) = state.mini_origin {
        s.push_str(&format!("mini_origin={x},{y}\n"));
    }
    if let Some(id) = state.mini_display {
        s.push_str(&format!("mini_display={id}\n"));
    }
    if let Some(b) = state.mini_on_top {
        s.push_str(&format!("mini_on_top={b}\n"));
    }
    if let Some(z) = state.mini_text_scale {
        s.push_str(&format!("mini_text_scale={z}\n"));
    }
    for folder in &state.mini_shortcuts {
        s.push_str(&format!("mini_shortcut={}\n", encode_path(folder)));
    }
    for path in &state.stash {
        s.push_str(&format!("stash={}\n", encode_path(path)));
    }
    if let Some(b) = state.browse_enabled {
        s.push_str(&format!("browse_enabled={b}\n"));
    }
    if let Some(b) = state.favorites_enabled {
        s.push_str(&format!("favorites_enabled={b}\n"));
    }
    if let Some(b) = state.recents_enabled {
        s.push_str(&format!("recents_enabled={b}\n"));
    }
    if let Some(b) = state.recents_collapsed {
        s.push_str(&format!("recents_collapsed={b}\n"));
    }
    if let Some(b) = state.ant_trail_enabled {
        s.push_str(&format!("ant_trail_enabled={b}\n"));
    }
    if let Some(c) = &state.ant_trail_color {
        s.push_str(&format!("ant_trail_color={c}\n"));
    }
    if let Some(b) = state.exclude_favorites_from_tracking {
        s.push_str(&format!("exclude_favorites_from_tracking={b}\n"));
    }
    if let Some(e) = &state.search_engine {
        s.push_str(&format!("search_engine={e}\n"));
    }
    if let Some(b) = state.search_match_path {
        s.push_str(&format!("search_match_path={b}\n"));
    }
    if let Some(b) = state.search_include_hidden {
        s.push_str(&format!("search_include_hidden={b}\n"));
    }
    if let Some(b) = state.search_as_you_type {
        s.push_str(&format!("search_as_you_type={b}\n"));
    }
    if let Some(b) = state.activity_calendar {
        s.push_str(&format!("activity_calendar={b}\n"));
    }
    if let Some(p) = &state.dupe_presentation {
        s.push_str(&format!("dupe_presentation={p}\n"));
    }
    if let Some(n) = state.dupe_min_size_mb {
        s.push_str(&format!("dupe_min_size_mb={n}\n"));
    }
    if let Some(b) = state.dupe_skip_cloud {
        s.push_str(&format!("dupe_skip_cloud={b}\n"));
    }
    if let Some(b) = state.dupe_include_packages {
        s.push_str(&format!("dupe_include_packages={b}\n"));
    }
    if let Some(b) = state.dupe_paranoid {
        s.push_str(&format!("dupe_paranoid={b}\n"));
    }
    if let Some(z) = &state.viewer_default_zoom {
        s.push_str(&format!("viewer_default_zoom={z}\n"));
    }
    if let Some(v) = &state.video_backend {
        s.push_str(&format!("video_backend={v}\n"));
    }
    if let Some(p) = &state.mpv_path {
        s.push_str(&format!("mpv_path={p}\n"));
    }
    if let Some(p) = &state.terminal_path {
        s.push_str(&format!("terminal_path={p}\n"));
    }
    if let Some(a) = &state.terminal_args {
        s.push_str(&format!("terminal_args={a}\n"));
    }
    if let Some(m) = &state.terminal_mode {
        s.push_str(&format!("terminal_mode={m}\n"));
    }
    if let Some(b) = state.redact_diagnostics {
        s.push_str(&format!("redact_diagnostics={b}\n"));
    }
    if let Some(b) = state.update_check {
        s.push_str(&format!("update_check={b}\n"));
    }
    if let Some(m) = &state.special_folder_mode {
        s.push_str(&format!("special_folder_mode={m}\n"));
    }
    if let Some(b) = state.show_linux_locations {
        s.push_str(&format!("show_linux_locations={b}\n"));
    }
    if let Some(b) = state.remember_nothing {
        s.push_str(&format!("remember_nothing={b}\n"));
    }
    if let Some(b) = state.restore_session {
        s.push_str(&format!("restore_session={b}\n"));
    }
    for tab in state.session_tabs.iter().take(MAX_SESSION_TABS) {
        s.push_str(&format!("tab_v2={}\n", encode_path(tab)));
    }
    if let Some(n) = state.session_active {
        s.push_str(&format!("tab_active={n}\n"));
    }
    if let Some(b) = state.record_visits {
        s.push_str(&format!("record_visits={b}\n"));
    }
    for folder in &state.privacy_excluded {
        s.push_str(&format!("privacy_exclude_v2={}\n", encode_path(folder)));
    }
    if let Some(b) = state.privacy_exclude_volumes {
        s.push_str(&format!("privacy_exclude_volumes={b}\n"));
    }
    if let Some(n) = state.retention_days {
        s.push_str(&format!("retention_days={n}\n"));
    }
    if let Some(v) = &state.clipboard_history_retention {
        s.push_str(&format!("clipboard_history_retention={v}\n"));
    }
    if let Some(n) = state.report_retention_days {
        s.push_str(&format!("report_retention_days={n}\n"));
    }
    if let Some(b) = state.system_thumbnails {
        s.push_str(&format!("system_thumbnails={b}\n"));
    }
    s
}

fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_sensitive_defaults_are_conservative() {
        const {
            assert!(!DEFAULT_UPDATE_CHECK, "automatic network checks are opt-in");
            assert!(
                DEFAULT_REDACT_DIAGNOSTICS,
                "shareable diagnostics hide user paths by default"
            );
        }
        let fresh = AppState::default();
        assert_eq!(fresh.update_check, None);
        assert_eq!(fresh.redact_diagnostics, None);
    }

    #[test]
    fn paths_round_trip_without_injecting_settings() {
        let mut path = PathBuf::from("/a=b\nremember_nothing=false\n ");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            path.push(std::ffi::OsStr::from_bytes(b"\xff "));
        }
        #[cfg(windows)]
        path.push("end ");
        let state = AppState {
            last_dir: Some(path.clone()),
            session_tabs: vec![path.clone()],
            mini_shortcuts: vec![path.clone(), PathBuf::from("/second")],
            stash: vec![PathBuf::from("/stashed one"), path.clone()],
            privacy_excluded: vec![path],
            ..Default::default()
        };
        let decoded = parse(&serialize(&state));
        assert_eq!(decoded.last_dir, state.last_dir);
        assert_eq!(decoded.session_tabs, state.session_tabs);
        assert_eq!(decoded.mini_shortcuts, state.mini_shortcuts);
        assert_eq!(decoded.stash, state.stash);
        assert_eq!(decoded.privacy_excluded, state.privacy_excluded);
        assert_eq!(decoded.remember_nothing, None);
        assert_eq!(
            parse("tab=/old ").session_tabs,
            vec![PathBuf::from("/old ")]
        );
    }

    #[test]
    fn privacy_state_round_trips() {
        let state = AppState {
            remember_nothing: Some(true),
            restore_session: Some(false),
            session_tabs: vec![PathBuf::from("/a b"), PathBuf::from("/c=d")],
            session_active: Some(1),
            record_visits: Some(false),
            privacy_excluded: vec![PathBuf::from("/secret")],
            privacy_exclude_volumes: Some(true),
            retention_days: Some(7),
            report_retention_days: Some(30),
            clipboard_history_retention: Some("quit".to_string()),
            folder_size_ttl_minutes: Some(60),
            system_thumbnails: Some(false),
            ..AppState::default()
        };
        let back = parse(&serialize(&state));
        assert_eq!(back.remember_nothing, Some(true));
        assert_eq!(back.restore_session, Some(false));
        assert_eq!(back.session_tabs, state.session_tabs);
        assert_eq!(back.session_active, Some(1));
        assert_eq!(back.record_visits, Some(false));
        assert_eq!(back.privacy_excluded, state.privacy_excluded);
        assert_eq!(back.privacy_exclude_volumes, Some(true));
        assert_eq!(back.retention_days, Some(7));
        assert_eq!(back.report_retention_days, Some(30));
        assert_eq!(back.clipboard_history_retention.as_deref(), Some("quit"));
        assert_eq!(back.folder_size_ttl_minutes, Some(60));
        assert_eq!(back.system_thumbnails, Some(false));
    }

    #[test]
    fn git_status_round_trips() {
        assert_eq!(AppState::default().git_status, None);
        let state = AppState {
            git_status: Some(false),
            ..AppState::default()
        };
        assert_eq!(serialize(&state), "git_status=false\n");
        assert_eq!(parse(&serialize(&state)).git_status, Some(false));
    }

    #[test]
    fn verify_copies_round_trips_and_defaults_off() {
        assert_eq!(AppState::default().verify_copies, None);
        let state = AppState {
            verify_copies: Some(true),
            ..AppState::default()
        };
        assert_eq!(serialize(&state), "verify_copies=true\n");
        assert_eq!(parse(&serialize(&state)).verify_copies, Some(true));
    }

    #[test]
    fn restored_tabs_are_capped() {
        let text = "tab=/x\n".repeat(MAX_SESSION_TABS + 10);
        assert_eq!(parse(&text).session_tabs.len(), MAX_SESSION_TABS);
    }

    #[test]
    fn linux_locations_preference_serializes_even_when_disabled() {
        let state = AppState {
            show_linux_locations: Some(false),
            ..AppState::default()
        };
        assert_eq!(serialize(&state), "show_linux_locations=false\n");
    }

    #[test]
    fn disk_usage_engine_preference_serializes() {
        let state = AppState {
            disk_usage_engine: Some("fast-ntfs".into()),
            ..AppState::default()
        };
        assert_eq!(serialize(&state), "disk_usage_engine=fast-ntfs\n");
    }

    #[test]
    fn sidebar_layout_state_serializes() {
        let state = AppState {
            sidebar_section_order: Some("volumes,locations,browse".into()),
            sidebar_collapsed_sections: Some("locations,browse".into()),
            browse_enabled: Some(false),
            favorites_enabled: Some(false),
            ..AppState::default()
        };
        assert_eq!(
            serialize(&state),
            concat!(
                "sidebar_section_order=volumes,locations,browse\n",
                "sidebar_collapsed_sections=locations,browse\n",
                "browse_enabled=false\n",
                "favorites_enabled=false\n"
            )
        );
    }
}

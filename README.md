# Ferail

**A power-user file manager that never freezes.** Native, written in Rust,
for macOS, Windows and Linux, with the tools you normally install separately
built in: exact-duplicate and similar-image finders, a disk-usage treemap you
can export as HTML, an archive browser that opens `.zip` / `.7z` / `.tar.*` /
`.lha` in place, magic-byte file identification, regex bulk rename, a media
viewer, and a command palette.

**[Download](#download)** · **[Feature tour](docs/FEATURES.md)** ·
**[Status](docs/STATUS.md)** · **[Documentation](docs/README.md)**

![Ferail main window](docs/images/tour-shell.png)

<!-- toc depth=2 -->

- [What is Ferail?](#what-is-ferail)
- [What makes it different](#what-makes-it-different)
- [Feature tour](#feature-tour)
- [Download](#download)
- [Current status](#current-status)
- [Vision & roadmap](#vision--roadmap)
- [Privacy](#privacy)
- [Getting started](#getting-started)
- [Project layout](#project-layout)
- [Documentation](#documentation)
- [Reporting bugs](#reporting-bugs)
- [Contributing](#contributing)
- [Acknowledgements](#acknowledgements)
- [License](#license)

<!-- /toc -->

## What is Ferail?

Ferail is a desktop file manager built around one rule: **the UI must never
stop.** Painting, scrolling, hovering, hit-testing and typing are read-only
and nonblocking. They never touch the filesystem, the network or the
database. A dead network mount slows a background task, never your pointer.
Everything expensive runs off the UI thread and reports back when it is
ready, and a result that arrives after you have moved on is dropped.

On that core, Ferail folds in the utilities power users otherwise juggle as
separate apps, and adds what the stock managers lack: every file is
identified by its **bytes, not its extension**. A `.jpg` that is really a
`.zip` is flagged in the list, and real facts (architecture, dimensions,
duration) show in a Description column.

## What makes it different

- **It refuses to beachball.** One invariant shapes the whole codebase, and
  debug builds panic when a render path touches a disk.
  ([how it is enforced](docs/ARCHITECTURE.md#prime-directive))
- **It reads bytes, not extensions.** Magic detection identifies every file
  and reports metadata other managers do not show.
  ([magic sniffing](docs/features/MAGIC_SNIFFING.md))
- **The power tools are built in.** Exact-duplicate finder (hash funnel,
  clone and hard-link aware), on-device similar-image search, a disk-usage
  treemap you can select in, act on and export as embeddable HTML, regex bulk
  rename with live preview, checksum verification, a sticky-zoom media
  viewer and a Cmd+K command palette.
- **Archives open like folders.** Browse inside a `.zip`, `.7z`, `.tar.*` or
  `.lha` without extracting first, extract only what you selected, and edit
  a plain ZIP as a transaction you review before saving. Anything that is an
  archive underneath (`.docx`, `.jar`, `.apk`) opens too, read-only.
  ([archives](docs/features/ARCHIVES.md))
- **A folder can become one list, however deep it is.** Flat View streams
  every file below the current location into one filterable list with a
  relative Path column and no row cap.
  ([flat view](docs/features/FLAT_VIEW.md))
- **It understands sidecars.** Scene and Kodi NFO previews, cancellable SFV
  and checksum verification, and SFV or `SHA256SUMS` generation.
  ([sidecars](docs/features/SIDECARS.md))
- **It learns your habits.** The Ant Trail heat-tints the folders you
  actually use and keeps them one click away.
  ([ant trail](docs/features/ANT_TRAIL.md))
- **Everything is undoable.** Rename, bulk rename, move, copy, trash: Cmd+Z,
  with guards so an undo never overwrites newer work.
- **It speaks your language, even if nobody shipped it.** French, German,
  Italian and Polish are bundled. For any other, **Settings ▸ Appearance ▸
  New language…** writes a JSON template of every string with the translator
  brief inside. Translate it by hand or with any chat assistant, press
  **Import…**, and the app switches on the spot: no code, no build, no API
  key. Ferail itself never calls an LLM.
  ([localization](docs/features/LOCALIZATION.md))

## Feature tour

The full tour, with a picture per feature, is
**[docs/FEATURES.md](docs/FEATURES.md)**. A taste:

| Disk-usage treemap → HTML export | Duplicates + similar images | Bulk rename |
|---|---|---|
| ![Disk Usage](docs/images/tour-disk-usage.png) | ![Duplicates](docs/images/tour-dupes.png) | ![Bulk rename](docs/images/tour-bulk-rename.png) |
| **Icon grid** | **Media viewer + live grading** | **Command palette** |
| ![Icon grid](docs/images/tour-grid.png) | ![Viewer](docs/images/tour-viewer.png) | ![Palette](docs/images/tour-palette.png) |
| **Archives, browsed in place** | **Ant Trail visit heat** | **Content-derived descriptions** |
| ![Archive workbench](docs/images/tour-archive.png) | ![Ant Trail](docs/images/tour-ant-trail.png) | ![Magic descriptions](docs/images/tour-magic.png) |

**Two folders at once.** Split Right or Split Down shows two tabs side by
side or stacked, to sort files between two folders or two disks by dragging
across ([split view](docs/features/SPLIT_VIEW.md)):

![Split view](docs/images/tour-split.png)

**Just the volumes.** Mini Mode (`Cmd+Shift+M`) folds Ferail into one small
window you park anywhere. Every volume gets a capacity bar that carries its
free space, percentage used and total size, and the folders you drop on the
window stay under them as shortcuts
([mini mode](docs/features/MINI_MODE.md)):

<img src="docs/images/tour-mini-mode.png" alt="Mini Mode" width="272">

**Deceptive filenames, exposed.** Zero-widths, bidi overrides, homoglyphs and
disguised whitespace are drawn as visible chips, so a name cannot lie:

![Filename hazards](docs/images/tour-filename-hazards.png)

**The same binary is a command-line toolbox.** `ferail magic` prints what
files really are, `ferail formats --recursive` audits that recognition across
a tree as TSV, `ferail du` prints a disk-usage summary, `ferail thumb`
extracts any file's thumbnail to a PNG, and `ferail doctor` runs a
configuration, storage and dependency health check:

![Ferail CLI](docs/images/tour-cli.png)

And the ones a screenshot cannot show: sticky zoom that carries your zoom and
pan to the next file, chroma-keyed transparent video windows you can stack
over your desktop (optional mpv backend), a dock drawer that parks against a
screen edge and slides in on an edge-slam, streaming search, paste from a
history of recent copies, and quarantine "where from" provenance.
**[Read the tour →](docs/FEATURES.md)**

## Download

Prebuilt builds are on the
[Releases](https://github.com/jonx/Ferail/releases) page.

| Platform | File | Signed |
|---|---|---|
| **macOS** (Apple silicon) | `Ferail-<version>.dmg`. Open it and drag Ferail to Applications. | ✅ Developer ID signed and notarized: it opens without a warning. |
| **Windows** (x64) | `Ferail-<version>-win-x64-setup.exe` installs per user and can update itself in one click. `Ferail-<version>-win-x64.zip` is portable: unzip anywhere, no admin rights. | ❌ Unsigned, see below. |
| **Linux** (Ubuntu 22.04+ and Debian, x64 and ARM) | `ferail_<version>-1_amd64.deb` or `…_arm64.deb`. Install with `sudo apt install ./ferail_*.deb`, run `ferail`. | Unsigned, like most `.deb` files outside a repository. Built and smoke-tested by CI. |

A release normally carries all three platforms. If one is missing from the
newest release, take it from the one before.

**AROS** has no download here. The native port is built from source
([details](docs/features/aros-port.md)) and runs as `C:Ferail` in
[PomAROS](https://github.com/pomaros), AROS on Apple Silicon Macs, as an
optional payload of a source build. It sits on
[pomaros/gpui-aros](https://github.com/pomaros/gpui-aros), the AROS platform
backend for GPUI, and on the AROS port of gpui-kit,
[pomaros/gpui-kit](https://github.com/pomaros/gpui-kit).

> ### ⚠️ The Windows download is not code-signed yet
>
> Windows shows **"Windows protected your PC"** when you run it. That is
> SmartScreen reporting that the file carries no Authenticode signature, not
> a malware detection. Click **More info → Run anyway** to proceed.
>
> **Unblock the download first.** Windows marks every file that comes from
> the internet, and every file extracted from a marked ZIP, as blocked. A
> blocked Ferail cannot start its own helper processes (the elevated Fast
> NTFS scanner, the context-menu broker), and Windows may refuse to run it
> at all. Before extracting the ZIP or running the installer:
>
> 1. Right-click the downloaded file and choose **Properties**.
> 2. On the **General** tab, tick **Unblock** at the bottom, then click
>    **OK**.
> 3. Extract the ZIP, or run the installer, only after that.
>
> The PowerShell equivalent is `Unblock-File .\Ferail-<version>-win-x64.zip`.
> If you already extracted a blocked ZIP, unblock the extracted folder with
> `Get-ChildItem -Recurse .\Ferail | Unblock-File`.
>
> **Verify the download with its SHA-256.** The release page lists a
> `sha256` digest beside every file. Compute yours and compare:
>
> ```pwsh
> Get-FileHash .\Ferail-<version>-win-x64.zip -Algorithm SHA256
> ```
>
> A match means the file is exactly what was built here. Unlike a signature,
> it cannot prove who built it. If it does not match, delete the file.
>
> Code-signing certificates cost a few hundred euros a year and require a
> hardware token, so the project ships unsigned for now.

## Current status

| Platform | State |
|---|---|
| **macOS** | **Primary, daily driver.** Feature-complete for everyday use, signed and notarized. |
| **Windows** | **Active port** with broad native parity. Builds, runs and ships; unsigned. |
| **Linux** | **Early port.** Builds and runs, with volumes, Trash and Open With real. |
| **AROS** | **Native port.** The `Ferail` command runs on the AROS desktop through its own GPUI backend, [pomaros/gpui-aros](https://github.com/pomaros/gpui-aros). |

What each of those means in detail, and where every feature stands, is in
**[docs/STATUS.md](docs/STATUS.md)**.

### How Ferail compares

The ❌ rows are real gaps, not modesty.

| Capability | Ferail | Finder (macOS) | File Explorer (Windows) | Dolphin / Nautilus (Linux) |
|---|---|---|---|---|
| **Never-block UI on slow / network I/O** | ✅ design invariant | ❌ beachballs | ❌ hangs | ⚠️ varies |
| **Content / magic detection** (sniff bytes, not extension) | ✅ | ❌ | ❌ | ⚠️ MIME |
| **Built-in disk usage** (treemap, HTML export) | ✅ | ❌ (3rd-party) | ❌ (3rd-party) | ⚠️ separate app |
| **Built-in duplicate finder** | ✅ hash funnel, clone/hard-link aware | ❌ (3rd-party) | ❌ (3rd-party) | ❌ (3rd-party) |
| **Similar-image search** | ✅ adjustable dual perceptual hashes, local-only | ❌ (3rd-party) | ❌ (3rd-party) | ❌ (3rd-party) |
| **Flat recursive view** | ✅ uncapped, streamed, relative Path | ❌ | ⚠️ search workaround | ⚠️ search workaround |
| **Browse inside archives** (no extract-first) | ✅ zip, 7z, tar.*, lha: browse, add, extract selected | ❌ extract only | ⚠️ zip only | ✅ Ark / File Roller |
| **Bulk rename** (regex + live preview) | ✅ | ❌ | ⚠️ PowerRename (PowerToys) | ✅ KRename etc. |
| **Predictive navigation** (visit heat) | ✅ Ant Trail | ❌ | ❌ | ❌ |
| **Previews** | ✅ Quick Look + inline highlighted code | ✅ Quick Look | ⚠️ preview pane | ✅ Dolphin strong |
| **Tabs, split view, multi-window** | ✅ two tabs side by side or stacked | ⚠️ tabs, no split | ⚠️ tabs (recent) | ✅ Dolphin best-in-class |
| **Command palette** | ✅ Cmd+K | ❌ | ❌ | ❌ |
| **Editable right-click menus** (hide, reorder, add separators) | ✅ per surface, in Settings | ❌ | ❌ | ⚠️ service menus only |
| **Chroma-keyed transparent video windows** | ✅ stack keyed videos over the desktop | ❌ | ❌ | ❌ |
| **Built-in text and image editing** | ✅ editor + redact/annotate | ⚠️ Quick Look markup | ❌ | ⚠️ opens another app |
| **Capture-safe screenshot mode** | ✅ Private Mode | ❌ | ❌ | ❌ |
| **Global / indexed search** | ⚠️ Spotlight-backed, single query box, saved searches that keep themselves current | ✅ rich | ✅ indexed | ✅ Tracker / Baloo |
| **Localization** | ⚠️ five bundled, ✅ any other added by the user, no code or API key | ✅ dozens, ❌ not user-extensible | ✅ dozens, ❌ not user-extensible | ✅ dozens, ⚠️ upstream `.po` only |
| **Accessibility / maturity** | ❌ young, single-dev | ✅ decades | ✅ decades | ✅ mature |

✅ first-class · ⚠️ partial / varies · ❌ absent

## Vision & roadmap

One file manager that is responsive, content-aware and equally at home on
every desktop, with the power tools first-class instead of bolted on.

- **Cross-platform parity.** macOS is the daily driver. The roadmap is full
  native parity on Windows and Linux, reusing the operating system's plumbing
  where it is good and building in the rest: indexed search and window
  docking on Windows, video and the X11 file clipboard on Linux.
- **Deeper content intelligence.** File-level frecency feeding search
  ranking, and richer magic and metadata.
- **Sharper everyday flow.** A pinned target panel with batched transfers,
  user-defined Open With tools, and one selection and hover design language
  across every surface.

The prioritized list of open work is **[TODO.md](TODO.md)**.

## Privacy

Ferail processes files locally and has no telemetry or automatic report
upload. Automatic update checks are opt-in and off by default, and diagnostic
bundles leave out file and folder names by default. The
**[Privacy Policy](PRIVACY.md)** covers local storage, update requests,
diagnostics, permissions and deletion.

## Getting started

To build from source:

```sh
git clone https://github.com/jonx/Ferail && cd Ferail
cargo run --release --bin ferail-gpui
```

On macOS, build the signed bundle instead. Desktop, Documents, Downloads and
removable or network volumes sit behind the system's privacy prompts, which
only a code-signed `.app` bundle triggers. The loose `cargo run` binary shows
an in-app "Access required" screen in their place.

```sh
scripts/bundle-mac.sh && open target/Ferail.app
```

On Windows, build a distributable: a portable ZIP, plus an installer when
[Inno Setup](https://jrsoftware.org/isinfo.php) is present. Licence notices
are staged next to the binaries. Authenticode signing is optional: an
unsigned build runs fine locally, and a public release wants a certificate
to avoid the SmartScreen warning.

```pwsh
./scripts/package-win.ps1                              # unsigned, local testing
./scripts/package-win.ps1 -SignCert C:\certs\ferail.pfx  # release
```

Prerequisites, permission caveats and packaging for each platform are in
**[GETTING_STARTED.md](GETTING_STARTED.md)**.

## Project layout

The active app is `ferail-gpui`. Domain logic lives in UI-free crates.

| Crate | Responsibility |
|---|---|
| `ferail-gpui` | The GPUI app and the CLI entry points: views, actions, scheduling, shell state |
| `ferail-core` | Platform-neutral domain types, command catalogue, `NodeId`, `FileEntry` |
| `ferail-fs-native` | Native filesystem: enumeration, metadata, magic, volumes, trash |
| `ferail-shell-mac` | AppKit/Cocoa integration, no painting |
| `ferail-shell-win32` | Windows shell integration |
| `ferail-shell-linux` | Linux (freedesktop) shell integration |
| `ferail-shell-aros` | AROS shell integration |
| `ferail-meta` | SQLite-backed metadata, layout, and Ant Trail persistence |
| `ferail-disk-usage` | Pure disk-usage model, aggregation, treemap layout, HTML export |
| `ferail-archive` | Pure archive model: format identity, capability matrix, TOC entries (codecs live in `ferail-fs-native`) |
| `ferail-ntfs` | Bounded, platform-neutral NTFS parsing for the optional Fast NTFS Disk Usage engine |
| `ferail-ntfs-win32` | Windows raw-volume reader and elevated-helper boundary for Fast NTFS |
| `ferail-video-mpv` | Optional libmpv video provider for the viewer (`--features mpv`) |
| `ferail-aros-app` | Ferail as an AROS `C:` command |
| `ferail-design` | Shared design tokens (color, spacing, typography) |

`dnd-lab`, `aros-alloc` and `aros-exit-probe` are development harnesses, not
part of the app.

Crate-boundary rules:
[docs/ARCHITECTURE.md → Crate Boundaries](docs/ARCHITECTURE.md#crate-boundaries).

## Documentation

**[docs/README.md](docs/README.md) is the map**: every document in the
repository and what it is for. The ones most people want:

| Document | Purpose |
|---|---|
| [docs/FEATURES.md](docs/FEATURES.md) | **The feature tour**: what the app does, with screenshots. |
| [GETTING_STARTED.md](GETTING_STARTED.md) | Zero-to-running setup, per platform. |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Source of truth for crate boundaries, data model, scheduling. |
| [docs/STATUS.md](docs/STATUS.md) | Where the project is, per platform and per feature. |
| [docs/features/](docs/features/README.md) | Deep design notes per feature. |
| [TODO.md](TODO.md) | Open work and roadmap. |
| [CHANGELOG.md](CHANGELOG.md) | What changed, newest first. |
| [CLAUDE.md](CLAUDE.md) | Operating manual for AI/human contributors. |

## Reporting bugs

[Reporting a Ferail bug](docs/REPORTING_BUGS.md) lists the exact crash and
freeze files to attach, privacy-safe screenshot guidance, and the elevated
standalone Fast NTFS helper diagnostic. A Windows freeze report is most
useful with both its `.txt` and its same-stem `.dmp`: a screenshot alone
contains no stacks.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Ferail is, by design, mostly **AI
pair-programmed**: that is the workflow, not a caveat, and **AI-generated
pull requests are welcome**. Point your agent at [CLAUDE.md](CLAUDE.md) and
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), keep the prime directive, and
run `cargo check` and `cargo test` before opening the PR. Human review gates
every merge.

- New product work belongs in `crates/ferail-gpui`; keep domain code UI-free
  in the core crates.
- Before finishing: `cargo check`, `cargo test`, and a fresh screenshot for
  UI changes. See [CLAUDE.md](CLAUDE.md#verification).

## Acknowledgements

The **Polish** language pack is the work of **Bohun**
([bohunamiga](https://github.com/bohunamiga)), contributed in
[PR #1](https://github.com/jonx/Ferail/pull/1).

The **Italian** language pack, the translated file-format labels and dates,
the optional sidebar sections, and the Linux Wayland clipboard, PDF previews,
portal theme, desktop launcher, file-association, Trash, UDisks2 volume and
XDG location work are by **ooonea** ([ooonea](https://github.com/ooonea)),
contributed in
[PRs #15 to #36](https://github.com/jonx/Ferail/pulls?q=is%3Apr+author%3Aooonea).

The Windows shell-integration work leans on the open-source explorations of
**Simon Mourier**, studied as reference implementations for preview hosting,
shell namespace identity and native context menus:

- [ShellBat](https://github.com/smourier/ShellBat): shell thumbnail and
  preview extraction patterns, including the STA hosting and capture shapes
  the preview pipeline learned from.
- [Filociraptor](https://github.com/smourier/Filociraptor): the path-vs-PIDL
  split for shell locations and the PIDL-based Reveal-in-Explorer pattern
  Ferail follows.

## License

Dual-licensed under either of

- MIT license ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option.

Third-party components incorporated into a built binary (GPUI, gpui-component,
and the bundled Lucide / Bootstrap icon artwork) are credited in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

> **Note:** Ferail is not published to crates.io. Use a
> [prebuilt download](#download) or build from source. GPUI and gpui-component
> come from crates.io, with a Git patch for the GPUI platform crate; the
> committed `Cargo.lock` pins the dependency versions.

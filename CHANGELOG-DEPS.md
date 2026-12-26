# Dependency changelog

GPUI and gpui-component come from crates.io at exact versions, and this log
records each deliberate bump. See the pinning-strategy comment in the root
`Cargo.toml` and the friction log in [docs/GPUI-UPSTREAM.md](docs/GPUI-UPSTREAM.md).

Pinning rule: bump gpui-component and the `gpui-pre` snapshot together, to the
snapshot version the gpui-component release declares in its own workspace
manifest (`gpui = { package = "gpui-pre", version = "=…" }`). Two snapshots in
the graph are two incompatible GPUIs.

## Unreleased

- Add symphonia 0.6.1 (MPL-2.0, unmodified) to decode audio for the preview
  pane's waveform, with only the audio codecs and containers it needs.

## 2026-12-15 - Ferail 0.8.2

- Migrate ZIP processing to zip 9.9.0, including the AES reader and
  checked entry names. Switch 7z handling to sevenz-rust2 0.28.0.
- Update rusqlite to 0.41.1 and bundled libsqlite3-sys to 0.39.1.
  Reapply the AROS VFS changes to the same pinned SQLite source.
- Refresh the locked TLS, HTTP, JSON, URL and crossbeam dependencies.
  The two 1.0.12 root certificate bundles have a version-specific license
  allowance and ship their license in THIRD-PARTY-NOTICES.md.
- Retire three obsolete RustSec exceptions. Track maintenance notices
  for chrono, rustybuzz, zbus_names, zvariant and zvariant_derive until
  their upstream consumers migrate.

## 2026-10-09 - gpui-component 0.7.1 and GPUI `gpui-pre` 0.3.8 from crates.io

- gpui-component `e8f54eb` (git, 0.5.2) → **0.7.1** from crates.io. The
  repository is now `longbridge/gpui-kit`; `gpui-component-assets` is the
  `gpui-kit-assets` package and `gpui-fps` follows at 0.7.1.
- Zed/GPUI `f66ed399` (git) → the **`gpui-pre` 0.3.8** snapshots of
  `zed@279fe07`, published Apache-2.0 on crates.io and renamed back to `gpui`,
  `gpui_platform` and `reqwest_client` in the workspace manifest.
  `gpui_platform` gains `runtime_shaders`, so builds no longer need Xcode's
  `metal` compiler.
- `vendor/ztracing` removed: Zed relicensed `ztracing`, `ztracing_macro` and
  `zlog` under Apache-2.0 (zed#63573) and dropped GPUI's direct `ztracing`
  edge (zed#64237).
- `vendor/gpui_windows` re-based onto `gpui-pre-windows` 0.3.8 and patched in
  through `[patch.crates-io]` (the outbound Shell/OLE drag delta only).
- The AROS overrides in `packaging/aros/` still target the old git sources and
  do not build until the AROS forks are rebased (port on standby).

## 2026-11-11 - `roxmltree` becomes a direct dependency

`ferail-fs-native` reads EPUB container and package documents with
`roxmltree` 0.21 (MIT/Apache-2.0) to find the declared cover
(docs/features/PREVIEW.md). The crate was already in the graph through the
SVG renderer, so the lockfile gains an edge and no package.

## 2026-09-01 - add `thumbhash` for Private Mode stand-in thumbnails

`thumbhash` 0.1 (MIT) is Evan Wallace's own crate for the compact
placeholder format of the same name: 332 lines and no dependencies of its
own, so it adds one leaf to the graph and nothing else. Private Mode uses it
to render a blurred stand-in synthesised from the session key rather than a
flat grey box (docs/features/PRIVATE_MODE.md). The same decoder is what a
real cached placeholder would use later, which is why the synthetic pixels
are encoded and decoded rather than drawn directly: one renderer, one look.

## 2026-08-26 - promote checksum implementations to direct dependencies

Sidecar verification now directly uses `crc32fast` 1.x, `md-5` 0.10 and
`sha1` 0.10 alongside the existing direct `sha2` 0.10 dependency. These pure
Rust implementations were already present transitively in `Cargo.lock`; the
change makes the formats Ferail calls part of its explicit dependency surface.

## 2026-08-20 - add reqwest_client (same zed rev; no bumps)

The update check needs real HTTP behind gpui's `cx.http_client()`, so
`reqwest_client` joins from the **already-locked** zed rev (`38ca910`),
not a bump; `cargo update -p gpui --precise` was used to keep the whole
zed set on that rev after cargo tried to ride the branch head. Its
`zed-reqwest`/tokio underpinnings were already in the graph via
`gpui-component-assets`; genuinely new transitives are the rustls TLS
stack (`http_client_tls`, `rustls-platform-verifier`, `aws-lc-rs`,
webpki roots) plus `futures-lite` as a direct dep. The vendored
`stacker`/`tar`/`filetime` patches were verified still active after the
re-resolve (a first attempt silently dropped the `stacker` patch: check
`[[patch.unused]]` in Cargo.lock whenever touching the zed source).

## 2026-08-08 - bump gpui-component (~8 weeks), zed to current main

| crate | from | to |
|---|---|---|
| `gpui-component` / `-assets` | `c112e7b482b6b9c53a8c43deaf5847b94a29ad82` (2026-06-16) | `6d7847e33ef3b8e043d1fcea82eb7e1b7f919d8b` (2026-08-08) |
| `gpui` / `gpui_platform` (zed) | `1d217ee39d381ac101b7cf49d3d22451ac1093fe` (2026-06-12, pinned) | `38ca9106c5306ef93e52c35643df015a27f15b72` (2026-08-07, unpinned: locked via Cargo.lock) |

Motive: zed #58161 (2026-07-29) added the `external_drag_payload` API: the
missing piece that makes dragging files out to Finder/other apps a real
native drag session (see GPUI-UPSTREAM.md #9). gpui-component `main` dropped
its gpui rev pin again, so both float and the lockfile is the pin.

Fallout handled in the same change:
- gpui gained a **direct GPL-3.0 `ztracing` dependency** (zed `00cba838a`);
  the `vendor/sum-tree` severance was no longer sufficient and was replaced
  by the clean-room `vendor/ztracing` no-op stub (GPUI-UPSTREAM.md #8), which
  also keeps `zlog` / `ztracing_macro` out and needs no per-bump re-sync.
- One source break: gpui-component's `LanguageConfig.language` became
  `Option<tree_sitter::Language>` (grammarless languages); `syntax_extra.rs`
  now skips registry entries without a grammar.
- wgpu moved from zed's git fork (29.0.3) to crates.io 29.0.4; taffy 0.10 →
  0.12; assorted transitive churn recorded in Cargo.lock.

Verified: `cargo check` / `clippy` (no new warnings from this change) /
workspace tests green; screenshot harness renders; drag-out to Finder needs
an interactive session to confirm (OS drag gestures aren't headlessly
drivable).

## 2026-06-16 - bump gpui-component (60 commits)

| crate | from | to |
|---|---|---|
| `gpui-component` / `-assets` | `ba44512e0cfe633869714054e8ea1afd133d4a28` (2026-05-13) | `c112e7b482b6b9c53a8c43deaf5847b94a29ad82` (2026-06-16) |
| `gpui` / `gpui_platform` (zed) | `d2953a2b57cd94402dad5fcf20746d8241ada00f` (unpinned, floated) | `1d217ee39d381ac101b7cf49d3d22451ac1093fe` (now pinned to match gpui-component) |

Notable: picks up ~12 TextView/highlighter fixes (code-block perf, scrollbar,
selection, empty-range style leak) and dropdown/ComboBox fixes, all relevant
to the preview pane and settings. Required source changes: 4 `flex_grow()` /
`flex_shrink()` calls in the forked `multi_table` gained a mandatory `f32` arg
(GPUI-UPSTREAM.md #3); `gpui` had to be pinned to mirror gpui-component's rev
(GPUI-UPSTREAM.md #1). Verified: `cargo check -p ferail-gpui` + scoped tests
green; preview/table/markdown screenshots inspected.

## Baseline - initial pins

`gpui-component` `ba44512…` with `gpui` left unpinned (matched gpui-component's
then-unpinned `gpui`). This worked until gpui-component started pinning `gpui`
to an explicit rev, which forced the mirroring rule above.

# Third-Party Notices

Ferail's own source is dual-licensed under **MIT OR Apache-2.0**
([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)). A built
Ferail binary also incorporates third-party components whose licenses
require their copyright and permission notices to travel with redistributed
copies. Those notices are collected here.

This file covers the components that are **compiled or embedded into the
shipped binary**. The complete transitive Rust dependency graph (hundreds of
crates, overwhelmingly MIT and/or Apache-2.0) is pinned in
[`Cargo.lock`](Cargo.lock); to regenerate a full per-crate license listing,
run [`cargo about`](https://github.com/EmbarkStudios/cargo-about) or
[`cargo bundle-licenses`](https://github.com/sstadick/cargo-bundle-licenses)
over the workspace.

---

## GPUI and GPUI Component (Apache-2.0)

The UI framework and component library. Each is licensed Apache-2.0; the
Apache-2.0 license text is reproduced in [LICENSE-APACHE](LICENSE-APACHE).
Per Apache-2.0 §4(d), the upstream attribution notices are preserved below.

- **gpui**, **gpui_platform**: from the Zed editor project.
  <https://github.com/zed-industries/zed>
  Copyright © 2022–2025 Zed Industries, Inc. Licensed under Apache-2.0.
  (The `gpui` crate is deliberately licensed Apache-2.0, separate from the
  GPL-licensed Zed editor crates in the same repository.)

- **gpui-component**, **gpui-kit-assets** (used as `gpui-component-assets`):
  the UI primitives and the bundled icon assets, from GPUI Kit.
  <https://github.com/longbridge/gpui-kit>
  Copyright © 2024–2025 Longbridge. Licensed under Apache-2.0.

### GPL-3.0 crates in GPUI (resolved upstream)

**The build contains no GPL-licensed code.** GPUI used to reach three small
GPL-3.0 crates from the Zed repository (`ztracing`, `ztracing_macro`, `zlog`),
which Ferail severed with a clean-room stub. Zed relicensed all three under
Apache-2.0 on 2026-09-01 (zed#63573) and removed GPUI's direct `ztracing`
dependency on 2026-09-15 (zed#64237). The `gpui-pre` crates.io snapshots Ferail
builds against carry the Apache-2.0 crates (`gpui-pre-ztracing`,
`gpui-pre-ztracing-macro`, `gpui-pre-zlog`), and the stub is gone.

`cargo deny check licenses` catches a copyleft crate reappearing after a bump.
The only license exceptions in `deny.toml` cover two pinned certificate bundles.
Audit the resolved graph, not the lockfile alone: a lockfile generated with the
AROS `[patch]` entries active once hid a GPL edge that a normal clone pulled
back in.

## Vendored crates carrying AROS support (MIT / Apache-2.0)

Three crates are vendored under `vendor/` unmodified except for additive
`target_os = "aros"` arms, and patched in from the workspace `Cargo.toml`.
The AROS SDK uses the Unix target family. These crates need additional
platform handling to compile with the native AROS SDK.

| Crate | Upstream version | Licence | Delta |
|---|---|---|---|
| [`vendor/tar`](vendor/tar/README.md) | 0.4.46 | MIT OR Apache-2.0 | AROS arms for `path2bytes`/`bytes2path`/`ends_with_slash`/`fill_platform_from`; AROS added to the existing symlink/permission/xattr fallbacks |
| `vendor/stacker` | 0.1.23 | MIT OR Apache-2.0 | AROS arm making stack growth a no-op (its probe is libc `mmap`/`mprotect`) |
| `vendor/filetime` | 0.2.26 | MIT OR Apache-2.0 | AROS arm reading times from std `Metadata`; set-times reported unsupported |

Each keeps its upstream `LICENSE-MIT` and `LICENSE-APACHE` as shipped, and each
behaves byte-identically to upstream off AROS: the arms are additive, no
existing arm is modified. `vendor/stacker` and `vendor/filetime` originate in
`zed-aros/vendor-aros`, where the AROS work was done; they are copied here so
Ferail's build does not depend on a sibling checkout for crates every platform
links.

> **Do not move these into the AROS-only patch file.** They differ in version
> from the registry, and cargo drops rather than downgrades to such a patch the
> moment a host command re-resolves the lock, leaving the AROS build broken in
> a way that looks like a missing toolchain.

## LHA / LZH decoding - `delharc` (MIT / Apache-2.0)

`.lha` / `.lzh` support links [`delharc`](https://github.com/royaltm/rust-delharc)
unmodified from crates.io. Pure Rust, no C, and taken with
`default-features = false` so its `std` feature (which enables `chrono/clock`)
stays off. Decoder only: Ferail cannot create LHA archives, which the
capability matrix reflects.

---

## RAR decoding - `unrar-rs` (Apache-2.0 with the UnRAR restriction)

`.rar` support links [`unrar-rs`](https://github.com/scryer-media/rarpar)
unmodified from crates.io, built without its default `aws-lc` crypto backend.
It is pure Rust, with no C. Decoder only: Ferail cannot create RAR archives,
which the capability matrix reflects. It is not built for AROS.

Its RAR engine was developed from the unRAR source code, whose licence
requires the following paragraph to accompany binaries:

> The RAR engine was developed using the source code of the unRAR program.
> All copyrights to the original unRAR code are owned by Alexander Roshal,
> and its license restriction continues to govern that code:
>
> UnRAR source code may be used in any software to handle RAR archives
> without limitations free of charge, but cannot be used to develop RAR
> (WinRAR) compatible archiver and to re-create RAR compression algorithm,
> which is proprietary. Distribution of modified UnRAR source code in
> separate form or as a part of other software is permitted, provided that
> full text of this paragraph, starting from "UnRAR source code" words, is
> included in license, or in documentation if license is not available, and
> in source code comments of resulting package.

The rest of `unrar-rs` is Apache-2.0; that text is in
[LICENSE-APACHE](LICENSE-APACHE).

---

## Audio decoding - `symphonia` (MPL-2.0)

The preview pane's waveform links [`symphonia`](https://github.com/pdeljanov/Symphonia)
0.6.1 and its codec and format crates, unmodified from crates.io. Pure Rust, no
C, decoder only. They are covered by the
[Mozilla Public License 2.0](https://www.mozilla.org/MPL/2.0/); their source is
available at the repository above and from crates.io at the versions pinned in
[`Cargo.lock`](Cargo.lock).

---

## Tree-sitter and its grammars (MIT / Apache-2.0)

The inline syntax-highlighted code preview embeds **tree-sitter** and 35
grammar crates, all compiled into the shipped binary. Their licenses require
the copyright and permission notices to travel with redistributed copies.

- **tree-sitter**: <https://github.com/tree-sitter/tree-sitter>
  Copyright © 2018–2025 Max Brunsfeld and contributors. Licensed under MIT.
- **Grammar crates**: 32 are MIT, 2 are `MIT OR Apache-2.0`, and 1 is
  Apache-2.0; `tree-sitter-graphql` (Copyright © 2025 Joohwan Oh) ships a
  `LICENSE` file rather than a manifest `license` field, and is MIT. Each
  grammar carries its own copyright holder: the authoritative per-crate
  list is pinned in [`Cargo.lock`](Cargo.lock) and can be regenerated with
  `cargo about` or `cargo bundle-licenses`.

The grammars reach the build transitively through `gpui-component`; the set
changes when that pin moves, so re-check this section on a rev bump.

---

## Icon artwork

Ferail embeds 53 SVG glyphs in `crates/ferail-gpui/resources/icons/` and
references the `gpui-component-assets` icon bundle at runtime. Their provenance
and per-glyph mapping are catalogued in
[docs/features/ICONS.md](docs/features/ICONS.md).

### Lucide (ISC License)

Most embedded glyphs, and the upstream `gpui-component-assets` bundle, derive
from [Lucide](https://lucide.dev). Local copies are re-saved at
`stroke-width="1.75"`; the artwork is unchanged.

```
ISC License

Copyright (c) 2020, Lucide Contributors

Permission to use, copy, modify, and/or distribute this software for any
purpose with or without fee is hereby granted, provided that the above
copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
```

### Bootstrap Icons (MIT License)

One glyph (`resources/icons/nav/cloud.svg`) is from
[Bootstrap Icons](https://icons.getbootstrap.com).

```
The MIT License (MIT)

Copyright (c) 2019-2024 The Bootstrap Authors

Permission is hereby granted, free of charge, to any person obtaining a
copy of this software and associated documentation files (the "Software"),
to deal in the Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, sublicense,
and/or sell copies of the Software, and to permit persons to whom the
Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```

### Apple system icons (not redistributed)

On macOS, folder and file-type artwork is fetched at runtime from the system
via `NSWorkspace`/`IconForFile`. This Apple artwork is **never bundled or
redistributed** with Ferail: it is read from the user's own OS at display
time, so no Apple artwork ships in the binary.

---

## libmpv (optional video player - not bundled)

The optional `mpv` build feature (off by default) plays video through
**libmpv** (LGPL-2.1-or-later / GPL depending on build). Ferail does **not**
link, bundle, or redistribute libmpv: when the feature is enabled it loads a
**user-installed** libmpv at runtime via `dlopen`/`LoadLibraryW` from a path the
user supplies (or a system install such as Homebrew's). A default Ferail build
contains no mpv code at all. If you distribute a binary built `--features mpv`,
note that video playback relies on a separately-installed libmpv that Ferail
does not ship.

## 7z archive support

[sevenz-rust2](https://crates.io/crates/sevenz-rust2) is distributed under
[Apache-2.0](LICENSE-APACHE).

## TLS trust anchors

The certificate data in webpki-roots and webpki-root-certs 1.0.12 is
distributed under the [Community Data License Agreement, Permissive
2.0](https://cdla.dev/permissive-2-0/). The license follows in full.

```text
# Community Data License Agreement - Permissive - Version 2.0

This is the Community Data License Agreement - Permissive, Version
2.0 (the "agreement"). Data Provider(s) and Data Recipient(s) agree
as follows:

## 1. Provision of the Data

1.1. A Data Recipient may use, modify, and share the Data made
available by Data Provider(s) under this agreement if that Data
Recipient follows the terms of this agreement.

1.2. This agreement does not impose any restriction on a Data
Recipient's use, modification, or sharing of any portions of the
Data that are in the public domain or that may be used, modified,
or shared under any other legal exception or limitation.

## 2. Conditions for Sharing Data

2.1. A Data Recipient may share Data, with or without modifications, so
long as the Data Recipient makes available the text of this agreement
with the shared Data.

## 3. No Restrictions on Results

3.1. This agreement does not impose any restriction or obligations
with respect to the use, modification, or sharing of Results.

## 4. No Warranty; Limitation of Liability

4.1. All Data Recipients receive the Data subject to the following
terms:

THE DATA IS PROVIDED ON AN "AS IS" BASIS, WITHOUT REPRESENTATIONS,
WARRANTIES OR CONDITIONS OF ANY KIND, EITHER EXPRESS OR IMPLIED
INCLUDING, WITHOUT LIMITATION, ANY WARRANTIES OR CONDITIONS OF TITLE,
NON-INFRINGEMENT, MERCHANTABILITY OR FITNESS FOR A PARTICULAR PURPOSE.

NO DATA PROVIDER SHALL HAVE ANY LIABILITY FOR ANY DIRECT, INDIRECT,
INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING
WITHOUT LIMITATION LOST PROFITS), HOWEVER CAUSED AND ON ANY THEORY OF
LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE DATA OR RESULTS,
EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGES.

## 5. Definitions

5.1. "Data" means the material received by a Data Recipient under
this agreement.

5.2. "Data Provider" means any person who is the source of Data
provided under this agreement and in reliance on a Data Recipient's
agreement to its terms.

5.3. "Data Recipient" means any person who receives Data directly
or indirectly from a Data Provider and agrees to the terms of this
agreement.

5.4. "Results" means any outcome obtained by computational analysis
of Data, including for example machine learning models and models'
insights.
```

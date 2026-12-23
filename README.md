# PaperTrail

Rebuilds scanned manuals into native-looking PDFs that keep the
original page design: real selectable text you can search and copy,
vector section bars, boxes, rules and tables, and cleaned diagram
crops — instead of a blurry page scan. Windows and Mac.

## How it works

1. **Render.** Every page is rendered at 300 dpi with Pdfium
   (bundled with the app; nothing to install). CPU worker pools
   render and encode pages ahead of the vision step.
2. **Layout.** Each rendered page goes to a local
   [Ollama](https://ollama.com) vision model (`qwen2.5vl` by
   default, all GPU layers offloaded, model kept resident across
   pages). It returns layout JSON: text, diagram, image, rule, box,
   table, badge, QR and section-bar blocks with bounding boxes.
   Anything it cannot actually read — clipped by the page edge,
   hidden under a punch hole, faded out — is flagged *obscured*
   and left blank, never guessed.
3. **Cleanup.** Diagram and image crops are cleaned onto a
   pure-white background (line art becomes black-on-white; colour
   pictures keep their colour). QR codes are cropped untouched so
   they stay scannable.
4. **Rebuild.** A fresh PDF at the original page sizes, with native
   selectable text at the original positions, vector bars/boxes/
   rules/table grids/badges, and the crops embedded at their
   original size and place. No reflow.
5. **Verify.** The output is rendered again and compared against
   the source: ink coverage, selectable-text recall, block
   overlap, and possible miscrops. The JSON report carries
   per-page results plus stage timings and CPU/GPU utilization
   (GPU via `nvidia-smi` when available).

Rendering, cleanup and verification run on CPU pools while the
vision model works through a bounded queue, so the GPU is not
waiting on PNG encoding and memory stays bounded on long manuals.

Everything is local. Your PDFs never leave your machine; the only
network traffic is to Ollama on your own computer (and a GitHub
check for PaperTrail updates).

**Ollama with the vision model is required.** If Ollama is not
running, the model is not pulled, or the bundled Pdfium library is
missing, conversion stops with a clear error and writes nothing.
There is deliberately no text-only fallback: silently reflowing
extracted text would lose the layout, the diagrams, and every
scanned page.

## Known gaps

- Layout quality is the vision model's: a wrong bbox or a missed
  block lands in the output. Verification flags ink/text/overlap/
  miscrop mismatches in the report, but nothing auto-repairs them
  yet — check the warnings.
- Text is set in Helvetica (regular/bold/italic). The original
  font is not matched, and characters outside WinAnsi (most
  non-Latin scripts, symbols like ✉) are dropped from the text
  layer and reported as missing text.
- Gradient section bars become a flat colour; panel boxes get a
  standard corner radius; badge shapes are ellipse-or-rectangle.
- Diagram cleanup thresholds near-grayscale art to bilevel, so
  light grey washes can drop out; colour crops keep colour but
  only the background is forced to pure white.
- Original page size and blank areas are preserved as-is — no
  auto-crop, deskew, or rotation of sideways content. A page
  whose content occupies half a letter sheet stays that way.
- Links are drawn as coloured underlined text but are not
  clickable annotations yet. Form fields, bookmarks, and PDF
  metadata beyond the title are not carried over.
- Pdfium's native rendering is serialized by its thread-safe
  bindings; the parallelism win is encode/cleanup/verify
  overlapping vision, not simultaneous native renders.
- Output crops are embedded as raw RGB (flate-compressed in
  release builds), so files with many diagrams are larger than a
  JPEG-based rebuild would be.

## Download

Builds will be on the
[Releases](https://github.com/shawnrodis/PaperTrail/releases) page:

- **Windows:** `PaperTrail-Setup-vX.Y.Z.exe`. Per-user install, no
  admin rights needed; installs to `%LOCALAPPDATA%\PaperTrail`.
  The installer is unsigned, so SmartScreen may warn on first run:
  click **More info**, then **Run anyway**.
- **Mac:** `PaperTrail-vX.Y.Z.dmg`. The app is unsigned (no paid
  Apple membership), so on first launch macOS will block it. Open
  **System Settings → Privacy & Security**, click **Open Anyway**
  next to the PaperTrail message, authenticate, then click **Open**.
  Terminal alternative:
  `xattr -dr com.apple.quarantine /Applications/PaperTrail.app`.
  On older macOS, right-click the app and choose **Open** instead.

Install [Ollama](https://ollama.com) and pull the vision model:
`ollama pull qwen2.5vl`. PaperTrail can do this setup from its
Settings tab. Conversion needs Ollama running with that model.

## Building

Rust core (`rust/`, cdylib `papertrail_core`) plus a
[Flutter](https://flutter.dev/) UI over a hand-written C ABI
(`pt_version`, `pt_ollama_check`, `pt_convert`, `pt_free_string`;
JSON in/out). Windows and Mac builds run in GitHub Actions
(`.github/workflows/`). Pdfium is a runtime library, not linked:
CI downloads the pinned bblanchon/pdfium-binaries `chromium/8179`
build (SHA-256 verified, matching `pdfium-render` 0.9.8 in
`rust/Cargo.toml` — bump both together) and ships `pdfium.dll`
beside the Windows exe / `libpdfium.dylib` in the Mac app's
`Contents/Frameworks`. The Windows exe needs `papertrail_core.dll`,
`pdfium.dll`, `flutter_windows.dll`, and `data/` beside it, so use
the setup exe or extract the whole zip. For local core work, point
`PAPERTRAIL_PDFIUM_PATH` at a folder containing the Pdfium library.

## Donations

Free and open source, and staying that way. If it helped and you feel
like saying thanks: [Venmo @Shawn-Rodis](https://venmo.com/u/Shawn-Rodis)
or [Cash App $ShawnRodis](https://cash.app/$ShawnRodis). Optional, any
amount, none expected.

## License

GNU General Public License v3.0. See [LICENSE](LICENSE).
Pdfium ships under its own license, included beside the library
as `PDFium-LICENSE.txt`.

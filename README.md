# PaperTrail

<p align="center">
  <img src="assets/icon-readme.png?v=2" alt="PaperTrail app icon" width="120">
</p>

Rebuilds scanned documents — manuals, forms, letters, reports,
books, anything scanned — into native-looking PDFs that keep the
original page design: real selectable text you can search and copy,
vector section bars, boxes, rules and tables, and cleaned diagram
and photo crops — instead of a blurry page scan. Windows and Mac.

I built this for scanned manuals I wanted to actually search and
copy from, not just look at.

## What's new in v0.3.0

Staged local pipeline: layout/order and table structure first, then a vision model per region, so text, tables, bars, and diagrams rebuild as native PDF content instead of a page image. Quick mode is meant to be quick; Deep mode can take its time. Patched through 2026-12-30: safer Windows update helper, Send log, crash reports to Downloads, health line in copied logs, and convert/retry timing summaries. Older notes are on the [Releases page](https://github.com/shawnrodis/PaperTrail/releases).

Patched (2026-12-31): smaller update downloads. I keep the last verified installer (Windows) or disk image (Mac) in the update cache, and each release now carries a small bsdiff patch from the previous one plus a manifest. When the cached copy matches, the app downloads just the patch, rebuilds the full installer from it, and checks the result's SHA-256 before installing; anything that does not match falls back to the full download, and the log says which path it took and why. The Windows installer also switched from solid to per-file LZMA compression: the full installer is about 1 MB bigger, but solid compression made the patch bigger than the installer itself, while per-file compression brings a typical update patch down to about 7 MB instead of 82 MB. The first update after this one still downloads in full, since that is what seeds the cache. Same v0.3.0, rebuilt in place.

## Screenshots

![Convert](docs/screenshots/papertrail-convert-v2.png)

![Settings](docs/screenshots/papertrail-settings-v2.png)

![About](docs/screenshots/papertrail-about-v2.png)

## How it works

1. **Render** each page at 300 dpi, deskew it, rotate sideways pages upright, and crop oversized blank margins.
2. **Find the layout** with local layout/OCR/table models: text, diagrams, images, rules, boxes, tables, badges, QR codes, and section bars, in reading order. Anything clipped or unreadable is flagged obscured and left blank, never guessed.
3. **Clean the crops** onto white — line art black-on-white, grey washes kept, colour photos white-balanced. QR codes are cropped untouched so they stay scannable.
4. **Rebuild** a fresh PDF at the original page sizes: selectable text in matching typeface classes, vector bars/boxes/rules/table grids, gradients, clickable links, and diagram/photo crops back in place. No reflow. Bookmarks, form fields, annotations, embedded files, and document metadata carry over where possible.
5. **Verify** the output against the source — ink coverage, selectable-text recall, overlaps, miscrops. Safe defects are repaired automatically; anything uncertain is flagged in the report.

Presets for manuals, receipts, forms, and books tune the cleanup. After a conversion you can compare source and output side by side (or with a slider), flag flaws and re-run a page, undo to a prior version, or export a training bundle. Batch queue runs several PDFs one at a time and resumes after an interruption.

Everything is local. Your PDFs never leave your machine; the only network traffic is to Ollama on your own computer and a GitHub update check. **Ollama with the vision model is required** — if it is not running or the model is not pulled, conversion stops with a clear error and writes nothing. There is no text-only fallback, because reflowing extracted text would lose the layout this app exists to keep.

Diagnostics log is on by default (Settings → Diagnostics): Copy log / Open log / Send log, counts and file basenames only, never document text. Crashes also write a report to Downloads.

## Self-test (Quick learn / Deep learn)

Settings has a built-in self-test: it generates synthetic
scanned documents with known ground-truth text — utility
bill, thermal receipt, owner's manual page, multi-column
warranty card, form, sideways page (Quick learn, 6 documents);
Deep learn adds invoice, letter, shipping label, book page,
newsletter, certificate, upside-down page, out-of-order
pages, noisy low-contrast scan, stamp/handwriting page, and
blank + mixed-orientation pages, ribbon-and-seals card, long
narrow receipt, and a blank page (20 documents). Each is
degraded like a real scan (skew, noise, fading, rotation)
and converted through the normal pipeline. The app reports
raw measurements only — selectable-word coverage,
duplicated-word excess, ink ratio, layout error, timing —
with no pass/fail verdict. Stopping either run at any point
keeps partial results (marked partial, with not-run
categories listed). One single zip (measurements, log,
side-by-side diff images, ground-truth text, and
source/output PDFs, hard-capped at 8 MB with omissions
named) is written directly to
`Downloads/papertrail-selftest.zip`, overwritten each run,
for sending as a training bundle.

## Known limitations

- A cryptographic signature cannot survive a rebuild (its
  ByteRange covers the original file bytes, and re-signing
  needs the signer's key), so a signed signature field is
  recreated unsigned and signable, and the report counts it —
  the signature appearance is never faked. XFA forms and the
  source's tagged-PDF structure tree are not carried over;
  AcroForm fields are.
- Typeface matching is by class, not identity: the model
  reports serif/sans/mono/condensed and the closest bundled
  family is used, so a Times-like original comes back in
  Liberation Serif, not Times. Script text uses the bundled
  Noto face for that script; CJK uses the Simplified-Chinese
  regional forms (Japanese/Korean variant glyph shapes may
  differ in style). Arabic shaping covers contextual forms
  and lam-alef; Indic shaping covers pre-base vowel
  reordering, but complex conjunct ligatures that need
  OpenType GSUB substitution are drawn with the font's
  default glyphs. A character with no glyph in any bundled
  font is reported as missing text by verification, never
  silently substituted.
- The vision model can still misread a word or misplace a
  block. What it no longer gets away with silently: a page
  where a large share of printed text was never transcribed
  (image-only coverage crops), duplicated (one column copied
  over another), or stacked colliding is measured against
  the source ink, re-asked per detected column/region, and
  reported with before/after selectable-text coverage.
  Check the warnings for anything that remains.
- A near-symmetric sideways/upside-down page (a single
  centred diagram, say) can still come out flipped:
  orientation is scored from text-line anatomy, and a page
  with too few text bands gives it nothing to score. The
  geometry note in the report says when a page was rotated.

## Download

Builds are on the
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

The font pack (Liberation Serif/Mono, Noto Condensed and the
Noto script fonts including CJK, ~90 MB) is not committed to
git: `scripts/fetch-fonts.sh` downloads it from pinned upstream
commits, SHA-256 verified, into `assets/fonts/`; CI runs it
before testing/building and ships the result in a `fonts/`
folder beside the Windows exe / in the Mac app's
`Contents/Frameworks`. Liberation Sans and DejaVu Sans are
embedded in the core binary. At runtime only the faces a
document uses are loaded and subsetted into the output; a
missing font file for a needed script/typeface is a named
conversion error, not a silent glyph drop. Fonts are SIL OFL
1.1 (`assets/fonts/LICENSE-Noto.txt`,
`assets/fonts/LICENSE-Liberation.txt`).

## Donations

Free and open source, and staying that way. If it helped and you feel
like saying thanks: [Venmo @Shawn-Rodis](https://venmo.com/u/Shawn-Rodis)
or [Cash App $ShawnRodis](https://cash.app/$ShawnRodis). Optional, any
amount, none expected.

## License

GNU General Public License v3.0. See [LICENSE](LICENSE).
Pdfium ships under its own license, included beside the library
as `PDFium-LICENSE.txt`. Bundled fonts are SIL Open Font License
1.1; license texts ship in the `fonts/` folder.

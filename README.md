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

Patched (2026-12-28): Defender false-positive audit. The
Windows update fallback wrote a .bat that spawned
PowerShell, robocopy and timeout hidden — that is gone.
PaperTrailUpdateHelper.exe (renamed from pt_update_helper,
now with proper version info) is the only Windows helper;
it waits via OpenProcess instead of tasklist, and if it is
missing the manual installer GUI launches and the log says
quarantine_suspected. The app exe and installer carry real
CompanyName/ProductName/FileVersion instead of the Flutter
template. Downloads, the helper copy, its job/log and the
rollback backup live in LocalAppData\\PaperTrail\\update-cache
with real filenames, never Temp. Downloads-folder lookup,
the fullscreen probe and opening URLs go through
SHGetKnownFolderPath/user32/ShellExecuteW in the core
instead of reg.exe, a hidden PowerShell Add-Type probe,
and rundll32; Ollama detection searches PATH in-process
instead of spawning where. No autostart: the installer
removes any legacy Run value and writes none, and refuses
to run two installers at once. Startup logs the recorded
fingerprint, exe/helper presence and cache; blocked or
missing-file spawns log quarantine/blocked suspected.
Quarantine-suspected, blocked spawns and update failures
also drop a timestamped PaperTrail-diagnostic-*.log
(sanitized tail, newest 10 kept) in the real Downloads
folder for upload, with an Export to Downloads button in
Settings. Same v0.3.0, rebuilt in place.

Patched (2026-12-28): fixed a self-update loop. Reinstalling
the identical build rewrote the identical version marker, so
the landed proof could never pass and the update installed,
rolled back, and repeated. The helper now clears the marker
before installing, so a recreated marker proves the install
landed; version.txt also carries the build stamp now.
Automatic retry after a failed landing backs off per build
(1 hour, then a day); manual Check/Reinstall still retries
right away. Updater buttons lock with progress once pressed
or updating, so a double-click cannot retrigger them, and
unlock at the terminal state. Screen-enter and major button hit/outcome lines are logged (throttled, sanitized) so a tab mismatch or dead button shows in the log. Same v0.3.0, rebuilt in place.

Patched (2026-12-28): diagnostics and update-check hardening.
The log now carries arch/pid/hidden at startup, update check
start/result with catalog age and last successful check, a
10-minute heartbeat, and repeated identical lines are
throttled with a summary instead of flooding the log. Crash
logs in Downloads are pruned to the newest 10 across runs.
Update checks no longer keep an ETag for a release whose
installer is missing (a later upload could be hidden behind
a 304), drafts/prereleases are refused, only a real GitHub
rate limit is treated as one, a manual install of a patched
build re-baselines instead of reinstalling itself, and
resuming after sleep/hidden re-checks if the last check is
stale. Same v0.3.0, rebuilt in place; the in-app update
check offers it as a patched build.

Patched (2026-12-28): facsimile fixes from the deep
self-test. A long narrow receipt is no longer flipped
upside down — its foot barcode counted as footer ink and
fooled the orientation check. An invoice table's borders
no longer read as text columns, so recovery stops
re-asking the page as column strips and duplicating the
header and amounts (a spacing-collapsed duplicate header
is also recognised now). A photo caption whose words occur
in the article above it is kept instead of dropping as a
duplicate. Faded low-contrast lines snap at full size,
a bold capital at a label's start is not read as a printed
bullet, barcode digits under a barcode are regrouped as
printed, a "2 Ib" unit reads as "2 lb", and the recovery
prompt no longer carries an example word that leaked into
barcode strips. Same v0.3.0, rebuilt in place.

Patched (2026-12-27): the staged layout models now stay
loaded for the whole session on Mac too — the bundled helper
used to restart and reload every model for each page; it now
starts once and is reused across pages and documents, and
unloads when the app closes. Windows already kept them
loaded; closing now unloads them explicitly there too.
Same output, less waiting between pages. Same v0.3.0,
rebuilt in place.

Patched (2026-12-27): facsimile fixes from the quick
self-test. Warranty columns stay in their columns at full
size with native section bars (the bars were being dropped
as duplicates of the text under them, then all three
paragraphs were squeezed into the first column). Form
labels snap to the printed lines at body size instead of
staying tiny, and the "Date:" label no longer drops as a
duplicate of "updates". Barcode digits claim their first
digit group, so the digit is not carried twice, and stray
one-word recovery fragments are dropped. Same v0.3.0,
rebuilt in place.

Patched (2026-12-27): diagnostics carry through the staged
front-end — per-page region/OCR-line/table counts and stage
timings in the log, model download and engine load timing,
the Mac staged helper writes the same crash log to Downloads
on a panic, and staged error/log lines carry file basenames
only, never local paths. Same v0.3.0, rebuilt in place; the
in-app update check offers it as a patched build.

Staged layout front-end. Each page now goes through layout
detection, OCR and table-structure models first (Docling Heron
layout, PP-OCR, TableFormer, run locally with ONNX Runtime):
regions, reading order, columns, checkboxes and table cells are
detected once, and text is transcribed once inside those regions
instead of asking the vision model to lay out the whole page.
The local vision model is demoted to per-region recovery where
coverage checks say a region needs it, and stays as the
whole-page fallback if the staged stage cannot produce a usable
layout. First conversion downloads the model weights once
(about 243 MB, SHA-256 verified, cached outside the app;
progress shows in the conversion detail). On Apple Silicon the
staged stage runs in a bundled native helper; on an Intel Mac it
falls back to whole-page vision. See THIRD_PARTY_NOTICES.md for
model licenses.

## What's new in v0.2.0

Patched (2026-12-26): third facsimile repair round from
the quick self-test — auto-crop now only trims a small page
centred on a big sheet (it was cropping pages with white
space below the content and narrowing receipts, changing
the page size), and crop white-masks snap to the actual
printed ink so an offset text box no longer leaves a ghost
copy of its line beside the native text. Same v0.2.0,
rebuilt in place; the in-app update check offers it as a
patched build.

Patched (2026-12-26): second facsimile repair round from
the quick self-test — crop white-masks now cover only the
ink a native block actually claims (they were erasing
neighbouring lines, footers and box borders), tables snap
to their printed grid and cell type is sized from row
height, short bordered boxes (amount-due, office-use) are
detected, black title bars snap to their band, columns are
assigned left-to-right and clamped at their gutters,
overlapping/fragment duplicate text is resolved, form body
sizes normalize to the dominant line height, captions and
barcode digits inside a crop are claimed by their native
text instead of doubling, a receipt subtotal digit is
corrected only when the item amounts prove it, and Quick
recovery no longer burns its budget on unactionable
re-asks. Same v0.2.0, rebuilt in place; the in-app update
check offers it as a patched build.

Patched (2026-12-26): facsimile repair from the quick
self-test — text is no longer squeezed/stretched to fill
its box (oversized type shrinks instead, line pitch is a
hard cap), genuine data tables keep their grid instead of
flattening into scrambled panels, invented filled slabs
behind titles/boxes are checked against the source ink
and dropped, duplicate recovery fragments, column tails
and repeated slogans are deduped, and Quick mode caps the
whole-page vision ask so one page cannot run for minutes.
Same v0.2.0, rebuilt in place; the in-app update check
offers it as a patched build.

Patched (2026-12-24): crash-on-first-launch rollback — the
backup of the old build is now kept until the new build
proves its first launch; if it crashes before that, the next
launch restores the old build automatically and that exact
build is not auto-installed again (Reinstall / patch forces
it). Same v0.2.0, rebuilt in place; the in-app update check
offers it as a patched build.

Patched (2026-12-24): update timing simplified — an update
installs and restarts as soon as it is found, deferring only
while converting or over a fullscreen app. Same v0.2.0, rebuilt in
place; the in-app update check offers it as a patched build.

Patched (2026-12-24): smaller downloads — the Windows
installer now uses solid LZMA compression and the Mac DMG
uses ULMO (LZFSE) instead of zlib. Same v0.2.0, rebuilt in
place; the in-app update check offers it as a patched build.

Patched (2026-12-24): auto-update audit fixes — no Dismiss button
blocks an update anymore (only the changelog note is
dismissible), checks run every ~10 minutes while open, Check /
Update now / Reinstall install right away (busy work still
defers), the staged installer is re-verified before installing,
and the Windows install backs up the old copy, proves the new
build landed, and rolls back if it did not. Same v0.2.0, rebuilt
in place; the in-app update check offers it as a patched build.

Patched (2026-12-24): removed the staged-rollout delay — updates
now download as soon as they are found, with no hour wait. Same
v0.2.0, rebuilt in place; the in-app update check offers it as a
patched build.

- Updates now install themselves: PaperTrail checks on opening
  and periodically while open, then downloads, verifies
  (SHA-256), installs, and relaunches with no button press. The
  download runs silently in the background at a reduced rate,
  even over a fullscreen game — no prompts, no focus steal;
  only the restart waits for a safe moment: not while
  converting and not over a fullscreen app. The verified installer is
  staged and swapped in at that moment. **Check for updates** /
  **Update now** / **Reinstall / patch** in Settings bypass the
  wait (busy work still defers), and a short changelog note
  shows after an update lands.
- The update download streams to disk instead of loading the
  whole installer into memory, progress repaints once per
  percent, and the conversion log appends in batches with a cap.

## Screenshots

![Convert](docs/screenshots/papertrail-convert-v2.png)

![Settings](docs/screenshots/papertrail-settings-v2.png)

![About](docs/screenshots/papertrail-about-v2.png)

## How it works

1. **Render.** Every page is rendered at 300 dpi with Pdfium
   (bundled with the app; nothing to install). Each CPU worker
   renders through its own Pdfium library copy, so native renders
   run truly in parallel. Pages are then deskewed, sideways pages
   rotated upright, and oversized blank margins auto-cropped.
2. **Layout.** Each rendered page goes to a local
   [Ollama](https://ollama.com) vision model (`qwen2.5vl` by
   default, all GPU layers offloaded, model kept resident across
   pages). It returns layout JSON: text, diagram, image, rule, box,
   table, badge, QR and section-bar blocks with bounding boxes,
   plus per-block typeface classification, gradient stops,
   rotation, and tracking where present.
   Anything it cannot actually read — clipped by the page edge,
   hidden under a punch hole, faded out — is flagged *obscured*
   and left blank, never guessed.
3. **Cleanup.** Diagram and image crops are cleaned onto a
   pure-white background: line art becomes black-on-white, grey
   washes are preserved (level-stretched, not thresholded away),
   and colour pictures are white-balanced from the paper colour.
   A crop that cuts through artwork is expanded until its edge is
   clean. QR codes are cropped untouched (with a white quiet-zone
   pad when needed) so they stay scannable.
4. **Rebuild.** A fresh PDF at the corrected page sizes, with
   native selectable text at the original positions in embedded,
   subsetted Unicode fonts. The vision model classifies each
   block's typeface (serif / sans / mono / condensed) and text is
   set in the matching family (Liberation Serif/Sans/Mono, Noto
   Sans Condensed, each with bold/italic), with per-script Noto
   fallback for CJK (Sans and Serif faces), the Indic scripts,
   Thai/Lao/Khmer/Myanmar, Arabic, Hebrew, Ethiopic, Tibetan,
   Mongolian and more, plus DejaVu/Noto Symbols/Noto Emoji for
   symbols and emoji. Arabic is shaped (contextual letter forms,
   lam-alef ligatures, right-to-left visual order), Indic
   pre-base vowel signs are reordered, and rotated text, letter
   tracking, underline and strikethrough are honoured. Vector
   bars/boxes/rules/table grids/badges are redrawn — gradients
   (multi-stop, axial or radial) as real PDF shading clipped to
   the shape, reported corner radii and badge shapes honoured —
   with clickable link annotations (vision-reported targets
   plus URLs/e-mails detected in text), and crops embedded
   compressed (packed 1-bit for bilevel/QR, lossless Flate for
   small greyscale/colour crops, JPEG for large photos) at
   their original size and place. No reflow. The source
   document's metadata (Info + XMP), bookmarks (with destination
   coordinates), AcroForm fields with values and appearance
   streams — signature fields recreated as real signable /Sig
   fields — link and other annotations, embedded files, page
   labels, and viewer preferences are carried over.
5. **Verify.** The output is rendered again and compared against
   the source: ink coverage, selectable-text recall, block
   overlap, and possible miscrops. Deterministic layout defects
   are auto-repaired before rebuild (duplicate blocks dropped,
   text moved off QR codes it grazes, absurd font sizes clamped,
   miscrops expanded); anything that cannot be repaired safely is
   flagged, never guessed. The JSON report carries per-page
   results plus stage timings and CPU/GPU utilization (GPU via
   NVML loaded directly from the driver library, falling back to
   `nvidia-smi`, AMD sysfs, or macOS IOAccelerator), and the
   Convert tab shows that utilization after each conversion.

Rendering, cleanup and verification run on CPU pools while the
vision model works through a bounded queue, so the GPU is not
waiting on PNG encoding and memory stays bounded on long manuals.

**Presets** (Manual / Receipt / Form / Book, next to Pick PDF)
tune the vision prompt and cleanup: receipts keep every amount
and threshold crisper, forms preserve blank field boxes, books
keep their margins and halftones, manuals auto-crop.

**Review and training.** After a conversion the Convert tab shows
source and output side by side (or a before/after slider), a
per-block confidence heatmap overlay, and the per-page
verification report. Click the output to flag a flaw with a
category and note; **Re-run page with flags** feeds those flags
back into the vision prompt and splices the rebuilt page in,
keeping the prior output in `<output>.versions/` so **Undo page**
can restore it (whole-output versions are also kept before any
overwrite). **Export training bundle** writes one zip with
`source.pdf`, `output.pdf`, `flags.json`, `report.json`, and
`log.txt` — fixed entry names, source/output paths and file
names redacted from the report and log. **Benchmark…** runs a
local manifest of pairs (`{"pairs":[{"name","source","output"?}]}`,
paths relative to the manifest; a pair without `output` is
converted first) and reports mean ink ratio / grid MAE / text
size per pair, writing `<manifest>.benchmark.json`.

**Crash resilience.** If Ollama or the GPU faults mid-page
(HTTP 500, CUDA error, dropped connection), PaperTrail unloads
the model — clearing its KV cache and VRAM — and retries the
page with a smaller image and context, stepping down several
times before giving up. Every completed page is checkpointed
beside the output (`<output>.papertrail-checkpoint/`), so even a
failed run resumes where it stopped on the next attempt instead
of redoing finished pages; the checkpoint is removed after a
verified conversion. Progress ETA is based on measured per-page
vision time, not guessed.

**Diagnostics.** A small rotating log (on by default, Settings
> Diagnostics, Copy log / Open log / Send log) records startup and
environment, update lifecycle, Ollama checks, per-page pipeline
timings and layout/coverage measurements, recovery decisions,
lifecycle/display changes, and errors — counts and metrics
only, file basenames only, paths redacted, never document text.
Crashes (UI errors and core panics) additionally write a
timestamped `PaperTrail-crash-<timestamp>.log` to your real
Downloads folder (never overwriting), with version/core build
stamp, error, backtrace/stack, pipeline state, and the recent
log tail. Send log opens a prefilled GitHub issue in your
browser with the recent log (redacted, truncated to fit) for
you to review, edit, and submit — nothing is sent until you
submit it. The self-test zip includes the diagnostics log tail
alongside its own log.

**Batch queue.** Drop several PDFs (or Add to batch) and run
them sequentially — one conversion at a time, since the GPU
vision queue is the bottleneck. Queue state is persisted after
each document, so an overnight run that is interrupted resumes
where it stopped with Run / resume.

Everything is local. Your PDFs never leave your machine; the only
network traffic is to Ollama on your own computer (and a GitHub
check for PaperTrail updates, on opening and periodically while
open — updates then install automatically at a safe moment, see
What's new above).

**Ollama with the vision model is required.** If Ollama is not
running, the model is not pulled, or the bundled Pdfium library is
missing, conversion stops with a clear error and writes nothing.
There is deliberately no text-only fallback: silently reflowing
extracted text would lose the layout, the diagrams, and every
scanned page.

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

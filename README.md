# PaperTrail

Rebuilds scanned manuals into native-looking PDFs: real selectable
text you can search and copy, instead of a blurry page scan. Windows
and Mac.

## How it works

1. Reads the text layer already embedded in the PDF, page by page.
2. If [Ollama](https://ollama.com) is running on your computer, a
   local model cleans up the extracted text — rejoins broken lines,
   keeps headings and numbered steps intact, changes no wording.
   Without Ollama, the raw extracted text is used as-is.
3. Writes a fresh PDF with native, selectable text at the original
   page sizes, then re-opens it to verify the text layer landed.

Everything is local. Your PDFs never leave your machine; the only
network traffic is to Ollama on your own computer (and, once the
app ships, a GitHub check for PaperTrail updates).

## Known gaps (v0.1.0 core)

- Image-only pages (scans with no text layer) are flagged in the
  conversion report and get a placeholder line — there is no PDF
  renderer/OCR bundled yet, so they cannot be read by a vision
  model from inside the app.
- Diagrams and images are not carried into the rebuilt PDF yet;
  this version is text-only. The Python prototype in `src/` (see
  `examples/winsome_build.py`) shows the cleaned line-art crop
  approach planned for that.
- Layout is reflowed plain text, not a facsimile of the original
  page design.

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

For the AI cleanup step, install [Ollama](https://ollama.com) and
pull the model: `ollama pull qwen2.5vl`. PaperTrail works without
it, just with uncleaned text.

## Building

Rust core (`rust/`, cdylib `papertrail_core`) plus a
[Flutter](https://flutter.dev/) UI over a hand-written C ABI
(`pt_version`, `pt_ollama_check`, `pt_convert`, `pt_free_string`;
JSON in/out). Windows and Mac builds run in GitHub Actions
(`.github/workflows/`); the Windows exe needs
`papertrail_core.dll`, `flutter_windows.dll`, and `data/` beside
it, so use the setup exe or extract the whole zip.

## Donations

Free and open source, and staying that way. If it helped and you feel
like saying thanks: [Venmo @Shawn-Rodis](https://venmo.com/u/Shawn-Rodis)
or [Cash App $ShawnRodis](https://cash.app/$ShawnRodis). Optional, any
amount, none expected.

## License

GNU General Public License v3.0. See [LICENSE](LICENSE).

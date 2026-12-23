# PaperTrail

Rebuilds scanned manuals into native-looking PDFs: real selectable text,
clean vector rules/boxes, and cleaned line-art crops for diagrams — instead
of a blurry page scan with a hidden OCR layer.

## Pipeline
1. **Render** source pages at 300 dpi (`pdftoppm`).
2. **Cleanup** (`src/papertrail/cleanup.py`): grayscale, deskew, threshold,
   despeckle; extract diagram/part crops as clean black-on-white line art.
3. **Text** (`src/papertrail/ocr.py`) fallback ladder: embedded text layer →
   local Ollama vision model (on your PC, localhost only) → Tesseract →
   manual transcription spec. Source is recorded per page.
4. **Rebuild** with ReportLab: native fonts, vector boxes/rules, embedded
   cleaned crops. See `examples/winsome_build.py` (the prototype spec).
5. **Verify** (`src/papertrail/verify.py`): render output, flag ink-at-edge
   (miscrops), near-empty pages, missing text layer; then eyeball every page
   against the source — overlaps and stray crop fragments are visual calls.

## Prototype
Winsome Wood Night Stand manual (Item 94922 R3), 3 pages, landscape.
Output: `Winsome_Wood_Nightstand_Manual-PaperTrail-prototype.pdf`.
Diagrams are cleaned crops (not redrawn vectors); all text is native.

## Status
Local prototype only. Not published. Icon mockups in `assets/icon-mockups/`
await selection. Planned app shell follows the usual fleet rules
(screenshot capture, Reinstall/patch, update check on open, diagnostics
default-on) once a UI exists.

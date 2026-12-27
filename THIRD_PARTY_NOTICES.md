# Third-party notices

PaperTrail's staged layout stage downloads model weights on first
use (about 243 MB, SHA-256 verified, cached outside the app) and
bundles ONNX Runtime beside the app.

- Layout detection: Docling Heron layout model
  (docling-project/docling-layout-heron), Apache-2.0.
  ONNX export via docling-project/docling.rs, MIT; the decode
  logic here is adapted from that project.
- Table structure: TableFormer (Docling), weights
  CDLA-Permissive-2.0.
- OCR detection/recognition: PP-OCR (PaddleOCR), Apache-2.0.
- Inference runtime: ONNX Runtime 1.24.2, MIT
  (microsoft/onnxruntime).
- PDF rendering: PDFium, BSD-style license (see
  PDFium-LICENSE.txt in the app bundle).
- Fonts: Noto (SIL Open Font License) and Liberation
  (SIL Open Font License); license files ship with the fonts.

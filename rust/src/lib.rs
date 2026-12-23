//! PaperTrail — Rust core (Rust logic, Flutter UI over a plain C ABI,
//! same pattern as File Namer AI: no codegen, just a cdylib the Dart
//! `ffi` package calls).
//!
//! Pipeline (v0.1.0):
//!   1. Extract the embedded text layer per page with lopdf.
//!   2. Pages whose embedded text is sparse are flagged. There is no
//!      PDF renderer bundled yet (a renderer crate is heavy and the
//!      prototype used `pdftoppm`), so image-only pages cannot be
//!      sent to a vision model from here — they are reported, not
//!      silently dropped, and get a placeholder line in the output.
//!   3. When a local Ollama is reachable and the model is present,
//!      each page's extracted text is sent to `/api/chat` with a
//!      clean/structure prompt (fix line breaks, keep every word,
//!      invent nothing). Any failure, empty reply, or reply that
//!      loses most of the text falls back to the raw extraction.
//!   4. Rebuild a native PDF with printpdf: real selectable text in
//!      a builtin font, original page sizes where readable.
//!      Diagrams/images are NOT carried over yet.
//!   5. Verify by re-opening the output with lopdf: page count,
//!      selectable-text chars, empty pages. Everything is returned
//!      as one JSON report.
//!
//! C ABI (all returned strings are heap-allocated; free each with
//! `pt_free_string`):
//!   char* pt_version()
//!   void  pt_free_string(char*)
//!   char* pt_ollama_check(const char* url, const char* model)  -> JSON
//!   char* pt_convert(const char* input, const char* output,
//!                    const char* url, const char* model)       -> JSON
//! NULL/empty url or model means the defaults below. Nothing here
//! panics across the FFI boundary; failures come back as JSON with
//! `"ok": false` and an `"error"` message.

use serde::Serialize;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::BufWriter;
use std::os::raw::c_char;
use std::path::Path;
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";
const DEFAULT_MODEL: &str = "qwen2.5vl";
/// Below this many non-whitespace chars a page counts as sparse
/// (image-only scan, or a broken/absent text layer).
const SPARSE_MIN_CHARS: usize = 20;
/// Cap what we send Ollama per page; longer pages keep raw text.
const MAX_OLLAMA_CHARS: usize = 12_000;
const RENDERER_NOTE: &str = "no PDF renderer bundled: sparse/image-only pages \
    cannot be OCR'd or sent to a vision model yet; they are flagged in the \
    report and get a placeholder line in the output";

// ---------------------------------------------------------------- helpers

fn cstr_to_string(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn to_c_string(s: String) -> *mut c_char {
    // JSON/version strings never contain NUL; strip defensively anyway.
    let clean: String = s.chars().filter(|c| *c != '\0').collect();
    CString::new(clean)
        .unwrap_or_else(|_| CString::new("{\"ok\":false,\"error\":\"encoding\"}").unwrap())
        .into_raw()
}

fn json_string<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v)
        .unwrap_or_else(|e| format!("{{\"ok\":false,\"error\":\"json: {e}\"}}"))
}

fn norm_url(url: Option<String>) -> String {
    url.unwrap_or_else(|| DEFAULT_OLLAMA_URL.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn norm_model(model: Option<String>) -> String {
    model.unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

// ----------------------------------------------------------------- Ollama

#[derive(Serialize)]
struct OllamaCheck {
    ok: bool,
    reachable: bool,
    url: String,
    model: String,
    model_present: bool,
    models: Vec<String>,
    error: Option<String>,
}

/// Probe `{url}/api/tags`. Never errors out: unreachable is a result.
fn ollama_check(url: &str, model: &str) -> OllamaCheck {
    let mut out = OllamaCheck {
        ok: false,
        reachable: false,
        url: url.to_string(),
        model: model.to_string(),
        model_present: false,
        models: Vec::new(),
        error: None,
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(format!("http client: {e}"));
            return out;
        }
    };
    match client.get(format!("{url}/api/tags")).send() {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>() {
            Ok(v) => {
                out.reachable = true;
                if let Some(arr) = v.get("models").and_then(|m| m.as_array()) {
                    out.models = arr
                        .iter()
                        .filter_map(|m| m.get("name").and_then(|n| n.as_str()))
                        .map(|s| s.to_string())
                        .collect();
                }
                // "qwen2.5vl" should match an installed "qwen2.5vl:latest".
                out.model_present = out.models.iter().any(|m| {
                    m == model
                        || m.split(':').next() == Some(model)
                        || model.split(':').next() == Some(m.as_str())
                });
                out.ok = out.model_present;
                if !out.model_present {
                    out.error = Some(format!(
                        "Ollama is reachable but model '{model}' is not installed \
                         (try: ollama pull {model})"
                    ));
                }
            }
            Err(e) => out.error = Some(format!("bad /api/tags reply: {e}")),
        },
        Ok(resp) => out.error = Some(format!("Ollama replied HTTP {}", resp.status())),
        Err(e) => out.error = Some(format!("Ollama unreachable at {url}: {e}")),
    }
    out
}

/// Ask Ollama to clean/structure one page of extracted text.
/// Returns None on any failure; the caller keeps the raw text.
fn ollama_clean_page(url: &str, model: &str, page: u32, text: &str) -> Option<String> {
    let prompt = format!(
        "You are cleaning text extracted from page {page} of a scanned manual. \
         Rejoin lines that were broken mid-sentence, keep headings on their own \
         lines, keep lists and numbered steps as separate lines, and preserve \
         every word, number, part label, and warning exactly. Do not add, \
         summarise, translate, or explain anything. Output only the cleaned \
         plain text, no markdown fences.\n\n---\n{text}"
    );
    let body = serde_json::json!({
        "model": model,
        "stream": false,
        "messages": [{ "role": "user", "content": prompt }],
    });
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .ok()?;
    let resp = client
        .post(format!("{url}/api/chat"))
        .json(&body)
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: serde_json::Value = resp.json().ok()?;
    let content = v
        .get("message")?
        .get("content")?
        .as_str()?
        .trim()
        .to_string();
    if content.is_empty() {
        return None;
    }
    // Guard against a model that summarised instead of cleaning:
    // a faithful cleanup keeps most of the characters.
    let raw_non_ws = text.chars().filter(|c| !c.is_whitespace()).count();
    let new_non_ws = content.chars().filter(|c| !c.is_whitespace()).count();
    if raw_non_ws > 0 && (new_non_ws as f64) < 0.5 * (raw_non_ws as f64) {
        return None;
    }
    Some(content)
}

// ------------------------------------------------------------- PDF reading

struct SourcePage {
    number: u32,
    text: String,
    width_pt: f32,
    height_pt: f32,
}

fn obj_f32(o: &lopdf::Object) -> Option<f32> {
    match o {
        lopdf::Object::Integer(i) => Some(*i as f32),
        lopdf::Object::Real(r) => Some(*r),
        _ => None,
    }
}

/// MediaBox (points), walking up the Parent chain; Letter fallback.
fn page_size_pt(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> (f32, f32) {
    let mut id = Some(page_id);
    for _ in 0..10 {
        let Some(cur) = id else { break };
        let Ok(obj) = doc.get_object(cur) else { break };
        let Ok(dict) = obj.as_dict() else { break };
        if let Ok(mb) = dict.get(b"MediaBox") {
            let arr = match mb {
                lopdf::Object::Array(a) => Some(a.clone()),
                lopdf::Object::Reference(r) => doc
                    .get_object(*r)
                    .ok()
                    .and_then(|o| o.as_array().ok().cloned()),
                _ => None,
            };
            if let Some(a) = arr {
                if a.len() == 4 {
                    let v: Vec<Option<f32>> = a.iter().map(obj_f32).collect();
                    if let [Some(x0), Some(y0), Some(x1), Some(y1)] = v[..] {
                        let (w, h) = ((x1 - x0).abs(), (y1 - y0).abs());
                        if w > 50.0 && h > 50.0 {
                            return (w, h);
                        }
                    }
                }
            }
        }
        id = match dict.get(b"Parent") {
            Ok(lopdf::Object::Reference(r)) => Some(*r),
            _ => None,
        };
    }
    (612.0, 792.0) // US Letter
}

fn extract_pages(path: &Path) -> Result<Vec<SourcePage>, String> {
    let doc = lopdf::Document::load(path)
        .map_err(|e| format!("could not open PDF '{}': {e}", path.display()))?;
    let pages = doc.get_pages(); // BTreeMap<page_number, ObjectId>
    if pages.is_empty() {
        return Err(format!("'{}' has no pages", path.display()));
    }
    let mut out = Vec::with_capacity(pages.len());
    for (number, page_id) in pages {
        // lopdf's extract_text can panic on malformed content streams;
        // one bad page must not take the whole conversion down.
        let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            doc.extract_text(&[number]).unwrap_or_default()
        }))
        .unwrap_or_default();
        let (width_pt, height_pt) = page_size_pt(&doc, page_id);
        out.push(SourcePage { number, text, width_pt, height_pt });
    }
    Ok(out)
}

// ------------------------------------------------------------ PDF writing

/// Builtin Helvetica is WinAnsi-encoded; map common punctuation and
/// drop anything it cannot represent instead of emitting mojibake.
fn sanitize(line: &str) -> String {
    let mut s = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\t' => s.push_str("    "),
            '\u{2018}' | '\u{2019}' => s.push('\''),
            '\u{201C}' | '\u{201D}' => s.push('"'),
            '\u{2013}' | '\u{2014}' => s.push('-'),
            '\u{2022}' => s.push('-'),
            '\u{00A0}' => s.push(' '),
            c if (c as u32) < 0x20 => {}
            c if (c as u32) <= 0xFF => s.push(c),
            _ => {}
        }
    }
    s.trim_end().to_string()
}

/// Word-wrap one logical line to `max_chars` (long words hard-split).
fn wrap_line(line: &str, max_chars: usize) -> Vec<String> {
    if line.trim().is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in line.split_whitespace() {
        let mut word = word.to_string();
        while word.chars().count() > max_chars {
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            let head: String = word.chars().take(max_chars).collect();
            word = word.chars().skip(max_chars).collect();
            lines.push(head);
        }
        if cur.is_empty() {
            cur = word;
        } else if cur.chars().count() + 1 + word.chars().count() <= max_chars {
            cur.push(' ');
            cur.push_str(&word);
        } else {
            lines.push(std::mem::take(&mut cur));
            cur = word;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn is_heading(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 3
        && t.chars().count() <= 80
        && t.chars().any(|c| c.is_alphabetic())
        && !t.chars().any(|c| c.is_lowercase())
}

/// Lay out cleaned pages as selectable text. Returns output page count
/// (a source page may spill onto continuation pages of the same size).
fn rebuild_pdf(pages: &[SourcePage], texts: &[String], output: &Path, title: &str) -> Result<usize, String> {
    use printpdf::{BuiltinFont, Mm, PdfDocument};

    const MARGIN_PT: f32 = 54.0; // 0.75 inch
    const FONT_PT: f32 = 10.0;
    const LEADING_PT: f32 = 13.5;
    let pt_to_mm = |pt: f32| Mm(pt * 25.4 / 72.0);

    let first = &pages[0];
    let (doc, mut page_idx, mut layer_idx) = PdfDocument::new(
        title,
        pt_to_mm(first.width_pt),
        pt_to_mm(first.height_pt),
        "Layer 1",
    );
    let font = doc
        .add_builtin_font(BuiltinFont::Helvetica)
        .map_err(|e| format!("font: {e}"))?;
    let font_bold = doc
        .add_builtin_font(BuiltinFont::HelveticaBold)
        .map_err(|e| format!("font: {e}"))?;

    let mut out_pages = 0usize;
    for (i, page) in pages.iter().enumerate() {
        // ~0.5 * font size average glyph width for Helvetica.
        let max_chars = (((page.width_pt - 2.0 * MARGIN_PT) / (FONT_PT * 0.5)) as usize).max(20);
        let lines_per_page =
            (((page.height_pt - 2.0 * MARGIN_PT) / LEADING_PT) as usize).max(5);

        let mut rendered: Vec<(String, bool)> = Vec::new(); // (line, heading)
        for raw in texts[i].lines() {
            let clean = sanitize(raw);
            let heading = is_heading(&clean);
            for wrapped in wrap_line(&clean, max_chars) {
                rendered.push((wrapped, heading));
            }
        }
        if rendered.iter().all(|(l, _)| l.trim().is_empty()) {
            rendered = vec![(
                format!("[PaperTrail: no extractable text on source page {}]", page.number),
                false,
            )];
        }

        for chunk in rendered.chunks(lines_per_page) {
            if out_pages > 0 {
                let (p, l) = doc.add_page(pt_to_mm(page.width_pt), pt_to_mm(page.height_pt), "Layer 1");
                page_idx = p;
                layer_idx = l;
            }
            let layer = doc.get_page(page_idx).get_layer(layer_idx);
            let mut y_pt = page.height_pt - MARGIN_PT;
            for (line, heading) in chunk {
                if !line.is_empty() {
                    let (f, size) = if *heading { (&font_bold, 11.0) } else { (&font, FONT_PT) };
                    layer.use_text(line.clone(), size, pt_to_mm(MARGIN_PT), pt_to_mm(y_pt), f);
                }
                y_pt -= LEADING_PT;
            }
            out_pages += 1;
        }
    }

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create output folder: {e}"))?;
        }
    }
    let file = File::create(output)
        .map_err(|e| format!("could not create '{}': {e}", output.display()))?;
    doc.save(&mut BufWriter::new(file))
        .map_err(|e| format!("could not save PDF: {e}"))?;
    Ok(out_pages)
}

// ---------------------------------------------------------------- convert

#[derive(Serialize)]
struct PageReport {
    page: u32,
    input_chars: usize,
    sparse: bool,
    empty: bool,
    /// "embedded-text" | "ollama-cleaned" | "none"
    source: String,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct ConvertReport {
    ok: bool,
    version: String,
    input: String,
    output: String,
    input_pages: usize,
    output_pages: usize,
    input_text_chars: usize,
    /// Selectable chars found by re-opening the output (verification).
    output_text_chars: usize,
    empty_pages: Vec<u32>,
    sparse_pages: Vec<u32>,
    ollama_reachable: bool,
    ollama_model: String,
    ollama_model_present: bool,
    ollama_pages_cleaned: usize,
    /// Output page count (the UI reads `pages` as a number).
    pages: usize,
    page_reports: Vec<PageReport>,
    /// Human-readable lines for the UI log pane.
    log: Vec<String>,
    warnings: Vec<String>,
    renderer_note: String,
    error: Option<String>,
}

fn convert(input: &str, output: &str, url: &str, model: &str) -> ConvertReport {
    let mut report = convert_inner(input, output, url, model);
    report.pages = report.output_pages;
    let mut log = vec![format!(
        "{} page(s) in, {} page(s) out, {} selectable chars verified",
        report.input_pages, report.output_pages, report.output_text_chars
    )];
    if report.ollama_pages_cleaned > 0 {
        log.push(format!(
            "Ollama ({}) cleaned {} page(s)",
            report.ollama_model, report.ollama_pages_cleaned
        ));
    }
    for pr in &report.page_reports {
        for w in &pr.warnings {
            log.push(format!("page {}: {w}", pr.page));
        }
    }
    log.extend(report.warnings.iter().cloned());
    if let Some(e) = &report.error {
        log.push(format!("error: {e}"));
    }
    report.log = log;
    report
}

fn convert_inner(input: &str, output: &str, url: &str, model: &str) -> ConvertReport {
    let mut report = ConvertReport {
        ok: false,
        version: VERSION.to_string(),
        input: input.to_string(),
        output: output.to_string(),
        input_pages: 0,
        output_pages: 0,
        input_text_chars: 0,
        output_text_chars: 0,
        empty_pages: Vec::new(),
        sparse_pages: Vec::new(),
        ollama_reachable: false,
        ollama_model: model.to_string(),
        ollama_model_present: false,
        ollama_pages_cleaned: 0,
        pages: 0,
        page_reports: Vec::new(),
        log: Vec::new(),
        warnings: Vec::new(),
        renderer_note: RENDERER_NOTE.to_string(),
        error: None,
    };

    let in_path = Path::new(input);
    if !in_path.is_file() {
        report.error = Some(format!("input file not found: {input}"));
        return report;
    }
    if Path::new(output) == in_path {
        report.error = Some("output path must differ from input path".to_string());
        return report;
    }

    let pages = match extract_pages(in_path) {
        Ok(p) => p,
        Err(e) => {
            report.error = Some(e);
            return report;
        }
    };
    report.input_pages = pages.len();

    let check = ollama_check(url, model);
    report.ollama_reachable = check.reachable;
    report.ollama_model_present = check.model_present;
    let use_ollama = check.reachable && check.model_present;
    if !use_ollama {
        report.warnings.push(format!(
            "Ollama cleanup skipped ({}); raw embedded text used",
            check.error.as_deref().unwrap_or("not available")
        ));
    }

    let mut texts: Vec<String> = Vec::with_capacity(pages.len());
    for page in &pages {
        let input_chars = page.text.chars().count();
        let non_ws = page.text.chars().filter(|c| !c.is_whitespace()).count();
        let empty = non_ws == 0;
        let sparse = non_ws < SPARSE_MIN_CHARS;
        report.input_text_chars += input_chars;
        if empty {
            report.empty_pages.push(page.number);
        }
        if sparse {
            report.sparse_pages.push(page.number);
        }

        let mut page_warnings = Vec::new();
        let (text, source) = if empty {
            page_warnings.push(
                "no embedded text (image-only page?); placeholder written, OCR/vision not run"
                    .to_string(),
            );
            (String::new(), "none".to_string())
        } else if sparse {
            page_warnings.push(format!(
                "sparse embedded text ({non_ws} non-whitespace chars); kept as-is, \
                 no renderer for vision OCR yet"
            ));
            (page.text.clone(), "embedded-text".to_string())
        } else if use_ollama && input_chars <= MAX_OLLAMA_CHARS {
            match ollama_clean_page(url, model, page.number, &page.text) {
                Some(cleaned) => {
                    report.ollama_pages_cleaned += 1;
                    (cleaned, "ollama-cleaned".to_string())
                }
                None => {
                    page_warnings.push(
                        "Ollama cleanup failed or dropped too much text; raw text kept"
                            .to_string(),
                    );
                    (page.text.clone(), "embedded-text".to_string())
                }
            }
        } else {
            if use_ollama {
                page_warnings.push(format!(
                    "page text over {MAX_OLLAMA_CHARS} chars; Ollama cleanup skipped"
                ));
            }
            (page.text.clone(), "embedded-text".to_string())
        };

        report.page_reports.push(PageReport {
            page: page.number,
            input_chars,
            sparse,
            empty,
            source,
            warnings: page_warnings,
        });
        texts.push(text);
    }

    let title = in_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "PaperTrail".to_string());
    match rebuild_pdf(&pages, &texts, Path::new(output), &title) {
        Ok(n) => report.output_pages = n,
        Err(e) => {
            report.error = Some(e);
            return report;
        }
    }
    if report.output_pages != report.input_pages {
        report.warnings.push(format!(
            "output has {} pages for {} source pages (long pages spill onto \
             continuation pages)",
            report.output_pages, report.input_pages
        ));
    }

    // Verification: re-open the output and measure its text layer.
    match extract_pages(Path::new(output)) {
        Ok(out_pages) => {
            report.output_text_chars =
                out_pages.iter().map(|p| p.text.chars().count()).sum();
            let empty_out: Vec<u32> = out_pages
                .iter()
                .filter(|p| p.text.trim().is_empty())
                .map(|p| p.number)
                .collect();
            if !empty_out.is_empty() {
                report
                    .warnings
                    .push(format!("output pages with no selectable text: {empty_out:?}"));
            }
            if report.output_text_chars == 0 {
                report
                    .warnings
                    .push("verification: output has no selectable text at all".to_string());
            }
        }
        Err(e) => report.warnings.push(format!("verification re-open failed: {e}")),
    }

    report.ok = true;
    report
}

// ------------------------------------------------------------------- FFI

/// Version string, e.g. "0.1.0". Free with `pt_free_string`.
#[no_mangle]
pub extern "C" fn pt_version() -> *mut c_char {
    to_c_string(VERSION.to_string())
}

/// Free any string returned by this library. NULL is a no-op.
#[no_mangle]
pub extern "C" fn pt_free_string(p: *mut c_char) {
    if !p.is_null() {
        unsafe {
            drop(CString::from_raw(p));
        }
    }
}

/// JSON: {ok, reachable, url, model, model_present, models[], error}
#[no_mangle]
pub extern "C" fn pt_ollama_check(url: *const c_char, model: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let url = norm_url(cstr_to_string(url));
        let model = norm_model(cstr_to_string(model));
        json_string(&ollama_check(&url, &model))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_ollama_check\"}".to_string()
    }))
}

/// JSON conversion report (see ConvertReport). `url`/`model` may be
/// NULL/empty for the defaults; conversion still runs without Ollama.
#[no_mangle]
pub extern "C" fn pt_convert(
    input: *const c_char,
    output: *const c_char,
    url: *const c_char,
    model: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let (Some(input), Some(output)) = (cstr_to_string(input), cstr_to_string(output))
        else {
            return "{\"ok\":false,\"error\":\"input and output paths are required\"}"
                .to_string();
        };
        let url = norm_url(cstr_to_string(url));
        let model = norm_model(cstr_to_string(model));
        json_string(&convert(&input, &output, &url, &model))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_convert\"}".to_string()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_and_sanitize() {
        assert_eq!(wrap_line("one two three", 7), vec!["one two", "three"]);
        assert_eq!(wrap_line("", 10), vec![""]);
        assert_eq!(sanitize("a\u{2019}b\u{2022}c\u{4E2D}"), "a'b-c");
        assert!(is_heading("WARNING"));
        assert!(!is_heading("Warning: read this first please"));
    }

    #[test]
    fn convert_roundtrip_without_ollama() {
        // Build a 2-page source (one text page, one empty), convert
        // it with Ollama pointed at a dead port, and check the
        // report: selectable text out, empty page flagged.
        let dir = std::env::temp_dir().join("papertrail-test");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.pdf");
        let dst = dir.join("dst.pdf");
        let pages = vec![
            SourcePage {
                number: 1,
                text: "WARNING\nStep 1: Attach the side panel with four bolts.".into(),
                width_pt: 612.0,
                height_pt: 792.0,
            },
            // Sparse (not empty): rebuild_pdf would write a
            // placeholder for a truly empty page, masking it.
            SourcePage { number: 2, text: "Fig. 2".into(), width_pt: 612.0, height_pt: 792.0 },
        ];
        let texts: Vec<String> = pages.iter().map(|p| p.text.clone()).collect();
        rebuild_pdf(&pages, &texts, &src, "test").unwrap();

        let r = convert(
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
            "http://127.0.0.1:9",
            DEFAULT_MODEL,
        );
        assert!(r.ok, "convert failed: {:?}", r.error);
        assert_eq!(r.input_pages, 2);
        assert_eq!(r.output_pages, 2);
        assert!(r.output_text_chars > 40, "output chars: {}", r.output_text_chars);
        assert!(r.empty_pages.is_empty());
        assert_eq!(r.sparse_pages, vec![2]);
        assert!(!r.ollama_reachable);
        assert_eq!(r.ollama_pages_cleaned, 0);
    }

    #[test]
    fn missing_input_is_json_error_not_panic() {
        let r = convert("/nonexistent/nope.pdf", "/tmp/out.pdf", DEFAULT_OLLAMA_URL, DEFAULT_MODEL);
        assert!(!r.ok);
        assert!(r.error.unwrap().contains("not found"));
    }
}

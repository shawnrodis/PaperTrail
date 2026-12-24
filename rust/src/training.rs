//! Training/review support: page splicing for auto-retry,
//! training-bundle zip export (redacted), and the regression
//! benchmark runner over local source/output pairs.

use lopdf::{Document, Object, ObjectId};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// ------------------------------------------------------------ zip (stored)

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Minimal stored (uncompressed) ZIP writer — enough for a
/// training bundle of already-compressed PDFs/PNGs, no new deps.
pub fn write_zip(path: &Path, entries: &[(String, Vec<u8>)]) -> Result<(), String> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let name_b = name.as_bytes();
        // Local file header.
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0x21u16.to_le_bytes()); // date 1980-01-01
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_b);
        out.extend_from_slice(data);
        // Central directory entry.
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x21u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_b);
    }
    let central_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create bundle folder: {e}"))?;
        }
    }
    std::fs::write(path, out).map_err(|e| format!("could not write bundle: {e}"))
}


/// Read one stored entry back from a zip written by
/// write_zip (local-header walk; stored entries only).
pub fn read_zip_entry(path: &Path, want: &str) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;
    let mut i = 0usize;
    while i + 30 <= data.len() {
        let sig = u32::from_le_bytes(data[i..i+4].try_into().ok()?);
        if sig != 0x0403_4b50 { break; }
        let method = u16::from_le_bytes(data[i+8..i+10].try_into().ok()?);
        let size = u32::from_le_bytes(data[i+18..i+22].try_into().ok()?) as usize;
        let nlen = u16::from_le_bytes(data[i+26..i+28].try_into().ok()?) as usize;
        let elen = u16::from_le_bytes(data[i+28..i+30].try_into().ok()?) as usize;
        let name_start = i + 30;
        let data_start = name_start + nlen + elen;
        if data_start + size > data.len() { return None; }
        let name = std::str::from_utf8(
            &data[name_start..name_start + nlen]).ok()?;
        if name == want && method == 0 {
            return Some(data[data_start..data_start + size].to_vec());
        }
        i = data_start + size;
    }
    None
}

// ------------------------------------------------------------ bundle export

#[derive(Debug, Serialize)]
pub struct BundleReport {
    pub ok: bool,
    pub path: String,
    pub entries: Vec<String>,
    pub flags: usize,
    pub error: Option<String>,
}

fn redact_text(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if secret.len() > 2 {
            out = out.replace(secret.as_str(), "[redacted]");
            // Also redact just the file name wherever it appears.
            if let Some(name) = Path::new(secret).file_name().and_then(|n| n.to_str()) {
                if name.len() > 2 {
                    out = out.replace(name, "[redacted]");
                }
            }
        }
    }
    out
}

/// Export a training bundle zip from a JSON spec:
/// `{source, output, flags:[...], report:{...}, log:[...]}`.
/// Entry names are fixed (source.pdf/output.pdf/flags.json/
/// report.json/log.txt/README.txt) and source/output paths and
/// file names are redacted from report/log text.
pub fn export_training_bundle(spec_json: &str, zip_path: &Path) -> BundleReport {
    let fail = |e: String| BundleReport {
        ok: false,
        path: zip_path.display().to_string(),
        entries: Vec::new(),
        flags: 0,
        error: Some(e),
    };
    let spec: serde_json::Value = match serde_json::from_str(spec_json) {
        Ok(v) => v,
        Err(e) => return fail(format!("bundle spec is not JSON: {e}")),
    };
    let source = spec.get("source").and_then(|v| v.as_str()).unwrap_or("");
    let output = spec.get("output").and_then(|v| v.as_str()).unwrap_or("");
    if source.is_empty() || output.is_empty() {
        return fail("bundle spec needs source and output paths".to_string());
    }
    let secrets = vec![source.to_string(), output.to_string()];
    let flags = spec.get("flags").cloned().unwrap_or(serde_json::json!([]));
    let flag_count = flags.as_array().map(|a| a.len()).unwrap_or(0);
    let report_text = redact_text(
        &serde_json::to_string_pretty(spec.get("report").unwrap_or(&serde_json::json!({})))
            .unwrap_or_default(),
        &secrets,
    );
    let log_text = redact_text(
        &spec
            .get("log")
            .and_then(|v| v.as_array())
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(|l| l.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default(),
        &secrets,
    );
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for (name, path) in [("source.pdf", source), ("output.pdf", output)] {
        match std::fs::read(path) {
            Ok(bytes) => entries.push((name.to_string(), bytes)),
            Err(e) => return fail(format!("could not read {name} for bundle: {e}")),
        }
    }
    entries.push((
        "flags.json".to_string(),
        serde_json::to_string_pretty(&flags).unwrap_or_default().into_bytes(),
    ));
    entries.push(("report.json".to_string(), report_text.into_bytes()));
    entries.push(("log.txt".to_string(), log_text.into_bytes()));
    entries.push((
        "README.txt".to_string(),
        format!(
            "PaperTrail training bundle\n\
             source.pdf  - original scanned document\n\
             output.pdf  - PaperTrail rebuild\n\
             flags.json  - reviewer-flagged flaws (page, x, y, category, note)\n\
             report.json - conversion + verification report (paths redacted)\n\
             log.txt     - conversion log (paths redacted)\n\
             flags: {flag_count}\n"
        )
        .into_bytes(),
    ));
    let names: Vec<String> = entries.iter().map(|(n, _)| n.clone()).collect();
    match write_zip(zip_path, &entries) {
        Ok(()) => BundleReport {
            ok: true,
            path: zip_path.display().to_string(),
            entries: names,
            flags: flag_count,
            error: None,
        },
        Err(e) => fail(e),
    }
}

// ------------------------------------------------------------ page splice

fn copy_object(
    src: &Document,
    obj: &Object,
    dst: &mut Document,
    map: &mut HashMap<ObjectId, ObjectId>,
) -> Object {
    match obj {
        Object::Reference(id) => {
            if let Some(new) = map.get(id) {
                return Object::Reference(*new);
            }
            let new_id = dst.new_object_id();
            map.insert(*id, new_id);
            let copied = match src.get_object(*id) {
                Ok(inner) => copy_object(src, inner, dst, map),
                Err(_) => Object::Null,
            };
            dst.objects.insert(new_id, copied);
            Object::Reference(new_id)
        }
        Object::Dictionary(dict) => {
            let mut out = lopdf::Dictionary::new();
            for (k, v) in dict.iter() {
                if k == b"Parent" {
                    continue;
                }
                out.set(
                    String::from_utf8_lossy(k).to_string(),
                    copy_object(src, v, dst, map),
                );
            }
            Object::Dictionary(out)
        }
        Object::Array(items) => {
            Object::Array(items.iter().map(|i| copy_object(src, i, dst, map)).collect())
        }
        Object::Stream(stream) => {
            let dict = match copy_object(src, &Object::Dictionary(stream.dict.clone()), dst, map) {
                Object::Dictionary(d) => d,
                _ => lopdf::Dictionary::new(),
            };
            // A stream whose dict claims FlateDecode but whose
            // content is plain (the corrupted-ToUnicode shape:
            // set_content on a filtered stream) must not be
            // copied as-is, or every extractor chokes on it.
            // Detect non-zlib content and drop the filter.
            let mut dict = dict;
            let claims_flate = format!("{:?}", dict.get(b"Filter"))
                .contains("FlateDecode");
            if claims_flate && stream.content.first() != Some(&0x78) {
                dict.remove(b"Filter");
                dict.remove(b"DecodeParms");
            }
            Object::Stream(lopdf::Stream::new(dict, stream.content.clone()))
        }
        other => other.clone(),
    }
}

/// Replace page `page_index` (0-based) of `output` with the first
/// page of `replacement` (a one-page rebuilt PDF), deep-copying
/// its content/resources/annotations. Other pages, bookmarks, and
/// form fields in `output` are untouched.
pub fn splice_page(output: &Path, replacement: &Path, page_index: usize) -> Result<(), String> {
    let repl = Document::load(replacement)
        .map_err(|e| format!("retry page could not be read: {e}"))?;
    let mut doc = Document::load(output)
        .map_err(|e| format!("output could not be re-opened for retry splice: {e}"))?;
    let repl_pages: Vec<ObjectId> = repl.get_pages().values().cloned().collect();
    let out_pages: Vec<ObjectId> = doc.get_pages().values().cloned().collect();
    let repl_page_id = *repl_pages
        .first()
        .ok_or_else(|| "retry PDF has no pages".to_string())?;
    let out_page_id = *out_pages
        .get(page_index)
        .ok_or_else(|| format!("page {} out of range", page_index + 1))?;
    let repl_page = repl
        .get_object(repl_page_id)
        .and_then(|o| o.as_dict().cloned())
        .map_err(|e| format!("retry page unreadable: {e}"))?;
    let mut map = HashMap::new();
    let mut new_entries: Vec<(String, Object)> = Vec::new();
    for key in ["Contents", "Resources", "MediaBox", "CropBox", "Annots", "Rotate"] {
        if let Ok(value) = repl_page.get(key.as_bytes()) {
            let copied = copy_object(&repl, value, &mut doc, &mut map);
            new_entries.push((key.to_string(), copied));
        }
    }
    let page_obj = doc
        .get_object_mut(out_page_id)
        .map_err(|e| e.to_string())?;
    let dict = page_obj.as_dict_mut().map_err(|e| e.to_string())?;
    for key in ["Contents", "Resources", "MediaBox", "CropBox", "Annots", "Rotate"] {
        dict.remove(key.as_bytes());
    }
    for (key, value) in new_entries {
        dict.set(key, value);
    }
    doc.save(output)
        .map_err(|e| format!("retry splice save failed: {e}"))?;
    Ok(())
}

// ------------------------------------------------------------ versions

/// Directory holding prior versions of an output PDF:
/// `<output>.versions/v1.pdf`, v2, ... (never overwritten).
pub fn versions_dir(output: &Path) -> PathBuf {
    let mut s = output.as_os_str().to_os_string();
    s.push(".versions");
    PathBuf::from(s)
}

pub fn list_versions(output: &Path) -> Vec<PathBuf> {
    let dir = versions_dir(output);
    let mut versions: Vec<(u64, PathBuf)> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let n: u64 = name
                        .strip_prefix('v')?
                        .strip_suffix(".pdf")?
                        .parse()
                        .ok()?;
                    Some((n, e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    versions.sort_by_key(|(n, _)| *n);
    versions.into_iter().map(|(_, p)| p).collect()
}

/// Snapshot the current output into its versions dir before it is
/// overwritten/spliced. Returns the version path, or None when
/// there is no existing output to keep.
pub fn snapshot_version(output: &Path) -> Result<Option<PathBuf>, String> {
    if !output.is_file() {
        return Ok(None);
    }
    let dir = versions_dir(output);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create versions folder: {e}"))?;
    let next = list_versions(output).len() as u64 + 1;
    // Avoid clobbering if numbering has gaps from manual deletes.
    let mut n = next;
    let mut dest = dir.join(format!("v{n}.pdf"));
    while dest.exists() {
        n += 1;
        dest = dir.join(format!("v{n}.pdf"));
    }
    std::fs::copy(output, &dest)
        .map_err(|e| format!("could not snapshot prior version: {e}"))?;
    Ok(Some(dest))
}

/// Undo a per-page re-run: splice page `page_index` from the most
/// recent prior version back into the output. The version files
/// are kept, so undo is itself reversible by re-running.
pub fn undo_page(output: &Path, page_index: usize) -> Result<PathBuf, String> {
    let versions = list_versions(output);
    let latest = versions
        .last()
        .ok_or_else(|| "no prior version to undo to".to_string())?
        .clone();
    splice_page(output, &latest, page_index)?;
    Ok(latest)
}

// ------------------------------------------------------------ benchmark

#[derive(Debug, Serialize, Default)]
pub struct BenchmarkPair {
    pub name: String,
    pub ok: bool,
    pub converted: bool,
    pub source_pages: usize,
    pub output_pages: usize,
    pub mean_ink_ratio: f32,
    pub mean_ink_grid_mae: f32,
    pub source_text_chars: usize,
    pub output_text_chars: usize,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct BenchmarkReport {
    pub ok: bool,
    pub pairs: Vec<BenchmarkPair>,
    pub mean_ink_ratio: f32,
    pub mean_ink_grid_mae: f32,
    pub report_path: Option<String>,
    pub error: Option<String>,
}

fn grid16(mask: &crate::render::InkMask) -> Vec<f32> {
    let n = 16u32;
    let mut cells = vec![0f32; (n * n) as usize];
    let mut counts = vec![0u32; (n * n) as usize];
    for y in 0..mask.height {
        for x in 0..mask.width {
            let cx = (x * n / mask.width.max(1)).min(n - 1);
            let cy = (y * n / mask.height.max(1)).min(n - 1);
            let i = (cy * n + cx) as usize;
            counts[i] += 1;
            if mask.ink_at(x, y) {
                cells[i] += 1.0;
            }
        }
    }
    for i in 0..cells.len() {
        if counts[i] > 0 {
            cells[i] /= counts[i] as f32;
        }
    }
    cells
}

/// Evaluate one source/output pair: per-page ink ratio + grid MAE
/// (150 dpi renders) and selectable-text sizes. No vision needed.
pub fn evaluate_pair(name: &str, source: &Path, output: &Path) -> BenchmarkPair {
    let mut pair = BenchmarkPair {
        name: name.to_string(),
        ..Default::default()
    };
    let src_sizes = match crate::render::page_sizes(source) {
        Ok(s) => s,
        Err(e) => {
            pair.error = Some(e);
            return pair;
        }
    };
    let out_sizes = match crate::render::page_sizes(output) {
        Ok(s) => s,
        Err(e) => {
            pair.error = Some(e);
            return pair;
        }
    };
    pair.source_pages = src_sizes.len();
    pair.output_pages = out_sizes.len();
    if src_sizes.len() != out_sizes.len() {
        pair.warnings.push(format!(
            "page count differs: {} source vs {} output",
            src_sizes.len(),
            out_sizes.len()
        ));
    }
    let mut ratios = Vec::new();
    let mut maes = Vec::new();
    for i in 0..src_sizes.len().min(out_sizes.len()) {
        let render = |path: &Path, size: &crate::render::PageSize| {
            crate::render::render_page(path, i, size.width_pt, size.height_pt, 150.0)
                .map(|img| crate::render::ink_mask(&img))
        };
        match (render(source, &src_sizes[i]), render(output, &out_sizes[i])) {
            (Ok(sm), Ok(om)) => {
                if sm.ink_fraction > 0.0005 {
                    ratios.push(om.ink_fraction / sm.ink_fraction);
                }
                let (gs, go) = (grid16(&sm), grid16(&om));
                maes.push(
                    gs.iter().zip(&go).map(|(a, b)| (a - b).abs()).sum::<f32>()
                        / gs.len() as f32,
                );
            }
            (Err(e), _) | (_, Err(e)) => pair.warnings.push(format!("page {}: {e}", i + 1)),
        }
    }
    if !ratios.is_empty() {
        pair.mean_ink_ratio = ratios.iter().sum::<f32>() / ratios.len() as f32;
    }
    if !maes.is_empty() {
        pair.mean_ink_grid_mae = maes.iter().sum::<f32>() / maes.len() as f32;
    }
    let text_chars = |path: &Path| -> usize {
        Document::load(path)
            .map(|doc| {
                doc.get_pages()
                    .keys()
                    .map(|n| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            doc.extract_text(&[*n]).unwrap_or_default()
                        }))
                        .unwrap_or_default()
                        .chars()
                        .count()
                    })
                    .sum()
            })
            .unwrap_or(0)
    };
    pair.source_text_chars = text_chars(source);
    pair.output_text_chars = text_chars(output);
    pair.ok = pair.error.is_none();
    pair
}

/// Run a benchmark manifest:
/// `{"pairs":[{"name":"...","source":"a.pdf","output":"b.pdf"}]}`
/// Paths are relative to the manifest. A pair without `output` is
/// converted first (needs Ollama) to `<name>-papertrail.pdf`
/// beside the source, then evaluated. Writes
/// `<manifest>.benchmark.json` beside the manifest when possible.
pub fn run_benchmark<F>(
    manifest_path: &Path,
    mut convert: F,
) -> BenchmarkReport
where
    F: FnMut(&Path, &Path) -> Result<(), String>,
{
    let mut report = BenchmarkReport::default();
    let text = match std::fs::read_to_string(manifest_path) {
        Ok(t) => t,
        Err(e) => {
            report.error = Some(format!("could not read benchmark manifest: {e}"));
            return report;
        }
    };
    let manifest: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            report.error = Some(format!("benchmark manifest is not JSON: {e}"));
            return report;
        }
    };
    let base: PathBuf = manifest_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let resolve = |v: Option<&serde_json::Value>| -> Option<PathBuf> {
        let s = v.and_then(|x| x.as_str())?;
        let p = PathBuf::from(s);
        Some(if p.is_absolute() { p } else { base.join(p) })
    };
    let pairs = manifest
        .get("pairs")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if pairs.is_empty() {
        report.error = Some(
            "benchmark manifest has no pairs (expected {\"pairs\":[{name,source,output?}]})"
                .to_string(),
        );
        return report;
    }
    for (i, entry) in pairs.iter().enumerate() {
        let name = entry
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("pair-{}", i + 1));
        let Some(source) = resolve(entry.get("source")) else {
            report.pairs.push(BenchmarkPair {
                name,
                error: Some("pair has no source".to_string()),
                ..Default::default()
            });
            continue;
        };
        let (output, converted) = match resolve(entry.get("output")) {
            Some(o) => (o, false),
            None => {
                let out = base.join(format!("{name}-papertrail.pdf"));
                match convert(&source, &out) {
                    Ok(()) => (out, true),
                    Err(e) => {
                        report.pairs.push(BenchmarkPair {
                            name,
                            error: Some(format!("conversion failed: {e}")),
                            ..Default::default()
                        });
                        continue;
                    }
                }
            }
        };
        let mut pair = evaluate_pair(&name, &source, &output);
        pair.converted = converted;
        report.pairs.push(pair);
    }
    let ok_pairs: Vec<&BenchmarkPair> = report.pairs.iter().filter(|p| p.ok).collect();
    if !ok_pairs.is_empty() {
        report.mean_ink_ratio =
            ok_pairs.iter().map(|p| p.mean_ink_ratio).sum::<f32>() / ok_pairs.len() as f32;
        report.mean_ink_grid_mae =
            ok_pairs.iter().map(|p| p.mean_ink_grid_mae).sum::<f32>() / ok_pairs.len() as f32;
    }
    report.ok = report.pairs.iter().all(|p| p.ok);
    let report_path = {
        let mut s = manifest_path.as_os_str().to_os_string();
        s.push(".benchmark.json");
        PathBuf::from(s)
    };
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        if std::fs::write(&report_path, json).is_ok() {
            report.report_path = Some(report_path.display().to_string());
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_bundle_is_valid_and_redacted() {
        let dir = std::env::temp_dir().join("papertrail-bundle-test");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("secret-manual.pdf");
        let out = dir.join("secret-output.pdf");
        std::fs::write(&src, b"%PDF-src").unwrap();
        std::fs::write(&out, b"%PDF-out").unwrap();
        let spec = serde_json::json!({
            "source": src.to_str().unwrap(),
            "output": out.to_str().unwrap(),
            "flags": [{"page":1,"x":0.5,"y":0.25,"category":"missing-text","note":"gone"}],
            "report": {"input": src.to_str().unwrap(), "pages": 1},
            "log": [format!("converted {}", src.display())]
        });
        let zip = dir.join("bundle.zip");
        let report = export_training_bundle(&spec.to_string(), &zip);
        assert!(report.ok, "{:?}", report.error);
        assert_eq!(report.flags, 1);
        let bytes = std::fs::read(&zip).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("source.pdf") && text.contains("flags.json"));
        assert!(!text.contains("secret-manual"), "filename redacted");
        assert!(!text.contains("secret-output"), "filename redacted");
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        // CRC check via a stored entry round-trip is covered by
        // unzip in CI; here verify central directory exists.
        assert!(bytes.windows(4).any(|w| w == b"PK\x01\x02"));
        assert!(bytes.windows(4).any(|w| w == b"PK\x05\x06"));
    }

    #[test]
    fn versions_snapshot_and_list() {
        let dir = std::env::temp_dir().join("papertrail-versions-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("doc.pdf");
        let _ = std::fs::remove_dir_all(versions_dir(&out));
        let _ = std::fs::remove_file(&out);
        assert!(snapshot_version(&out).unwrap().is_none());
        std::fs::write(&out, b"%PDF-v1").unwrap();
        let v1 = snapshot_version(&out).unwrap().unwrap();
        std::fs::write(&out, b"%PDF-v2").unwrap();
        let v2 = snapshot_version(&out).unwrap().unwrap();
        assert_ne!(v1, v2);
        assert_eq!(list_versions(&out).len(), 2);
        assert_eq!(std::fs::read(&v1).unwrap(), b"%PDF-v1");
    }

    #[test]
    fn benchmark_manifest_errors_are_named() {
        let dir = std::env::temp_dir().join("papertrail-bench-test");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("bench.json");
        std::fs::write(&manifest, r#"{"pairs":[]}"#).unwrap();
        let report = run_benchmark(&manifest, |_, _| Ok(()));
        assert!(!report.ok);
        assert!(report.error.unwrap().contains("no pairs"));
        // Pair with missing source file: named error, no panic.
        std::fs::write(
            &manifest,
            r#"{"pairs":[{"name":"x","source":"nope.pdf","output":"also-nope.pdf"}]}"#,
        )
        .unwrap();
        let report = run_benchmark(&manifest, |_, _| Ok(()));
        assert_eq!(report.pairs.len(), 1);
        assert!(report.pairs[0].error.is_some());
    }

    #[test]
    fn splice_replaces_one_page() {
        // Two 2-page PDFs via lopdf; splice page 2 of A with page 1
        // of B (different MediaBox proves replacement).
        fn make(path: &Path, widths: &[i64]) {
            let mut doc = Document::with_version("1.5");
            let pages_id = doc.new_object_id();
            let mut kids = Vec::new();
            for w in widths {
                let mut page = lopdf::Dictionary::new();
                page.set("Type", Object::Name(b"Page".to_vec()));
                page.set("Parent", Object::Reference(pages_id));
                page.set(
                    "MediaBox",
                    Object::Array(vec![0.into(), 0.into(), (*w).into(), 792.into()]),
                );
                kids.push(doc.add_object(Object::Dictionary(page)));
            }
            let mut pages = lopdf::Dictionary::new();
            pages.set("Type", Object::Name(b"Pages".to_vec()));
            pages.set(
                "Kids",
                Object::Array(kids.iter().map(|id| Object::Reference(*id)).collect()),
            );
            pages.set("Count", Object::Integer(widths.len() as i64));
            doc.objects.insert(pages_id, Object::Dictionary(pages));
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            doc.save(path).unwrap();
        }
        let dir = std::env::temp_dir().join("papertrail-splice-test");
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.pdf"), dir.join("b.pdf"));
        make(&a, &[612, 612]);
        make(&b, &[300]);
        splice_page(&a, &b, 1).unwrap();
        let doc = Document::load(&a).unwrap();
        assert_eq!(doc.get_pages().len(), 2);
        let text = String::from_utf8_lossy(&std::fs::read(&a).unwrap()).to_string();
        assert!(text.contains("300"), "page 2 MediaBox replaced");
    }
}

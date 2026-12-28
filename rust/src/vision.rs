//! Ollama vision layout extraction (qwen2.5vl by default).
//!
//! One request per page to `/api/chat` with the 300 dpi PNG,
//! `format: "json"`, temperature 0, `num_gpu: -1` (offload every
//! layer Ollama can) and `keep_alive` so the model stays resident
//! across the page queue instead of reloading per page. A reply
//! that fails schema validation gets exactly one repair retry with
//! the validation error fed back. Transient Ollama/GPU failures
//! (HTTP 5xx, CUDA errors, dropped connections) retry on a
//! recovery ladder: unload the model (clears KV cache / VRAM),
//! then retry with a smaller image and smaller context, several
//! steps down, before giving up on the page. Completed pages are
//! checkpointed by the pipeline, so even a final failure never
//! loses the document. No layout is ever invented locally.

use crate::layout::{parse_layout_aspect, vision_prompt_preset, PageLayout, Preset};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use std::time::Duration;

/// How long Ollama keeps the vision model loaded after each
/// request. Refreshed by every page/strip, so it stays
/// resident across a conversion, batch queue, and self-test
/// categories (gaps are seconds), then frees its ~7 GB of
/// VRAM a minute after work ends. Was 10m: closing the app
/// left llama-server holding 81% VRAM (Shawn, 2026-12-24).
/// App close also unloads explicitly (pt_unload_model).
pub const KEEP_ALIVE: &str = "60s";

/// Recovery-strip generation caps. A strip reply is a few
/// paragraph blocks; 1536 predict tokens is generous and
/// bounds a rambling reply to well under a minute.
pub const STRIP_CTX: u32 = 6144;
pub const STRIP_PREDICT: u32 = 1536;
/// Hard per-strip timeout and total recovery budget per page.
/// Recovery is a quality bonus on top of a usable whole-page
/// layout; it must never grind for minutes (Quick learn
/// owners-manual recovery alone took 291s + 200s).
pub const STRIP_TIMEOUT_SECS: u64 = 60;

/// Quick-tier whole-page caps. Recovery was already budgeted
/// at 20s, but the whole-page ask was not: num_predict 6144
/// at a 240s timeout, plus a compact re-ask on truncation,
/// let one utility-bill page run 120s in Quick (bundle
/// 7249c106; every other category 20-30s). Quick must be
/// genuinely quick: one capped ask, smaller image, hard
/// timeout, truncated replies salvaged as-is. Deep/default
/// keep the full ladder.
pub const QUICK_PREDICT: u32 = 2816;
pub const QUICK_TIMEOUT_SECS: u64 = 60;
pub const QUICK_IMAGE_MAX: u32 = 1400;

/// Timeout for the next strip given the page budget left.
/// None = budget exhausted, skip remaining recovery.
pub fn strip_timeout(remaining: Duration) -> Option<Duration> {
    if remaining < Duration::from_secs(5) { return None; }
    // Deep learn (budget >90s) may spend longer per strip.
    // Budget 0 = Deep learn, no time pressure.
    let cap = if crate::progress::recovery_budget_secs() == 0 {
        240
    } else if crate::progress::recovery_budget_secs() > 90 {
        90
    } else if crate::progress::quick_tier() {
        25
    } else {
        STRIP_TIMEOUT_SECS
    };
    Some(remaining.min(Duration::from_secs(cap)))
}

/// Unload the model from Ollama now (keep_alive 0), freeing
/// VRAM. Best-effort and short-timeout: used on app close
/// and after cancel/CUDA faults. `settle` waits for the
/// runner to release VRAM before a retry reloads it; app
/// close does not wait.
/// Returns a one-line outcome ("ok http=200 elapsed_ms=N"
/// or the failure) so app close can log whether VRAM
/// unload actually landed instead of assuming it did.
pub fn unload_model_at(url: &str, model: &str, settle: bool) -> String {
    let t = std::time::Instant::now();
    let outcome = (|| -> String {
        let client = match reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(10))
            .build()
        {
            Ok(c) => c,
            Err(e) => return format!("failed: http client: {e}"),
        };
        let body = serde_json::json!({"model": model, "keep_alive": 0});
        match client
            .post(format!("{}/api/generate",
                          url.trim_end_matches('/')))
            .json(&body)
            .send()
        {
            Ok(resp) => format!("ok http={}", resp.status().as_u16()),
            Err(e) => format!("failed: {e}"),
        }
    })();
    let outcome = format!("{outcome} elapsed_ms={}", t.elapsed().as_millis());
    crate::progress::log_line(format!(
        "vision: unload requested for {model} (keep_alive 0): {outcome}"));
    if settle {
        std::thread::sleep(Duration::from_secs(2));
    }
    outcome
}

pub struct VisionClient {
    client: reqwest::blocking::Client,
    url: String,
    model: String,
}

impl VisionClient {
    pub fn new(url: &str, model: &str) -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            // A dense page is ~35s; 240s is generous. 900s let a
            // wedged runner hang a conversion invisibly.
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(240))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Self {
            client,
            url: url.trim_end_matches('/').to_string(),
            model: model.to_string(),
        })
    }

    /// Returns (reply, truncated): truncated = Ollama stopped
    /// at the token limit (done_reason=length), so the layout
    /// is missing whatever came after the cut.
    fn chat_with(&self, prompt: &str, png: &[u8], num_ctx: u32, num_predict: u32)
        -> Result<(String, bool), String> {
        self.chat_with_timeout(prompt, png, num_ctx, num_predict,
                               Duration::from_secs(240))
    }

    fn chat_with_timeout(&self, prompt: &str, png: &[u8], num_ctx: u32,
                         num_predict: u32, timeout: Duration)
        -> Result<(String, bool), String> {
        let body = serde_json::json!({
            "model": self.model,
            "stream": false,
            "format": "json",
            "keep_alive": KEEP_ALIVE,
            "options": {
                "temperature": 0,
                // -1 = offload as many layers to GPU as fit.
                "num_gpu": -1,
                "num_ctx": num_ctx,
                "num_predict": num_predict,
                "num_batch": 256
            },
            "messages": [{
                "role": "user",
                "content": prompt,
                "images": [BASE64.encode(png)]
            }]
        });
        // Cancel-aware: request on its own thread; if the user
        // cancels, unload the model (aborts generation) and
        // return instead of waiting out the HTTP timeout.
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let client = self.client.clone();
            let url = format!("{}/api/chat", self.url);
            std::thread::spawn(move || {
                let r = client.post(url).json(&body).timeout(timeout).send()
                    .map_err(|e| format!("Ollama vision request failed: {e}"));
                let _ = tx.send(r);
            });
        }
        let resp = loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(r) => break r?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if crate::progress::cancelled() {
                        crate::progress::log_line("vision: cancel requested, unloading model to abort".into());
                        self.unload_model();
                        return Err("cancelled by user".to_string());
                    }
                }
                Err(e) => return Err(format!("Ollama vision request failed: {e}")),
            }
        };
        let status = resp.status();
        let v: serde_json::Value = resp
            .json()
            .map_err(|e| format!("Ollama vision reply was not JSON (HTTP {status}): {e}"))?;
        if !status.is_success() {
            let msg = v
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("no error detail");
            return Err(format!("Ollama vision request failed: HTTP {status}: {msg}"));
        }
        let truncated = v.get("done_reason").and_then(|r| r.as_str())
            == Some("length");
        if truncated {
            crate::progress::log_line(
                "vision: done_reason=length (reply truncated at token limit)".into());
        }
        v.get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .map(|s| (s.to_string(), truncated))
            .ok_or_else(|| "Ollama vision reply had no message content".to_string())
    }

    /// Unload the model from Ollama (keep_alive 0): frees VRAM and
    /// clears the KV cache, so the next request reloads clean.
    /// Best-effort — after a CUDA fault the runner may already be
    /// gone, which is the state we want anyway.
    fn unload_model(&self) {
        unload_model_at(&self.url, &self.model, true);
    }

    /// Chat with the recovery ladder for transient Ollama/GPU
    /// failures. Returns the reply plus recovery notes (empty on
    /// the clean first attempt) for the page report.
    fn chat_resilient(&self, page: u32, prompt: &str, png: &[u8])
        -> Result<(String, Vec<String>), String> {
        // (max image dimension, num_ctx, num_predict); None = as-is.
        // Context never shrinks: a dense page's prompt+image is
        // ~9500 tokens, so the old 8192/4096 rungs failed with
        // HTTP 400 "exceeds the available context size" and the
        // ladder gave up (bundle d0875a72 page 3 retry). Only
        // the image (and finally predict) gets smaller.
        const LADDER: &[(Option<u32>, u32, u32)] = &[
            (None, 16384, 6144),
            (Some(2048), 16384, 6144),
            (Some(1536), 16384, 6144),
            (Some(1152), 16384, 4096),
        ];
        // Quick: a single capped rung (see QUICK_PREDICT).
        const QUICK_LADDER: &[(Option<u32>, u32, u32)] = &[
            (Some(QUICK_IMAGE_MAX), 16384, QUICK_PREDICT),
        ];
        let quick = crate::progress::quick_tier();
        let ladder = if quick { QUICK_LADDER } else { LADDER };
        let mut notes = Vec::new();
        let mut last_err = String::new();
        for (attempt, &(max_dim, ctx, predict)) in ladder.iter().enumerate() {
            if crate::progress::cancelled() { return Err("cancelled by user".into()); }
            crate::progress::log_line(format!(
                "vision page {page} attempt {} ctx={ctx} predict={predict}", attempt + 1));
            if attempt > 0 {
                crate::progress::stage("recovering vision model");
                self.unload_model();
            }
            // First attempt: measuring-grid overlay at a size
            // the vision encoder grounds well (the raw 300dpi
            // PNG is ~2500px; coordinates came back on an
            // invented grid for a landscape card).
            let gridded;
            let png = if attempt == 0 {
                gridded = grid_overlay_png(png).unwrap_or_else(|_| png.to_vec());
                &gridded
            } else { png };
            let image: std::borrow::Cow<'_, [u8]> = match max_dim {
                Some(d) => match downscale_png(png, d) {
                    Ok(small) => std::borrow::Cow::Owned(small),
                    Err(_) => std::borrow::Cow::Borrowed(png),
                },
                None => std::borrow::Cow::Borrowed(png),
            };
            let ask_start = std::time::Instant::now();
            let timeout = if quick {
                Duration::from_secs(QUICK_TIMEOUT_SECS)
            } else {
                Duration::from_secs(240)
            };
            match self.chat_with_timeout(prompt, &image, ctx, predict, timeout) {
                Ok((reply, truncated)) => {
                    // Truncated reply = later columns/sections
                    // never transcribed (Soft-Tex p3: 60 line
                    // blocks hit the cap, Spanish/French lost).
                    // One compact re-ask with more room; keep
                    // whichever reply is longer.
                    crate::progress::log_line(format!(
                        "vision page {page} attempt {}: {}ms, reply {} bytes{}",
                        attempt + 1, ask_start.elapsed().as_millis(),
                        reply.len(),
                        if truncated { " (truncated)" } else { "" }));
                    // Quick never re-asks: a truncated reply's
                    // complete blocks are salvaged by the
                    // parser; the compact re-ask is exactly
                    // the second full ask that blew the budget.
                    let reply = if truncated && !quick {
                        let compact = format!(
                            "{prompt}\n\nIMPORTANT: your previous reply was cut off at the token limit. Reply COMPACTLY: one block per paragraph/section (NEVER one block per line), only kind, bbox and text per block, omit every optional field. Cover EVERY column/section of the page.");
                        let small = downscale_png(png, 1400)
                            .unwrap_or_else(|_| png.to_vec());
                        crate::progress::log_line(format!(
                            "vision page {page}: truncated reply ({} bytes), compact re-ask ctx=24576 predict=8192",
                            reply.len()));
                        match self.chat_with(&compact, &small, 24576, 8192) {
                            Ok((again, again_trunc)) if again.len() > reply.len() => {
                                notes.push(format!(
                                    "vision reply truncated at token limit; compact re-ask recovered {} bytes{}",
                                    again.len(),
                                    if again_trunc { " (still truncated)" } else { "" }));
                                again
                            }
                            Ok(_) => {
                                notes.push(
                                    "vision reply truncated at token limit; compact re-ask no better, truncated layout salvaged".into());
                                reply
                            }
                            Err(e) => {
                                notes.push(format!(
                                    "vision reply truncated at token limit; compact re-ask failed ({e}), truncated layout salvaged"));
                                reply
                            }
                        }
                    } else { reply };
                    if attempt > 0 {
                        notes.push(format!(
                            "vision recovered on attempt {} after Ollama/GPU \
                             failure (model unloaded/reloaded, image max \
                             {}px, context {ctx})",
                            attempt + 1,
                            max_dim.map(|d| d.to_string()).unwrap_or_else(|| "full".into())));
                    }
                    return Ok((reply, notes));
                }
                Err(e) => {
                    last_err = e;
                    if !is_transient(&last_err) {
                        break;
                    }
                }
            }
        }
        Err(format!(
            "page {page}: {last_err} (recovery ladder exhausted: model \
             unload/reload + reduced image/context retries all failed)"))
    }

    /// Layout for one rendered page, with one repair retry.
    #[allow(dead_code)] // default-preset wrapper, used by tests
    pub fn layout_for_page(
        &self,
        page: u32,
        page_count: usize,
        width_pt: f32,
        height_pt: f32,
        png: &[u8],
    ) -> Result<PageLayout, String> {
        self.layout_for_page_with_context(page, page_count, width_pt, height_pt, png, None, Preset::Manual)
    }

    /// Layout with reviewer flag context from a previous attempt
    /// (auto-retry): the flags are fed into the prompt so the model
    /// fixes the specific flaws a human flagged.
    pub fn layout_for_page_with_context(
        &self,
        page: u32,
        page_count: usize,
        width_pt: f32,
        height_pt: f32,
        png: &[u8],
        flag_context: Option<&str>,
        preset: Preset,
    ) -> Result<PageLayout, String> {
        let mut prompt = vision_prompt_preset(page, page_count, width_pt, height_pt, preset);
        if let Some(context) = flag_context.filter(|c| !c.trim().is_empty()) {
            prompt.push_str(&format!(
                "\n\nA human reviewer flagged these flaws in the previous \
                 rebuild of THIS page. Pay special attention to fixing \
                 them; everything else must still be covered exactly:\n{context}"
            ));
        }
        let (first, mut recovery_notes) = self.chat_resilient(page, &prompt, png)?;
        recovery_notes.push(format!(
            "vision raw response: {} bytes, fnv1a {:016x}, prompt {} chars, png {} bytes",
            first.len(), fnv1a(first.as_bytes()), prompt.len(), png.len()));
        let aspect = Some(width_pt / height_pt.max(1.0));
        let mut layout = match parse_layout_aspect(&first, aspect) {
            Ok(layout) => layout,
            Err(first_err) => {
                let repair = format!(
                    "{prompt}\n\nYour previous reply was rejected: {first_err}\n\
                     Fix exactly that. Every bbox must be [x0,y0,x1,y1] integers \
                     0-1000 with x0<x1, y0<y1, and NOTHING past 1000 — a block \
                     at the very bottom still ends at y1<=1000. Reply again \
                     with ONLY the corrected JSON object."
                );
                let (second, notes) = self.chat_resilient(page, &repair, png)?;
                recovery_notes.push(format!(
                    "vision repair response: {} bytes, fnv1a {:016x}",
                    second.len(), fnv1a(second.as_bytes())));
                recovery_notes.extend(notes);
                match parse_layout_aspect(&second, aspect) {
                    Ok(layout) => layout,
                    Err(second_err) if crate::progress::quick_tier() => {
                        // Quick: two capped asks is the budget;
                        // salvage rather than a third full ask.
                        salvage_page_layout(
                            page, &first_err, &second_err,
                            "quick tier: no third ask",
                            &mut recovery_notes)
                    }
                    Err(second_err) => {
                        // Third attempt, radically simpler ask:
                        // dense pages (Soft-Tex p3) return prose
                        // or truncate under the full schema.
                        let simple = format!(
                            "{prompt}\n\nIMPORTANT: reply with ONLY a JSON \
                             object, no prose, no markdown. Keep it compact: \
                             only kind, bbox and text per block; omit every \
                             optional field. Start with {{ and end with }}.");
                        let third = self.chat_resilient(page, &simple, png);
                        match third {
                            Ok((reply, notes)) => {
                                recovery_notes.push(format!(
                                    "vision simplified-retry response: {} bytes, fnv1a {:016x}",
                                    reply.len(), fnv1a(reply.as_bytes())));
                                recovery_notes.extend(notes);
                                match parse_layout_aspect(&reply, aspect) {
                                    Ok(layout) => layout,
                                    Err(e) => salvage_page_layout(
                                        page, &first_err, &second_err, &e,
                                        &mut recovery_notes),
                                }
                            }
                            Err(e) => salvage_page_layout(
                                page, &first_err, &second_err, &e,
                                &mut recovery_notes),
                        }
                    }
                }
            }
        };
        layout.warnings.extend(recovery_notes);
        Ok(layout)
    }

    /// One recovery-strip ask. Strips previously went through
    /// chat_resilient: ctx 16384, predict 6144, grid overlay,
    /// 240s timeout, ladder retries — a strip where the model
    /// rambled per-line generated thousands of tokens and one
    /// owners-manual recovery stage ran 291s (Quick learn
    /// 2026-12-24, GPU pinned 99%). A strip needs a fraction
    /// of that: small ctx/predict, hard timeout, no ladder —
    /// a failed strip just keeps the whole-page text.
    fn chat_strip(&self, page: u32, prompt: &str, png: &[u8],
                  timeout: Duration) -> Result<String, String> {
        let t = std::time::Instant::now();
        let (reply, truncated) = self.chat_with_timeout(
            prompt, png, STRIP_CTX, STRIP_PREDICT, timeout)?;
        crate::progress::log_line(format!(
            "page {page} recovery strip: {}ms, reply {} bytes{}",
            t.elapsed().as_millis(), reply.len(),
            if truncated { " (truncated at predict cap)" } else { "" }));
        Ok(reply)
    }

    /// Transcribe one page region (a column strip or a
    /// coverage-crop area) in chunks, returning blocks with
    /// page-normalized bboxes. Bundle 59c18572: the whole-page
    /// ask on a 3-column card omitted/duplicated columns and
    /// left them as image-only coverage crops; asking one
    /// column at a time is a task the model actually finishes.
    fn transcribe_region(&self, page: u32, image: &image::RgbImage,
                         region: crate::layout::BBox,
                         page_w_pt: f32, page_h_pt: f32,
                         deadline: std::time::Instant)
        -> Result<Vec<crate::layout::Block>, String> {
        use crate::layout::BlockKind;
        let (iw, ih) = (image.width(), image.height());
        // Pad the crop: isolated caption/footer/slogan lines
        // sat flush against the strip edge and the model
        // skipped or truncated them (manual caption+footer,
        // warranty slogan, seeds 99081/57116). Mapping below
        // uses the padded rect, so bboxes stay page-true.
        let pad_x = (iw as f32 * 0.015) as u32;
        let pad_y = ((ih as f32 * region.height() * 0.6) as u32)
            .clamp(24, (ih as f32 * 0.03) as u32);
        let region = crate::layout::BBox {
            x0: (region.x0 - pad_x as f32 / iw as f32).max(0.0),
            y0: (region.y0 - pad_y as f32 / ih as f32).max(0.0),
            x1: (region.x1 + pad_x as f32 / iw as f32).min(1.0),
            y1: (region.y1 + pad_y as f32 / ih as f32).min(1.0),
        };
        let (rx, ry, rw, rh) = region.to_pixels(iw, ih);
        // Chunks no taller than ~1.8x their width so the
        // vision copy stays legible; 6% overlap so a paragraph
        // split across chunks is whole in at least one.
        // Cap at 3 chunks per region: a full-width region
        // otherwise re-asks the whole page in slices
        // (self-test utility-bill took 90s for one page).
        let max_chunks = if crate::progress::quick_tier() { 2 } else { 3 };
        let chunk_h = ((rw as f32 * 1.8) as u32).max(200)
            .max(rh.div_ceil(max_chunks));
        let step = (chunk_h as f32 * 0.94) as u32;
        let mut out: Vec<crate::layout::Block> = Vec::new();
        let mut y = 0u32;
        loop {
            let h = chunk_h.min(rh.saturating_sub(y));
            if h < 40 { break; }
            let crop = image::imageops::crop_imm(
                image, rx, ry + y, rw, h).to_image();
            // Upscale thin/small strips: a 9pt footer line in
            // a short strip is illegible at native size and
            // the model returns nothing for it.
            // Cap strip size: full-width regions arrived at
            // native ~2550px wide, inflating vision tokens.
            // Upscale only thin strips, never past the cap.
            let crop = {
                let mut scale = 1.0f32;
                if crop.width() > 1400 {
                    scale = 1400.0 / crop.width() as f32;
                } else if crop.height() < 320 {
                    scale = (320.0 / crop.height() as f32).min(3.0)
                        .min(1600.0 / crop.width() as f32);
                }
                if (scale - 1.0).abs() > 0.01 {
                    image::imageops::resize(&crop,
                        ((crop.width() as f32 * scale) as u32).max(1),
                        ((crop.height() as f32 * scale) as u32).max(1),
                        image::imageops::FilterType::Triangle)
                } else { crop }
            };
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(crop)
                .write_to(&mut png, image::ImageFormat::Png)
                .map_err(|e| e.to_string())?;
            let prompt = "This image is a cropped strip from a larger \
                scanned page. Transcribe EVERY printed word visible in \
                this strip, verbatim: accents, punctuation and spelling \
                exactly as printed — never add an accent, diacritic or \
                letter the source does not print, and never fix a \
                printed typo. A strip with no printed words (barcode \
                bars, blank margin, artwork) returns an empty blocks \
                list. \
                Reply with ONLY a JSON object {\"blocks\":[...]}. One block \
                per paragraph, heading, list, or filled section bar — \
                NEVER one block per line. Each block: {\"kind\":\"text\" \
                or \"section_bar\" (white/light text on a filled colour \
                band), \"bbox\":[x0,y0,x1,y1] integers 0-1000 relative to \
                THIS strip image, \"text\":\"...\", \"bold\":true/false}. \
                Cover the strip top to bottom; do not skip small print, \
                headers, or footers. Do not invent text that is not \
                printed here; if a word is cut off at the strip edge, \
                OMIT that word entirely — never transcribe a partial \
                word fragment.";
            let Some(timeout) = strip_timeout(
                deadline.saturating_duration_since(std::time::Instant::now()))
            else {
                crate::progress::log_line(format!(
                    "page {page} recovery budget exhausted,                      skipping remaining strip chunks"));
                break;
            };
            let reply = self.chat_strip(page, prompt, &png.into_inner(), timeout)?;
            let aspect = Some((rw as f32 * page_w_pt / iw as f32)
                / (h as f32 * page_h_pt / ih as f32).max(1.0));
            let layout = parse_layout_aspect(&reply, aspect)
                .map_err(|e| format!("strip reply unusable: {e}"))?;
            // Chunk rect in page-normalized coords.
            let (cx0, cx1) = (rx as f32 / iw as f32,
                              (rx + rw) as f32 / iw as f32);
            let (cy0, cy1) = ((ry + y) as f32 / ih as f32,
                              (ry + y + h) as f32 / ih as f32);
            for mut b in layout.blocks {
                if !matches!(b.kind, BlockKind::Text | BlockKind::SectionBar
                    | BlockKind::Table | BlockKind::Badge)
                    || (b.text.trim().is_empty() && b.rows.is_empty()) {
                    continue;
                }
                b.bbox = crate::layout::BBox {
                    x0: cx0 + b.bbox.x0 * (cx1 - cx0),
                    x1: cx0 + b.bbox.x1 * (cx1 - cx0),
                    y0: cy0 + b.bbox.y0 * (cy1 - cy0),
                    y1: cy0 + b.bbox.y1 * (cy1 - cy0),
                };
                // Overlap-zone duplicate of an earlier chunk.
                let norm = b.text.split_whitespace()
                    .collect::<Vec<_>>().join(" ").to_lowercase();
                let dup = !norm.is_empty() && out.iter().any(|o| {
                    let on = o.text.split_whitespace()
                        .collect::<Vec<_>>().join(" ").to_lowercase();
                    on.contains(&norm) || norm.contains(&on)
                });
                if !dup { out.push(b); }
            }
            if y + h >= rh { break; }
            y += step.max(1);
        }
        Ok(out)
    }

    /// Selectable-text recovery: assess the whole-page layout
    /// against the source ink; when a large share of the page
    /// is image-only coverage crop, duplicated, or colliding
    /// (bundle 59c18572, all three Soft-Tex pages), re-ask
    /// per detected column (or per coverage region) and merge.
    /// Good pages pay one assessment and no extra GPU time.
    pub fn recover_page(&self, page: u32, layout: PageLayout,
                        image: &image::RgbImage,
                        page_w_pt: f32, page_h_pt: f32) -> PageLayout {
        if layout.warnings.iter().any(|w| w.contains("SALVAGED page")) {
            return layout;
        }
        let before = crate::repair::assess_page(
            &layout, image, page_w_pt, page_h_pt);
        crate::progress::log_line(format!(
            "page {page} selectable coverage: native_chars={} \
             image_only_area={:.1}% duplicate_text={:.0}% overlaps={} \
             unclaimed_ink={:.0}% missing_lines={:.0}%",
            before.native_chars, before.coverage_area * 100.0,
            before.duplicate_char_frac * 100.0, before.overlap_pairs,
            before.unclaimed_ink_frac * 100.0,
            before.missing_line_frac * 100.0));
        let Some(why) = before.needs_recovery() else {
            return layout;
        };
        crate::progress::log_line(format!(
            "page {page} recovery re-ask: {why}"));
        crate::progress::stage("recovering untranscribed regions");
        let budget_secs = crate::progress::recovery_budget_secs();
        let deadline = std::time::Instant::now()
            + Duration::from_secs(if budget_secs == 0 { 86400 }
                                  else { budget_secs });
        let recovery_start = std::time::Instant::now();
        let recovered = if let Some(columns) = &before.columns {
            let mut strips = Vec::new();
            for (ci, col) in columns.iter().enumerate() {
                match self.transcribe_region(
                    page, image, *col, page_w_pt, page_h_pt, deadline) {
                    Ok(blocks) => {
                        let chars: usize = blocks.iter()
                            .map(|b| b.text.chars().count()).sum();
                        crate::progress::log_line(format!(
                            "page {page} column {} strip: {} block(s), {chars} chars",
                            ci + 1, blocks.len()));
                        strips.push(blocks);
                    }
                    Err(e) => {
                        crate::progress::log_line(format!(
                            "page {page} column {} strip failed: {e}", ci + 1));
                        strips.push(Vec::new());
                    }
                }
            }
            let merged = crate::repair::merge_column_strips(
                &layout, columns, strips);
            // Full-width bands (footer slogan) sit across the
            // columns; no strip owns them, so re-ask those
            // regions directly (seed 99081).
            let wide: Vec<_> = before.coverage_regions.iter()
                .chain(before.unclaimed_regions.iter())
                .copied()
                .filter(|r| r.width() > 0.55 && r.height() <= 0.09)
                .take(if crate::progress::quick_tier() { 1 } else { 2 })
                .collect();
            if wide.is_empty() { merged } else {
                let mut per_region = Vec::new();
                for r in &wide {
                    match self.transcribe_region(
                        page, image, *r, page_w_pt, page_h_pt, deadline) {
                        Ok(b) => per_region.push((*r, b)),
                        Err(e) => crate::progress::log_line(format!(
                            "page {page} wide-band strip failed: {e}")),
                    }
                }
                accept_region_merges(page, merged, per_region,
                    image, page_w_pt, page_h_pt)
            }
        } else {
            // Coverage crops plus unclaimed-ink bands (footnote,
            // footer, omitted lines the crops didn't name).
            let mut regions: Vec<_> = before.coverage_regions.iter()
                .chain(before.unclaimed_regions.iter())
                .copied().filter(|r| r.area() > 0.0025).collect();
            regions.sort_by(|a, b| a.y0.total_cmp(&b.y0));
            regions.dedup_by(|b, a| {
                a.intersection_area(b) > 0.6 * a.area().min(b.area())
            });
            // Missing lines inside a paragraph bbox: re-ask
            // the whole text region in strips.
            if before.missing_line_frac > 0.18 {
                if let Some(tr) = before.text_region {
                    if !regions.iter().any(|r| {
                        r.intersection_area(&tr)
                            > 0.6 * r.area().min(tr.area())
                    }) {
                        regions.push(tr);
                    }
                }
            }
            // Thin header/footer lines first (the owners-manual
            // footer was filtered/truncated away), then largest.
            regions.sort_by(|a, b| {
                let thin = |r: &crate::layout::BBox| r.height() < 0.04;
                thin(b).cmp(&thin(a))
                    .then(b.area().total_cmp(&a.area()))
            });
            // Quick tier: one region only. Two regions x two
            // chunks burned the whole 20s budget on re-asks
            // that were then rejected (54d57e75).
            regions.truncate(
                if crate::progress::quick_tier() { 1 } else { 4 });
            if regions.is_empty() { return layout; }
            let mut per_region = Vec::new();
            for r in &regions {
                match self.transcribe_region(
                    page, image, *r, page_w_pt, page_h_pt, deadline) {
                    Ok(b) => per_region.push((*r, b)),
                    Err(e) => crate::progress::log_line(format!(
                        "page {page} region strip failed: {e}")),
                }
            }
            accept_region_merges(page, layout.clone(), per_region,
                image, page_w_pt, page_h_pt)
        };
        // Dedupe fragments/slabs the strips added before
        // scoring, or overlaps reject a recovery that
        // actually transcribed the missing lines.
        let mut recovered = recovered;
        crate::repair::repair_layout_page(&mut recovered, page_h_pt);
        crate::progress::log_line(format!(
            "page {page} recovery total: {}ms (budget {}s)",
            recovery_start.elapsed().as_millis(), budget_secs));
        let after = crate::repair::assess_page(
            &recovered, image, page_w_pt, page_h_pt);
        crate::progress::log_line(format!(
            "page {page} selectable coverage after recovery: \
             native_chars={} image_only_area={:.1}% duplicate_text={:.0}% overlaps={}",
            after.native_chars, after.coverage_area * 100.0,
            after.duplicate_char_frac * 100.0, after.overlap_pairs));
        if after.score() > before.score() + 4.0
            || after.overlap_pairs > before.overlap_pairs + 2
            || after.duplicate_char_frac
                > before.duplicate_char_frac + 0.02
            || after.native_chars * 2 < before.native_chars {
            let mut layout = layout;
            layout.warnings.push(format!(
                "recovery re-ask ({why}) did not improve the page \
                 (defect score {:.1} -> {:.1}, {} vs {} chars); \
                 whole-page layout kept",
                before.score(), after.score(),
                after.native_chars, before.native_chars));
            return layout;
        }
        recovered.warnings.push(format!(
            "recovery re-ask ({why}): native text {} -> {} chars, \
             image-only area {:.0}% -> {:.0}%",
            before.native_chars, after.native_chars,
            before.coverage_area * 100.0, after.coverage_area * 100.0));
        recovered
    }
}


/// Merge recovery regions one at a time, keeping only merges
/// that do not worsen the page. All-or-nothing acceptance
/// let one fragment-spewing strip reject the whole recovery
/// — caption/footer/slogan gains included — so isolated
/// lines stayed image-only across seeds (manual 83.5% at
/// seeds 99081 and 57116). Each decision is logged.
/// A recovery merge is kept only if it does not make the
/// page more duplicated/colliding, however good its score:
/// seed 58138 utility recovery took overlaps 17 -> 41 and
/// was kept on score, doubling the table by eye.
fn recovery_merge_keep(cur: &crate::repair::PageDefects,
                       after: &crate::repair::PageDefects) -> bool {
    // A merge must earn its place: measurably more native
    // text, less image-only area, or less unclaimed ink,
    // without making the page worse. Merges kept on a
    // slightly-worse score with no gain (owners-manual,
    // form, sideways in bundle 7249c106) only churned the
    // layout; the warranty merge kept at score +1.5 added
    // duplicate column tails.
    recovery_merge_reason(cur, after).is_none()
}

/// Why a recovery merge was rejected (first failing guard),
/// or None when kept — logged with each merge decision so
/// a rejected region explains itself in the bundle.
fn recovery_merge_reason(cur: &crate::repair::PageDefects,
                         after: &crate::repair::PageDefects)
    -> Option<&'static str> {
    let gain = after.native_chars >= cur.native_chars + 8
        || after.coverage_area <= cur.coverage_area - 0.01
        || after.unclaimed_ink_frac <= cur.unclaimed_ink_frac - 0.02;
    if !gain { return Some("no-gain"); }
    if after.score() > cur.score() + 0.5 { return Some("score-worse"); }
    if after.native_chars + 10 < cur.native_chars {
        return Some("chars-lost");
    }
    if after.overlap_pairs > cur.overlap_pairs + 2 {
        return Some("overlaps-grew");
    }
    if after.duplicate_char_frac > cur.duplicate_char_frac + 0.02 {
        return Some("duplicates-grew");
    }
    None
}

fn accept_region_merges(page: u32, base: PageLayout,
                        per_region: Vec<(crate::layout::BBox,
                                         Vec<crate::layout::Block>)>,
                        image: &image::RgbImage,
                        page_w_pt: f32, page_h_pt: f32) -> PageLayout {
    let mut current = base;
    let mut cur = crate::repair::assess_page(
        &current, image, page_w_pt, page_h_pt);
    for (i, (region, blocks)) in per_region.into_iter().enumerate() {
        if blocks.is_empty() {
            crate::progress::log_line(format!(
                "page {page} recovery region {}: no blocks, skipped",
                i + 1));
            continue;
        }
        let mut candidate = crate::repair::merge_region_recovery(
            &current, &[region], blocks);
        crate::repair::repair_layout_page(&mut candidate, page_h_pt);
        let after = crate::repair::assess_page(
            &candidate, image, page_w_pt, page_h_pt);
        let reason = recovery_merge_reason(&cur, &after);
        let keep = reason.is_none();
        crate::progress::log_line(format!(
            "page {page} recovery region {} [{:.2},{:.2},{:.2},{:.2}]:              score {:.1} -> {:.1}, chars {} -> {}, overlaps {} -> {},              dup {:.0}% -> {:.0}% -> {}{}",
            i + 1, region.x0, region.y0, region.x1, region.y1,
            cur.score(), after.score(),
            cur.native_chars, after.native_chars,
            cur.overlap_pairs, after.overlap_pairs,
            cur.duplicate_char_frac * 100.0,
            after.duplicate_char_frac * 100.0,
            if keep { "kept" } else { "rejected" },
            reason.map(|r| format!(" ({r})")).unwrap_or_default()));
        if keep { current = candidate; cur = after; }
    }
    current
}

/// Last-resort page salvage: vision failed three times, but
/// one bad page must never kill the document (Soft-Tex 4p).
/// The page is carried as a single cleaned full-page diagram
/// crop — visually faithful, no invented text — flagged in
/// warnings, NOT checkpointed (pipeline checks the marker),
/// and verification (0% text recall) auto-retries it; a
/// re-run resumes every other page from checkpoint and
/// redoes only this one.
fn salvage_page_layout(
    page: u32, first: &str, second: &str, third: &str,
    notes: &mut Vec<String>,
) -> PageLayout {
    notes.push(format!(
        "SALVAGED page {page}: vision returned no usable layout in \
         three attempts (first: {first}; second: {second}; third: {third}); \
         page carried as a cleaned full-page crop, no text invented; \
         re-run to retry this page (other pages resume from checkpoint)"));
    crate::progress::log_line(format!(
        "vision page {page}: SALVAGED as full-page crop after 3 failed attempts"));
    parse_layout_aspect(
        r#"{"blocks":[{"kind":"diagram","bbox":[0,0,1000,1000]}]}"#, None)
        .expect("synthetic salvage layout parses")
}

/// Failures worth retrying on the recovery ladder: Ollama 5xx
/// (incl. CUDA faults in the runner), connection drops, timeouts.
fn is_transient(err: &str) -> bool {
    if err.contains("cancelled by user") { return false; }
    let e = err.to_ascii_lowercase();
    e.contains("http 5")
        || e.contains("cuda")
        || e.contains("illegal memory")
        || e.contains("connection")
        || e.contains("timed out")
        || e.contains("timeout")
        || e.contains("eof")
        || e.contains("reset")
        || e.contains("broken pipe")
        || e.contains("not json")
        // Context-size 400: next rung's smaller image fits.
        || e.contains("exceeds the available context")
}

/// Downscale a PNG so its longest side is at most `max_dim`,
/// re-encoded as PNG. Layout bboxes are normalized, so a smaller
/// image needs no coordinate adjustment.
fn downscale_png(png: &[u8], max_dim: u32) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(png).map_err(|e| e.to_string())?;
    if img.width() <= max_dim && img.height() <= max_dim {
        return Ok(png.to_vec());
    }
    let small = img.thumbnail(max_dim, max_dim);
    let mut out = std::io::Cursor::new(Vec::new());
    small
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_classification() {
        assert!(is_transient(
            "Ollama vision request failed: HTTP 500 Internal Server Error: \
             CUDA error: an illegal memory access was encountered"));
        assert!(is_transient("Ollama vision request failed: connection reset"));
        assert!(!is_transient(
            "Ollama vision request failed: HTTP 404 Not Found: model not found"));
        // Context-size 400 recovers on the smaller-image rung.
        assert!(is_transient(
            "Ollama vision request failed: HTTP 400 Bad Request: request (9448 tokens) exceeds the available context size (8192 tokens)"));
    }

    #[test]
    fn strip_budget_caps() {
        // Exhausted / nearly exhausted budget skips recovery.
        assert_eq!(strip_timeout(Duration::from_secs(0)), None);
        assert_eq!(strip_timeout(Duration::from_secs(4)), None);
        // Remaining budget bounds the strip timeout.
        assert_eq!(strip_timeout(Duration::from_secs(30)),
                   Some(Duration::from_secs(30)));
        // Hard cap even with budget to spare.
        assert_eq!(strip_timeout(Duration::from_secs(600)),
                   Some(Duration::from_secs(STRIP_TIMEOUT_SECS)));
        // Strip generation caps stay far below whole-page.
        assert!(STRIP_PREDICT <= 2048 && STRIP_CTX <= 8192);
        // Model frees VRAM shortly after work ends, not 10m.
        assert_eq!(KEEP_ALIVE, "60s");
        // Tier budgets: Quick strict, Deep thorough.
        crate::progress::set_recovery_budget_secs(45);
        assert_eq!(crate::progress::recovery_budget_secs(), 45);
        crate::progress::set_recovery_budget_secs(0);
        assert_eq!(strip_timeout(Duration::from_secs(600)),
                   Some(Duration::from_secs(240)));
        crate::progress::set_recovery_budget_secs(
            crate::progress::RECOVERY_BUDGET_DEFAULT_SECS);
    }

    #[test]
    fn recovery_merge_rejects_overlap_growth() {
        // Seed 58138 utility: overlaps 17 -> 41 kept on
        // score alone, table doubled by eye.
        let cur = crate::repair::PageDefects {
            overlap_pairs: 17, native_chars: 463,
            ..Default::default() };
        let worse = crate::repair::PageDefects {
            overlap_pairs: 41, native_chars: 659,
            ..Default::default() };
        assert!(!recovery_merge_keep(&cur, &worse));
        // Real gain (more native text, less image-only)
        // at no worse score: kept.
        let cur2 = crate::repair::PageDefects {
            overlap_pairs: 2, native_chars: 400,
            coverage_area: 0.20, unclaimed_ink_frac: 0.30,
            ..Default::default() };
        let better = crate::repair::PageDefects {
            overlap_pairs: 2, native_chars: 460,
            coverage_area: 0.10, unclaimed_ink_frac: 0.15,
            ..Default::default() };
        assert!(recovery_merge_keep(&cur2, &better));
        // Bundle 7249c106: merges kept with zero char gain
        // and a slightly worse score only churned layout.
        let no_gain = crate::repair::PageDefects {
            overlap_pairs: 2, native_chars: 400,
            coverage_area: 0.20, unclaimed_ink_frac: 0.30,
            ..Default::default() };
        assert!(!recovery_merge_keep(&cur2, &no_gain));
        // Quick caps stay strict.
        assert!(QUICK_PREDICT <= 3072 && QUICK_TIMEOUT_SECS <= 60);
        // Quick tier is the strict budget only.
        crate::progress::set_recovery_budget_secs(
            crate::progress::RECOVERY_BUDGET_QUICK_SECS);
        assert!(crate::progress::quick_tier());
        crate::progress::set_recovery_budget_secs(0);
        assert!(!crate::progress::quick_tier());
        crate::progress::set_recovery_budget_secs(
            crate::progress::RECOVERY_BUDGET_DEFAULT_SECS);
        assert!(!crate::progress::quick_tier());
    }

    #[test]
    fn downscale_shrinks_long_side() {
        let img = image::RgbImage::new(2000, 3000);
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let small = downscale_png(&png.into_inner(), 1152).unwrap();
        let decoded = image::load_from_memory(&small).unwrap();
        assert_eq!(decoded.height(), 1152);
        assert!(decoded.width() <= 1152);
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes { h ^= *b as u64; h = h.wrapping_mul(0x100000001b3); }
    h
}

/// Vision-copy preparation: downscale to <=1600px long side and
/// draw thin magenta measuring lines every 100/1000 units on
/// both axes. The prompt tells the model the grid is an aid,
/// not document content. Layout coordinates are normalized,
/// so the resize needs no adjustment.
fn grid_overlay_png(png: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(png).map_err(|e| e.to_string())?;
    let mut img = img.thumbnail(1600, 1600).to_rgb8();
    let (w, h) = (img.width(), img.height());
    let magenta = image::Rgb([255, 0, 255]);
    for i in 1..10u32 {
        let x = w * i / 10;
        for dx in 0..2u32 {
            if x + dx < w {
                for y in 0..h { img.put_pixel(x + dx, y, magenta); }
            }
        }
        let y = h * i / 10;
        for dy in 0..2u32 {
            if y + dy < h {
                for x in 0..w { img.put_pixel(x, y + dy, magenta); }
            }
        }
    }
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

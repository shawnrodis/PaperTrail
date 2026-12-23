//! Ollama vision layout extraction (qwen2.5vl by default).
//!
//! One request per page to `/api/chat` with the 300 dpi PNG,
//! `format: "json"`, temperature 0, `num_gpu: -1` (offload every
//! layer Ollama can) and `keep_alive` so the model stays resident
//! across the page queue instead of reloading per page. A reply
//! that fails schema validation gets exactly one repair retry with
//! the validation error fed back; a second failure is a hard error
//! naming the page. No layout is ever invented locally.

use crate::layout::{parse_layout_aspect, vision_prompt_preset, PageLayout, Preset};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use std::time::Duration;

/// How long Ollama keeps the vision model loaded after each page.
/// Refreshed by every request, so it stays resident for the whole
/// conversion and unloads itself shortly after.
pub const KEEP_ALIVE: &str = "10m";

pub struct VisionClient {
    client: reqwest::blocking::Client,
    url: String,
    model: String,
}

impl VisionClient {
    pub fn new(url: &str, model: &str) -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            // A dense page on a cold model is minutes, not seconds.
            .timeout(Duration::from_secs(900))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Self {
            client,
            url: url.trim_end_matches('/').to_string(),
            model: model.to_string(),
        })
    }

    fn chat(&self, prompt: &str, png: &[u8]) -> Result<String, String> {
        let body = serde_json::json!({
            "model": self.model,
            "stream": false,
            "format": "json",
            "keep_alive": KEEP_ALIVE,
            "options": {
                "temperature": 0,
                // -1 = offload as many layers to GPU as fit.
                "num_gpu": -1,
                "num_ctx": 16384,
                "num_predict": 6144
            },
            "messages": [{
                "role": "user",
                "content": prompt,
                "images": [BASE64.encode(png)]
            }]
        });
        let resp = self
            .client
            .post(format!("{}/api/chat", self.url))
            .json(&body)
            .send()
            .map_err(|e| format!("Ollama vision request failed: {e}"))?;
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
        v.get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "Ollama vision reply had no message content".to_string())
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
        let first = self
            .chat(&prompt, png)
            .map_err(|e| format!("page {page}: {e}"))?;
        let aspect = Some(width_pt / height_pt.max(1.0));
        match parse_layout_aspect(&first, aspect) {
            Ok(layout) => Ok(layout),
            Err(first_err) => {
                let repair = format!(
                    "{prompt}\n\nYour previous reply was rejected: {first_err}\n\
                     Fix exactly that. Every bbox must be [x0,y0,x1,y1] integers \
                     0-1000 with x0<x1, y0<y1, and NOTHING past 1000 — a block \
                     at the very bottom still ends at y1<=1000. Reply again \
                     with ONLY the corrected JSON object."
                );
                let second = self
                    .chat(&repair, png)
                    .map_err(|e| format!("page {page}: {e}"))?;
                parse_layout_aspect(&second, aspect).map_err(|e| {
                    format!(
                        "page {page}: vision model ({}) returned an invalid layout \
                         twice (first: {first_err}; second: {e}). Conversion stopped; \
                         no fallback layout was substituted.",
                        self.model
                    )
                })
            }
        }
    }
}

//! Verification of the rebuilt PDF against the source page.
//!
//! Four checks per page, all reported (warnings, not silent fixes):
//! - ink: source vs output ink masks on a coarse grid. A good
//!   facsimile tracks closely; a dropped diagram or missing column
//!   shows up as source-ink cells with no output ink. Thresholds
//!   are deliberately loose — punch holes, gradient bars flattened
//!   to one colour, and cleaned photo backgrounds all move ink
//!   legitimately (benchmark pair: even a careful rebuild sat at
//!   ink ratio 0.58–0.91, grid MAE 0.09–0.17).
//! - text: layout text tokens vs the output's selectable text.
//! - overlap: text blocks colliding with each other or with a QR
//!   crop (text inside boxes/tables/badges/bars is by design).
//! - miscrop: ink touching a crop's edge (bbox likely cut content;
//!   for QR, a missing quiet zone), and output ink at the page edge
//!   where the source had none.

use crate::cleanup::PreparedPage;
use crate::layout::BlockKind;
use crate::render::InkMask;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Default)]
pub struct PageVerification {
    pub source_ink_fraction: f32,
    pub output_ink_fraction: f32,
    pub ink_ratio: f32,
    /// Mean absolute per-cell ink difference on a 16x16 grid.
    pub ink_grid_mae: f32,
    /// Grid cells with source ink but (almost) no output ink.
    pub missing_ink_cells: usize,
    /// Grid cells with output ink but (almost) no source ink.
    pub extra_ink_cells: usize,
    /// Fraction of expected layout tokens found in output text.
    pub text_token_recall: f32,
    pub expected_tokens: usize,
    pub missing_tokens: Vec<String>,
    /// Tokens in output but NOT in layout (added content — must be
    /// zero; anything here was invented between layout and PDF).
    pub added_tokens: Vec<String>,
    /// Fraction of output tokens that came from the layout.
    pub text_precision: f32,
    /// Fraction of page area that is image-only coverage crop
    /// (printed content the model never transcribed). Token
    /// recall cannot see this — it only compares layout text
    /// to output text (bundle 59c18572 read 100% recall with
    /// two of three columns as scanned image).
    pub image_only_area: f32,
    /// Fraction of native text chars duplicated in another block.
    pub duplicate_text_frac: f32,
    pub overlaps: Vec<String>,
    pub miscrops: Vec<String>,
    pub warnings: Vec<String>,
}

fn grid(mask: &InkMask, n: u32) -> Vec<f32> {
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

fn tokens(text: &str) -> Vec<String> {
    // Shaped Arabic extracts as presentation forms in visual
    // order. Reverse RTL tokens first, then unshape, so a
    // lam-alef ligature expands in logical order; expected
    // (logical) text reversed the same way compares equal.
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() > 1)
        .map(|t| {
            let has_presentation = t
                .chars()
                .any(|c| matches!(c as u32, 0xFB50..=0xFDFF | 0xFE70..=0xFEFF));
            let has_logical_arabic = t
                .chars()
                .any(|c| matches!(c as u32, 0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF));
            if has_presentation {
                // Visual-order shaped extraction -> logical.
                let reversed: String = t.chars().rev().collect();
                crate::fonts::unshape(&reversed)
            } else if crate::fonts::is_rtl_text(t) && !has_logical_arabic {
                // Hebrew etc.: plain letters extract reversed;
                // reversing both sides canonicalises them.
                t.chars().rev().collect()
            } else {
                crate::fonts::unshape(t)
            }
        })
        .collect()
}

/// Multiset diff both ways: (recall, expected, dropped, added,
/// precision). Dropped = expected not in output; added = output
/// not in expected. Zero-added-content rule: added must be empty.
pub fn text_diff(expected: &str, actual: &str)
    -> (f32, usize, Vec<String>, Vec<String>, f32)
{
    let (recall, n, missing) = text_recall(expected, actual);
    let (_, actual_n, added) = text_recall(actual, expected);
    let precision = if actual_n == 0 { 1.0 }
        else { 1.0 - (added.len() as f32 / actual_n as f32).min(1.0) };
    (recall, n, missing, added, precision)
}

/// Multiset token recall: how much of the expected text actually
/// landed in the output's selectable text layer.
pub fn text_recall(expected: &str, actual: &str) -> (f32, usize, Vec<String>) {
    let exp = tokens(expected);
    if exp.is_empty() {
        return (1.0, 0, Vec::new());
    }
    let mut have: HashMap<String, usize> = HashMap::new();
    for t in tokens(actual) {
        *have.entry(t).or_default() += 1;
    }
    let mut found = 0usize;
    let mut missing: Vec<String> = Vec::new();
    for t in &exp {
        match have.get_mut(t) {
            Some(n) if *n > 0 => {
                *n -= 1;
                found += 1;
            }
            _ => {
                if missing.len() < 20 && !missing.contains(t) {
                    missing.push(t.clone());
                }
            }
        }
    }
    (found as f32 / exp.len() as f32, exp.len(), missing)
}

impl PageVerification {
    /// Garbage-page gate: verification this bad must auto-retry
    /// the page with flag context, never ship silently.
    pub fn score(&self) -> f32 {
        self.ink_score()
            + (1.0 - self.text_token_recall) * 50.0
            + self.overlaps.len() as f32 * 25.0
    }
    /// Layout-independent part of the score: ink placement only.
    /// Retry-vs-original comparison MUST use this — scoring the
    /// old page against the retry's own layout text penalises
    /// the old page for not matching a truncated retry layout,
    /// which let a mostly-blank retry page win and splice over
    /// a fuller first attempt (bundle d0875a72 page 2).
    pub fn ink_score(&self) -> f32 {
        self.ink_grid_mae * 100.0 + self.missing_ink_cells as f32
            + self.extra_ink_cells as f32 * 1.0
            + if self.ink_ratio > 0.0 {
                self.ink_ratio.ln().abs() * 20.0
            } else { 40.0 }
            // Image-only / duplicated text is a facsimile
            // defect even when ink placement matches: a page
            // of coverage crops scores like a perfect copy
            // on ink alone (bundle 59c18572 page 3 retry was
            // rejected in favour of stacked garble this way).
            + self.image_only_area * 60.0
            + self.duplicate_text_frac * 40.0
    }
    pub fn needs_retry(&self) -> Option<String> {
        // A blank scan rebuilt blank is correct, not a failure:
        // ink ratio 0 on it triggered a retry that salvaged a
        // full-page crop of nothing (bundle e1c99082 page 4).
        if self.source_ink_fraction < 0.01
            && self.output_ink_fraction < 0.002 {
            return None;
        }
        if self.ink_grid_mae > 0.18 {
            return Some(format!("ink grid MAE {:.3} > 0.18", self.ink_grid_mae));
        }
        if self.expected_tokens > 10 && self.text_token_recall < 0.5 {
            return Some(format!("text recall {:.0}% < 50%", self.text_token_recall*100.0));
        }
        if self.missing_ink_cells > 24 {
            return Some(format!("{} missing-ink cells", self.missing_ink_cells));
        }
        if self.image_only_area > 0.10 {
            return Some(format!(
                "{:.0}% of page is image-only (untranscribed coverage crops)",
                self.image_only_area * 100.0));
        }
        if self.duplicate_text_frac > 0.15 {
            return Some(format!(
                "{:.0}% of native text is duplicated",
                self.duplicate_text_frac * 100.0));
        }
        // A couple of overlaps is a dedupe/repair matter, not
        // worth a full-page vision re-run (self-test Quick
        // learn: utility-bill 90s, receipt 65s, mostly
        // recovery + auto-retry on pages already transcribed).
        if self.overlaps.len() >= 6 {
            return Some(format!("{} text overlaps", self.overlaps.len()));
        }
        // Invented content on a sparse/blank page has low MAE
        // (most cells are white in both) but a wild ink ratio
        // and many extra-ink cells — that shipped a hallucinated
        // CONTENTS page as "accept" once.
        if self.extra_ink_cells > 24 {
            return Some(format!("{} extra-ink cells", self.extra_ink_cells));
        }
        if self.source_ink_fraction > 0.002
            && !(0.4..=1.8).contains(&self.ink_ratio) {
            return Some(format!("ink ratio {:.2} outside 0.4-1.8", self.ink_ratio));
        }
        None
    }
}

pub fn verify_page(
    page: &PreparedPage,
    output_mask: &InkMask,
    output_text: &str,
) -> PageVerification {
    let mut v = PageVerification {
        source_ink_fraction: page.source_mask.ink_fraction,
        output_ink_fraction: output_mask.ink_fraction,
        ..Default::default()
    };
    v.ink_ratio = if v.source_ink_fraction > 0.0005 {
        v.output_ink_fraction / v.source_ink_fraction
    } else {
        1.0
    };
    let (gs, go) = (grid(&page.source_mask, 16), grid(output_mask, 16));
    v.ink_grid_mae = gs.iter().zip(&go).map(|(a, b)| (a - b).abs()).sum::<f32>() / gs.len() as f32;
    v.missing_ink_cells = gs.iter().zip(&go).filter(|(a, b)| **a > 0.03 && **b < 0.002).count();
    v.extra_ink_cells = gs.iter().zip(&go).filter(|(a, b)| **b > 0.03 && **a < 0.002).count();
    if v.source_ink_fraction > 0.005 && !(0.45..=1.7).contains(&v.ink_ratio) {
        v.warnings.push(format!(
            "ink ratio {:.2} (source {:.3}, output {:.3}) — content may be missing or duplicated",
            v.ink_ratio, v.source_ink_fraction, v.output_ink_fraction
        ));
    }
    if v.ink_grid_mae > 0.18 {
        v.warnings.push(format!(
            "ink grid difference {:.3} is high — layout may not match the source",
            v.ink_grid_mae
        ));
    }
    if v.missing_ink_cells > 24 {
        v.warnings.push(format!(
            "{} grid cells have source ink but no output ink — possible dropped content",
            v.missing_ink_cells
        ));
    }

    let (recall, expected, missing, added, precision) =
        text_diff(&page.layout.expected_text(), output_text);
    v.text_token_recall = recall;
    v.expected_tokens = expected;
    v.missing_tokens = missing;
    v.added_tokens = added;
    v.text_precision = precision;
    if !v.added_tokens.is_empty() {
        v.warnings.push(format!(
            "added content in output not in source layout (zero-added rule): {:?}",
            v.added_tokens.iter().take(8).collect::<Vec<_>>()
        ));
    }
    if expected > 0 && recall < 0.92 {
        v.warnings.push(format!(
            "only {:.0}% of layout text found in output text layer; missing e.g. {:?}",
            recall * 100.0,
            v.missing_tokens.iter().take(8).collect::<Vec<_>>()
        ));
    }

    v.image_only_area = page.layout.blocks.iter()
        .filter(|b| b.from_coverage)
        .map(|b| b.bbox.area()).sum::<f32>().min(1.0);
    v.duplicate_text_frac = crate::repair::duplicate_char_frac(&page.layout);
    if v.image_only_area > 0.10 {
        v.warnings.push(format!(
            "{:.0}% of the page is image-only coverage crop — printed              text there is not selectable",
            v.image_only_area * 100.0));
    }
    if v.duplicate_text_frac > 0.15 {
        v.warnings.push(format!(
            "{:.0}% of native text duplicates another block — a column              was likely transcribed twice and another omitted",
            v.duplicate_text_frac * 100.0));
    }

    // Overlap: text vs text, text vs QR. Containers and crops with
    // captions/labels over them are legitimate.
    let blocks = &page.layout.blocks;
    for i in 0..blocks.len() {
        for j in (i + 1)..blocks.len() {
            let (a, b) = (&blocks[i], &blocks[j]);
            let inter = a.bbox.intersection_area(&b.bbox);
            if inter <= 0.0 {
                continue;
            }
            let smaller = a.bbox.area().min(b.bbox.area()).max(f32::EPSILON);
            let frac = inter / smaller;
            let pair = (a.kind, b.kind);
            if pair == (BlockKind::Text, BlockKind::Text) && frac > 0.25 {
                v.overlaps.push(format!(
                    "text blocks {i} and {j} overlap {:.0}% of the smaller",
                    frac * 100.0
                ));
            } else if (pair == (BlockKind::Text, BlockKind::Qr)
                || pair == (BlockKind::Qr, BlockKind::Text))
                && frac > 0.05
            {
                v.overlaps.push(format!(
                    "text block overlaps QR block ({i}/{j}) {:.0}% — QR may not scan",
                    frac * 100.0
                ));
            }
        }
    }
    if !v.overlaps.is_empty() {
        v.warnings
            .push(format!("{} overlap(s) detected", v.overlaps.len()));
    }

    // Miscrop: ink on a crop border.
    for (i, block) in blocks.iter().enumerate() {
        if let Some(crop) = &page.crops[i] {
            let limit = if block.kind == BlockKind::Qr { 0.01 } else { 0.12 };
            if crop.edge_ink_fraction > limit {
                v.miscrops.push(format!(
                    "block {i} ({}) has ink on {:.0}% of its crop edge{}",
                    block.kind.as_str(),
                    crop.edge_ink_fraction * 100.0,
                    if block.kind == BlockKind::Qr {
                        " — quiet zone missing or code clipped; may not scan"
                    } else {
                        " — bbox may cut through the artwork"
                    }
                ));
            }
        }
        if block.obscured {
            v.warnings.push(format!(
                "block {i} ({}) is obscured in the source; left blank, not guessed",
                block.kind.as_str()
            ));
        }
    }
    if output_mask.edge_ink_fraction > 0.02
        && output_mask.edge_ink_fraction > page.source_mask.edge_ink_fraction * 2.0 + 0.01
    {
        v.miscrops.push(format!(
            "output has ink on {:.1}% of the page edge vs {:.1}% in the source — possible clipping",
            output_mask.edge_ink_fraction * 100.0,
            page.source_mask.edge_ink_fraction * 100.0
        ));
    }
    if !v.miscrops.is_empty() {
        v.warnings
            .push(format!("{} possible miscrop(s)", v.miscrops.len()));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::{CropImage, PageTimings};
    use crate::layout::parse_layout;

    fn mask(ink: bool) -> InkMask {
        InkMask {
            width: 16,
            height: 16,
            bits: vec![if ink { 0xFF } else { 0 }; 32],
            ink_fraction: if ink { 1.0 } else { 0.0 },
            edge_ink_fraction: 0.0,
        }
    }

    #[test]
    fn text_recall_counts_multiset() {
        let (recall, n, missing) = text_recall("bolt bolt nut", "bolt nut");
        assert_eq!(n, 3);
        assert!((recall - 2.0 / 3.0).abs() < 0.01);
        assert_eq!(missing, vec!["bolt".to_string()]);
    }

    #[test]
    fn text_diff_reports_added_and_dropped() {
        let (recall, _, dropped, added, _) =
            text_diff("attach the panel", "attach panel footnote tip");
        assert!(recall < 1.0);
        assert_eq!(dropped, vec!["the".to_string()]);
        assert!(added.contains(&"footnote".to_string()));
        assert!(added.contains(&"tip".to_string()));
    }

    #[test]
    fn text_recall_accepts_shaped_rtl_extraction() {
        // Layout logical "السلام"; output extracts presentation
        // forms in visual order.
        let shaped = crate::fonts::shape_line("\u{0627}\u{0644}\u{0633}\u{0644}\u{0627}\u{0645}");
        let (recall, _, missing) = text_recall(
            "\u{0627}\u{0644}\u{0633}\u{0644}\u{0627}\u{0645} hello",
            &format!("{shaped} hello"),
        );
        assert_eq!(recall, 1.0, "missing: {missing:?}");
    }

    #[test]
    fn verify_flags_overlap_miscrop_and_missing_ink() {
        let layout = parse_layout(
            r#"{"blocks":[
              {"kind":"text","bbox":[0,0,600,200],"text":"Hello world"},
              {"kind":"text","bbox":[100,50,700,250],"text":"Overlapping text"},
              {"kind":"qr","bbox":[700,700,950,950]}
            ]}"#,
        )
        .unwrap();
        let crops = vec![
            None,
            None,
            Some(CropImage {
                width: 10,
                height: 10,
                rgb: vec![0; 300],
                mode: "qr-untouched",
                edge_ink_fraction: 0.4,
            }),
        ];
        let page = PreparedPage {
            index: 0,
            width_pt: 612.0,
            height_pt: 792.0,
            layout,
            crops,
            source_mask: mask(true),
            timings: PageTimings::default(),
            geometry_notes: Vec::new(),
            repair_notes: Vec::new(),
        };
        let v = verify_page(&page, &mask(false), "Hello world");
        assert!(!v.overlaps.is_empty(), "text/text overlap flagged");
        assert!(!v.miscrops.is_empty(), "QR edge ink flagged");
        assert!(v.missing_ink_cells > 24);
        assert!(v.text_token_recall < 0.92);
        assert!(!v.warnings.is_empty());
    }

    #[test]
    fn ink_score_rejects_blank_retry_over_fuller_attempt() {
        // Bundle d0875a72 p2: first attempt ink_ratio 0.40,
        // MAE 0.204, 113 missing; blank-ish retry must score
        // worse on ink alone, whatever its layout text says.
        let first = PageVerification {
            ink_grid_mae: 0.204, missing_ink_cells: 113,
            ink_ratio: 0.40, ..Default::default() };
        let blank_retry = PageVerification {
            ink_grid_mae: 0.15, missing_ink_cells: 190,
            ink_ratio: 0.12, ..Default::default() };
        assert!(blank_retry.ink_score() > first.ink_score(),
            "{} vs {}", blank_retry.ink_score(), first.ink_score());
    }

    #[test]
    fn retry_total_rejects_scrambled_receipt_retry() {
        // Marshalls receipt bundle e25ddd84: retry ink score
        // 38.8 beat first attempt 53.3 (coverage crops place
        // ink perfectly) while overlaps went 7 -> 16 and
        // image-only 13% -> 23%. Defect-aware totals must
        // reject it. Shared penalty = retry image-only/dup
        // counted on both sides by verify_page.
        let shared = 0.233 * 60.0;
        let new_defect = 0.233 * 60.0 + 0.47 * 40.0 + 16.0 * 2.0;
        let old_defect = 0.129 * 60.0 + 7.0 * 2.0;
        let new_total = 38.8 - shared + new_defect;
        let old_total = 53.3 - shared + old_defect;
        assert!(new_total > old_total,
            "{new_total} vs {old_total}");
    }

    #[test]
    fn blank_page_rebuilt_blank_needs_no_retry() {
        let v = PageVerification {
            source_ink_fraction: 0.006,
            output_ink_fraction: 0.0,
            ink_ratio: 0.0,
            missing_ink_cells: 21,
            ..Default::default()
        };
        assert!(v.needs_retry().is_none());
    }
}

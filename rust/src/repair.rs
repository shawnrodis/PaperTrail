//! Deterministic auto-repair of vision layout defects, applied
//! before rebuild (and re-checked by verification afterwards).
//! Repairs never invent content: they remove duplicates the model
//! emitted twice, drop a text block wholly contained in an
//! identical larger one, shrink an absurd font size to its bbox,
//! and split a text block that overlaps a QR code by moving the
//! text bbox off the code when it only grazes it. Anything that
//! cannot be repaired safely stays and is flagged by verification.

use crate::layout::{BlockKind, PageLayout};

fn norm_text(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Repair in place; returns human-readable repair notes (also
/// appended to layout warnings by the caller).
pub fn repair_layout(layout: &mut PageLayout) -> Vec<String> {
    repair_layout_page(layout, 792.0)
}

/// As `repair_layout`, with the real page height for font/pitch
/// maths (a 397pt landscape card is not Letter: assuming 792
/// let 10pt text keep a 6pt slot).
pub fn repair_layout_page(layout: &mut PageLayout, page_h_pt: f32) -> Vec<String> {
    let mut notes = Vec::new();

    // 0. Zero-added-content audit: placeholders for obscured text
    //    ([?], [illegible], ...) never belong in the document —
    //    obscured is flagged in the report only. Strip them; drop
    //    blocks that were nothing but a placeholder/annotation.
    const PLACEHOLDERS: &[&str] = &["[?]", "[illegible]", "[unreadable]",
        "[obscured]", "[text illegible]", "(illegible)", "�"];
    for block in layout.blocks.iter_mut() {
        for ph in PLACEHOLDERS {
            if block.text.contains(ph) {
                block.text = block.text.replace(ph, "").trim().to_string();
                notes.push(format!(
                    "auto-repair: stripped added placeholder {ph} from {} block (obscured belongs in the report, not the document)",
                    block.kind.as_str()));
            }
        }
        for row in block.rows.iter_mut() {
            for cell in row.iter_mut() {
                for ph in PLACEHOLDERS {
                    if cell.contains(ph) {
                        *cell = cell.replace(ph, "").trim().to_string();
                    }
                }
            }
        }
    }
    let before = layout.blocks.len();
    layout.blocks.retain(|b| !(b.kind == BlockKind::Text
        && b.text.trim().is_empty() && !b.obscured));
    if layout.blocks.len() < before {
        notes.push(format!(
            "auto-repair: dropped {} empty/placeholder-only text block(s)",
            before - layout.blocks.len()));
    }

    // 1. Exact/near duplicates: same kind, same text, bboxes
    //    overlapping >60% of the smaller. Keep the larger bbox.
    let mut drop = vec![false; layout.blocks.len()];
    for i in 0..layout.blocks.len() {
        if drop[i] {
            continue;
        }
        for j in (i + 1)..layout.blocks.len() {
            if drop[j] {
                continue;
            }
            let (a, b) = (&layout.blocks[i], &layout.blocks[j]);
            if (a.kind != b.kind && !(a.kind.is_crop() && b.kind.is_crop())) || a.obscured || b.obscured {
                continue;
            }
            let same_text = !a.text.trim().is_empty()
                && norm_text(&a.text) == norm_text(&b.text);
            let same_crop = a.kind.is_crop();
            if !same_text && !same_crop {
                continue;
            }
            let inter = a.bbox.intersection_area(&b.bbox);
            let smaller = a.bbox.area().min(b.bbox.area()).max(f32::EPSILON);
            if inter / smaller > if a.kind.is_crop() { 0.35 } else { 0.6 } {
                let victim = if a.bbox.area() >= b.bbox.area() { j } else { i };
                drop[victim] = true;
                notes.push(format!(
                    "auto-repair: dropped duplicate {} block {victim} (same content as block {})",
                    a.kind.as_str(),
                    if victim == i { j } else { i }
                ));
                if victim == i {
                    break;
                }
            }
        }
    }
    if drop.iter().any(|d| *d) {
        let mut idx = 0;
        layout.blocks.retain(|_| {
            let keep = !drop[idx];
            idx += 1;
            keep
        });
    }

    // 2. Text grazing a QR code: shrink the text bbox off the code
    //    (only when the overlap is a graze, <40% of the text area;
    //    a text block mostly over a QR is left for verification).
    let qr_boxes: Vec<_> = layout
        .blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Qr)
        .map(|b| b.bbox)
        .collect();
    for block in layout.blocks.iter_mut() {
        if block.kind != BlockKind::Text {
            continue;
        }
        for qr in &qr_boxes {
            let inter = block.bbox.intersection_area(qr);
            if inter <= 0.0 || inter / block.bbox.area().max(f32::EPSILON) > 0.4 {
                continue;
            }
            // Push the nearest text edge out of the QR box.
            let overlaps_x = block.bbox.x0 < qr.x1 && block.bbox.x1 > qr.x0;
            let overlaps_y = block.bbox.y0 < qr.y1 && block.bbox.y1 > qr.y0;
            if overlaps_x && overlaps_y {
                if block.bbox.x0 < qr.x0 && block.bbox.x1 > qr.x0 {
                    block.bbox.x1 = qr.x0;
                } else if block.bbox.x1 > qr.x1 && block.bbox.x0 < qr.x1 {
                    block.bbox.x0 = qr.x1;
                } else if block.bbox.y0 < qr.y0 && block.bbox.y1 > qr.y0 {
                    block.bbox.y1 = qr.y0;
                } else if block.bbox.y1 > qr.y1 && block.bbox.y0 < qr.y1 {
                    block.bbox.y0 = qr.y1;
                }
                notes.push(
                    "auto-repair: moved text bbox off QR code it grazed".to_string(),
                );
            }
        }
    }

    // 2b. Oversized / wordy badges: a badge is a SMALL marker.
    //     The EONJOE seals came back as giant green ellipses
    //     labelled SAFE/DISHWASHER because the model boxed the
    //     whole seal as a badge. A badge covering >1.2% of the
    //     page (or >18% in either axis) is artwork: convert to
    //     a diagram crop so the original seal is carried over.
    //     A badge with a sentence is plain text.
    for block in layout.blocks.iter_mut() {
        if block.kind != BlockKind::Badge { continue; }
        let words = block.text.split_whitespace().count();
        if block.text.chars().count() > 24 || words > 3 {
            block.kind = BlockKind::Text;
            block.fill = None; block.shape = None;
            notes.push("auto-repair: wordy badge converted to text".into());
        } else if block.bbox.area() > 0.012
            || block.bbox.width() > 0.18 || block.bbox.height() > 0.18 {
            block.kind = BlockKind::Diagram;
            block.text.clear(); block.fill = None; block.shape = None;
            notes.push(format!(
                "auto-repair: oversized badge ({:.0}% of page) converted to diagram crop — seals/icons are artwork, not badges",
                block.bbox.area() * 100.0));
        }
    }

    // 2c. Cell-less table = mislabelled panel container.
    for block in layout.blocks.iter_mut() {
        if block.kind == BlockKind::Table && block.rows.iter().all(|r| r.iter().all(|c| c.trim().is_empty())) {
            block.kind = BlockKind::Box;
            if block.stroke.is_none() { block.stroke = block.fill; }
            block.fill = None;
            notes.push("auto-repair: cell-less table converted to panel box (border drawn)".into());
        }
    }
    // 3. Absurd font sizes: a reported size whose line height
    //    exceeds the bbox slot by >2.5x would bury neighbouring
    //    blocks; clamp to the slot, using the real page height.
    for block in layout.blocks.iter_mut() {
        if let Some(fs) = block.font_size_pt {
            let lines = block.text.lines().count().max(1) as f32;
            let slot_pt = block.bbox.height() * page_h_pt / lines;
            if slot_pt > 4.0 && fs > slot_pt * 1.15 {
                block.font_size_pt = Some((slot_pt * 0.85).clamp(3.0, 144.0));
                notes.push(format!(
                    "auto-repair: clamped {} font size {fs:.0}pt to bbox slot",
                    block.kind.as_str()
                ));
            }
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::parse_layout;

    #[test]
    fn strips_added_placeholders() {
        let mut l = parse_layout(
            r#"{"blocks":[
              {"kind":"text","bbox":[100,100,900,200],"text":"Serial [?] number"},
              {"kind":"text","bbox":[100,300,900,400],"text":"[illegible]"}
            ]}"#).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks.len(), 1);
        assert_eq!(l.blocks[0].text, "Serial  number");
        assert!(!notes.is_empty());
    }

    #[test]
    fn drops_duplicate_text_and_crop_blocks() {
        let mut l = parse_layout(
            r#"{"blocks":[
              {"kind":"text","bbox":[100,100,900,200],"text":"Attach the panel"},
              {"kind":"text","bbox":[110,105,890,195],"text":"Attach  the panel"},
              {"kind":"diagram","bbox":[100,300,500,600]},
              {"kind":"diagram","bbox":[105,305,495,595]},
              {"kind":"text","bbox":[100,700,900,760],"text":"Different line"}
            ]}"#,
        )
        .unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks.len(), 3, "notes: {notes:?}");
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn moves_text_off_qr_and_clamps_font() {
        let mut l = parse_layout(
            r#"{"blocks":[
              {"kind":"text","bbox":[100,100,760,140],"text":"Scan me","font_size_pt":90},
              {"kind":"qr","bbox":[700,80,950,330]}
            ]}"#,
        )
        .unwrap();
        let notes = repair_layout(&mut l);
        assert!(l.blocks[0].bbox.x1 <= 0.7 + f32::EPSILON);
        assert!(l.blocks[0].font_size_pt.unwrap() < 90.0);
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn oversized_badge_becomes_diagram() {
        // EONJOE seal: badge bbox 130x200/1000 = 2.6% of page.
        let mut l = parse_layout(
            r##"{"blocks":[
              {"kind":"badge","bbox":[200,200,330,400],"text":"SAFE","fill":"#66cc66","shape":"ellipse"},
              {"kind":"badge","bbox":[100,100,140,140],"text":"A","fill":"#000000"}
            ]}"##).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks[0].kind, BlockKind::Diagram);
        assert!(l.blocks[0].text.is_empty());
        assert_eq!(l.blocks[1].kind, BlockKind::Badge);
        assert!(!notes.is_empty());
    }

    #[test]
    fn bundle_flaws_dedupe_and_panel() {
        // EONJOE bundle: duplicate seals after ink-snap, cell-less tables.
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"diagram","bbox":[69,191,208,388]},
          {"kind":"diagram","bbox":[31,182,173,436]},
          {"kind":"table","bbox":[0,130,596,855],"rows":[]},
          {"kind":"image","bbox":[75,503,199,688],"text":"Prohibit microwave heating"}
        ]}"#).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks.iter().filter(|b| b.kind==BlockKind::Diagram).count(), 1, "{notes:?}");
        assert!(l.blocks.iter().any(|b| b.kind==BlockKind::Box));
    }
    #[test]
    fn clean_layout_untouched() {
        let mut l = parse_layout(
            r#"{"blocks":[{"kind":"text","bbox":[100,100,900,200],"text":"Hello","font_size_pt":11}]}"#,
        )
        .unwrap();
        assert!(repair_layout(&mut l).is_empty());
        assert_eq!(l.blocks.len(), 1);
    }
}

// ------------------------------------------------------------ ink snap
//
// The vision model sometimes returns an invented grid instead of
// measured boxes (EONJOE card, 596x397 landscape: text lines at a
// uniform 15/1000 pitch = 6pt for 10pt text, columns at x
// 100-596 / 700-1000 while the real cards sit at 35-485 /
// 525-965). The source raster knows where the ink actually is,
// so layout boxes are snapped to it deterministically:
//   - section bars -> filled colour bands
//   - boxes -> long border lines enclosing the model centre
//   - diagrams/images -> connected ink components
//   - suspicious text clusters (line pitch far below the font
//     size) -> real ink line bands in the same column, in order
// Snapping only moves boxes; it never invents or drops content.

use crate::layout::BBox;
use image::RgbImage;

fn lum(p: [u8; 3]) -> u32 {
    (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000
}
fn is_dark(p: [u8; 3]) -> bool { lum(p) < 130 }
fn is_coloured(p: [u8; 3]) -> bool {
    let mx = p.iter().max().copied().unwrap_or(0) as i32;
    let mn = p.iter().min().copied().unwrap_or(0) as i32;
    mx - mn > 45 && lum(p) < 225
}
fn is_ink_any(p: [u8; 3]) -> bool { lum(p) < 200 || is_coloured(p) }

struct Band { y0: f32, y1: f32, x0: f32, x1: f32 }

/// Row bands of pixels matching `pred` inside x range [xa,xb]
/// (normalized), with per-band ink x extent. Rows need at least
/// `min_frac` of the range width matching; gaps up to
/// `gap_frac` of height are merged.
fn row_bands(img: &RgbImage, xa: f32, xb: f32, pred: fn([u8;3]) -> bool,
             min_frac: f32, gap_frac: f32) -> Vec<Band> {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let (x_lo, x_hi) = ((xa * w) as u32, ((xb * w) as u32).min(img.width()));
    if x_hi <= x_lo || img.height() == 0 { return Vec::new(); }
    let step = 2u32;
    let min_count = ((x_hi - x_lo) as f32 * min_frac / step as f32).max(1.0);
    let mut rows: Vec<Option<(u32, u32)>> = Vec::with_capacity(img.height() as usize);
    for y in 0..img.height() {
        let (mut count, mut mn, mut mx) = (0u32, u32::MAX, 0u32);
        let mut x = x_lo;
        while x < x_hi {
            if pred(img.get_pixel(x, y).0) {
                count += 1; mn = mn.min(x); mx = mx.max(x);
            }
            x += step;
        }
        rows.push(if count as f32 >= min_count { Some((mn, mx)) } else { None });
    }
    let gap = (h * gap_frac) as usize;
    let mut bands = Vec::new();
    let mut y = 0usize;
    while y < rows.len() {
        if rows[y].is_none() { y += 1; continue; }
        let start = y;
        let (mut mn, mut mx) = rows[y].unwrap();
        let mut last = y;
        let mut g = 0usize;
        while y < rows.len() {
            match rows[y] {
                Some((a, b)) => { mn = mn.min(a); mx = mx.max(b); last = y; g = 0; }
                None => { g += 1; if g > gap { break; } }
            }
            y += 1;
        }
        bands.push(Band {
            y0: start as f32 / h, y1: (last + 1) as f32 / h,
            x0: mn as f32 / w, x1: (mx + step) as f32 / w,
        });
        y = last + 1;
    }
    bands
}

/// Long straight lines: columns/rows where ink covers at least
/// `min_frac` of the page dimension, grouped into line positions
/// (normalized centres). Used for box borders.
fn line_positions(img: &RgbImage, vertical: bool, min_frac: f32) -> Vec<f32> {
    let (w, h) = (img.width(), img.height());
    let (n, m) = if vertical { (w, h) } else { (h, w) };
    let step = 2u32;
    let mut hits = vec![false; n as usize];
    for i in 0..n {
        // Longest CONTIGUOUS ink run: a border is one unbroken
        // line, while text rows / bars stack up separated ink
        // in the same column and must not qualify.
        let (mut run, mut best) = (0u32, 0u32);
        let mut j = 0;
        while j < m {
            let p = if vertical { img.get_pixel(i, j).0 } else { img.get_pixel(j, i).0 };
            if is_ink_any(p) { run += 1; best = best.max(run); }
            else { run = 0; }
            j += step;
        }
        hits[i as usize] = best as f32 >= m as f32 * min_frac / step as f32;
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < hits.len() {
        if !hits[i] { i += 1; continue; }
        let start = i;
        while i < hits.len() && hits[i] { i += 1; }
        out.push((start + i) as f32 / 2.0 / n as f32);
    }
    out
}

/// Connected ink components (bbox + pixel count) on a 2x
/// downsampled mask, largest first.
fn ink_components(img: &RgbImage) -> Vec<(BBox, usize)> {
    let step = 2u32;
    let (gw, gh) = ((img.width() / step).max(1), (img.height() / step).max(1));
    let mut mask = vec![false; (gw * gh) as usize];
    for gy in 0..gh {
        for gx in 0..gw {
            mask[(gy * gw + gx) as usize] =
                is_ink_any(img.get_pixel(gx * step, gy * step).0);
        }
    }
    let mut seen = vec![false; mask.len()];
    let mut comps = Vec::new();
    for start in 0..mask.len() {
        if !mask[start] || seen[start] { continue; }
        let (mut mnx, mut mny, mut mxx, mut mxy, mut count) =
            (u32::MAX, u32::MAX, 0u32, 0u32, 0usize);
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(idx) = stack.pop() {
            let (x, y) = ((idx as u32) % gw, (idx as u32) / gw);
            mnx = mnx.min(x); mny = mny.min(y);
            mxx = mxx.max(x); mxy = mxy.max(y);
            count += 1;
            for (nx, ny) in [(x.wrapping_sub(1), y), (x + 1, y),
                             (x, y.wrapping_sub(1)), (x, y + 1)] {
                if nx < gw && ny < gh {
                    let nidx = (ny * gw + nx) as usize;
                    if mask[nidx] && !seen[nidx] {
                        seen[nidx] = true;
                        stack.push(nidx);
                    }
                }
            }
        }
        comps.push((BBox {
            x0: mnx as f32 / gw as f32, y0: mny as f32 / gh as f32,
            x1: (mxx + 1) as f32 / gw as f32, y1: (mxy + 1) as f32 / gh as f32,
        }, count));
    }
    comps.sort_by_key(|c| std::cmp::Reverse(c.1));
    comps
}

/// Snap layout boxes to source ink. `page_h_pt` is the real page
/// height (font/pitch maths must not assume Letter).
pub fn snap_layout_to_ink(layout: &mut PageLayout, img: &RgbImage,
                          page_w_pt: f32, page_h_pt: f32) -> Vec<String> {
    let mut notes = Vec::new();
    if img.width() < 50 || img.height() < 50 { return notes; }

    // Section bars: filled colour bands, assigned in order.
    // Side-by-side bars share rows, so each colour band is
    // split into x segments by column projection within it.
    let mut bar_bands: Vec<Band> = Vec::new();
    for band in row_bands(img, 0.0, 1.0, is_coloured, 0.18, 0.002) {
        if !(0.02..=0.14).contains(&(band.y1 - band.y0)) { continue; }
        let (w, h) = (img.width(), img.height());
        let (y_lo, y_hi) = ((band.y0 * h as f32) as u32,
                            ((band.y1 * h as f32) as u32).min(h));
        let mut x = 0u32;
        while x < w {
            let col_hit = |x: u32| {
                let mut c = 0u32;
                let mut y = y_lo;
                while y < y_hi {
                    if is_coloured(img.get_pixel(x, y).0) { c += 1; }
                    y += 2;
                }
                c as f32 > (y_hi - y_lo) as f32 * 0.3
            };
            if !col_hit(x) { x += 2; continue; }
            let start = x;
            let mut gap = 0u32;
            while x < w {
                if col_hit(x) { gap = 0; } else {
                    gap += 2;
                    if gap > w / 50 { break; }
                }
                x += 2;
            }
            let end = x.saturating_sub(gap);
            if (end - start) as f32 / w as f32 > 0.18 {
                bar_bands.push(Band {
                    y0: band.y0, y1: band.y1,
                    x0: start as f32 / w as f32,
                    x1: end as f32 / w as f32,
                });
            }
        }
    }
    let bar_idx: Vec<usize> = layout.blocks.iter().enumerate()
        .filter(|(_, b)| b.kind == BlockKind::SectionBar)
        .map(|(i, _)| i).collect();
    if !bar_bands.is_empty() && bar_bands.len() >= bar_idx.len() {
        // Pair each bar with the nearest band by centre distance.
        let mut used = vec![false; bar_bands.len()];
        for &bi in &bar_idx {
            let c = layout.blocks[bi].bbox;
            let (cx, cy) = ((c.x0 + c.x1) / 2.0, (c.y0 + c.y1) / 2.0);
            let best = bar_bands.iter().enumerate()
                .filter(|(i, _)| !used[*i])
                .min_by_key(|(_, b)| {
                    let d = ((b.x0 + b.x1) / 2.0 - cx).powi(2)
                        + ((b.y0 + b.y1) / 2.0 - cy).powi(2);
                    (d * 1e6) as i64
                });
            if let Some((i, b)) = best {
                used[i] = true;
                let old = layout.blocks[bi].bbox;
                layout.blocks[bi].bbox = BBox { x0: b.x0, y0: b.y0, x1: b.x1, y1: b.y1 };
                if (old.x0 - b.x0).abs() > 0.02 || (old.y0 - b.y0).abs() > 0.02 {
                    notes.push(format!(
                        "ink-snap: section_bar {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}]",
                        old.x0, old.y0, old.x1, old.y1, b.x0, b.y0, b.x1, b.y1));
                }
            }
        }
    }

    // Boxes: nearest enclosing rectangle from long border lines.
    let vlines = line_positions(img, true, 0.28);
    let hlines = line_positions(img, false, 0.18);
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        if block.kind != BlockKind::Box { continue; }
        let c = block.bbox;
        let (cx, cy) = ((c.x0 + c.x1) / 2.0, (c.y0 + c.y1) / 2.0);
        let left = vlines.iter().filter(|&&x| x < cx).max_by(|a, b| a.total_cmp(b));
        let right = vlines.iter().filter(|&&x| x > cx).min_by(|a, b| a.total_cmp(b));
        let top = hlines.iter().filter(|&&y| y < cy).max_by(|a, b| a.total_cmp(b));
        let bottom = hlines.iter().filter(|&&y| y > cy).min_by(|a, b| a.total_cmp(b));
        if let (Some(&x0), Some(&x1), Some(&y0), Some(&y1)) = (left, right, top, bottom) {
            if x1 - x0 > 0.08 && y1 - y0 > 0.08 {
                if (c.x0 - x0).abs() > 0.015 || (c.x1 - x1).abs() > 0.015
                    || (c.y0 - y0).abs() > 0.015 || (c.y1 - y1).abs() > 0.015 {
                    notes.push(format!(
                        "ink-snap: box {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{x0:.3},{y0:.3},{x1:.3},{y1:.3}]",
                        c.x0, c.y0, c.x1, c.y1));
                }
                block.bbox = BBox { x0, y0, x1, y1 };
            }
        }
    }

    // Diagrams/images: nearest sizeable ink component that is not
    // a bar/box frame (those span most of the page).
    let comps: Vec<BBox> = ink_components(img).into_iter()
        .map(|(b, _)| b)
        .filter(|b| b.area() > 0.0015 && b.area() < 0.22
            && b.width() < 0.62 && b.height() < 0.62)
        .collect();
    let mut used_comp = vec![false; comps.len()];
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        if !matches!(block.kind, BlockKind::Diagram | BlockKind::Image) { continue; }
        let c = block.bbox;
        let (cx, cy) = ((c.x0 + c.x1) / 2.0, (c.y0 + c.y1) / 2.0);
        let best = comps.iter().enumerate()
            .filter(|(i, _)| !used_comp[*i])
            .map(|(i, b)| {
                let d = ((b.x0 + b.x1) / 2.0 - cx).powi(2)
                    + ((b.y0 + b.y1) / 2.0 - cy).powi(2);
                (i, d - c.intersection_area(b))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, score)) = best {
            if score < 0.09 {
                used_comp[i] = true;
                let b = comps[i];
                if (c.x0 - b.x0).abs() > 0.02 || (c.y0 - b.y0).abs() > 0.02
                    || (c.x1 - b.x1).abs() > 0.02 || (c.y1 - b.y1).abs() > 0.02 {
                    notes.push(format!(
                        "ink-snap: {} {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}]",
                        block.kind.as_str(), c.x0, c.y0, c.x1, c.y1,
                        b.x0, b.y0, b.x1, b.y1));
                }
                block.bbox = b;
            }
        }
    }

    // Text clusters with impossible pitch: consecutive text
    // blocks in one column whose line pitch is far below their
    // font size are on an invented grid. Reassign them, in
    // order, to real dark-ink line bands in that column.
    // Column split at the widest low-ink vertical gutter.
    let gutter = {
        // Widest near-empty vertical strip in the middle of the
        // page by column ink projection.
        let (w, h) = (img.width(), img.height());
        let mut empty = vec![false; w as usize];
        for x in 0..w {
            let mut count = 0u32;
            let mut y = 0;
            while y < h {
                if is_ink_any(img.get_pixel(x, y).0) { count += 1; }
                y += 2;
            }
            empty[x as usize] = (count as f32) < h as f32 * 0.01;
        }
        let (mut best_mid, mut best_w) = (0.5f32, 0.0f32);
        let mut x = (w as f32 * 0.2) as usize;
        let x_end = (w as f32 * 0.8) as usize;
        while x < x_end {
            if !empty[x] { x += 1; continue; }
            let start = x;
            while x < x_end && empty[x] { x += 1; }
            let width = (x - start) as f32 / w as f32;
            if width > best_w {
                best_w = width;
                best_mid = (start + x) as f32 / 2.0 / w as f32;
            }
        }
        if best_w > 0.015 { Some(best_mid) } else { None }
    };
    let columns: Vec<(f32, f32)> = match gutter {
        Some(g) => vec![(0.0, g), (g, 1.0)],
        None => vec![(0.0, 1.0)],
    };
    for &(xa, xb) in &columns {
        // Text blocks whose centre sits in this column, in order.
        let mut idx: Vec<usize> = layout.blocks.iter().enumerate()
            .filter(|(_, b)| b.kind == BlockKind::Text && !b.obscured
                && !b.text.trim().is_empty())
            .filter(|(_, b)| {
                let cx = (b.bbox.x0 + b.bbox.x1) / 2.0;
                cx >= xa && cx < xb
            })
            .map(|(i, _)| i).collect();
        idx.sort_by(|&a, &b| layout.blocks[a].bbox.y0
            .total_cmp(&layout.blocks[b].bbox.y0));
        // Clusters of >=3 blocks with tight, uniform pitch.
        let mut clusters: Vec<Vec<usize>> = Vec::new();
        for &bi in &idx {
            let join = clusters.last().and_then(|c: &Vec<usize>| c.last())
                .map(|&prev| {
                    let (a, b) = (&layout.blocks[prev], &layout.blocks[bi]);
                    let pitch_pt = (b.bbox.y0 - a.bbox.y0) * page_h_pt;
                    let font = b.font_size_pt.or(a.font_size_pt).unwrap_or(10.0);
                    pitch_pt > 0.0 && pitch_pt < font * 1.05
                        && (a.bbox.x0 - b.bbox.x0).abs() < 0.05
                }).unwrap_or(false);
            if join { clusters.last_mut().unwrap().push(bi); }
            else { clusters.push(vec![bi]); }
        }
        for cluster in clusters.into_iter().filter(|c| c.len() >= 3) {
            // Estimated printed lines per block: explicit breaks,
            // else wrap estimate at the column text width.
            let col_w_pt = (xb - xa) * page_w_pt;
            let est_lines: Vec<usize> = cluster.iter().map(|&bi| {
                let b = &layout.blocks[bi];
                let explicit = b.text.lines().count();
                if explicit > 1 { return explicit; }
                let font = b.font_size_pt.unwrap_or(10.0);
                let text_w = b.text.chars().count() as f32 * font * 0.48;
                ((text_w / (col_w_pt * 0.86)).ceil() as usize).max(1)
            }).collect();
            let total_lines: usize = est_lines.iter().sum();
            // Real text bands in this column.
            let bands: Vec<Band> = row_bands(img, xa, xb, is_dark, 0.012, 0.0015)
                .into_iter()
                .filter(|b| {
                    let h_pt = (b.y1 - b.y0) * page_h_pt;
                    (4.0..=30.0).contains(&h_pt) && b.x1 - b.x0 > 0.03
                }).collect();
            if std::env::var("PT_SNAP_DEBUG").is_ok() {
                eprintln!("snap-debug col [{xa:.3},{xb:.3}] cluster {cluster:?} est {est_lines:?} total {total_lines} bands {} {:?}",
                    bands.len(), bands.iter().map(|b| (b.y0, b.y1)).collect::<Vec<_>>());
            }
            // Candidate bands: all text bands in the column
            // except those inside a section bar. When the
            // cluster is every text block in the column, it
            // owns all of them (estimated wrap counts are too
            // unreliable to choose a subsequence by); otherwise
            // bands after the previous non-cluster text block.
            let bar_ranges: Vec<(f32, f32)> = layout.blocks.iter()
                .filter(|b| b.kind == BlockKind::SectionBar)
                .map(|b| (b.bbox.y0, b.bbox.y1)).collect();
            let cluster_set: std::collections::HashSet<usize> =
                cluster.iter().copied().collect();
            let prev_y = idx.iter()
                .filter(|i| !cluster_set.contains(i))
                .map(|&i| layout.blocks[i].bbox.y1)
                .filter(|&y| y < layout.blocks[cluster[0]].bbox.y0 + 0.05)
                .fold(0.0f32, f32::max);
            let cand: Vec<&Band> = bands.iter()
                .filter(|b| !bar_ranges.iter()
                    .any(|&(y0, y1)| b.y0 >= y0 - 0.01 && b.y1 <= y1 + 0.01))
                .filter(|b| prev_y == 0.0 || b.y0 > prev_y)
                .collect();
            // Distribute candidate bands: one per block, extras
            // to the longest blocks (they wrapped to more lines).
            let (sub_owned, lines_per_block): (Vec<Band>, Vec<usize>) =
                if cand.len() >= cluster.len()
                    && cand.len() <= cluster.len() * 2 + 4 {
                    let mut lines = vec![1usize; cluster.len()];
                    let mut extra = cand.len() - cluster.len();
                    while extra > 0 {
                        let pick = (0..cluster.len()).max_by_key(|&ci| {
                            let chars = layout.blocks[cluster[ci]]
                                .text.chars().count();
                            chars / lines[ci]
                        }).unwrap();
                        lines[pick] += 1;
                        extra -= 1;
                    }
                    (cand.iter().map(|b| Band {
                        y0: b.y0, y1: b.y1, x0: b.x0, x1: b.x1,
                    }).collect(), lines)
                } else {
                    if bands.len() < total_lines { continue; }
                    let font = cluster.iter()
                        .filter_map(|&bi| layout.blocks[bi].font_size_pt)
                        .next().unwrap_or(10.0);
                    let mut best: Option<(f32, usize)> = None;
                    for start in 0..=(bands.len() - total_lines) {
                        let sub = &bands[start..start + total_lines];
                        let pitches: Vec<f32> = sub.windows(2)
                            .map(|w| (w[1].y0 - w[0].y0) * page_h_pt).collect();
                        if pitches.iter().any(|&p| p < font * 0.9 || p > font * 4.2) {
                            continue;
                        }
                        let mean = pitches.iter().sum::<f32>()
                            / pitches.len().max(1) as f32;
                        let var = pitches.iter()
                            .map(|p| (p - mean).powi(2)).sum::<f32>()
                            / pitches.len().max(1) as f32;
                        let band_h = sub.iter()
                            .map(|b| (b.y1 - b.y0) * page_h_pt)
                            .sum::<f32>() / sub.len() as f32;
                        let score = (var.sqrt() / mean.max(1.0)).min(0.6)
                            + ((band_h - font * 0.95).abs() / font) * 0.5;
                        if best.map_or(true, |(bs, _)| score < bs) {
                            best = Some((score, start));
                        }
                    }
                    let Some((score, start)) = best else { continue };
                    if score > 0.85 { continue; }
                    (bands[start..start + total_lines].iter().map(|b| Band {
                        y0: b.y0, y1: b.y1, x0: b.x0, x1: b.x1,
                    }).collect(), est_lines.clone())
                };
            let total_lines = sub_owned.len();
            let est_lines = lines_per_block;
            let sub = &sub_owned[..];
            let font = cluster.iter()
                .filter_map(|&bi| layout.blocks[bi].font_size_pt)
                .next().unwrap_or(10.0);
            let mut li = 0usize;
            for (ci, &bi) in cluster.iter().enumerate() {
                let n = est_lines[ci];
                let first = &sub[li];
                let last = &sub[li + n - 1];
                let pitch = if total_lines > 1 {
                    (sub[1].y0 - sub[0].y0).max(0.01)
                } else { (first.y1 - first.y0) * 1.3 };
                let old = layout.blocks[bi].bbox;
                let x0 = sub[li..li + n].iter().map(|b| b.x0)
                    .fold(f32::MAX, f32::min);
                let x1 = sub[li..li + n].iter().map(|b| b.x1)
                    .fold(0.0f32, f32::max);
                let (mut x0, mut x1) = (x0.max(0.002), x1.min(0.995));
                for b in layout.blocks.iter() {
                    if b.kind == BlockKind::Box
                        && old.x0 > b.bbox.x0 - 0.1 && old.x1 < b.bbox.x1 + 0.1 {
                        x0 = x0.max(b.bbox.x0 + 0.004);
                        x1 = x1.min(b.bbox.x1 - 0.004);
                    }
                }
                layout.blocks[bi].bbox = BBox {
                    x0, x1,
                    y0: (first.y0 - pitch * 0.18).max(0.0),
                    y1: (last.y1 + pitch * 0.30).min(1.0),
                };
                // Font from real band height (cap+ascender ink
                // is roughly 0.85em), bounded near the estimate.
                let band_h_pt = (first.y1 - first.y0) * page_h_pt;
                layout.blocks[bi].font_size_pt =
                    Some((band_h_pt / 0.85).clamp(font * 0.75, font * 1.6));
                notes.push(format!(
                    "ink-snap: text {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}] (invented-grid pitch, {n} line(s))",
                    old.x0, old.y0, old.x1, old.y1,
                    layout.blocks[bi].bbox.x0, layout.blocks[bi].bbox.y0,
                    layout.blocks[bi].bbox.x1, layout.blocks[bi].bbox.y1));
                li += n;
            }
        }
    }
    notes
}

#[cfg(test)]
mod snap_tests {
    use super::*;
    use crate::layout::parse_layout;
    use image::{Rgb, RgbImage};

    #[test]
    fn ink_snap_fixes_invented_grid() {
        // EONJOE-shaped page: 1200x800 (596x397pt), two cards,
        // green bars, bordered boxes, seal, right-column text
        // lines at real pitch; model layout on an invented grid.
        let mut img = RgbImage::from_pixel(1200, 800, Rgb([255, 255, 255]));
        let green = Rgb([140, 200, 60]);
        let black = Rgb([0, 0, 0]);
        let rect = |img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, c: Rgb<u8>| {
            for y in y0..y1 { for x in x0..x1 { img.put_pixel(x, y, c); } }
        };
        rect(&mut img, 30, 30, 580, 95, green);       // left bar
        rect(&mut img, 620, 30, 1160, 95, green);     // right bar
        // Box borders.
        for (x0, x1) in [(40u32, 580u32), (630, 1160)] {
            rect(&mut img, x0, 110, x1, 114, green);
            rect(&mut img, x0, 760, x1, 764, green);
            rect(&mut img, x0, 110, x0 + 4, 764, green);
            rect(&mut img, x1 - 4, 110, x1, 764, green);
        }
        rect(&mut img, 90, 150, 230, 300, green);     // seal
        // Right text lines: 8 lines, pitch 27px (~13pt), h 20px.
        for i in 0..8u32 {
            rect(&mut img, 660, 170 + i * 27, 1120, 190 + i * 27, black);
        }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[100,35,596,100],"text":"Instructions","fill":"#66cc66"},
          {"kind":"section_bar","bbox":[700,35,1000,100],"text":"Warranty","fill":"#66cc66"},
          {"kind":"box","bbox":[100,100,596,996],"stroke":"#66cc66"},
          {"kind":"box","bbox":[700,100,1000,996],"stroke":"#66cc66"},
          {"kind":"diagram","bbox":[40,10,359,389]},
          {"kind":"text","bbox":[700,100,1000,115],"text":"Thank you for choosing us today","font_size_pt":10},
          {"kind":"text","bbox":[700,115,1000,130],"text":"Important notice about glass care","font_size_pt":10},
          {"kind":"text","bbox":[700,130,1000,145],"text":"Glass products are fragile please","font_size_pt":10},
          {"kind":"text","bbox":[700,145,1000,160],"text":"handle with care and contact us","font_size_pt":10},
          {"kind":"text","bbox":[700,160,1000,175],"text":"We guarantee satisfaction always","font_size_pt":10},
          {"kind":"text","bbox":[700,175,1000,190],"text":"Product replacement refund policy","font_size_pt":10},
          {"kind":"text","bbox":[700,190,1000,205],"text":"If damaged within six months","font_size_pt":10},
          {"kind":"text","bbox":[700,205,1000,220],"text":"Thank you for your support team","font_size_pt":10}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 596.0, 397.0);
        assert!(!notes.is_empty(), "expected snap notes");
        // Bars snapped to real extents.
        assert!(l.blocks[0].bbox.x0 < 0.05, "{:?}", l.blocks[0].bbox);
        assert!(l.blocks[1].bbox.x0 > 0.48 && l.blocks[1].bbox.x0 < 0.55,
            "{:?}", l.blocks[1].bbox);
        // Boxes snapped to borders.
        assert!(l.blocks[2].bbox.x0 < 0.05 && l.blocks[2].bbox.x1 < 0.52,
            "{:?}", l.blocks[2].bbox);
        assert!(l.blocks[3].bbox.x0 > 0.50 && l.blocks[3].bbox.x0 < 0.55,
            "{:?}", l.blocks[3].bbox);
        // Seal snapped to component.
        assert!(l.blocks[4].bbox.x0 > 0.05 && l.blocks[4].bbox.x1 < 0.22,
            "{:?}", l.blocks[4].bbox);
        // Text lines on real bands: first near y=170/800, pitch real.
        let t0 = l.blocks[5].bbox;
        let t1 = l.blocks[6].bbox;
        assert!(t0.y0 > 0.17 && t0.y0 < 0.24, "{t0:?}");
        assert!((t1.y0 - t0.y0) * 397.0 > 10.0, "pitch {:?} {:?}", t0, t1);
        assert!(t0.x0 > 0.52 && t0.x0 < 0.58, "{t0:?}");
        assert!(l.blocks[5].font_size_pt.unwrap() > 10.0);
    }
}

#[cfg(test)]
mod snap_real {
    use super::*;
    use crate::layout::parse_layout;
    /// Manual check against a real page raster:
    /// PT_SNAP_IMG=/tmp/eon-1.png cargo test snap_real -- --ignored --nocapture
    #[test]
    #[ignore]
    fn snap_real_page() {
        let path = std::env::var("PT_SNAP_IMG").unwrap();
        let img = image::open(&path).unwrap().to_rgb8();
        // EONJOE layout exactly as logged 2026-12-23.
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[100,35,596,100],"text":"Instructions for Use","fill":"#66cc66"},
          {"kind":"box","bbox":[100,100,596,996],"stroke":"#66cc66"},
          {"kind":"diagram","bbox":[40,10,359,389]},
          {"kind":"diagram","bbox":[240,10,656,389]},
          {"kind":"text","bbox":[100,300,596,315],"text":"Dishwasher safe","font_size_pt":10},
          {"kind":"diagram","bbox":[100,315,299,414]},
          {"kind":"diagram","bbox":[300,315,596,414]},
          {"kind":"text","bbox":[100,415,596,430],"text":"Fridge safe","font_size_pt":10},
          {"kind":"diagram","bbox":[100,430,299,529],"text":"Prohibit microwave heating"},
          {"kind":"diagram","bbox":[285,407,611,552],"text":"Prohibition freezing"},
          {"kind":"text","bbox":[100,530,596,545],"text":"Prohibit microwave heating","font_size_pt":10},
          {"kind":"text","bbox":[100,545,596,560],"text":"Prohibition freezing","font_size_pt":10},
          {"kind":"text","bbox":[100,560,596,575],"text":"To extend the lifespan of the glass jar, please avoid using it in sudden temperature changes.","font_size_pt":10},
          {"kind":"text","bbox":[100,575,596,590],"text":"The optimal temperature range is 5C to 80C;","font_size_pt":10},
          {"kind":"text","bbox":[100,590,596,605],"text":"otherwise, it may cause the jar to break.","font_size_pt":10},
          {"kind":"section_bar","bbox":[700,35,1000,100],"text":"EONJOE Product Warranty Card","fill":"#66cc66"},
          {"kind":"box","bbox":[700,100,1000,996],"stroke":"#66cc66"},
          {"kind":"text","bbox":[700,100,1000,115],"text":"Thank you for choosing EONJOE!","font_size_pt":10},
          {"kind":"text","bbox":[700,115,1000,130],"text":"Important Notice:","font_size_pt":10},
          {"kind":"text","bbox":[700,130,1000,145],"text":"Glass products are fragile, please handle with care.","font_size_pt":10},
          {"kind":"text","bbox":[700,145,1000,160],"text":"If you receive damaged items or any product defects caused by any reason, please","font_size_pt":10},
          {"kind":"text","bbox":[700,160,1000,175],"text":"contact us through Amazon immediately.","font_size_pt":10},
          {"kind":"text","bbox":[700,175,1000,190],"text":"We guarantee 100% satisfaction and will provide you with a satisfactory solution.","font_size_pt":10},
          {"kind":"text","bbox":[700,190,1000,205],"text":"Product replacement/refund policy:","font_size_pt":10},
          {"kind":"text","bbox":[700,205,1000,220],"text":"If your product is intact but damaged within six months of purchase,","font_size_pt":10},
          {"kind":"text","bbox":[700,220,1000,235],"text":"You can still contact us for replacement or refund.","font_size_pt":10},
          {"kind":"text","bbox":[700,235,1000,250],"text":"Thank you for your understanding and support!","font_size_pt":10},
          {"kind":"text","bbox":[700,250,1000,265],"text":"EONJOE Team/Sincere Greetings","font_size_pt":10}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 596.0, 397.0);
        for n in &notes { println!("{n}"); }
        for (i, b) in l.blocks.iter().enumerate() {
            println!("{i} {} [{:.3},{:.3},{:.3},{:.3}] font {:?} {}",
                b.kind.as_str(), b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1,
                b.font_size_pt, b.text.chars().take(40).collect::<String>());
        }
    }
}

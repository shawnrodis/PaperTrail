//! Crop extraction and cleanup for raster blocks.
//!
//! - diagram/image: cropped from the 300 dpi render at the layout
//!   bbox and cleaned onto a pure-white (255,255,255) background.
//!   Near-grayscale line art becomes bilevel black-on-white via
//!   Otsu threshold + despeckle; grayscale art with real mid-grey
//!   washes keeps them (level-stretched, paper forced to white,
//!   ink to black) instead of thresholding the wash away; colour
//!   crops are white-balanced from the paper colour and the
//!   background forced to pure white.
//! - miscrop repair: a crop whose edge carries ink is expanded
//!   outward (and the block bbox with it) until the edge is clean
//!   or the page edge is reached, so artwork cut by a tight vision
//!   bbox is recovered instead of merely flagged.
//! - qr: cropped and embedded *untouched* — no threshold, no
//!   despeckle, no contrast change — so the code stays scannable.
//!   The only check is whether ink touches the crop edge (missing
//!   quiet zone / miscrop), which is flagged, not "fixed".

use crate::layout::{BlockKind, PageLayout};
use crate::render::InkMask;
use image::RgbImage;

#[derive(Debug, Clone)]
pub struct CropImage {
    pub width: u32,
    pub height: u32,
    /// Row-major RGB, 3 bytes per pixel.
    pub rgb: Vec<u8>,
    /// "bilevel" | "colour-white-bg" | "qr-untouched"
    pub mode: &'static str,
    /// Fraction of outermost-border pixels that are ink. High values
    /// suggest the bbox cut through content (miscrop).
    pub edge_ink_fraction: f32,
}

#[derive(Debug, Clone, Default)]
pub struct PageTimings {
    pub render_ms: u64,
    pub png_encode_ms: u64,
    pub vision_queue_wait_ms: u64,
    pub vision_ms: u64,
    pub cleanup_ms: u64,
    pub verify_ms: u64,
}

/// One page after cleanup: layout + prepared crops, ready to draw.
/// The full 300 dpi render is dropped by then; only the ink mask
/// is retained for verification.
pub struct PreparedPage {
    pub index: usize,
    pub width_pt: f32,
    pub height_pt: f32,
    pub layout: PageLayout,
    /// Parallel to `layout.blocks`; Some only for crop kinds.
    pub crops: Vec<Option<CropImage>>,
    pub source_mask: InkMask,
    pub timings: PageTimings,
    /// Geometry correction notes (deskew/auto-crop/sideways).
    pub geometry_notes: Vec<String>,
    /// Auto-repair notes applied to the layout.
    pub repair_notes: Vec<String>,
}

fn luminance(p: [u8; 3]) -> u32 {
    (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000
}

fn crop_rgb(page: &RgbImage, x: u32, y: u32, w: u32, h: u32) -> RgbImage {
    image::imageops::crop_imm(page, x, y, w, h).to_image()
}

fn edge_ink_fraction(img: &RgbImage) -> f32 {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return 0.0;
    }
    let mut ink = 0usize;
    let mut total = 0usize;
    let mut scan = |x: u32, y: u32| {
        total += 1;
        if luminance(img.get_pixel(x, y).0) < 200 {
            ink += 1;
        }
    };
    for x in 0..w {
        scan(x, 0);
        if h > 1 {
            scan(x, h - 1);
        }
    }
    for y in 1..h.saturating_sub(1) {
        scan(0, y);
        if w > 1 {
            scan(w - 1, y);
        }
    }
    if total == 0 {
        0.0
    } else {
        ink as f32 / total as f32
    }
}

/// Otsu threshold over a luminance histogram, clamped so a mostly
/// white crop with faint paper texture still thresholds sensibly.
fn otsu_threshold(hist: &[u64; 256], total: u64) -> u8 {
    let sum: f64 = hist.iter().enumerate().map(|(i, c)| i as f64 * *c as f64).sum();
    let mut sum_bg = 0f64;
    let mut w_bg = 0u64;
    let mut best_var = -1f64;
    let mut best = 225u8;
    for (i, c) in hist.iter().enumerate() {
        w_bg += c;
        if w_bg == 0 {
            continue;
        }
        let w_fg = total - w_bg;
        if w_fg == 0 {
            break;
        }
        sum_bg += i as f64 * *c as f64;
        let mean_bg = sum_bg / w_bg as f64;
        let mean_fg = (sum - sum_bg) / w_fg as f64;
        let var = w_bg as f64 * w_fg as f64 * (mean_bg - mean_fg).powi(2);
        if var > best_var {
            best_var = var;
            best = i as u8;
        }
    }
    best.clamp(120, 242)
}

/// Remove bilevel ink components smaller than `min_blob` pixels
/// (scan dust). Two-pass union-find, 4-connectivity.
fn despeckle(ink: &mut [bool], w: usize, h: usize, min_blob: usize) {
    let n = w * h;
    let mut parent: Vec<u32> = (0..n as u32).collect();
    fn find(parent: &mut [u32], mut i: u32) -> u32 {
        while parent[i as usize] != i {
            parent[i as usize] = parent[parent[i as usize] as usize];
            i = parent[i as usize];
        }
        i
    }
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if !ink[i] {
                continue;
            }
            if x > 0 && ink[i - 1] {
                let (a, b) = (find(&mut parent, i as u32), find(&mut parent, (i - 1) as u32));
                if a != b {
                    parent[a as usize] = b;
                }
            }
            if y > 0 && ink[i - w] {
                let (a, b) = (find(&mut parent, i as u32), find(&mut parent, (i - w) as u32));
                if a != b {
                    parent[a as usize] = b;
                }
            }
        }
    }
    let mut sizes = vec![0usize; n];
    for i in 0..n {
        if ink[i] {
            let r = find(&mut parent, i as u32);
            sizes[r as usize] += 1;
        }
    }
    for i in 0..n {
        if ink[i] {
            let r = find(&mut parent, i as u32);
            if sizes[r as usize] < min_blob {
                ink[i] = false;
            }
        }
    }
}

fn percentile_luminance(hist: &[u64; 256], total: u64, q: f64) -> u32 {
    let target = (total as f64 * q) as u64;
    let mut acc = 0u64;
    for (i, c) in hist.iter().enumerate() {
        acc += c;
        if acc >= target {
            return i as u32;
        }
    }
    255
}

/// Clean a diagram/image crop onto pure white. Returns the cleaned
/// image and the mode used.
#[allow(dead_code)] // default-preset wrapper, used by tests
pub fn clean_diagram(crop: &RgbImage) -> (RgbImage, &'static str) {
    clean_diagram_with(crop, 0.04)
}

pub fn clean_diagram_with(crop: &RgbImage, grey_wash_min_fraction: f64) -> (RgbImage, &'static str) {
    let (w, h) = (crop.width(), crop.height());
    let mut hist = [0u64; 256];
    let mut saturation_sum = 0u64;
    for p in crop.pixels() {
        hist[luminance(p.0) as usize] += 1;
        let (mx, mn) = (*p.0.iter().max().unwrap(), *p.0.iter().min().unwrap());
        saturation_sum += (mx - mn) as u64;
    }
    let total = (w as u64 * h as u64).max(1);
    let mean_saturation = saturation_sum as f64 / total as f64;

    if mean_saturation < 14.0 {
        // Mid-grey wash present? Count pixels well between ink and
        // paper. Shaded diagrams (fairings, halftones, grey panels)
        // would lose the wash to a bilevel threshold, so keep a
        // level-stretched grayscale instead: paper -> white,
        // darkest ink -> black, wash preserved in between.
        let mid: u64 = hist[70..210].iter().sum();
        if mid as f64 / total as f64 > grey_wash_min_fraction {
            let paper = percentile_luminance(&hist, total, 0.97).max(180) as f32;
            let ink_lo = percentile_luminance(&hist, total, 0.01).min(90) as f32;
            let span = (paper - ink_lo).max(1.0);
            let mut out = RgbImage::new(w, h);
            for (i, p) in crop.pixels().enumerate() {
                let lum = luminance(p.0) as f32;
                let v = ((lum - ink_lo) / span * 255.0).clamp(0.0, 255.0);
                let v = if v > 248.0 { 255 } else { v.round() as u8 };
                out.put_pixel(i as u32 % w, i as u32 / w, image::Rgb([v, v, v]));
            }
            return (out, "grayscale-wash");
        }
        // Line art: bilevel. Background is exactly white, ink
        // exactly black — no grey paper, no JPEG-ish halo.
        let t = otsu_threshold(&hist, total) as u32;
        let mut ink: Vec<bool> = crop.pixels().map(|p| luminance(p.0) <= t).collect();
        // <3px only: stipple/halftone dots in line art (fairing
        // shading) are legitimate ink, not dust.
        despeckle(&mut ink, w as usize, h as usize, 3);
        let mut out = RgbImage::from_pixel(w, h, image::Rgb([255, 255, 255]));
        for (i, is_ink) in ink.iter().enumerate() {
            if *is_ink {
                out.put_pixel(i as u32 % w, i as u32 / w, image::Rgb([0, 0, 0]));
            }
        }
        (out, "bilevel")
    } else {
        // Colour: white-balance from the paper colour (per-channel
        // 97th percentile = paper), so a yellowed scan's colours
        // are corrected, not just its background; then force
        // near-white paper to pure white so the crop blends into
        // the rebuilt page.
        let mut gains = [1.0f32; 3];
        for c in 0..3 {
            let mut ch = [0u64; 256];
            for p in crop.pixels() {
                ch[p.0[c] as usize] += 1;
            }
            let paper = percentile_luminance(&ch, total, 0.97) as f32;
            if paper > 120.0 {
                gains[c] = (255.0 / paper).clamp(1.0, 1.35);
            }
        }
        let mut out = crop.clone();
        for p in out.pixels_mut() {
            for c in 0..3 {
                p.0[c] = (p.0[c] as f32 * gains[c]).clamp(0.0, 255.0).round() as u8;
            }
            let mn = *p.0.iter().min().unwrap();
            if mn >= 235 || luminance(p.0) >= 244 {
                *p = image::Rgb([255, 255, 255]);
            }
        }
        (out, "colour-white-bg")
    }
}

/// Prepare every crop block on a page. QR pixels pass through
/// byte-for-byte; diagram/image pixels are cleaned. A crop with
/// ink on its edge is expanded (bbox mutated to match, so the
/// rebuild places the recovered artwork correctly) up to 4 steps
/// of 1.5% of page size, stopping at the page edge. QR crops get
/// a white quiet-zone pad instead of expansion when ink touches
/// the edge and expansion is impossible (page edge).
#[allow(dead_code)] // default-preset wrapper, used by tests
pub fn prepare_crops(page: &RgbImage, layout: &mut PageLayout) -> Vec<Option<CropImage>> {
    prepare_crops_with(page, layout, 0.04)
}

pub fn prepare_crops_with(
    page: &RgbImage,
    layout: &mut PageLayout,
    grey_wash_min_fraction: f64,
) -> Vec<Option<CropImage>> {
    let (pw, ph) = (page.width(), page.height());
    let mut out = Vec::with_capacity(layout.blocks.len());
    let mut notes: Vec<String> = Vec::new();
    // Text boxes a crop must not expand into (caption tops
    // were being cropped into the artwork above them).
    let text_boxes: Vec<crate::layout::BBox> = layout.blocks.iter()
        .filter(|b| b.kind == crate::layout::BlockKind::Text && !b.obscured)
        .map(|b| b.bbox).collect();
    // Native-drawn areas a crop must not duplicate: text,
    // section bars, badges, tables and panel boxes are
    // redrawn natively, so their scanned ink inside ANY
    // crop (coverage or model-emitted diagram/image) is
    // masked white. Masking only coverage crops left
    // diagram crops doubling title bars, table rows and
    // slogans that were also drawn natively (Quick learn
    // seed 58138: every category duplicated by eye while
    // extracted text was single).
    //
    // The mask covers ONLY the claimed ink: a small fixed
    // pad for glyph halves, never a pad proportional to
    // block size. The old pad (18% of block height) let a
    // tall paragraph/table mask erase the neighbouring
    // printed line inside a crop — "purchase." clipped,
    // warning last line and manual footer gone, table
    // borders partial (self-test 54d57e75). A box masks
    // only its border ring: its interior holds separate
    // native blocks, and masking the whole box painted a
    // white slab over the amount-due / office-use border
    // and text the crop overlapped.
    let mut native_boxes: Vec<crate::layout::BBox> = Vec::new();
    for b in layout.blocks.iter().filter(|b| !b.obscured) {
        let pad = |bb: crate::layout::BBox| crate::layout::BBox {
            x0: (bb.x0 - 0.003).max(0.0),
            y0: (bb.y0 - 0.0025).max(0.0),
            x1: (bb.x1 + 0.003).min(1.0),
            y1: (bb.y1 + 0.0025).min(1.0),
        };
        match b.kind {
            crate::layout::BlockKind::Text
            | crate::layout::BlockKind::SectionBar
            | crate::layout::BlockKind::Badge
            | crate::layout::BlockKind::Table => {
                native_boxes.push(pad(b.bbox));
            }
            crate::layout::BlockKind::Box => {
                let ring = 0.006;
                let bb = b.bbox;
                for r in [
                    crate::layout::BBox { x0: bb.x0, y0: bb.y0,
                        x1: bb.x1, y1: bb.y0 + ring },
                    crate::layout::BBox { x0: bb.x0, y0: bb.y1 - ring,
                        x1: bb.x1, y1: bb.y1 },
                    crate::layout::BBox { x0: bb.x0, y0: bb.y0,
                        x1: bb.x0 + ring, y1: bb.y1 },
                    crate::layout::BBox { x0: bb.x1 - ring, y0: bb.y0,
                        x1: bb.x1, y1: bb.y1 },
                ] {
                    native_boxes.push(pad(r));
                }
                // A box carrying its own text redraws that
                // text inside; mask the whole interior then.
                if !b.text.trim().is_empty() {
                    native_boxes.push(pad(bb));
                }
            }
            _ => {}
        }
    }
    // Other crops a crop must not expand into (a coverage crop
    // of arc text above an icon expanded down through the
    // whole icon, duplicating it).
    let crop_boxes: Vec<(usize, crate::layout::BBox)> = layout.blocks.iter()
        .enumerate()
        .filter(|(_, b)| b.kind.is_crop())
        .map(|(i, b)| (i, b.bbox)).collect();
    for (block_idx, block) in layout.blocks.iter_mut().enumerate() {
        if !block.kind.is_crop() {
            out.push(None);
            continue;
        }
        // Per-edge expansion until a white margin: the old
        // 4 steps of 1.5% on every side stopped with the
        // fridge seal still cut in half (its snap had landed
        // on a narrow component, so the real artwork lay
        // >6% beyond the left edge while other edges were
        // already clean and kept growing into captions).
        // Each edge now expands on its own, in small steps,
        // while ink touches that edge, up to 30% of the page
        // per side — stopping at the page edge, at text, or
        // at a long straight line (panel border / rule) in
        // the strip being added, which is not artwork.
        let is_ink = |p: [u8; 3]| {
            luminance(p) < 205
                || (*p.iter().max().unwrap() as i32
                    - *p.iter().min().unwrap() as i32 > 45
                    && luminance(p) < 238)
        };
        // Ink fraction along one bbox edge (0=left,1=top,
        // 2=right,3=bottom), sampled just inside it.
        let edge_frac = |bbox: crate::layout::BBox, edge: usize| -> f32 {
            let (x, y, w, h) = bbox.to_pixels(pw, ph);
            let (mut ink, mut total) = (0u32, 0u32);
            match edge {
                0 | 2 => {
                    let ex = if edge == 0 { x } else { x + w - 1 };
                    let mut yy = y;
                    while yy < y + h {
                        total += 1;
                        if is_ink(page.get_pixel(ex, yy).0) { ink += 1; }
                        yy += 2;
                    }
                }
                _ => {
                    let ey = if edge == 1 { y } else { y + h - 1 };
                    let mut xx = x;
                    while xx < x + w {
                        total += 1;
                        if is_ink(page.get_pixel(xx, ey).0) { ink += 1; }
                        xx += 2;
                    }
                }
            }
            if total == 0 { 0.0 } else { ink as f32 / total as f32 }
        };
        // A strip about to be added contains a border/rule:
        // a line parallel to the edge covering >85% of it.
        let strip_has_border = |bbox: crate::layout::BBox, edge: usize,
                                step: f32| -> bool {
            let (x, y, w, h) = bbox.to_pixels(pw, ph);
            let strip = ((step * pw as f32) as u32).max(1);
            match edge {
                0 | 2 => {
                    let (sx0, sx1) = if edge == 0 {
                        (x.saturating_sub(strip), x)
                    } else {
                        (x + w, (x + w + strip).min(pw))
                    };
                    // A panel border continues well past the
                    // crop; an artwork wall ends with it.
                    let ey0 = y.saturating_sub(h / 2);
                    let ey1 = (y + h + h / 2).min(ph);
                    (sx0..sx1).any(|cx| {
                        let mut ink = 0u32;
                        let mut yy = ey0;
                        while yy < ey1 {
                            if is_ink(page.get_pixel(cx, yy).0) { ink += 1; }
                            yy += 2;
                        }
                        ink as f32 > ((ey1 - ey0) / 2) as f32 * 0.80
                    })
                }
                _ => {
                    let strip_y = ((step * ph as f32) as u32).max(1);
                    let (sy0, sy1) = if edge == 1 {
                        (y.saturating_sub(strip_y), y)
                    } else {
                        (y + h, (y + h + strip_y).min(ph))
                    };
                    let ex0 = x.saturating_sub(w / 2);
                    let ex1 = (x + w + w / 2).min(pw);
                    (sy0..sy1).any(|cy| {
                        let mut ink = 0u32;
                        let mut xx = ex0;
                        while xx < ex1 {
                            if is_ink(page.get_pixel(xx, cy).0) { ink += 1; }
                            xx += 2;
                        }
                        ink as f32 > ((ex1 - ex0) / 2) as f32 * 0.80
                    })
                }
            }
        };
        // Coverage crops already bound unclaimed ink exactly;
        // miscrop expansion grew them over native columns.
        let (max_steps, edge_limit) = if block.kind == BlockKind::Qr {
            (4, 0.01)
        } else if block.from_coverage {
            (0, 0.02)
        } else {
            (40, 0.02)
        };
        let origin = block.bbox;
        let mut expanded = [0.0f32; 4];
        for _ in 0..max_steps {
            let step_x = 0.0075;
            let step_y = 0.0075 * pw as f32 / ph.max(1) as f32;
            let before = block.bbox;
            let hits_text = |candidate: crate::layout::BBox| {
                text_boxes.iter().any(|t| {
                    candidate.intersection_area(t)
                        > origin.intersection_area(t) + 0.15 * t.area()
                }) || crop_boxes.iter()
                    .filter(|(i, _)| *i != block_idx)
                    .any(|(_, t)| {
                        candidate.intersection_area(t)
                            > origin.intersection_area(t) + 0.10 * t.area()
                    })
            };
            for edge in 0..4 {
                if expanded[edge] >= 0.30 { continue; }
                if edge_frac(block.bbox, edge) <= edge_limit { continue; }
                let step = if edge % 2 == 0 { step_x } else { step_y };
                if block.kind != BlockKind::Qr
                    && strip_has_border(block.bbox, edge, step) {
                    continue;
                }
                let mut candidate = block.bbox;
                match edge {
                    0 => candidate.x0 = (candidate.x0 - step).max(0.0),
                    1 => candidate.y0 = (candidate.y0 - step).max(0.0),
                    2 => candidate.x1 = (candidate.x1 + step).min(1.0),
                    _ => candidate.y1 = (candidate.y1 + step).min(1.0),
                }
                if candidate != block.bbox && !hits_text(candidate) {
                    expanded[edge] += step;
                    block.bbox = candidate;
                }
            }
            if block.bbox == before {
                break;
            }
            let note = format!(
                "{} crop expanded to recover edge ink (miscrop repair)",
                block.kind.as_str()
            );
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
        let (x, y, w, h) = block.bbox.to_pixels(pw, ph);
        let raw = crop_rgb(page, x, y, w, h);
        let edge = edge_ink_fraction(&raw);
        if block.kind == BlockKind::Qr {
            // Ink still on the edge at the page boundary: pad a
            // white quiet zone so the code can scan. The bbox is
            // unchanged; rebuild scales the padded crop into it.
            let (rgb, cw, ch) = if edge > 0.01 {
                let pad = (w.min(h) / 12).max(8);
                let mut padded =
                    RgbImage::from_pixel(w + pad * 2, h + pad * 2, image::Rgb([255, 255, 255]));
                image::imageops::overlay(&mut padded, &raw, pad as i64, pad as i64);
                (padded.into_raw(), w + pad * 2, h + pad * 2)
            } else {
                (raw.into_raw(), w, h)
            };
            out.push(Some(CropImage {
                width: cw,
                height: ch,
                rgb,
                mode: "qr-untouched",
                edge_ink_fraction: edge,
            }));
        } else {
            let (mut cleaned, mode) = clean_diagram_with(&raw, grey_wash_min_fraction);
            {
                // Every crop, not just coverage: see native_boxes.
                let mut masked_any = false;
                for nb in &native_boxes {
                    let ix0 = nb.x0.max(block.bbox.x0);
                    let iy0 = nb.y0.max(block.bbox.y0);
                    let ix1 = nb.x1.min(block.bbox.x1);
                    let iy1 = nb.y1.min(block.bbox.y1);
                    if ix1 <= ix0 || iy1 <= iy0 { continue; }
                    masked_any = true;
                    let cx0 = ((ix0 - block.bbox.x0) / block.bbox.width().max(f32::EPSILON)
                        * w as f32) as u32;
                    let cy0 = ((iy0 - block.bbox.y0) / block.bbox.height().max(f32::EPSILON)
                        * h as f32) as u32;
                    let cx1 = (((ix1 - block.bbox.x0) / block.bbox.width().max(f32::EPSILON)
                        * w as f32).ceil() as u32).min(w);
                    let cy1 = (((iy1 - block.bbox.y0) / block.bbox.height().max(f32::EPSILON)
                        * h as f32).ceil() as u32).min(h);
                    // Snap the mask to the actual ink: model
                    // bboxes sit offset from the glyphs, so a
                    // bbox-exact mask left ghost halves of the
                    // same line visible beside the native text
                    // (self-test e370b12b, every category).
                    // Expand over contiguous sparse-ink rows /
                    // columns, stopping at white gaps (the
                    // neighbouring line) and at solid fills.
                    let ink_frac_row = |yy: u32, xa: u32, xb: u32| -> f32 {
                        if xb <= xa { return 0.0; }
                        let n = (xa..xb).filter(|&xx| luminance(raw.get_pixel(xx, yy).0) < 205).count();
                        n as f32 / (xb - xa) as f32
                    };
                    let ink_frac_col = |xx: u32, ya: u32, yb: u32| -> f32 {
                        if yb <= ya { return 0.0; }
                        let n = (ya..yb).filter(|&yy| luminance(raw.get_pixel(xx, yy).0) < 205).count();
                        n as f32 / (yb - ya) as f32
                    };
                    let sparse = |f: f32| f > 0.003 && f < 0.70;
                    let (mut mx0, mut my0, mut mx1, mut my1) = (cx0, cy0, cx1, cy1);
                    let vlim = (cy1 - cy0).max(8);
                    let mut steps = 0;
                    while my0 > 0 && steps < vlim && sparse(ink_frac_row(my0 - 1, mx0, mx1)) {
                        my0 -= 1; steps += 1;
                    }
                    steps = 0;
                    while my1 < h && steps < vlim && sparse(ink_frac_row(my1, mx0, mx1)) {
                        my1 += 1; steps += 1;
                    }
                    let hlim = ((cx1 - cx0) / 2).max(8);
                    steps = 0;
                    while mx0 > 0 && steps < hlim && sparse(ink_frac_col(mx0 - 1, my0, my1)) {
                        mx0 -= 1; steps += 1;
                    }
                    steps = 0;
                    while mx1 < w && steps < hlim && sparse(ink_frac_col(mx1, my0, my1)) {
                        mx1 += 1; steps += 1;
                    }
                    for yy in my0..my1 {
                        for xx in mx0..mx1 {
                            cleaned.put_pixel(xx, yy, image::Rgb([255, 255, 255]));
                        }
                    }
                }
                if masked_any {
                    let note = "crop ink masked where native blocks \
                                redraw the same content".to_string();
                    if !notes.contains(&note) { notes.push(note); }
                }
            }
            out.push(Some(CropImage {
                width: w,
                height: h,
                rgb: cleaned.into_raw(),
                mode,
                edge_ink_fraction: edge,
            }));
        }
    }
    layout.warnings.extend(notes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::parse_layout;

    #[test]
    fn line_art_becomes_pure_black_on_pure_white() {
        // Grey paper, dark line, one dust speck.
        let mut img = RgbImage::from_pixel(40, 40, image::Rgb([232, 230, 228]));
        for x in 5..35 {
            img.put_pixel(x, 20, image::Rgb([30, 30, 30]));
        }
        img.put_pixel(2, 2, image::Rgb([0, 0, 0]));
        let (out, mode) = clean_diagram(&img);
        assert_eq!(mode, "bilevel");
        assert_eq!(out.get_pixel(0, 0).0, [255, 255, 255]);
        assert_eq!(out.get_pixel(20, 20).0, [0, 0, 0]);
        assert_eq!(out.get_pixel(2, 2).0, [255, 255, 255], "speck removed");
        assert!(out.pixels().all(|p| p.0 == [0, 0, 0] || p.0 == [255, 255, 255]));
    }

    #[test]
    fn colour_crop_keeps_colour_whitens_paper() {
        let mut img = RgbImage::from_pixel(20, 20, image::Rgb([248, 246, 240]));
        for y in 5..15 {
            for x in 5..15 {
                img.put_pixel(x, y, image::Rgb([200, 40, 40]));
            }
        }
        let (out, mode) = clean_diagram(&img);
        assert_eq!(mode, "colour-white-bg");
        assert_eq!(out.get_pixel(0, 0).0, [255, 255, 255]);
        let red = out.get_pixel(10, 10).0;
        assert!(red[0] > 190 && red[1] < 60 && red[2] < 60, "colour kept (white-balanced): {red:?}");
    }

    #[test]
    fn grey_wash_is_preserved_not_thresholded() {
        // Black line, mid-grey shaded panel, grey paper.
        let mut img = RgbImage::from_pixel(60, 60, image::Rgb([238, 238, 238]));
        for y in 10..50 {
            for x in 10..50 {
                img.put_pixel(x, y, image::Rgb([160, 160, 160]));
            }
        }
        for x in 5..55 {
            img.put_pixel(x, 5, image::Rgb([0, 0, 0]));
        }
        let (out, mode) = clean_diagram(&img);
        assert_eq!(mode, "grayscale-wash");
        let wash = out.get_pixel(30, 30).0[0];
        assert!(wash > 80 && wash < 220, "wash kept mid-grey, got {wash}");
        assert_eq!(out.get_pixel(0, 0).0, [255, 255, 255]);
    }

    #[test]
    fn colour_crop_is_white_balanced() {
        // Yellowed paper (255,240,200), red block.
        let mut img = RgbImage::from_pixel(30, 30, image::Rgb([250, 238, 196]));
        for y in 8..22 {
            for x in 8..22 {
                img.put_pixel(x, y, image::Rgb([180, 60, 50]));
            }
        }
        let (out, mode) = clean_diagram(&img);
        assert_eq!(mode, "colour-white-bg");
        assert_eq!(out.get_pixel(0, 0).0, [255, 255, 255]);
        // Blue channel gained the most: yellow cast reduced.
        let red = out.get_pixel(15, 15).0;
        assert!(red[2] > 50, "blue lifted by white balance: {red:?}");
    }

    #[test]
    fn miscrop_expansion_recovers_edge_ink() {
        // Artwork extends past the vision bbox on every side.
        let mut page = RgbImage::from_pixel(200, 200, image::Rgb([255, 255, 255]));
        for y in 40..160 {
            for x in 40..160 {
                if x % 20 == 0 || y % 20 == 0 {
                    page.put_pixel(x, y, image::Rgb([0, 0, 0]));
                }
            }
        }
        let mut layout = parse_layout(
            r#"{"blocks":[{"kind":"diagram","bbox":[300,300,700,700]}]}"#,
        )
        .unwrap();
        let crops = prepare_crops(&page, &mut layout);
        assert!(layout.blocks[0].bbox.x0 < 0.3, "bbox expanded");
        assert!(crops[0].as_ref().unwrap().width > 80);
        assert!(!layout.warnings.is_empty());
    }

    #[test]
    fn miscrop_expansion_is_per_edge_until_white_margin() {
        // Fridge-seal shape: artwork extends far past the
        // left edge only; the old uniform 4x1.5% expansion
        // stopped with it still cut and grew clean edges.
        let mut page = RgbImage::from_pixel(400, 200, image::Rgb([255, 255, 255]));
        // Seal ring outline x40..180, y40..160.
        for x in 40..180 {
            for t in 0..4 {
                page.put_pixel(x, 40 + t, image::Rgb([120, 180, 40]));
                page.put_pixel(x, 156 + t, image::Rgb([120, 180, 40]));
            }
        }
        for y in 40..160 {
            for t in 0..4 {
                page.put_pixel(40 + t, y, image::Rgb([120, 180, 40]));
                page.put_pixel(176 + t, y, image::Rgb([120, 180, 40]));
            }
        }
        // Model bbox cuts the seal at x=140 (0.35), clean right.
        let mut layout = parse_layout(
            r#"{"blocks":[{"kind":"diagram","bbox":[350,150,500,850]}]}"#,
        )
        .unwrap();
        let _crops = prepare_crops(&page, &mut layout);
        let b = layout.blocks[0].bbox;
        assert!(b.x0 < 0.11, "left edge recovered to white margin: {b:?}");
        assert!(b.x1 < 0.54, "clean right edge barely grew: {b:?}");
    }

    #[test]
    fn qr_crop_is_byte_identical_to_source() {
        let mut page = RgbImage::from_pixel(100, 100, image::Rgb([250, 250, 250]));
        for y in 30..70 {
            for x in 30..70 {
                if (x / 5 + y / 5) % 2 == 0 {
                    page.put_pixel(x, y, image::Rgb([10, 10, 10]));
                }
            }
        }
        let mut layout = parse_layout(
            r#"{"blocks":[{"kind":"qr","bbox":[250,250,750,750]}]}"#,
        )
        .unwrap();
        let crops = prepare_crops(&page, &mut layout);
        let crop = crops[0].as_ref().unwrap();
        assert_eq!(crop.mode, "qr-untouched");
        let expect = crop_rgb(&page, 25, 25, 50, 50).into_raw();
        assert_eq!(crop.rgb, expect);
        assert_eq!(crop.edge_ink_fraction, 0.0, "quiet zone present");
    }
    #[test]
    fn coverage_crop_masks_native_text_and_does_not_expand() {
        // Bundle 0_hcnk: coverage crops expanded over native
        // columns and doubled scanned text under native text.
        let mut page = RgbImage::from_pixel(200, 200, image::Rgb([255, 255, 255]));
        for y in 40..160 { for x in 40..160 {
            page.put_pixel(x, y, image::Rgb([0, 0, 0]));
        } }
        let mut layout = parse_layout(
            r#"{"blocks":[
              {"kind":"diagram","bbox":[100,100,900,900]},
              {"kind":"text","bbox":[200,200,600,400],"text":"native text here"}
            ]}"#,
        ).unwrap();
        layout.blocks[0].from_coverage = true;
        let before = layout.blocks[0].bbox;
        let crops = prepare_crops(&page, &mut layout);
        assert_eq!(layout.blocks[0].bbox, before, "no miscrop expansion");
        let crop = crops[0].as_ref().unwrap();
        let px = |x: u32, y: u32| {
            let i = ((y * crop.width + x) * 3) as usize;
            [crop.rgb[i], crop.rgb[i + 1], crop.rgb[i + 2]]
        };
        // Inside native text bbox (crop coords ~16..80, 16..48): white.
        assert_eq!(px(40, 30), [255, 255, 255], "native area masked");
        // Outside it, scanned ink kept.
        assert_eq!(px(120, 120), [0, 0, 0], "unclaimed ink kept");
    }
    #[test]
    fn diagram_crop_masks_native_text_too() {
        // Seed 58138: model-emitted diagram crops (not
        // coverage) carried scanned title/table ink that
        // was also drawn natively — doubled by eye.
        let mut page = RgbImage::from_pixel(200, 200, image::Rgb([255, 255, 255]));
        for y in 40..160 { for x in 40..160 {
            page.put_pixel(x, y, image::Rgb([0, 0, 0]));
        } }
        let mut layout = parse_layout(
            r#"{"blocks":[
              {"kind":"diagram","bbox":[100,100,900,900]},
              {"kind":"section_bar","bbox":[200,200,600,400],"text":"TITLE"}
            ]}"#,
        ).unwrap();
        assert!(!layout.blocks[0].from_coverage);
        let crops = prepare_crops(&page, &mut layout);
        let crop = crops[0].as_ref().unwrap();
        let px = |x: u32, y: u32| {
            let i = ((y * crop.width + x) * 3) as usize;
            [crop.rgb[i], crop.rgb[i + 1], crop.rgb[i + 2]]
        };
        assert_eq!(px(40, 30), [255, 255, 255], "native bar area masked");
        assert_eq!(px(120, 120), [0, 0, 0], "artwork ink kept");
    }
    #[test]
    fn mask_snaps_to_offset_ink() {
        // Self-test e370b12b: the native bbox sat half a line
        // below the printed glyphs, so the crop kept a ghost
        // copy of the line above the native text.
        let mut page = RgbImage::from_pixel(400, 400, image::Rgb([255, 255, 255]));
        // Printed line at y 100..120, sparse glyph strokes.
        for y in 100..120 { for x in (60..340).step_by(6) {
            page.put_pixel(x, y, image::Rgb([0, 0, 0]));
        } }
        // Neighbour line below a white gap, y 160..180.
        for y in 160..180 { for x in (60..340).step_by(6) {
            page.put_pixel(x, y, image::Rgb([0, 0, 0]));
        } }
        let mut layout = parse_layout(
            r#"{"blocks":[
              {"kind":"diagram","bbox":[0,0,1000,1000]},
              {"kind":"text","bbox":[150,280,850,340],"text":"offset native line"}
            ]}"#,
        ).unwrap();
        layout.blocks[0].from_coverage = true;
        let crops = prepare_crops(&page, &mut layout);
        let crop = crops[0].as_ref().unwrap();
        let px = |x: u32, y: u32| {
            let i = ((y * crop.width + x) * 3) as usize;
            [crop.rgb[i], crop.rgb[i + 1], crop.rgb[i + 2]]
        };
        assert_eq!(px(120, 110), [255, 255, 255], "ghost line masked");
        assert_eq!(px(120, 170), [0, 0, 0], "neighbour line kept");
    }
    #[test]
    fn mask_covers_claimed_ink_only_not_neighbours() {
        // Self-test 54d57e75: the proportional mask pad let
        // a tall native block erase the printed line below
        // it inside a crop, and a box mask white-slabbed
        // its whole interior. Neighbour ink and box
        // interior ink must survive; claimed ink must not.
        let mut page = RgbImage::from_pixel(400, 400, image::Rgb([255, 255, 255]));
        for y in 40..360 { for x in 40..360 {
            page.put_pixel(x, y, image::Rgb([0, 0, 0]));
        } }
        let mut layout = parse_layout(
            r#"{"blocks":[
              {"kind":"diagram","bbox":[0,0,1000,1000]},
              {"kind":"text","bbox":[100,100,600,500],"text":"tall native paragraph"},
              {"kind":"box","bbox":[100,600,900,900]}
            ]}"#,
        ).unwrap();
        layout.blocks[0].from_coverage = true;
        let crops = prepare_crops(&page, &mut layout);
        let crop = crops[0].as_ref().unwrap();
        let px = |x: u32, y: u32| {
            let i = ((y * crop.width + x) * 3) as usize;
            [crop.rgb[i], crop.rgb[i + 1], crop.rgb[i + 2]]
        };
        assert_eq!(px(120, 120), [255, 255, 255], "claimed text masked");
        // One line below the tall block (y 0.53): neighbour kept.
        assert_eq!(px(120, 212), [0, 0, 0], "neighbour line not erased");
        // Box border ring masked, interior ink kept.
        assert_eq!(px(200, 242), [255, 255, 255], "box ring masked");
        assert_eq!(px(200, 300), [0, 0, 0], "box interior not slabbed");
    }
}

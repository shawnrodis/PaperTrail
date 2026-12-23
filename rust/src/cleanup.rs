//! Crop extraction and cleanup for raster blocks.
//!
//! - diagram/image: cropped from the 300 dpi render at the layout
//!   bbox and cleaned onto a pure-white (255,255,255) background.
//!   Near-grayscale crops (line art) become bilevel black-on-white
//!   via Otsu threshold + despeckle; colour crops keep their colour
//!   with only the paper background forced to pure white.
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

/// Clean a diagram/image crop onto pure white. Returns the cleaned
/// image and the mode used.
pub fn clean_diagram(crop: &RgbImage) -> (RgbImage, &'static str) {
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
        // Colour: keep the picture, force near-white paper to pure
        // white so the crop blends into the rebuilt page.
        let mut out = crop.clone();
        for p in out.pixels_mut() {
            let mn = *p.0.iter().min().unwrap();
            if mn >= 235 || luminance(p.0) >= 244 {
                *p = image::Rgb([255, 255, 255]);
            }
        }
        (out, "colour-white-bg")
    }
}

/// Prepare every crop block on a page. QR pixels pass through
/// byte-for-byte; diagram/image pixels are cleaned.
pub fn prepare_crops(page: &RgbImage, layout: &PageLayout) -> Vec<Option<CropImage>> {
    layout
        .blocks
        .iter()
        .map(|block| {
            if !block.kind.is_crop() {
                return None;
            }
            let (x, y, w, h) = block.bbox.to_pixels(page.width(), page.height());
            let raw = crop_rgb(page, x, y, w, h);
            let edge = edge_ink_fraction(&raw);
            if block.kind == BlockKind::Qr {
                Some(CropImage {
                    width: w,
                    height: h,
                    rgb: raw.into_raw(),
                    mode: "qr-untouched",
                    edge_ink_fraction: edge,
                })
            } else {
                let (cleaned, mode) = clean_diagram(&raw);
                Some(CropImage {
                    width: w,
                    height: h,
                    rgb: cleaned.into_raw(),
                    mode,
                    edge_ink_fraction: edge,
                })
            }
        })
        .collect()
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
        assert_eq!(out.get_pixel(10, 10).0, [200, 40, 40]);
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
        let layout = parse_layout(
            r#"{"blocks":[{"kind":"qr","bbox":[250,250,750,750]}]}"#,
        )
        .unwrap();
        let crops = prepare_crops(&page, &layout);
        let crop = crops[0].as_ref().unwrap();
        assert_eq!(crop.mode, "qr-untouched");
        let expect = crop_rgb(&page, 25, 25, 50, 50).into_raw();
        assert_eq!(crop.rgb, expect);
        assert_eq!(crop.edge_ink_fraction, 0.0, "quiet zone present");
    }
}

//! Page geometry correction before vision: deskew, sideways
//! rotation, and auto-crop of oversized blank margins.
//!
//! A scanned manual page is often a small page image centred on a
//! letter sheet, slightly rotated, or sideways. Vision layout and
//! the facsimile rebuild both assume upright content filling the
//! page, so geometry is fixed on the 300 dpi render first and the
//! corrected page size (points) travels with the page.
//!
//! Detection is projection-profile based on a downsampled ink map:
//! text lines produce a sharply peaked row profile when upright.
//! - Sideways: if the column profile is far peakier than the row
//!   profile, the page is rotated 90/270; direction is chosen by
//!   scoring both candidates for upright text anatomy (line-band
//!   ink centroid, header/footer balance) — see
//!   `sideways_rotation_deg`.
//! - Deskew: search -6..=+6 degrees for the angle maximising row
//!   profile variance; rotate (bilinear, white fill) when the best
//!   angle exceeds 0.15 degrees.
//! - Auto-crop: only when ink occupies <72% of BOTH width and
//!   height (a small page centred on a big sheet), crop to the ink
//!   bbox plus a small margin. One short axis is just a page with
//!   white space below the content or a narrow receipt; cropping
//!   it changed the page size and squeezed the layout
//!   (self-test e370b12b: receipt 288pt wide came back 120pt).

use image::{Rgb, RgbImage};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GeometryFix {
    /// Degrees the image was rotated clockwise to upright it
    /// (90/270 for sideways pages, small values for deskew).
    pub rotated_deg: f32,
    pub deskew_deg: f32,
    pub cropped: bool,
    pub notes: Vec<String>,
}

fn is_ink(p: [u8; 3]) -> bool {
    let lum = (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000;
    lum < 200
}

/// Ink points on a coarse grid (step px), for profile scoring.
fn ink_points(img: &RgbImage, step: u32) -> Vec<(f32, f32)> {
    let mut pts = Vec::new();
    let mut y = 0;
    while y < img.height() {
        let mut x = 0;
        while x < img.width() {
            if is_ink(img.get_pixel(x, y).0) {
                pts.push((x as f32, y as f32));
            }
            x += step;
        }
        y += step;
    }
    pts
}

/// Variance of the row projection after rotating points by `deg`
/// (counter-clockwise in image coords, y down). Peaked = aligned.
fn row_profile_score(pts: &[(f32, f32)], cx: f32, cy: f32, deg: f32, bins: usize) -> f64 {
    if pts.is_empty() || bins == 0 {
        return 0.0;
    }
    let a = deg.to_radians();
    let (sin, cos) = (a.sin(), a.cos());
    let mut hist = vec![0u32; bins];
    // Projected y range is roughly the image diagonal; scale bins
    // over +-diag/2 around the centre.
    let diag = ((cx * 2.0).powi(2) + (cy * 2.0).powi(2)).sqrt();
    for &(x, y) in pts {
        let (dx, dy) = (x - cx, y - cy);
        let ry = -dx * sin + dy * cos;
        let t = (ry / diag + 0.5) * bins as f32;
        if t >= 0.0 && (t as usize) < bins {
            hist[t as usize] += 1;
        }
    }
    let mean = pts.len() as f64 / bins as f64;
    hist.iter()
        .map(|&c| {
            let d = c as f64 - mean;
            d * d
        })
        .sum::<f64>()
        / bins as f64
}

/// Best deskew angle (degrees to rotate the image by, clockwise
/// positive in image coordinates) in -6..=6, or 0 when there is too
/// little ink to judge.
pub fn estimate_skew_deg(img: &RgbImage) -> f32 {
    let step = (img.width().max(img.height()) / 700).max(1);
    let pts = ink_points(img, step);
    if pts.len() < 200 {
        return 0.0;
    }
    let (cx, cy) = (img.width() as f32 / 2.0, img.height() as f32 / 2.0);
    let bins = (img.height() / step).max(16) as usize;
    let mut best_deg = 0.0f32;
    let mut best = f64::MIN;
    let mut deg = -6.0f32;
    while deg <= 6.001 {
        // Rotating the image by +deg (clockwise, y down) moves a
        // point's row coordinate by the -deg projection above.
        let score = row_profile_score(&pts, cx, cy, -deg, bins);
        if score > best {
            best = score;
            best_deg = deg;
        }
        deg += 0.25;
    }
    // Refine around the coarse winner.
    let mut deg = best_deg - 0.25;
    while deg <= best_deg + 0.251 {
        let score = row_profile_score(&pts, cx, cy, -deg, bins);
        if score > best {
            best = score;
            best_deg = deg;
        }
        deg += 0.05;
    }
    best_deg
}

/// True when text lines run vertically (sideways page): rotating
/// the projection by 90 degrees is much peakier than upright.
pub fn is_sideways(img: &RgbImage) -> bool {
    // A tall narrow page (thermal receipt) is upright by
    // shape; its barcode's vertical bars otherwise dominate
    // the projection and the page gets rotated into a strip
    // (self-test thermal-receipt, seed 6477: 288x640pt came
    // back 640x143pt). Sideways sheets are landscape.
    if img.height() as f32 > img.width() as f32 * 1.35 {
        return false;
    }
    let step = (img.width().max(img.height()) / 700).max(1);
    let pts = ink_points(img, step);
    if pts.len() < 400 {
        return false;
    }
    let (cx, cy) = (img.width() as f32 / 2.0, img.height() as f32 / 2.0);
    let bins = (img.height().max(img.width()) / step).max(16) as usize;
    let upright = row_profile_score(&pts, cx, cy, 0.0, bins);
    let sideways = row_profile_score(&pts, cx, cy, 90.0, bins);
    sideways > upright * 1.6
}

/// How upright an image looks, from text-line anatomy: in an
/// upright line the ink centroid sits below the band centre
/// (sparse ascenders above, dense x-height below, sparse
/// descenders under the baseline), and headers/titles put more
/// ink near the top than page numbers put near the bottom.
/// Positive = upright, negative = upside down.
fn upright_score(img: &RgbImage) -> f64 { upright_evidence(img).0 }

/// (score, text-line bands counted) — band count gates the
/// upside-down correction so a diagram page with two bands
/// never flips on noise.
fn upright_evidence(img: &RgbImage) -> (f64, usize) {
    let step = (img.width().max(img.height()) / 900).max(1);
    let pts = ink_points(img, step);
    if pts.len() < 200 {
        return (0.0, 0);
    }
    let h_bins = (img.height() / step).max(1) as usize;
    let mut rows = vec![0u32; h_bins];
    for &(_, y) in &pts {
        let bin = ((y as u32 / step) as usize).min(h_bins - 1);
        rows[bin] += 1;
    }
    // Line bands: contiguous ink rows, merging 1-bin gaps
    // (dotted i's, accents). Every band is recorded; which
    // bands count as text is decided below.
    // (start, last, height, ink, centroid fraction)
    let mut all_bands: Vec<(usize, usize, usize, u32, f64)> = Vec::new();
    let mut i = 0;
    while i < h_bins {
        if rows[i] == 0 {
            i += 1;
            continue;
        }
        let start = i;
        let mut last_ink = i;
        let mut gap = 0;
        while i < h_bins {
            if rows[i] > 0 {
                last_ink = i;
                gap = 0;
            } else {
                gap += 1;
                if gap > 1 {
                    break;
                }
            }
            i += 1;
        }
        let band_h = last_ink + 1 - start;
        let ink: u32 = rows[start..=last_ink].iter().sum();
        if band_h >= 3 && ink >= 20 {
            let centroid: f64 = rows[start..=last_ink]
                .iter()
                .enumerate()
                .map(|(j, &c)| (j as f64 + 0.5) * c as f64)
                .sum::<f64>()
                / ink as f64;
            all_bands.push((start, last_ink, band_h, ink,
                            centroid / band_h as f64));
        }
    }
    // Text bands: line-height bands, excluding outliers far
    // taller than the median line — a barcode at a receipt's
    // foot is one tall dense band, and counting it as text
    // (centroid weight plus footer ink) flipped an upright
    // narrow receipt 180 degrees (2026-12-28 self-test:
    // score -0.19 over 22 bands, barcode band 58 bins tall
    // against 11-15 bin text lines).
    let mut text_bands: Vec<_> = all_bands.iter()
        .filter(|b| b.2 <= 60).copied().collect();
    if !text_bands.is_empty() {
        let mut heights: Vec<usize> =
            text_bands.iter().map(|b| b.2).collect();
        heights.sort_unstable();
        let median_h = heights[heights.len() / 2] as f64;
        let cap = (median_h * 2.5).max(median_h + 6.0);
        text_bands.retain(|b| b.2 as f64 <= cap);
    }
    let bands = text_bands.len();
    let centroid_weight: f64 =
        text_bands.iter().map(|b| b.3 as f64).sum();
    let centroid_signal = if centroid_weight > 0.0 {
        text_bands.iter()
            .map(|b| (b.4 - 0.5) * b.3 as f64).sum::<f64>()
            / centroid_weight * 4.0
    } else {
        0.0
    };
    // Header/footer ink balance. With text bands to judge
    // by, every band (banner, photo, barcode included)
    // contributes at most a few text lines' worth of ink,
    // so one heavy graphic at the foot cannot outweigh a
    // page of header text. Without text bands (merged
    // columns/banners) the raw strip balance stands; the
    // band-count gate keeps it from flipping a page alone.
    let strip = (h_bins / 8).max(1);
    let header_signal = if text_bands.is_empty() {
        let top: u32 = rows[..strip.min(h_bins)].iter().sum();
        let bottom: u32 =
            rows[h_bins.saturating_sub(strip)..].iter().sum();
        if top + bottom > 0 {
            (top as f64 - bottom as f64) / (top + bottom) as f64 * 0.5
        } else {
            0.0
        }
    } else {
        let mut inks: Vec<u32> =
            text_bands.iter().map(|b| b.3).collect();
        inks.sort_unstable();
        let cap = inks[inks.len() / 2] as f64 * 3.0;
        let (mut top, mut bottom) = (0.0f64, 0.0f64);
        for b in &all_bands {
            let centre = (b.0 + b.1) as f64 / 2.0;
            let ink = (b.3 as f64).min(cap);
            if centre < strip as f64 {
                top += ink;
            } else if centre >= (h_bins - strip) as f64 {
                bottom += ink;
            }
        }
        if top + bottom > 0.0 {
            (top - bottom) / (top + bottom) * 0.5
        } else {
            0.0
        }
    };
    (centroid_signal + header_signal, bands)
}

/// Which way to rotate a sideways page: +90 (clockwise) or -90.
/// Both candidates are scored with `upright_score` (line-band
/// ink centroid + header/footer balance); the old lighter-edge
/// heuristic is only the tie-breaker for near-symmetric pages.
pub fn sideways_rotation_deg(img: &RgbImage) -> f32 {
    let cw = rotate_quarter(img, 90);
    let ccw = rotate_quarter(img, -90);
    let (score_cw, score_ccw) = (upright_score(&cw), upright_score(&ccw));
    if (score_cw - score_ccw).abs() > 0.02 {
        return if score_cw > score_ccw { 90.0 } else { -90.0 };
    }
    let (w, h) = (img.width(), img.height());
    let strip = (w / 12).max(1);
    let count = |x0: u32, x1: u32| -> usize {
        let mut n = 0;
        let mut y = 0;
        while y < h {
            let mut x = x0;
            while x < x1 {
                if is_ink(img.get_pixel(x, y).0) {
                    n += 1;
                }
                x += 4;
            }
            y += 4;
        }
        n
    };
    let left = count(0, strip);
    let right = count(w - strip, w);
    // Rotating clockwise (+90) puts the left edge at the top.
    // The top of an upright page is margin/header (lighter), so
    // put the lighter side on top.
    if left <= right {
        90.0
    } else {
        -90.0
    }
}

/// Rotate by 90/-90/180 exactly (no resampling).
pub fn rotate_quarter(img: &RgbImage, deg: i32) -> RgbImage {
    let (w, h) = (img.width(), img.height());
    match deg.rem_euclid(360) {
        0 => img.clone(),
        90 => {
            // Clockwise: (x,y) -> (h-1-y, x)
            let mut out = RgbImage::new(h, w);
            for y in 0..h {
                for x in 0..w {
                    out.put_pixel(h - 1 - y, x, *img.get_pixel(x, y));
                }
            }
            out
        }
        180 => {
            let mut out = RgbImage::new(w, h);
            for y in 0..h {
                for x in 0..w {
                    out.put_pixel(w - 1 - x, h - 1 - y, *img.get_pixel(x, y));
                }
            }
            out
        }
        270 => {
            let mut out = RgbImage::new(h, w);
            for y in 0..h {
                for x in 0..w {
                    out.put_pixel(y, w - 1 - x, *img.get_pixel(x, y));
                }
            }
            out
        }
        _ => img.clone(),
    }
}

/// Rotate by a small angle (clockwise positive, image coords),
/// bilinear, white fill, same canvas size.
pub fn rotate_small(img: &RgbImage, deg_clockwise: f32) -> RgbImage {
    if deg_clockwise.abs() < 0.01 {
        return img.clone();
    }
    let (w, h) = (img.width(), img.height());
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
    let a = deg_clockwise.to_radians();
    let (sin, cos) = (a.sin(), a.cos());
    let mut out = RgbImage::from_pixel(w, h, Rgb([255, 255, 255]));
    for y in 0..h {
        for x in 0..w {
            // Inverse map: source = rotate output point by -deg.
            let (dx, dy) = (x as f32 - cx, y as f32 - cy);
            let sx = cx + dx * cos + dy * sin;
            let sy = cy - dx * sin + dy * cos;
            if sx < 0.0 || sy < 0.0 || sx > (w - 1) as f32 || sy > (h - 1) as f32 {
                continue;
            }
            let (x0, y0) = (sx.floor() as u32, sy.floor() as u32);
            let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
            let (fx, fy) = (sx - x0 as f32, sy - y0 as f32);
            let mut px = [0f32; 3];
            for (xx, yy, weight) in [
                (x0, y0, (1.0 - fx) * (1.0 - fy)),
                (x1, y0, fx * (1.0 - fy)),
                (x0, y1, (1.0 - fx) * fy),
                (x1, y1, fx * fy),
            ] {
                let p = img.get_pixel(xx, yy).0;
                for c in 0..3 {
                    px[c] += p[c] as f32 * weight;
                }
            }
            out.put_pixel(
                x,
                y,
                Rgb([
                    px[0].round().clamp(0.0, 255.0) as u8,
                    px[1].round().clamp(0.0, 255.0) as u8,
                    px[2].round().clamp(0.0, 255.0) as u8,
                ]),
            );
        }
    }
    out
}

/// Ink bounding box (x0,y0,x1,y1 exclusive), ignoring isolated
/// specks: a row/column needs at least 3 ink pixels (sampled).
pub fn ink_bbox(img: &RgbImage) -> Option<(u32, u32, u32, u32)> {
    let (w, h) = (img.width(), img.height());
    let mut col = vec![0u32; w as usize];
    let mut row = vec![0u32; h as usize];
    for y in 0..h {
        for x in 0..w {
            if is_ink(img.get_pixel(x, y).0) {
                col[x as usize] += 1;
                row[y as usize] += 1;
            }
        }
    }
    let lo = |v: &[u32]| v.iter().position(|&c| c >= 3).map(|i| i as u32);
    let hi = |v: &[u32]| v.iter().rposition(|&c| c >= 3).map(|i| i as u32 + 1);
    Some((lo(&col)?, lo(&row)?, hi(&col)?, hi(&row)?))
}

/// Auto-crop oversized blank margins. Returns the (possibly same)
/// image and whether it cropped. Only crops an axis when ink
/// occupies <72% of it, keeping a 1.5%-of-page margin so the
/// rebuilt page still breathes like the original.
pub fn auto_crop(img: &RgbImage) -> (RgbImage, bool) {
    let (w, h) = (img.width(), img.height());
    let Some((x0, y0, x1, y1)) = ink_bbox(img) else {
        return (img.clone(), false);
    };
    let margin_x = (w as f32 * 0.015) as u32;
    let margin_y = (h as f32 * 0.015) as u32;
    let crop_x = (x1 - x0) as f32 / w as f32;
    let crop_y = (y1 - y0) as f32 / h as f32;
    let (mut nx0, mut nx1, mut ny0, mut ny1) = (0, w, 0, h);
    if crop_x < 0.72 && crop_y < 0.72 {
        nx0 = x0.saturating_sub(margin_x);
        nx1 = (x1 + margin_x).min(w);
        ny0 = y0.saturating_sub(margin_y);
        ny1 = (y1 + margin_y).min(h);
    }
    if nx0 == 0 && ny0 == 0 && nx1 == w && ny1 == h {
        return (img.clone(), false);
    }
    (
        image::imageops::crop_imm(img, nx0, ny0, nx1 - nx0, ny1 - ny0).to_image(),
        true,
    )
}

/// Full correction: sideways rotation, deskew, auto-crop.
/// Returns corrected image; caller derives page size from the
/// image dimensions at the render dpi.
#[allow(dead_code)] // default-preset wrapper, used by tests
pub fn correct_geometry(img: &RgbImage) -> (RgbImage, GeometryFix) {
    correct_geometry_with(img, true)
}

pub fn correct_geometry_with(img: &RgbImage, allow_auto_crop: bool) -> (RgbImage, GeometryFix) {
    let mut fix = GeometryFix::default();
    let mut cur = img.clone();
    if is_sideways(&cur) {
        let deg = sideways_rotation_deg(&cur);
        cur = rotate_quarter(&cur, deg as i32);
        fix.rotated_deg += deg;
        fix.notes.push(format!(
            "sideways page rotated {deg:.0} degrees to upright"
        ));
    }
    // Upside-down (180) page: strong negative upright evidence
    // across many text bands. Near-symmetric pages score near
    // zero and are left alone (still a stated limitation).
    // Tiered gate (self-test seed 22269): a sparse page —
    // heading + five body lines, content in the bottom half —
    // scored -0.43 over only 7 bands and the old >=8-band gate
    // left it upside down (45% coverage). Very strong evidence
    // needs fewer bands; weak evidence still needs many.
    let (score, bands) = upright_evidence(&cur);
    if (score < -0.12 && bands >= 8) || (score < -0.20 && bands >= 6) {
        cur = rotate_quarter(&cur, 180);
        fix.rotated_deg += 180.0;
        fix.notes.push(format!(
            "upside-down page rotated 180 degrees (upright score {score:.2} over {bands} text bands)"));
    }
    let skew = estimate_skew_deg(&cur);
    if skew.abs() > 0.15 {
        cur = rotate_small(&cur, skew);
        fix.deskew_deg = skew;
        fix.rotated_deg += skew;
        fix.notes.push(format!("deskewed by {skew:.2} degrees"));
    }
    let (cropped_img, cropped) = if allow_auto_crop {
        auto_crop(&cur)
    } else {
        (cur.clone(), false)
    };
    if cropped {
        fix.cropped = true;
        fix.notes.push(format!(
            "auto-cropped blank margins {}x{} -> {}x{} px",
            cur.width(),
            cur.height(),
            cropped_img.width(),
            cropped_img.height()
        ));
        cur = cropped_img;
    }
    (cur, fix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_page(w: u32, h: u32) -> RgbImage {
        // Lines of "text": dark bars with gaps, like paragraphs.
        let mut img = RgbImage::from_pixel(w, h, Rgb([255, 255, 255]));
        let mut y = 60;
        while y + 8 < h - 40 {
            let mut x = 50;
            while x + 40 < w - 50 {
                for yy in y..y + 8 {
                    for xx in x..x + 34 {
                        img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                    }
                }
                x += 46;
            }
            y += 26;
        }
        img
    }

    #[test]
    fn deskew_detects_and_fixes_rotation() {
        let page = text_page(800, 1000);
        let skewed = rotate_small(&page, 2.0);
        let est = estimate_skew_deg(&skewed);
        // Image rotated +2 clockwise needs -2 to fix.
        assert!((est + 2.0).abs() < 0.4, "estimated {est}");
        let (fixed, fix) = correct_geometry(&skewed);
        assert!(fix.deskew_deg.abs() > 0.15);
        assert!(estimate_skew_deg(&fixed).abs() < 0.4);
    }

    #[test]
    fn upright_page_is_left_alone() {
        let page = text_page(800, 1000);
        assert!(estimate_skew_deg(&page).abs() <= 0.15);
        assert!(!is_sideways(&page));
    }

    #[test]
    fn tall_receipt_with_barcode_is_not_sideways() {
        // Self-test seed 6477: 288x640pt receipt, barcode bars
        // dominate projection; must not rotate into a strip.
        let mut img = RgbImage::from_pixel(576, 1280, Rgb([255, 255, 255]));
        let mut y = 60;
        while y < 700 {
            let mut x = 60;
            while x < 480 {
                for yy in y..y + 10 { for xx in x..x + 34 {
                    img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                } }
                x += 46;
            }
            y += 30;
        }
        let mut x = 120;
        while x < 460 {
            for yy in 800..1150 { for xx in x..x + 6 {
                img.put_pixel(xx, yy, Rgb([0, 0, 0]));
            } }
            x += 14;
        }
        assert!(!is_sideways(&img));
    }

    #[test]
    fn sideways_page_detected_and_uprighted() {
        let page = text_page(800, 1000);
        let sideways = rotate_quarter(&page, 90);
        assert!(is_sideways(&sideways));
        let (fixed, fix) = correct_geometry(&sideways);
        assert!(fix.rotated_deg.abs() >= 90.0);
        assert!(!is_sideways(&fixed));
        assert_eq!((fixed.width(), fixed.height()), (800, 1000));
    }

    #[test]
    fn sideways_direction_uses_line_anatomy() {
        // Upright page: dense header band at top, body lines with
        // sparse ascenders above a dense x-height band.
        let mut img = RgbImage::from_pixel(800, 1000, Rgb([255, 255, 255]));
        for y in 40..70 {
            for x in 60..740 {
                img.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
        let mut y = 140;
        while y + 30 < 940 {
            let mut x = 60;
            while x + 40 < 740 {
                // Ascender tick (sparse, above).
                for yy in y..y + 8 {
                    for xx in x..x + 6 {
                        img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                    }
                }
                // X-height body (dense, below).
                for yy in y + 8..y + 22 {
                    for xx in x..x + 34 {
                        img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                    }
                }
                x += 46;
            }
            y += 44;
        }
        assert!(upright_score(&img) > upright_score(&rotate_quarter(&img, 180)));
        // Rotated clockwise: correcting rotation is -90.
        let sideways = rotate_quarter(&img, 90);
        assert!(is_sideways(&sideways));
        assert_eq!(sideways_rotation_deg(&sideways), -90.0);
        // Rotated counter-clockwise: correcting rotation is +90.
        let sideways = rotate_quarter(&img, -90);
        assert_eq!(sideways_rotation_deg(&sideways), 90.0);
        let (fixed, _) = correct_geometry(&rotate_quarter(&img, 90));
        assert_eq!((fixed.width(), fixed.height()), (800, 1000));
        assert!(upright_score(&fixed) > 0.0);
    }

    #[test]
    fn upside_down_page_is_rotated_back() {
        // Same anatomy page as sideways_direction test, flipped.
        let mut img = RgbImage::from_pixel(800, 1000, Rgb([255, 255, 255]));
        for y in 40..70 { for x in 60..740 {
            img.put_pixel(x, y, Rgb([0, 0, 0]));
        } }
        let mut y = 140;
        while y + 30 < 940 {
            let mut x = 60;
            while x + 40 < 740 {
                for yy in y..y + 8 { for xx in x..x + 6 {
                    img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                } }
                for yy in y + 8..y + 22 { for xx in x..x + 34 {
                    img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                } }
                x += 46;
            }
            y += 44;
        }
        let flipped = rotate_quarter(&img, 180);
        let (score, bands) = upright_evidence(&flipped);
        assert!(score < -0.12 && bands >= 8, "score {score} bands {bands}");
        let (fixed, fix) = correct_geometry(&flipped);
        assert!(fix.notes.iter().any(|n| n.contains("upside-down")),
            "{:?}", fix.notes);
        assert!(upright_score(&fixed) > 0.0);
        // Upright original is not flipped.
        let (_, fix2) = correct_geometry(&img);
        assert!(!fix2.notes.iter().any(|n| n.contains("upside-down")));
    }

    #[test]
    fn sparse_upside_down_page_is_rotated_back() {
        // Self-test seed 22269 shape: heading + five body lines
        // only (6-7 bands), content ending mid-page. The old
        // >=8-band gate left it upside down.
        let mut img = RgbImage::from_pixel(800, 1000, Rgb([255, 255, 255]));
        for y in 40..70 { for x in 200..600 {
            img.put_pixel(x, y, Rgb([0, 0, 0]));
        } }
        let mut y = 120;
        for _ in 0..5 {
            let mut x = 60;
            while x + 40 < 740 {
                for yy in y..y + 8 { for xx in x..x + 6 {
                    img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                } }
                for yy in y + 8..y + 22 { for xx in x..x + 34 {
                    img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                } }
                x += 46;
            }
            y += 44;
        }
        let flipped = rotate_quarter(&img, 180);
        let (score, bands) = upright_evidence(&flipped);
        assert!(bands < 8 && score < -0.20,
            "sparse flipped evidence: score {score} bands {bands}");
        let (_, fix) = correct_geometry(&flipped);
        assert!(fix.notes.iter().any(|n| n.contains("upside-down")),
            "{:?}", fix.notes);
        let (_, fix2) = correct_geometry(&img);
        assert!(!fix2.notes.iter().any(|n| n.contains("upside-down")));
    }

    #[test]
    fn auto_crop_trims_oversized_blank_margins() {
        // Small page centred on a big sheet.
        let mut sheet = RgbImage::from_pixel(1600, 2000, Rgb([255, 255, 255]));
        let inner = text_page(700, 900);
        image::imageops::overlay(&mut sheet, &inner, 450, 550);
        let (out, cropped) = auto_crop(&sheet);
        assert!(cropped);
        assert!(out.width() < 900 && out.height() < 1100, "{}x{}", out.width(), out.height());
        // A normal full page is not cropped.
        let (_, cropped2) = auto_crop(&text_page(800, 1000));
        assert!(!cropped2);
        // One short axis only (content ends mid-page, or a
        // narrow receipt): page size is preserved.
        let mut half = RgbImage::from_pixel(800, 1000, Rgb([255, 255, 255]));
        image::imageops::overlay(&mut half, &text_page(760, 500), 20, 20);
        let (out3, cropped3) = auto_crop(&half);
        assert!(!cropped3 && out3.width() == 800 && out3.height() == 1000);
    }
    #[test]
    fn narrow_receipt_with_foot_barcode_is_not_flipped() {
        // 2026-12-28 self-test narrow-receipt-long: text in
        // the top half, a heavy barcode at the foot. The
        // barcode band counted as a text band and as footer
        // ink, scored the upright page -0.19, and flipped it
        // 180 degrees; OCR then read it upside down.
        let mut img = RgbImage::from_pixel(500, 2000, Rgb([255, 255, 255]));
        let mut y = 60;
        while y < 900 {
            let mut x = 90;
            while x < 380 {
                for yy in y..y + 12 { for xx in x..x + 30 {
                    img.put_pixel(xx, yy, Rgb([0, 0, 0]));
                } }
                x += 42;
            }
            y += 44;
        }
        // Barcode: tall dense bars near the foot + digits.
        let mut x = 110;
        while x < 400 {
            for yy in 1700..1900 { for xx in x..x + 5 {
                img.put_pixel(xx, yy, Rgb([0, 0, 0]));
            } }
            x += 11;
        }
        let mut x = 130;
        while x < 380 {
            for yy in 1920..1934 { for xx in x..x + 16 {
                img.put_pixel(xx, yy, Rgb([0, 0, 0]));
            } }
            x += 26;
        }
        let (score, bands) = upright_evidence(&img);
        assert!(bands >= 8, "bands {bands}");
        assert!(score > -0.12, "upright receipt score {score}");
        let (_, fix) = correct_geometry(&img);
        assert!(!fix.notes.iter().any(|n| n.contains("upside-down")),
            "{:?}", fix.notes);
    }
}

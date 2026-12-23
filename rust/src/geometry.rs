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
//!   profile, the page is rotated 90/270; direction is chosen so
//!   the heavier ink mass (headers/footers are usually lighter than
//!   body, title blocks sit at the top) lands correctly — see
//!   `sideways_direction`.
//! - Deskew: search -6..=+6 degrees for the angle maximising row
//!   profile variance; rotate (bilinear, white fill) when the best
//!   angle exceeds 0.15 degrees.
//! - Auto-crop: when ink occupies <72% of width or height, crop to
//!   the ink bbox plus a small margin. Full-bleed bars/photos touch
//!   the edges and therefore prevent cropping on that axis.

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

/// Which way to rotate a sideways page: +90 (clockwise) or -90.
/// Heuristic: in upright documents the top strip usually carries a
/// header/title and the bottom a page number — both light — while
/// the first body lines are dense; more robustly, ascender-heavy
/// text lines make the ink centroid of each line sit above the line
/// centre. We use the simpler, testable signal: ink mass in the
/// half that becomes the top after rotation should be the half
/// with *less* ink in its outermost 8% strip (margin/header) —
/// i.e. the original top edge has the wider blank margin.
pub fn sideways_rotation_deg(img: &RgbImage) -> f32 {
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
    if crop_x < 0.72 {
        nx0 = x0.saturating_sub(margin_x);
        nx1 = (x1 + margin_x).min(w);
    }
    if crop_y < 0.72 {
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
    }
}

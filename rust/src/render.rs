//! Pdfium rendering: bundled library discovery + 300 dpi pages.
//!
//! The Pdfium binary is NOT linked at build time; it ships beside
//! the app (CI downloads the pinned bblanchon/pdfium-binaries build
//! and places `pdfium.dll` next to the Windows exe /
//! `libpdfium.dylib` in the Mac app's Contents/Frameworks, beside
//! `papertrail_core`). Search order at runtime:
//!
//! 1. `$PAPERTRAIL_PDFIUM_PATH` (file or directory)
//! 2. directory of the running executable
//! 3. `../Frameworks` from the executable (macOS .app layout)
//! 4. current working directory
//! 5. system library path
//!
//! No Pdfium anywhere is a clear, named error — conversion stops.
//! There is no text-only fallback hiding behind it.

use image::RgbImage;
use pdfium_render::prelude::*;
use std::path::{Path, PathBuf};

/// Render resolution for every page, source and verification alike.
/// Crops are embedded back at their original bbox, so 300 dpi in =
/// 300 dpi out.
pub const RENDER_DPI: f32 = 300.0;
/// Pdfium build the bundled binary must match (pdfium-render 0.9.8
/// binds this API; CI pins the same chromium/8179 archive).
pub const PDFIUM_BUILD: &str = "chromium/8179";

fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(p) = std::env::var("PAPERTRAIL_PDFIUM_PATH") {
        if !p.trim().is_empty() {
            dirs.push(PathBuf::from(p.trim()));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
            dirs.push(dir.join("..").join("Frameworks"));
        }
    }
    dirs.push(PathBuf::from("."));
    dirs
}

/// Bind Pdfium, reusing the process-wide bindings when a previous
/// conversion already loaded them (pdfium-render initializes once).
pub fn bind_pdfium() -> Result<Pdfium, String> {
    let lib_name = Pdfium::pdfium_platform_library_name();
    let mut tried: Vec<String> = Vec::new();
    for dir in candidate_dirs() {
        // Env var may point straight at the library file.
        let path = if dir.is_file() {
            dir.clone()
        } else {
            dir.join(&lib_name)
        };
        tried.push(path.display().to_string());
        if !path.is_file() {
            continue;
        }
        match Pdfium::bind_to_library(&path) {
            Ok(bindings) => return Ok(Pdfium::new(bindings)),
            Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => {
                return Ok(Pdfium::default());
            }
            Err(e) => {
                return Err(format!(
                    "Pdfium library at {} failed to load: {e}",
                    path.display()
                ));
            }
        }
    }
    match Pdfium::bind_to_system_library() {
        Ok(bindings) => Ok(Pdfium::new(bindings)),
        Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => Ok(Pdfium::default()),
        Err(e) => Err(format!(
            "Pdfium renderer not found: no {} in [{}] and no system Pdfium ({e}). \
             PaperTrail ships Pdfium {PDFIUM_BUILD} beside the app; reinstall, or set \
             PAPERTRAIL_PDFIUM_PATH to the folder containing it. Conversion cannot \
             run without the renderer — there is no text-only fallback.",
            lib_name.to_string_lossy(),
            tried.join(", ")
        )),
    }
}

pub struct PageSize {
    pub width_pt: f32,
    pub height_pt: f32,
}

/// Page count + displayed page sizes (points), without rendering.
pub fn page_sizes(input: &Path) -> Result<Vec<PageSize>, String> {
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_file(input, None)
        .map_err(|e| format!("could not open PDF '{}' with Pdfium: {e}", input.display()))?;
    let pages = doc.pages();
    if pages.is_empty() {
        return Err(format!("'{}' has no pages", input.display()));
    }
    let mut out = Vec::with_capacity(pages.len() as usize);
    for i in 0..pages.len() {
        let page = pages
            .get(i)
            .map_err(|e| format!("could not load page {}: {e}", i + 1))?;
        out.push(PageSize {
            width_pt: page.width().value,
            height_pt: page.height().value,
        });
    }
    Ok(out)
}

/// Render one page at exactly `dpi` on a pure-white background,
/// annotations and form data included (what a reader would show).
/// Each CPU worker opens its own document handle; pdfium-render's
/// thread_safe bindings serialize the native calls themselves, so
/// the parallelism win is PNG encode / cleanup / verify overlapping
/// the GPU vision queue, not simultaneous native renders.
pub fn render_page(
    input: &Path,
    index: usize,
    width_pt: f32,
    height_pt: f32,
    dpi: f32,
) -> Result<RgbImage, String> {
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_file(input, None)
        .map_err(|e| format!("could not open PDF '{}' with Pdfium: {e}", input.display()))?;
    let page = doc
        .pages()
        .get(index as PdfPageIndex)
        .map_err(|e| format!("could not load page {}: {e}", index + 1))?;
    let px_w = ((width_pt / 72.0) * dpi).round().max(1.0) as i32;
    let px_h = ((height_pt / 72.0) * dpi).round().max(1.0) as i32;
    let config = PdfRenderConfig::new()
        .set_fixed_size(px_w, px_h)
        .set_clear_color(PdfColor::WHITE)
        .render_annotations(true)
        .render_form_data(true)
        .use_print_quality(true);
    let bitmap = page
        .render_with_config(&config)
        .map_err(|e| format!("Pdfium render failed on page {}: {e}", index + 1))?;
    let image = bitmap
        .as_image()
        .map_err(|e| format!("Pdfium bitmap conversion failed on page {}: {e}", index + 1))?;
    Ok(image.into_rgb8())
}

/// Encode a rendered page as PNG for the vision model. Fast
/// compression: the bytes are base64'd to local Ollama, not stored.
pub fn encode_png(img: &RgbImage) -> Result<Vec<u8>, String> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::ImageEncoder;
    let mut buf = Vec::new();
    let enc = PngEncoder::new_with_quality(&mut buf, CompressionType::Fast, FilterType::Adaptive);
    enc.write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(buf)
}

/// Downsampled ink mask (1 bit per pixel at ~100 dpi) retained per
/// page for source-vs-output verification, instead of keeping every
/// 300 dpi page in memory. Ink = luminance below 200.
#[derive(Debug, Clone)]
pub struct InkMask {
    pub width: u32,
    pub height: u32,
    pub bits: Vec<u8>,
    pub ink_fraction: f32,
    /// Ink pixels in the outermost rows/columns of the full-res page
    /// (miscrop/clipping signal), as a fraction of edge pixels.
    pub edge_ink_fraction: f32,
}

impl InkMask {
    pub fn ink_at(&self, x: u32, y: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        let i = (y * self.width + x) as usize;
        self.bits.get(i / 8).map(|b| b & (1 << (i % 8)) != 0).unwrap_or(false)
    }
}

pub fn ink_mask(img: &RgbImage) -> InkMask {
    let (w, h) = (img.width(), img.height());
    // ~100 dpi mask regardless of render dpi: factor 3 at 300 dpi.
    let factor = ((w as f32 / 850.0).round() as u32).max(1);
    let mw = (w / factor).max(1);
    let mh = (h / factor).max(1);
    let mut bits = vec![0u8; ((mw * mh) as usize).div_ceil(8)];
    let mut ink = 0usize;
    for my in 0..mh {
        for mx in 0..mw {
            // Any ink in the source block marks the mask pixel, so
            // thin rules survive downsampling.
            let mut found = false;
            'block: for dy in 0..factor {
                for dx in 0..factor {
                    let x = (mx * factor + dx).min(w - 1);
                    let y = (my * factor + dy).min(h - 1);
                    let p = img.get_pixel(x, y).0;
                    let lum = (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000;
                    if lum < 200 {
                        found = true;
                        break 'block;
                    }
                }
            }
            if found {
                let i = (my * mw + mx) as usize;
                bits[i / 8] |= 1 << (i % 8);
                ink += 1;
            }
        }
    }
    let edge = 3u32.min(w).min(h);
    let mut edge_ink = 0usize;
    let mut edge_total = 0usize;
    let mut scan = |x: u32, y: u32| {
        let p = img.get_pixel(x, y).0;
        let lum = (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000;
        edge_total += 1;
        if lum < 200 {
            edge_ink += 1;
        }
    };
    for x in 0..w {
        for d in 0..edge {
            scan(x, d);
            scan(x, h - 1 - d);
        }
    }
    for y in 0..h {
        for d in 0..edge {
            scan(d, y);
            scan(w - 1 - d, y);
        }
    }
    InkMask {
        width: mw,
        height: mh,
        bits,
        ink_fraction: ink as f32 / (mw * mh).max(1) as f32,
        edge_ink_fraction: if edge_total > 0 {
            edge_ink as f32 / edge_total as f32
        } else {
            0.0
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ink_mask_marks_dark_blocks_and_edges() {
        let mut img = RgbImage::from_pixel(90, 90, image::Rgb([255, 255, 255]));
        for y in 30..60 {
            for x in 30..60 {
                img.put_pixel(x, y, image::Rgb([0, 0, 0]));
            }
        }
        let m = ink_mask(&img);
        assert!(m.ink_fraction > 0.05 && m.ink_fraction < 0.2);
        assert_eq!(m.edge_ink_fraction, 0.0);
        img.put_pixel(0, 0, image::Rgb([0, 0, 0]));
        assert!(ink_mask(&img).edge_ink_fraction > 0.0);
    }

    #[test]
    fn png_encode_roundtrips_size() {
        let img = RgbImage::from_pixel(8, 4, image::Rgb([10, 20, 30]));
        let png = encode_png(&img).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }
}

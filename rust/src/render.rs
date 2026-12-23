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
/// Each CPU worker renders through its own Pdfium library copy
/// (see parallel section below), so native renders run truly in
/// parallel; the serialized pdfium-render path is the fallback
/// when a per-thread copy cannot be loaded.
pub fn render_page(
    input: &Path,
    index: usize,
    width_pt: f32,
    height_pt: f32,
    dpi: f32,
) -> Result<RgbImage, String> {
    match render_page_parallel(input, index, width_pt, height_pt, dpi) {
        Ok(img) => Ok(img),
        Err(e) if e.starts_with("setup:") => {
            render_page_serial(input, index, width_pt, height_pt, dpi)
        }
        Err(e) => Err(e),
    }
}

fn render_page_serial(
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
    fn parallel_render_falls_back_without_library() {
        // No bundled Pdfium in the test env: setup error, and the
        // public entry point reports the named Pdfium error via
        // the serialized fallback instead of panicking.
        if !parallel_render_available() {
            let r = render_page(Path::new("/nonexistent.pdf"), 0, 612.0, 792.0, 72.0);
            assert!(r.is_err());
        }
    }

    #[test]
    fn png_encode_roundtrips_size() {
        let img = RgbImage::from_pixel(8, 4, image::Rgb([10, 20, 30]));
        let png = encode_png(&img).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }
}

// ------------------------------------------------- parallel Pdfium
//
// Pdfium itself is single-threaded: pdfium-render's thread_safe
// bindings marshal every native call through one mutex, so renders
// serialize. To render truly in parallel, each worker thread loads
// its OWN copy of the Pdfium library file (a uniquely-named copy in
// the temp dir; the OS loader gives each copy separate globals)
// and calls the FPDF C API directly. Instances are thread-local
// and reused across pages/conversions. Any failure to set an
// instance up falls back to the serialized pdfium-render path —
// slower, never wrong.

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_ulong, c_void, CString};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

type Handle = *mut c_void;
type FnInit = unsafe extern "C" fn();
type FnLoadDoc = unsafe extern "C" fn(*const c_char, *const c_char) -> Handle;
type FnCloseDoc = unsafe extern "C" fn(Handle);
type FnLoadPage = unsafe extern "C" fn(Handle, c_int) -> Handle;
type FnClosePage = unsafe extern "C" fn(Handle);
type FnBitmapCreate = unsafe extern "C" fn(c_int, c_int, c_int) -> Handle;
type FnBitmapFill = unsafe extern "C" fn(Handle, c_int, c_int, c_int, c_int, c_ulong);
type FnRender = unsafe extern "C" fn(Handle, Handle, c_int, c_int, c_int, c_int, c_int, c_int);
type FnBitmapBuffer = unsafe extern "C" fn(Handle) -> *mut c_void;
type FnBitmapStride = unsafe extern "C" fn(Handle) -> c_int;
type FnBitmapDestroy = unsafe extern "C" fn(Handle);
type FnLastError = unsafe extern "C" fn() -> c_ulong;
type FnInitForm = unsafe extern "C" fn(Handle, *mut c_void) -> Handle;
type FnExitForm = unsafe extern "C" fn(Handle);
type FnFormPage = unsafe extern "C" fn(Handle, Handle);
type FnFflDraw =
    unsafe extern "C" fn(Handle, Handle, Handle, c_int, c_int, c_int, c_int, c_int, c_int);

struct PdfiumInstance {
    _lib: libloading::Library,
    load_doc: FnLoadDoc,
    close_doc: FnCloseDoc,
    load_page: FnLoadPage,
    close_page: FnClosePage,
    bitmap_create: FnBitmapCreate,
    bitmap_fill: FnBitmapFill,
    render: FnRender,
    bitmap_buffer: FnBitmapBuffer,
    bitmap_stride: FnBitmapStride,
    bitmap_destroy: FnBitmapDestroy,
    last_error: FnLastError,
    init_form: Option<FnInitForm>,
    exit_form: Option<FnExitForm>,
    form_after_load: Option<FnFormPage>,
    form_before_close: Option<FnFormPage>,
    ffl_draw: Option<FnFflDraw>,
    /// Cached open document (path, doc handle, form handle, form info).
    doc: Option<(PathBuf, Handle, Handle, Box<[u8; 1024]>)>,
}

impl Drop for PdfiumInstance {
    fn drop(&mut self) {
        // Never leak an open document: on Windows the cached
        // FPDF handle keeps the source/output PDF locked
        // ("file is in use in papertrail_flutter") long after
        // conversion finished.
        self.close_doc();
    }
}

impl PdfiumInstance {
    fn close_doc(&mut self) {
        if let Some((_, doc, form, _info)) = self.doc.take() {
            unsafe {
                if !form.is_null() {
                    if let Some(exit) = self.exit_form {
                        exit(form);
                    }
                }
                (self.close_doc)(doc);
            }
        }
    }

    fn render(
        &mut self,
        input: &Path,
        index: usize,
        width_pt: f32,
        height_pt: f32,
        dpi: f32,
    ) -> Result<RgbImage, String> {
        let need_open = match &self.doc {
            Some((path, _, _, _)) => path != input,
            None => true,
        };
        if need_open {
            self.close_doc();
            let c_path = CString::new(input.to_string_lossy().as_bytes())
                .map_err(|_| "input path contains NUL".to_string())?;
            let doc = unsafe { (self.load_doc)(c_path.as_ptr(), std::ptr::null()) };
            if doc.is_null() {
                let code = unsafe { (self.last_error)() };
                return Err(format!(
                    "could not open PDF '{}' with Pdfium (error {code})",
                    input.display()
                ));
            }
            let mut info = Box::new([0u8; 1024]);
            // FPDF_FORMFILLINFO.version = 2, all callbacks NULL.
            info[0..4].copy_from_slice(&2i32.to_ne_bytes());
            let form = match self.init_form {
                Some(init) => unsafe { init(doc, info.as_mut_ptr() as *mut c_void) },
                None => std::ptr::null_mut(),
            };
            self.doc = Some((input.to_path_buf(), doc, form, info));
        }
        let (_, doc, form, _) = self.doc.as_ref().unwrap();
        let (doc, form) = (*doc, *form);
        let page = unsafe { (self.load_page)(doc, index as c_int) };
        if page.is_null() {
            self.close_doc();
            return Err(format!("could not load page {}", index + 1));
        }
        let px_w = ((width_pt / 72.0) * dpi).round().max(1.0) as c_int;
        let px_h = ((height_pt / 72.0) * dpi).round().max(1.0) as c_int;
        // FPDF_ANNOT | FPDF_PRINTING: annotations + form data,
        // print quality — same as the pdfium-render config.
        const FLAGS: c_int = 0x01 | 0x800;
        let bitmap = unsafe { (self.bitmap_create)(px_w, px_h, 0) };
        if bitmap.is_null() {
            unsafe { (self.close_page)(page) };
            self.close_doc();
            return Err(format!("Pdfium bitmap allocation failed on page {}", index + 1));
        }
        let result = (|| {
            unsafe {
                (self.bitmap_fill)(bitmap, 0, 0, px_w, px_h, 0xFFFF_FFFF);
                if !form.is_null() {
                    if let Some(after) = self.form_after_load {
                        after(page, form);
                    }
                }
                (self.render)(bitmap, page, 0, 0, px_w, px_h, 0, FLAGS);
                if !form.is_null() {
                    if let Some(draw) = self.ffl_draw {
                        draw(form, bitmap, page, 0, 0, px_w, px_h, 0, FLAGS);
                    }
                    if let Some(before) = self.form_before_close {
                        before(page, form);
                    }
                }
                let stride = (self.bitmap_stride)(bitmap);
                let buffer = (self.bitmap_buffer)(bitmap) as *const u8;
                if buffer.is_null() || stride <= 0 {
                    return Err(format!("Pdfium render failed on page {}", index + 1));
                }
                // BGRx -> RGB.
                let mut img = RgbImage::new(px_w as u32, px_h as u32);
                for y in 0..px_h as usize {
                    let row = buffer.add(y * stride as usize);
                    for x in 0..px_w as usize {
                        let p = row.add(x * 4);
                        img.put_pixel(
                            x as u32,
                            y as u32,
                            image::Rgb([*p.add(2), *p.add(1), *p]),
                        );
                    }
                }
                Ok(img)
            }
        })();
        unsafe {
            (self.bitmap_destroy)(bitmap);
            (self.close_page)(page);
        }
        // Detach from the file immediately. Caching the open
        // document across renders kept source AND output PDFs
        // locked on Windows after conversion/review (Explorer:
        // "file is in use in papertrail_flutter"), because
        // review renders run on a long-lived UI thread and
        // worker thread-locals outlive the conversion. Reopening
        // per page is milliseconds next to a 300 dpi render.
        self.close_doc();
        result
    }
}

static INSTANCE_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn pdfium_library_path() -> Option<PathBuf> {
    let lib_name = Pdfium::pdfium_platform_library_name();
    for dir in candidate_dirs() {
        let path = if dir.is_file() {
            dir.clone()
        } else {
            dir.join(&lib_name)
        };
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn load_instance() -> Result<PdfiumInstance, String> {
    let source = pdfium_library_path()
        .ok_or_else(|| "no bundled Pdfium library file for per-thread copy".to_string())?;
    let n = INSTANCE_COUNTER.fetch_add(1, AtomicOrdering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "papertrail-pdfium-{}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("pdfium copy dir: {e}"))?;
    let file_name = source
        .file_name()
        .map(|f| f.to_os_string())
        .unwrap_or_else(|| "pdfium".into());
    let copy = dir.join(&file_name);
    let source_len = std::fs::metadata(&source).map(|m| m.len()).unwrap_or(0);
    let copy_len = std::fs::metadata(&copy).map(|m| m.len()).unwrap_or(0);
    if copy_len != source_len {
        std::fs::copy(&source, &copy).map_err(|e| format!("pdfium copy: {e}"))?;
    }
    let lib = unsafe { libloading::Library::new(&copy) }
        .map_err(|e| format!("pdfium copy load: {e}"))?;
    macro_rules! sym {
        ($name:literal, $ty:ty) => {{
            let s: libloading::Symbol<$ty> = unsafe { lib.get($name.as_bytes()) }
                .map_err(|e| format!("pdfium symbol {}: {e}", $name))?;
            *s
        }};
        (opt $name:literal, $ty:ty) => {{
            let s: Result<libloading::Symbol<$ty>, _> = unsafe { lib.get($name.as_bytes()) };
            s.ok().map(|s| *s)
        }};
    }
    let init: FnInit = sym!("FPDF_InitLibrary", FnInit);
    let instance = PdfiumInstance {
        load_doc: sym!("FPDF_LoadDocument", FnLoadDoc),
        close_doc: sym!("FPDF_CloseDocument", FnCloseDoc),
        load_page: sym!("FPDF_LoadPage", FnLoadPage),
        close_page: sym!("FPDF_ClosePage", FnClosePage),
        bitmap_create: sym!("FPDFBitmap_Create", FnBitmapCreate),
        bitmap_fill: sym!("FPDFBitmap_FillRect", FnBitmapFill),
        render: sym!("FPDF_RenderPageBitmap", FnRender),
        bitmap_buffer: sym!("FPDFBitmap_GetBuffer", FnBitmapBuffer),
        bitmap_stride: sym!("FPDFBitmap_GetStride", FnBitmapStride),
        bitmap_destroy: sym!("FPDFBitmap_Destroy", FnBitmapDestroy),
        last_error: sym!("FPDF_GetLastError", FnLastError),
        init_form: sym!(opt "FPDFDOC_InitFormFillEnvironment", FnInitForm),
        exit_form: sym!(opt "FPDFDOC_ExitFormFillEnvironment", FnExitForm),
        form_after_load: sym!(opt "FORM_OnAfterLoadPage", FnFormPage),
        form_before_close: sym!(opt "FORM_OnBeforeClosePage", FnFormPage),
        ffl_draw: sym!(opt "FPDF_FFLDraw", FnFflDraw),
        _lib: lib,
        doc: None,
    };
    unsafe { init() };
    Ok(instance)
}

thread_local! {
    static INSTANCE: RefCell<Option<Result<PdfiumInstance, String>>> =
        const { RefCell::new(None) };
}

/// Render via this thread's own Pdfium copy; Err only for setup
/// failures the caller may fall back from, distinguished by the
/// `setup:` prefix.
fn render_page_parallel(
    input: &Path,
    index: usize,
    width_pt: f32,
    height_pt: f32,
    dpi: f32,
) -> Result<RgbImage, String> {
    // FPDF_LoadDocument path encoding is not reliably UTF-8 on
    // Windows for non-ASCII paths; those take the serialized path.
    if !input.to_string_lossy().is_ascii() {
        return Err("setup: non-ASCII path".to_string());
    }
    INSTANCE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(load_instance());
        }
        match slot.as_mut().unwrap() {
            Ok(instance) => instance.render(input, index, width_pt, height_pt, dpi),
            Err(e) => Err(format!("setup: {e}")),
        }
    })
}

/// Close any document this thread's Pdfium instance still
/// holds open. Renders already close after every page; this is
/// the belt-and-braces detach callers make when a conversion /
/// review render finishes so no PDF stays locked by the app.
pub fn release_cached_documents() {
    INSTANCE.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            if let Some(Ok(instance)) = slot.as_mut() {
                instance.close_doc();
            }
        }
    });
}

/// True when per-thread Pdfium copies are in use on this thread
/// (report/diagnostics).
pub fn parallel_render_available() -> bool {
    pdfium_library_path().is_some()
}

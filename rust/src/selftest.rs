//! In-app synthetic self-test ("Quick learn" / "Deep learn").
//!
//! Generates scanned-looking documents with known ground truth
//! (bills, receipts, manuals, warranty columns, forms, rotated
//! pages, ...), converts each through the real pipeline, and
//! scores selectable-text word coverage against ground truth.
//! Scorecard is written incrementally after every category, so
//! stopping at any point (or closing the app) keeps partial
//! results; the failure export is capped for upload limits.
//! Synthetic only — no real documents, seeded for reproducibility.

use crate::layout::{parse_layout, PageLayout};
use serde::Serialize;
use std::path::{Path, PathBuf};

pub const EXPORT_CAP_BYTES: usize = 8 * 1024 * 1024;

#[derive(Serialize, Clone, Default)]
pub struct CategoryResult {
    pub name: String,
    pub pages: usize,
    pub status: String, // pass | fail | error | not-run
    pub word_coverage: f32,
    /// Excess output words beyond ground truth, as a
    /// fraction of ground-truth words. Coverage alone
    /// called duplicated/garbled pages "pass" (seed 6477:
    /// utility-bill 100% coverage, every line twice).
    #[serde(default)]
    pub duplicate_word_frac: f32,
    /// Rendered output/source ink ratio and 16x16 grid ink
    /// MAE. Word presence alone passed scrambled pages:
    /// duplicates were image crops over native text, so
    /// extracted text was clean while ink doubled
    /// (seed 31264 receipt 100% cov, ink ratio 3.5).
    #[serde(default)]
    pub ink_ratio: f32,
    #[serde(default)]
    pub grid_mae: f32,
    pub ground_truth_words: usize,
    pub output_chars: usize,
    pub elapsed_ms: u64,
    pub note: String,
}

#[derive(Serialize, Clone, Default)]
pub struct Scorecard {
    pub mode: String,
    pub seed: u64,
    pub partial: bool,
    pub elapsed_ms: u64,
    pub categories: Vec<CategoryResult>,
    pub export_path: Option<String>,
    pub export_bytes: usize,
    pub export_omitted: Vec<String>,
    pub error: Option<String>,
    /// Rust core build stamp (version+git sha from CI).
    /// Seed 14378: Dart updated but core DLL apparently
    /// did not, and nothing in the export could prove
    /// which core ran. Now it can.
    #[serde(default)]
    pub core_build: String,
    #[serde(default)]
    pub model: String,
}

struct Category {
    name: &'static str,
    /// Clean pages as layout JSON (ground truth = block text).
    pages: Vec<&'static str>,
    width_pt: f32,
    height_pt: f32,
    rotate_deg: i32,
    skew_deg: f32,
    noise: u32,
    fade: f32,
}

fn cat(name: &'static str, pages: Vec<&'static str>) -> Category {
    Category { name, pages, width_pt: 612.0, height_pt: 792.0,
        rotate_deg: 0, skew_deg: 0.6, noise: 900, fade: 0.06 }
}

const BODY: &str = "This synthetic document was generated locally by PaperTrail for self testing. \
Every printed word on this page is known in advance, so the conversion can be scored exactly \
instead of judged by eye. The quick brown fox jumps over the lazy dog near the river bank. \
Pack my box with five dozen liquor jugs before the meeting on Tuesday morning at nine.";

fn categories(mode: &str, seed: u64) -> Vec<Category> {
    let variant = (seed % 3) as usize;
    let amounts = ["$142.18", "$87.40", "$231.99"][variant];
    let mut bill = cat("utility-bill", vec![Box::leak(format!(r##"{{"blocks":[
      {{"kind":"section_bar","bbox":[40,40,960,95],"text":"CITY POWER AND WATER","fill":"#123a6d","color":"#ffffff"}},
      {{"kind":"text","bbox":[60,120,520,220],"text":"Account holder: J. Example\nService address: 12 Sample Street\nAccount number: 0042-8817-03","font_size_pt":12}},
      {{"kind":"box","bbox":[600,120,940,230],"stroke":"#123a6d"}},
      {{"kind":"text","bbox":[620,135,920,215],"text":"AMOUNT DUE {amounts}\nDue date: January 15\nPay online or by mail","font_size_pt":13,"bold":true}},
      {{"kind":"table","bbox":[60,270,940,520],"rows":[["Service","Usage","Charge"],["Electric","412 kWh","$61.20"],["Water","9 units","$38.55"],["Sewer","9 units","$27.10"],["Taxes and fees","","$15.33"]],"grid":true}},
      {{"kind":"text","bbox":[60,560,940,760],"text":"{BODY}","font_size_pt":11}}
    ]}}"##).into_boxed_str()) as &'static str]);
    bill.skew_deg = 0.4;
    let receipt = {
        let mut c = cat("thermal-receipt", vec![r##"{"blocks":[
          {"kind":"text","bbox":[120,40,880,300],"text":"SAMPLE MART\n123 Example Avenue\nOpen daily 7am to 10pm\n\nMilk 1 gallon        4.29\nEggs dozen           3.99\nCoffee beans         11.50\nPaper towels         6.75\n\nSubtotal            26.53\nTax                  1.59\nTOTAL               28.12\nCash                30.00\nChange               1.88\n\nThank you for shopping","font_size_pt":13,"align":"center"},
          {"kind":"diagram","bbox":[300,640,700,760]},
          {"kind":"text","bbox":[250,770,750,820],"text":"8 901234 567890","font_size_pt":12,"align":"center"}
        ]}"##]);
        c.width_pt = 288.0; c.height_pt = 640.0; c.fade = 0.22; c.noise = 1600; c
    };
    let manual = cat("owners-manual", vec![r##"{"blocks":[
      {"kind":"section_bar","bbox":[40,40,960,100],"text":"WIDGET X200 - SETUP GUIDE","fill":"#222222","color":"#ffffff"},
      {"kind":"text","bbox":[60,130,560,420],"text":"1. Unpack the widget and check all parts are present.\n2. Connect the power cable to the rear socket.\n3. Press and hold the power button for three seconds.\n4. Follow the on-screen prompts to finish setup.\n\nWARNING: Keep the widget away from water. Do not open the casing; there are no user serviceable parts inside.","font_size_pt":12},
      {"kind":"diagram","bbox":[600,130,940,420]},
      {"kind":"text","bbox":[600,435,940,475],"text":"Figure 1: Rear panel connections","font_size_pt":10,"italic":true,"align":"center"},
      {"kind":"table","bbox":[60,520,940,720],"rows":[["Part","Qty","Description"],["A","1","Widget body"],["B","1","Power cable"],["C","4","Mounting screws"]],"grid":true},
      {"kind":"text","bbox":[60,750,940,790],"text":"Model X200 - Page 1 of 12 - Printed on recycled paper","font_size_pt":9,"align":"center"}
    ]}"##]);
    let warranty = cat("warranty-columns", vec![r##"{"blocks":[
      {"kind":"section_bar","bbox":[20,60,330,110],"text":"LIMITED WARRANTY","fill":"#023866","color":"#ffffff"},
      {"kind":"section_bar","bbox":[345,60,655,110],"text":"GARANTIA LIMITADA","fill":"#023866","color":"#ffffff"},
      {"kind":"section_bar","bbox":[670,60,980,110],"text":"GARANTIE LIMITEE","fill":"#023866","color":"#ffffff"},
      {"kind":"text","bbox":[30,140,320,700],"text":"This limited warranty covers any manufacturing defect present prior to the time of use. The manufacturer reserves the right to repair or replace the defective product with a similar item of equal or greater value. Keep this warranty card and your original receipt as proof of purchase.","font_size_pt":11},
      {"kind":"text","bbox":[355,140,645,700],"text":"Esta garantia limitada cubre cualquier defecto de fabricacion presente antes del momento de uso. El fabricante se reserva el derecho de reparar o reemplazar el producto defectuoso con un articulo similar de igual o mayor valor. Conserve esta tarjeta de garantia y su recibo original.","font_size_pt":11},
      {"kind":"text","bbox":[680,140,970,700],"text":"Cette garantie limitee couvre tout defaut de fabrication present avant le moment de l'utilisation. Le fabricant se reserve le droit de reparer ou de remplacer le produit defectueux par un article similaire de valeur egale ou superieure. Conservez cette carte de garantie et votre recu original.","font_size_pt":11},
      {"kind":"text","bbox":[30,730,970,780],"text":"WE HAVE SOLUTIONS TO HELP YOU SLEEP BETTER","font_size_pt":12,"bold":true,"align":"center"}
    ]}"##]);
    let form = cat("form", vec![r##"{"blocks":[
      {"kind":"text","bbox":[60,50,940,110],"text":"APPLICATION FORM","font_size_pt":20,"bold":true,"align":"center"},
      {"kind":"text","bbox":[60,150,940,520],"text":"Full name: ________________________________\n\nDate of birth: ____ / ____ / ________\n\nEmail address: ________________________________\n\n[ ] I agree to the terms and conditions\n[ ] Send me updates by email\n[ ] I need assistance completing this form\n\nSignature: ________________________________   Date: ____________","font_size_pt":13},
      {"kind":"box","bbox":[60,560,940,700],"stroke":"#444444"},
      {"kind":"text","bbox":[80,580,920,680],"text":"Office use only. Received by: ____________  Reference: ____________","font_size_pt":11}
    ]}"##]);
    let mut sideways = cat("sideways-page", vec![Box::leak(format!(r##"{{"blocks":[
      {{"kind":"text","bbox":[60,60,940,160],"text":"SIDEWAYS REFERENCE CHART","font_size_pt":18,"bold":true,"align":"center"}},
      {{"kind":"text","bbox":[60,200,940,700],"text":"{BODY}","font_size_pt":12}}
    ]}}"##).into_boxed_str()) as &'static str]);
    sideways.rotate_deg = 90; sideways.skew_deg = 0.0;

    let mut out = vec![bill, receipt, manual, warranty, form, sideways];
    if mode != "deep" { return out; }

    let invoice = cat("invoice", vec![r##"{"blocks":[
      {"kind":"text","bbox":[60,50,600,180],"text":"EXAMPLE SERVICES LLC\nInvoice 1042\nIssued January 3","font_size_pt":13},
      {"kind":"table","bbox":[60,230,940,520],"rows":[["Item","Hours","Rate","Amount"],["Consulting","6","$95","$570"],["Travel","","","$84"],["Materials","","","$129"]],"grid":true},
      {"kind":"text","bbox":[560,560,940,680],"text":"Subtotal $783\nTax $47\nTOTAL DUE $830","font_size_pt":13,"bold":true},
      {"kind":"text","bbox":[60,720,940,780],"text":"Payment due within thirty days. Thank you for your business.","font_size_pt":11}
    ]}"##]);
    let letter = cat("letter", vec![Box::leak(format!(r##"{{"blocks":[
      {{"kind":"text","bbox":[80,70,920,760],"text":"Dear Ms Example,\n\nThank you for your letter of last Tuesday. {BODY}\n\nWe look forward to hearing from you soon.\n\nYours sincerely,\nA. Sample","font_size_pt":12}}
    ]}}"##).into_boxed_str()) as &'static str]);
    let mut label = cat("shipping-label", vec![r##"{"blocks":[
      {"kind":"box","bbox":[60,60,940,760],"stroke":"#000000"},
      {"kind":"text","bbox":[100,100,900,420],"text":"SHIP TO:\nJ EXAMPLE\n12 SAMPLE STREET\nSPRINGFIELD VA 22150\n\nPriority Mail - 2 lb","font_size_pt":16,"bold":true},
      {"kind":"diagram","bbox":[200,480,800,640]},
      {"kind":"text","bbox":[250,660,750,710],"text":"9400 1000 2000 3000 4000","font_size_pt":13,"align":"center"}
    ]}"##]);
    label.width_pt = 432.0; label.height_pt = 576.0;
    let book = cat("book-page", vec![Box::leak(format!(r##"{{"blocks":[
      {{"kind":"text","bbox":[90,70,910,720],"text":"Chapter Four\n\n{BODY} {BODY}","font_size_pt":11}},
      {{"kind":"text","bbox":[90,740,910,800],"text":"1. A footnote with small print at the bottom of the page.","font_size_pt":8}},
      {{"kind":"text","bbox":[450,820,550,855],"text":"42","font_size_pt":10,"align":"center"}}
    ]}}"##).into_boxed_str()) as &'static str]);
    let newsletter = cat("newsletter", vec![r##"{"blocks":[
      {"kind":"section_bar","bbox":[40,40,960,110],"text":"THE SAMPLE GAZETTE","fill":"#7a1f1f","color":"#ffffff"},
      {"kind":"text","bbox":[60,140,600,700],"text":"Local library opens new reading room this spring, with evening hours on Thursdays and a community archive of photographs dating back to 1912. Residents are invited to bring documents for scanning during the opening week.","font_size_pt":12},
      {"kind":"diagram","bbox":[630,140,940,420]},
      {"kind":"text","bbox":[630,435,940,485],"text":"The new reading room on opening day.","font_size_pt":10,"italic":true,"align":"center"},
      {"kind":"box","bbox":[630,520,940,720],"fill":"#f2ead8","stroke":"#7a1f1f"},
      {"kind":"text","bbox":[650,545,920,700],"text":"A room full of light, said the mayor at the ceremony.","font_size_pt":14,"italic":true,"align":"center"}
    ]}"##]);
    let certificate = cat("certificate", vec![r##"{"blocks":[
      {"kind":"box","bbox":[50,50,950,800],"stroke":"#8a6d1f"},
      {"kind":"text","bbox":[100,120,900,650],"text":"Certificate of Achievement\n\nPresented to\nJ. Example\n\nfor outstanding work in synthetic document testing\n\nAwarded this day by the Sample Institute","font_size_pt":16,"align":"center"},
      {"kind":"badge","bbox":[430,670,570,800],"text":"SEAL","fill":"#8a6d1f","color":"#ffffff"}
    ]}"##]);
    let mut upside = cat("upside-down-page", vec![Box::leak(format!(r##"{{"blocks":[
      {{"kind":"text","bbox":[60,60,940,160],"text":"REFERENCE NOTES","font_size_pt":18,"bold":true,"align":"center"}},
      {{"kind":"text","bbox":[60,200,940,700],"text":"{BODY}","font_size_pt":12}}
    ]}}"##).into_boxed_str()) as &'static str]);
    upside.rotate_deg = 180; upside.skew_deg = 0.0;
    let out_of_order = cat("out-of-order-pages", vec![
        r##"{"blocks":[{"kind":"text","bbox":[60,60,940,700],"text":"Second page of the report. The results described here follow from the method on page one. Measurements were taken three times and averaged. Page 2","font_size_pt":12}]}"##,
        r##"{"blocks":[{"kind":"text","bbox":[60,60,940,700],"text":"First page of the report. This document describes a simple method for measuring synthetic pages. Page 1","font_size_pt":12}]}"##,
    ]);
    let mut noisy = cat("noisy-low-contrast", vec![Box::leak(format!(r##"{{"blocks":[
      {{"kind":"text","bbox":[60,60,940,160],"text":"FADED MEMORANDUM","font_size_pt":16,"bold":true}},
      {{"kind":"text","bbox":[60,200,940,700],"text":"{BODY}","font_size_pt":12}}
    ]}}"##).into_boxed_str()) as &'static str]);
    noisy.noise = 9000; noisy.fade = 0.38; noisy.skew_deg = 1.4;
    let stamped = cat("stamp-and-handwriting", vec![Box::leak(format!(r##"{{"blocks":[
      {{"kind":"text","bbox":[60,60,940,650],"text":"DELIVERY NOTE\n\n{BODY}","font_size_pt":12}},
      {{"kind":"section_bar","bbox":[560,620,930,700],"text":"RECEIVED","fill":"#b00020","color":"#ffffff","rotation_deg":-8}}
    ]}}"##).into_boxed_str()) as &'static str]);
    let mut mixed = cat("blank-and-mixed-orientation", vec![
        r##"{"blocks":[]}"##,
        Box::leak(format!(r##"{{"blocks":[{{"kind":"text","bbox":[60,60,940,700],"text":"APPENDIX CHART\n\n{BODY}","font_size_pt":12}}]}}"##).into_boxed_str()) as &'static str,
    ]);
    mixed.rotate_deg = 0;
    // Real flaw classes from Shawn's bundles, synthetic:
    // ribbon bars + seals/badges + captions (EONJOE),
    // long narrow receipt (Marshalls), single blank page.
    let ribbon = cat("ribbon-and-seals", vec![r##"{"blocks":[
      {"kind":"section_bar","bbox":[40,40,960,95],"text":"THANK YOU FOR YOUR PURCHASE","fill":"#1d6f42","color":"#ffffff"},
      {"kind":"text","bbox":[60,120,940,300],"text":"Register your product within thirty days to activate the extended coverage plan. Keep this card with your receipt.","font_size_pt":12},
      {"kind":"badge","bbox":[120,340,320,500],"text":"SAFE","fill":"#1d6f42","color":"#ffffff"},
      {"kind":"badge","bbox":[420,340,620,500],"text":"DISHWASHER","fill":"#123a6d","color":"#ffffff"},
      {"kind":"text","bbox":[100,515,340,555],"text":"Food safe materials","font_size_pt":10,"align":"center"},
      {"kind":"text","bbox":[400,515,640,555],"text":"Dishwasher safe","font_size_pt":10,"align":"center"},
      {"kind":"section_bar","bbox":[40,620,960,675],"text":"WE ARE HERE TO HELP","fill":"#123a6d","color":"#ffffff"},
      {"kind":"text","bbox":[60,700,940,790],"text":"Call 1-800-555-0100 Monday to Friday. Thank you for choosing our product and welcome to the family.","font_size_pt":11}
    ]}"##]);
    let mut narrow = cat("narrow-receipt-long", vec![r##"{"blocks":[
      {"kind":"text","bbox":[80,30,920,900],"text":"SAMPLE MARKET\n456 Example Road\nOpen daily 7am to 10pm\n\nApples 3.20\nBread 2.50\nMilk 4.29\nEggs 3.99\nCoffee 11.50\nPaper towels 6.75\nSoap 5.25\nRice 8.40\n\nSubtotal 45.88\nTax 2.75\nTOTAL 48.63\nCash 50.00\nChange 1.37\n\nTHANKS FOR SHOPPING\nSEE YOU TOMORROW\nRefunds within thirty days with receipt","font_size_pt":12,"align":"center"},
      {"kind":"diagram","bbox":[250,905,750,965]},
      {"kind":"text","bbox":[250,968,750,995],"text":"8 901234 567890","font_size_pt":11,"align":"center"}
    ]}"##]);
    narrow.width_pt = 224.0; narrow.height_pt = 900.0;
    narrow.fade = 0.18; narrow.noise = 1600;
    let blank = cat("blank-page", vec![r##"{"blocks":[]}"##]);
    out.extend([invoice, letter, label, book, newsletter, certificate,
        upside, out_of_order, noisy, stamped, mixed,
        ribbon, narrow, blank]);
    out
}

fn rng(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    *seed >> 33
}

/// Degrade a clean render into a scan: fade toward off-white,
/// speckle noise, slight skew, optional quarter rotation,
/// barcode-like bars where a diagram block sits (receipt/label).
fn degrade(img: &image::RgbImage, c: &Category, seed: u64,
           diagrams: &[(f32, f32, f32, f32)]) -> image::RgbImage {
    let mut img = img.clone();
    let (w, h) = (img.width(), img.height());
    for (x0, y0, x1, y1) in diagrams {
        // Barcode bars + finder squares: artwork that must be
        // carried as a crop, never transcribed as text.
        let mut s = seed ^ 0x9e3779b9;
        let (px0, py0) = ((x0 * w as f32) as u32, (y0 * h as f32) as u32);
        let (px1, py1) = ((x1 * w as f32) as u32, (y1 * h as f32) as u32);
        let mut x = px0;
        while x < px1 {
            let bw = 2 + (rng(&mut s) % 7) as u32;
            if rng(&mut s) % 2 == 0 {
                for yy in py0..py1 { for xx in x..(x + bw).min(px1) {
                    img.put_pixel(xx, yy, image::Rgb([20, 20, 20]));
                } }
            }
            x += bw + 2;
        }
    }
    let mut s = seed;
    for _ in 0..c.noise {
        let x = (rng(&mut s) % w as u64) as u32;
        let y = (rng(&mut s) % h as u64) as u32;
        let v = 90 + (rng(&mut s) % 120) as u8;
        img.put_pixel(x, y, image::Rgb([v, v, v]));
    }
    if c.fade > 0.0 {
        for p in img.pixels_mut() {
            for ch in 0..3 {
                p.0[ch] = (p.0[ch] as f32 * (1.0 - c.fade)
                    + 248.0 * c.fade) as u8;
            }
        }
    }
    if c.skew_deg.abs() > 0.05 {
        img = crate::geometry::rotate_small(&img, c.skew_deg);
    }
    if c.rotate_deg != 0 {
        img = crate::geometry::rotate_quarter(&img, c.rotate_deg);
    }
    img
}

/// Write pages as a scanned-image PDF (JPEG XObjects).
fn write_image_pdf(pages: &[(image::RgbImage, f32, f32)], out: &Path)
    -> Result<(), String> {
    use lopdf::{Dictionary, Document, Object, Stream};
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let mut kids = Vec::new();
    for (img, w_pt, h_pt) in pages {
        let mut jpg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img.clone())
            .write_to(&mut jpg, image::ImageFormat::Jpeg)
            .map_err(|e| e.to_string())?;
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"XObject".to_vec()));
        dict.set("Subtype", Object::Name(b"Image".to_vec()));
        dict.set("Width", Object::Integer(img.width() as i64));
        dict.set("Height", Object::Integer(img.height() as i64));
        dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        dict.set("BitsPerComponent", Object::Integer(8));
        dict.set("Filter", Object::Name(b"DCTDecode".to_vec()));
        let img_id = doc.add_object(Object::Stream(
            Stream::new(dict, jpg.into_inner())));
        let content = format!("q {w_pt} 0 0 {h_pt} 0 0 cm /Im0 Do Q");
        let content_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(), content.into_bytes())));
        let mut resources = Dictionary::new();
        let mut xobjects = Dictionary::new();
        xobjects.set("Im0", Object::Reference(img_id));
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("MediaBox", Object::Array(vec![
            0.into(), 0.into(),
            Object::Real(*w_pt), Object::Real(*h_pt)]));
        page.set("Resources", Object::Dictionary(resources));
        page.set("Contents", Object::Reference(content_id));
        kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
    }
    let mut pages_dict = Dictionary::new();
    pages_dict.set("Type", Object::Name(b"Pages".to_vec()));
    pages_dict.set("Kids", Object::Array(kids.clone()));
    pages_dict.set("Count", Object::Integer(kids.len() as i64));
    doc.objects.insert(pages_id, Object::Dictionary(pages_dict));
    let mut catalog = Dictionary::new();
    catalog.set("Type", Object::Name(b"Catalog".to_vec()));
    catalog.set("Pages", Object::Reference(pages_id));
    let catalog_id = doc.add_object(Object::Dictionary(catalog));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    doc.save(out).map_err(|e| e.to_string())?;
    Ok(())
}

/// Generate one category's scanned source PDF + ground truth.
fn generate(c: &Category, seed: u64, dir: &Path)
    -> Result<(PathBuf, String), String> {
    let mut layouts: Vec<PageLayout> = Vec::new();
    let mut truth = String::new();
    for json in &c.pages {
        let l = if json.contains("\"blocks\":[]") {
            PageLayout::default() // blank page category
        } else {
            parse_layout(json).map_err(|e| e.to_string())?
        };
        truth.push_str(&l.expected_text());
        truth.push('\n');
        layouts.push(l);
    }
    // Clean native PDF, rendered back and degraded = scan.
    let prepared: Vec<crate::cleanup::PreparedPage> = layouts.iter()
        .enumerate().map(|(i, l)| crate::cleanup::PreparedPage {
            index: i, width_pt: c.width_pt, height_pt: c.height_pt,
            layout: l.clone(),
            crops: vec![None; l.blocks.len()],
            source_mask: crate::render::InkMask {
                width: 0, height: 0, bits: Vec::new(),
                ink_fraction: 0.0, edge_ink_fraction: 0.0 },
            timings: Default::default(),
            geometry_notes: Vec::new(), repair_notes: Vec::new(),
        }).collect();
    let clean = dir.join(format!("{}-clean.pdf", c.name));
    crate::rebuild::rebuild_pdf(&prepared, &clean, "PaperTrail self-test")?;
    let mut pages = Vec::new();
    for (i, l) in layouts.iter().enumerate() {
        let img = crate::render::render_page(
            &clean, i, c.width_pt, c.height_pt, 200.0)?;
        let diagrams: Vec<(f32, f32, f32, f32)> = l.blocks.iter()
            .filter(|b| b.kind == crate::layout::BlockKind::Diagram)
            .map(|b| (b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1))
            .collect();
        let scan = degrade(&img, c, seed + i as u64 * 7919, &diagrams);
        let (w_pt, h_pt) = if c.rotate_deg % 180 != 0 {
            (c.height_pt, c.width_pt)
        } else { (c.width_pt, c.height_pt) };
        pages.push((scan, w_pt, h_pt));
    }
    let src = dir.join(format!("{}-source.pdf", c.name));
    write_image_pdf(&pages, &src)?;
    let _ = std::fs::remove_file(&clean);
    Ok((src, truth))
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() > 1).map(|t| t.to_string()).collect()
}

fn coverage(truth: &str, output: &str) -> (f32, usize) {
    let (cov, n, _) = coverage_and_duplicates(truth, output);
    (cov, n)
}

/// (coverage, ground-truth words, duplicate excess frac):
/// output words beyond the ground-truth multiset, over
/// ground-truth words. Duplicated columns/lines score
/// high here even at 100% coverage.
fn coverage_and_duplicates(truth: &str, output: &str) -> (f32, usize, f32) {
    let exp = words(truth);
    if exp.is_empty() { return (1.0, 0, 0.0); }
    let mut have: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for t in words(output) { *have.entry(t).or_default() += 1; }
    let mut found = 0usize;
    for t in &exp {
        if let Some(n) = have.get_mut(t) {
            if *n > 0 { *n -= 1; found += 1; }
        }
    }
    let excess: usize = have.values().sum();
    (found as f32 / exp.len() as f32, exp.len(),
     excess as f32 / exp.len() as f32)
}

/// Grid ink MAE between two masks (16x16 cells, sampled
/// in normalized coords so page-size changes still score).
pub fn grid_ink_mae(a: &crate::render::InkMask,
                    b: &crate::render::InkMask) -> f32 {
    let cell = |m: &crate::render::InkMask, gx: u32, gy: u32| -> f32 {
        let (mut ink, mut n) = (0u32, 0u32);
        for sy in 0..8u32 {
            for sx in 0..8u32 {
                let x = ((gx * 8 + sx) as f32 / 128.0
                    * m.width as f32) as u32;
                let y = ((gy * 8 + sy) as f32 / 128.0
                    * m.height as f32) as u32;
                if m.ink_at(x.min(m.width.saturating_sub(1)),
                            y.min(m.height.saturating_sub(1))) {
                    ink += 1;
                }
                n += 1;
            }
        }
        ink as f32 / n as f32
    };
    let mut sum = 0.0f32;
    for gy in 0..16 {
        for gx in 0..16 {
            sum += (cell(a, gx, gy) - cell(b, gx, gy)).abs();
        }
    }
    sum / 256.0
}

/// Render source+output pages and compare ink. None when
/// rendering unavailable (score then rests on words only,
/// and the log says so).
fn ink_metrics(src: &Path, out: &Path, w_pt: f32, h_pt: f32,
               pages: usize) -> Option<(f32, f32)> {
    let (mut ratio_sum, mut mae_sum, mut n) = (0.0f32, 0.0f32, 0usize);
    for i in 0..pages {
        let a = crate::render::render_page(src, i, w_pt, h_pt, 100.0).ok()?;
        let b = crate::render::render_page(out, i, w_pt, h_pt, 100.0).ok()?;
        let (ma, mb) = (crate::render::ink_mask(&a),
                        crate::render::ink_mask(&b));
        if ma.ink_fraction < 0.001 { continue; }
        ratio_sum += mb.ink_fraction / ma.ink_fraction;
        mae_sum += grid_ink_mae(&ma, &mb);
        n += 1;
    }
    if n == 0 { return None; }
    Some((ratio_sum / n as f32, mae_sum / n as f32))
}

/// Side-by-side source|output render for FRIDAY's visual
/// judgment (the app itself renders no verdict).
fn diff_png(src: &Path, out: &Path, w_pt: f32, h_pt: f32)
    -> Option<Vec<u8>> {
    let a = crate::render::render_page(src, 0, w_pt, h_pt, 80.0).ok()?;
    let b = crate::render::render_page(out, 0, w_pt, h_pt, 80.0).ok()?;
    let h = a.height().max(b.height());
    let mut canvas = image::RgbImage::from_pixel(
        a.width() + b.width() + 8, h, image::Rgb([200, 0, 0]));
    image::imageops::overlay(&mut canvas, &a, 0, 0);
    image::imageops::overlay(&mut canvas, &b, (a.width() + 8) as i64, 0);
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(canvas)
        .write_to(&mut png, image::ImageFormat::Png).ok()?;
    Some(png.into_inner())
}

/// A scorecard is partial whenever any category never
/// finished (not-run or left running by a stop/kill).
fn mark_partial(card: &mut Scorecard) {
    card.partial = card.categories.iter()
        .any(|c| c.status == "not-run" || c.status == "running");
}

/// Redact local paths/usernames from exported log text:
/// Windows drive paths and unix home paths become <path>.
pub fn redact_log(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut l = line.to_string();
        // Windows paths: X:\... up to whitespace or quote.
        loop {
            let bytes = l.as_bytes();
            let mut hit = None;
            for i in 0..bytes.len().saturating_sub(2) {
                if bytes[i].is_ascii_alphabetic()
                    && bytes[i + 1] == b':'
                    && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
                { hit = Some(i); break; }
            }
            let Some(i) = hit else { break };
            let end = l[i..].find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .map(|e| i + e).unwrap_or(l.len());
            l.replace_range(i..end, "<path>");
        }
        for marker in ["/home/", "/Users/"] {
            while let Some(i) = l.find(marker) {
                let end = l[i..].find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                    .map(|e| i + e).unwrap_or(l.len());
                l.replace_range(i..end, "<path>");
            }
        }
        out.push_str(&l);
        out.push('\n');
    }
    out
}

/// Core build stamp shared with pt_version.
pub fn core_build() -> String {
    format!("{}+{}", env!("CARGO_PKG_VERSION"),
        option_env!("PT_BUILD").unwrap_or("dev"))
}

/// Run Quick/Deep learn. `convert` is lib's convert_preset.
/// Scorecard persisted after every category under
/// `<out_dir>/papertrail-selftest/measurements.json`; failure
/// export zip beside it, capped at EXPORT_CAP_BYTES.
pub fn run<F>(mode: &str, seed: u64, out_dir: &Path, convert: F)
    -> Scorecard
where F: Fn(&str, &str) -> (bool, Option<String>, Vec<String>) {
    let dir = out_dir.join("papertrail-selftest");
    let _ = std::fs::create_dir_all(&dir);
    // No mixed-seed leftovers: a new run overwrites the
    // previous run's outputs in this folder.
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.ends_with("-source.pdf")
                || name.ends_with("-output.pdf")
                || name == "measurements.json"
                || name == "selftest.log"
                || name.starts_with("papertrail-selftest")
                    && name.ends_with(".zip")
            { let _ = std::fs::remove_file(e.path()); }
        }
    }
    // Suite log: every loop decision, written incrementally
    // to selftest.log and included in the export zip, so
    // the export alone proves why a run ended.
    let log_path = dir.join("selftest.log");
    let mut slog: Vec<String> = Vec::new();
    macro_rules! slog {
        ($($a:tt)*) => {{
            let line = format!($($a)*);
            crate::progress::log_line(line.clone());
            slog.push(line);
            let _ = std::fs::write(&log_path,
                redact_log(&slog.join("\n")));
        }};
    }
    let cats = categories(mode, seed);
    let t0 = std::time::Instant::now();
    // Partial until every category has finished: a run
    // stopped/killed mid-category (seed 99081: form
    // checkpoint left behind, scorecard still on disk)
    // must never read partial=false with not-run rows.
    let mut card = Scorecard {
        mode: mode.to_string(), seed, partial: true,
        core_build: core_build(),
        model: crate::progress::selftest_model(),
        categories: cats.iter().map(|c| CategoryResult {
            name: c.name.to_string(), pages: c.pages.len(),
            status: "not-run".into(), ..Default::default()
        }).collect(),
        ..Default::default()
    };
    let save = |card: &Scorecard| {
        if let Ok(json) = serde_json::to_string_pretty(card) {
            let _ = std::fs::write(dir.join("measurements.json"), json);
        }
    };
    save(&card);
    crate::progress::selftest_start(cats.len());
    // Tier-aware recovery budget: Quick strict (~5 min
    // suite), Deep thorough (long runs live there).
    crate::progress::set_recovery_budget_secs(
        if mode == "deep" { 0 } else { 45 }); // Deep: no time pressure
    slog!("self-test suite start: mode={mode} seed={seed} \
           categories={} core={} cancelled={}",
        cats.len(), core_build(), crate::progress::cancelled());
    let mut stopped = false;
    for (i, c) in cats.iter().enumerate() {
        slog!("self-test loop decision before category {}/{} ({}): \
               cancelled={} partial={} error={:?} -> {}",
            i + 1, cats.len(), c.name,
            crate::progress::cancelled(), card.partial, card.error,
            if crate::progress::cancelled() { "break" } else { "run" });
        if crate::progress::cancelled() {
            stopped = true;
            slog!("self-test stop observed before category {}/{} ({})",
                i + 1, cats.len(), c.name);
            break;
        }
        slog!("self-test category {}/{} start: {}",
            i + 1, cats.len(), c.name);
        crate::progress::selftest_category(c.name);
        card.categories[i].status = "running".into();
        card.elapsed_ms = t0.elapsed().as_millis() as u64;
        save(&card);
        let ct = std::time::Instant::now();
        // A panic in one category (seed 99081 run ended
        // mid-form with no partial marking) must not abort
        // the suite: record error, continue with the rest.
        let result = std::panic::catch_unwind(
            std::panic::AssertUnwindSafe(|| -> Result<CategoryResult, String> {
            let (src, truth) = generate(c, seed, &dir)?;
            let _ = std::fs::write(
                dir.join(format!("{}-truth.txt", c.name)), &truth);
            let out = dir.join(format!("{}-output.pdf", c.name));
            let (ok, err, conv_log) = convert(
                &src.to_string_lossy(), &out.to_string_lossy());
            // Pipeline lines (selectable coverage, recovery
            // decisions, retry) into the exported log: the
            // heartbeat drain alone missed them because
            // convert_preset drains it into its report first
            // (seed 57116 export log had no pipeline lines).
            for line in conv_log {
                crate::progress::log_line(
                    format!("convert {}: {line}", c.name));
            }
            if !ok {
                return Ok(CategoryResult {
                    name: c.name.into(), pages: c.pages.len(),
                    status: "error".into(),
                    note: err.unwrap_or_else(|| "conversion failed".into()),
                    ..Default::default()
                });
            }
            let doc = lopdf::Document::load(&out)
                .map_err(|e| e.to_string())?;
            let mut text = String::new();
            for n in 1..=doc.get_pages().len() as u32 {
                text.push_str(&std::panic::catch_unwind(
                    std::panic::AssertUnwindSafe(||
                        doc.extract_text(&[n]).unwrap_or_default()))
                    .unwrap_or_default());
                text.push('\n');
            }
            let (cov, nwords, dup) =
                coverage_and_duplicates(&truth, &text);
            let blank_ok = nwords == 0 && text.trim().len() < 20;
            // Visual honesty gate: scrambled/duplicated
            // pages fail even at 100% word coverage.
            let (ink_ratio, grid_mae) = ink_metrics(
                &src, &out, c.width_pt, c.height_pt, c.pages.len())
                .unwrap_or((0.0, 0.0));
            let visual_ok = blank_ok || ink_ratio == 0.0
                || (grid_mae <= 0.04
                    && (0.45..=1.7).contains(&ink_ratio));
            let pass = ((cov >= 0.85 && dup <= 0.35) || blank_ok)
                && visual_ok;
            Ok(CategoryResult {
                name: c.name.into(), pages: c.pages.len(),
                status: "done".into(), // no verdict: FRIDAY judges visually
                word_coverage: cov, duplicate_word_frac: dup,
                ink_ratio, grid_mae,
                ground_truth_words: nwords,
                output_chars: text.chars().count(),
                note: if cov < 0.85 {
                    "word coverage below 85%".into()
                } else if !visual_ok {
                    format!("visually scrambled/duplicated                              (ink ratio {ink_ratio:.2}, grid MAE                              {grid_mae:.3})")
                } else if dup > 0.35 {
                    format!("duplicated/garbled text ({:.0}% excess \
                             words) — see failure export", dup * 100.0)
                } else { String::new() },
                ..Default::default()
            })
        })).unwrap_or_else(|_| Err(
            "internal panic during category (suite continued)".into()));
        let mut r = result.unwrap_or_else(|e| CategoryResult {
            name: c.name.into(), pages: c.pages.len(),
            status: "error".into(), note: e, ..Default::default()
        });
        r.elapsed_ms = ct.elapsed().as_millis() as u64;
        slog!("self-test {}: {} coverage {:.0}% dup {:.0}% ink_ratio {:.2} grid_mae {:.3} ({} words) in {}s",
            r.name, r.status, r.word_coverage * 100.0,
            r.duplicate_word_frac * 100.0, r.ink_ratio, r.grid_mae,
            r.ground_truth_words, r.elapsed_ms / 1000);
        // Core pipeline lines for this category into the
        // exported log (they were drained into a conversion
        // report nobody kept during self-test).
        for line in crate::progress::drain_heartbeat() {
            slog.push(format!("core: {line}"));
        }
        let _ = std::fs::write(&log_path,
            redact_log(&slog.join("\n")));
        crate::progress::selftest_category_done();
        card.categories[i] = r;
        card.elapsed_ms = t0.elapsed().as_millis() as u64;
        save(&card);
        // Only an explicit cancel ends the suite early.
        // card.partial stays true in the saved scorecard
        // until mark_partial at the end (honest mid-run
        // marking) — it must never be the loop-exit test:
        // seed 91823 broke after category 1 that way.
        slog!("self-test loop decision after category {}/{} ({}): \
               cancelled={} partial={} error={:?} stopped={} -> {}",
            i + 1, cats.len(), c.name,
            crate::progress::cancelled(), card.partial, card.error,
            stopped,
            if crate::progress::cancelled() { "break" } else { "continue" });
        if crate::progress::cancelled() {
            stopped = true;
            slog!("self-test stop observed after category {}/{} ({})",
                i + 1, cats.len(), c.name);
            break;
        }
    }
    crate::progress::set_recovery_budget_secs(
        crate::progress::RECOVERY_BUDGET_DEFAULT_SECS);
    card.elapsed_ms = t0.elapsed().as_millis() as u64;
    mark_partial(&mut card);
    if card.partial && card.error.is_none() {
        card.error = Some(if stopped {
            "stopped by user before all categories finished".into()
        } else {
            "run ended before all categories finished".into()
        });
    }
    slog!("self-test suite end: mode={mode} seed={seed} partial={} \
         stopped={stopped} finished={}/{} elapsed={}s{}",
        card.partial,
        card.categories.iter()
            .filter(|c| c.status != "not-run" && c.status != "running")
            .count(),
        card.categories.len(),
        card.elapsed_ms / 1000,
        card.error.as_deref()
            .map(|e| format!(" reason={e}")).unwrap_or_default());
    // Always zipped (pass, fail, or partial/stopped):
    // scorecard + redacted log first-class, then failing
    // source/output PDFs until the cap; omitted named.
    // Stable filename, overwritten every run.
    slog!("self-test export: writing zip (partial={} error={:?})",
        card.partial, card.error);
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let card_json = serde_json::to_string_pretty(&card)
        .unwrap_or_default().into_bytes();
    let log_bytes = redact_log(&slog.join("\n")).into_bytes();
    let mut total = card_json.len() + log_bytes.len();
    entries.push(("measurements.json".into(), card_json));
    entries.push(("selftest.log".into(), log_bytes));
    // Everything inside the one zip: failing categories
    // first (cap priority), then the rest.
    let mut ordered: Vec<&CategoryResult> = card.categories.iter()
        .filter(|r| r.status == "error" || r.grid_mae > 0.04 || r.word_coverage < 0.85)
        .chain(card.categories.iter()
            .filter(|r| r.status != "error" && r.grid_mae <= 0.04 && r.word_coverage >= 0.85))
        .collect();
    ordered.dedup_by(|a, b| a.name == b.name);
    let dims: std::collections::HashMap<String, (f32, f32)> =
        categories(mode, seed).iter()
            .map(|c| (c.name.to_string(), (c.width_pt, c.height_pt)))
            .collect();
    for r in ordered {
        // Diff image + ground truth first: judgment evidence.
        if let Some((w, h)) = dims.get(&r.name) {
            if let Some(png) = diff_png(
                &dir.join(format!("{}-source.pdf", r.name)),
                &dir.join(format!("{}-output.pdf", r.name)), *w, *h) {
                if total + png.len() <= EXPORT_CAP_BYTES {
                    total += png.len();
                    entries.push((format!("{}-diff.png", r.name), png));
                } else {
                    card.export_omitted.push(
                        format!("{}-diff.png ({} bytes)", r.name, png.len()));
                }
            }
        }
        if let Ok(truth) = std::fs::read(
            dir.join(format!("{}-truth.txt", r.name))) {
            if total + truth.len() <= EXPORT_CAP_BYTES {
                total += truth.len();
                entries.push((format!("{}-truth.txt", r.name), truth));
            }
        }
        for suffix in ["source", "output"] {
            let p = dir.join(format!("{}-{suffix}.pdf", r.name));
            if let Ok(bytes) = std::fs::read(&p) {
                if total + bytes.len() <= EXPORT_CAP_BYTES {
                    total += bytes.len();
                    entries.push((format!("{}-{suffix}.pdf", r.name), bytes));
                } else {
                    card.export_omitted.push(
                        format!("{}-{suffix}.pdf ({} bytes)", r.name, bytes.len()));
                }
            }
        }
    }
    let zip = dir.join("papertrail-selftest.zip");
    match crate::training::write_zip(&zip, &entries) {
        Ok(()) => {
            card.export_bytes = std::fs::metadata(&zip)
                .map(|m| m.len() as usize).unwrap_or(total);
            card.export_path = Some(zip.to_string_lossy().into_owned());
        }
        Err(e) => card.error = Some(format!("failure export: {e}")),
    }
    save(&card);
    // ONE single zip: after a run the folder holds only
    // papertrail-selftest.zip — no loose PDFs, .versions
    // folders, scorecard or log files (Shawn: "I asked
    // for one single zip"). Only clean when the zip
    // actually landed; a failed zip keeps loose files.
    if zip.exists() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if e.file_name() == "papertrail-selftest.zip" {
                    continue;
                }
                let path = e.path();
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    card
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_and_deep_category_counts() {
        assert_eq!(categories("quick", 1).len(), 6);
        let deep = categories("deep", 1);
        assert_eq!(deep.len(), 20);
        let pages: usize = deep.iter().map(|c| c.pages.len()).sum();
        assert!((20..=25).contains(&pages), "deep pages {pages}");
        for c in &deep {
            for json in &c.pages {
                if !json.contains("\"blocks\":[]") {
                    parse_layout(json).unwrap_or_else(|e|
                        panic!("{} layout: {e}", c.name));
                }
            }
        }
    }

    #[test]
    fn coverage_scoring_is_exact() {
        let (cov, n) = coverage("the quick brown fox", "the quick fox");
        assert_eq!(n, 4);
        assert!((cov - 0.75).abs() < 0.001);
        assert_eq!(coverage("", "anything"), (1.0, 0));
        // Duplicated output: full coverage, high excess.
        let (cov, _, dup) = coverage_and_duplicates(
            "the quick brown fox", "the quick brown fox the quick brown fox");
        assert!((cov - 1.0).abs() < 0.001 && dup > 0.9, "{cov} {dup}");
    }

    #[test]
    fn grid_mae_catches_scrambled_ink() {
        // Seed 31264 receipt: 100% word coverage, ink
        // ratio 3.5, grid MAE 0.049 — must fail visual gate.
        let mask = |fill: &dyn Fn(u32, u32) -> bool| {
            let (w, h) = (128u32, 128u32);
            let mut bits = vec![0u8; (w * h / 8) as usize];
            let mut ink = 0usize;
            for y in 0..h { for x in 0..w {
                if fill(x, y) {
                    bits[((y * w + x) / 8) as usize] |= 1 << ((y * w + x) % 8);
                    ink += 1;
                }
            }}
            crate::render::InkMask { width: w, height: h, bits,
                ink_fraction: ink as f32 / (w * h) as f32,
                edge_ink_fraction: 0.0 }
        };
        let src = mask(&|x, y| y < 16 && x % 4 == 0);
        let same = mask(&|x, y| y < 16 && x % 4 == 0);
        assert!(grid_ink_mae(&src, &same) < 0.001);
        // Duplicated/scrambled: ink everywhere.
        let scrambled = mask(&|x, y| (x + y) % 3 == 0);
        assert!(grid_ink_mae(&src, &scrambled) > 0.04,
            "mae {}", grid_ink_mae(&src, &scrambled));
        assert!(scrambled.ink_fraction / src.ink_fraction > 1.7);
    }

    #[test]
    fn stopped_run_is_partial() {
        // Seed 99081: stopped during form, scorecard read
        // partial=false with form/sideways not-run.
        let mut card = Scorecard { categories: vec![
            CategoryResult { status: "done".into(), ..Default::default() },
            CategoryResult { status: "running".into(), ..Default::default() },
            CategoryResult { status: "not-run".into(), ..Default::default() },
        ], ..Default::default() };
        mark_partial(&mut card);
        assert!(card.partial);
        for c in &mut card.categories { c.status = "done".into(); }
        mark_partial(&mut card);
        assert!(!card.partial);
    }

    #[test]
    fn suite_runs_every_category() {
        // Seed 91823: Quick learn stopped by itself after
        // utility-bill. card.partial starts true (honest
        // mid-run marking) and the loop broke on it after
        // category 1; only an explicit cancel may end the
        // suite early. Fake convert copies source to output
        // (image PDF, no selectable text -> fail, but every
        // category must still run).
        crate::progress::clear_cancel();
        let dir = std::env::temp_dir()
            .join(format!("papertrail-selftest-suite-{}",
                          std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let card = run("quick", 91823, &dir, |src, out| {
            match std::fs::copy(src, out) {
                Ok(_) => (true, None, vec!["fake convert line".into()]),
                Err(e) => (false, Some(e.to_string()), Vec::new()),
            }
        });
        assert_eq!(card.categories.len(), 6);
        assert!(card.categories.iter()
            .all(|c| c.status != "not-run" && c.status != "running"),
            "categories: {:?}",
            card.categories.iter().map(|c| &c.status)
                .collect::<Vec<_>>());
        assert!(!card.partial, "error: {:?}", card.error);
        // ONE single zip: folder holds only the zip after
        // a run; scorecard+log live inside it.
        let out = dir.join("papertrail-selftest");
        assert!(out.join("papertrail-selftest.zip").exists());
        let names: Vec<String> = std::fs::read_dir(&out).unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["papertrail-selftest.zip".to_string()],
            "folder must contain only the zip: {names:?}");
        let log = String::from_utf8(crate::training::read_zip_entry(
            &out.join("papertrail-selftest.zip"), "selftest.log")
            .expect("log inside zip")).unwrap();
        // Pipeline lines land in the exported log when
        // conversion actually ran (generate needs Pdfium,
        // absent in some dev VMs; CI ships it).
        if card.categories.iter().any(|c| c.status != "error") {
            assert!(log.contains("fake convert line"),
                "pipeline lines in exported log: {log}");
        }
        assert!(log.contains("loop decision after category 1/6"),
            "log: {log}");
        assert!(log.contains("core="), "log: {log}");
        assert!(!card.core_build.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redact_log_strips_paths() {
        let r = redact_log(
            "open C:\\Users\\someone\\Downloads\\x.pdf and /home/someone/y.pdf ok");
        assert!(!r.contains("someone"), "{r}");
        assert!(r.contains("<path>"), "{r}");
    }

    #[test]
    fn image_pdf_roundtrip() {
        let img = image::RgbImage::from_pixel(200, 260, image::Rgb([240, 240, 240]));
        let dir = std::env::temp_dir()
            .join(format!("papertrail-selftest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("scan.pdf");
        write_image_pdf(&[(img, 612.0, 792.0)], &out).unwrap();
        let doc = lopdf::Document::load(&out).unwrap();
        assert_eq!(doc.get_pages().len(), 1);
    }
}

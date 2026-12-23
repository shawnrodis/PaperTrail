//! Fonts: typeface families, per-script fallback, shaping.
//!
//! Liberation Sans (regular/bold/italic/bold-italic) and DejaVu
//! Sans are embedded in the binary. Every other family ships as
//! files in a `fonts/` folder beside the executable (downloaded
//! in CI by `scripts/fetch-fonts.sh`, SHA-256 pinned, SIL OFL):
//! Liberation Serif/Mono, Noto Sans Condensed, and the Noto script
//! fonts — Arabic, Hebrew, the Indic scripts, Thai/Lao/Khmer/
//! Myanmar, CJK (Sans + Serif), Ethiopic, Tibetan, Mongolian and
//! more, plus Noto Emoji and Symbols 2 for astral characters.
//! The CJK faces alone are ~80 MB, so they are files, not
//! `include_bytes!`; only the faces a document actually uses are
//! loaded, and printpdf subsets each to the glyphs used, so the
//! output PDF stays small. A needed font file that is missing is
//! a named error before anything is written — glyphs are never
//! silently dropped for want of a font.
//!
//! Text is routed per character: script fonts win for their
//! script, otherwise the block's typeface family (the vision
//! model's serif/sans/mono/condensed classification), otherwise
//! DejaVu / Symbols 2 / Emoji by actual glyph coverage.
//!
//! Shaping (`shape_line`) converts logical-order text to the
//! visual order a PDF text run needs: Arabic letters take their
//! contextual presentation forms (initial/medial/final, lam-alef
//! ligatures) and RTL runs (Arabic, Hebrew, Syriac, Thaana,
//! N'Ko, Adlam) are reversed cluster-wise; Indic pre-base vowel
//! signs are moved before their consonant cluster. Combining
//! marks in the bundled fonts are zero-advance, so sequential
//! writing positions them correctly.

use crate::cleanup::PreparedPage;
use printpdf::{IndirectFontRef, PdfDocumentReference};
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::PathBuf;

/// Vision-reported typeface class for a text block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Typeface {
    #[default]
    Sans,
    Serif,
    Mono,
    Condensed,
}

impl Typeface {
    pub fn parse(s: &str) -> Option<Typeface> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sans" | "sans-serif" | "sans_serif" | "gothic" => Some(Typeface::Sans),
            "serif" | "roman" | "times" => Some(Typeface::Serif),
            "mono" | "monospace" | "typewriter" | "courier" => Some(Typeface::Mono),
            "condensed" | "narrow" | "compressed" => Some(Typeface::Condensed),
            _ => None,
        }
    }
    #[allow(dead_code)] // report/debug surface
    pub fn as_str(&self) -> &'static str {
        match self {
            Typeface::Sans => "sans",
            Typeface::Serif => "serif",
            Typeface::Mono => "mono",
            Typeface::Condensed => "condensed",
        }
    }
}

/// Font file for a typeface family member.
fn family_file(typeface: Typeface, bold: bool, italic: bool) -> &'static str {
    match (typeface, bold, italic) {
        (Typeface::Sans, false, false) => "LiberationSans-Regular.ttf",
        (Typeface::Sans, true, false) => "LiberationSans-Bold.ttf",
        (Typeface::Sans, false, true) => "LiberationSans-Italic.ttf",
        (Typeface::Sans, true, true) => "LiberationSans-BoldItalic.ttf",
        (Typeface::Serif, false, false) => "LiberationSerif-Regular.ttf",
        (Typeface::Serif, true, false) => "LiberationSerif-Bold.ttf",
        (Typeface::Serif, false, true) => "LiberationSerif-Italic.ttf",
        (Typeface::Serif, true, true) => "LiberationSerif-BoldItalic.ttf",
        (Typeface::Mono, false, false) => "LiberationMono-Regular.ttf",
        (Typeface::Mono, true, false) => "LiberationMono-Bold.ttf",
        (Typeface::Mono, false, true) => "LiberationMono-Italic.ttf",
        (Typeface::Mono, true, true) => "LiberationMono-BoldItalic.ttf",
        (Typeface::Condensed, false, false) => "NotoSans-Condensed.ttf",
        (Typeface::Condensed, true, false) => "NotoSans-CondensedBold.ttf",
        (Typeface::Condensed, false, true) => "NotoSans-CondensedItalic.ttf",
        (Typeface::Condensed, true, true) => "NotoSans-CondensedBoldItalic.ttf",
    }
}

fn embedded_bytes(file: &str) -> Option<&'static [u8]> {
    Some(match file {
        "LiberationSans-Regular.ttf" => {
            include_bytes!("../../assets/fonts/LiberationSans-Regular.ttf")
        }
        "LiberationSans-Bold.ttf" => include_bytes!("../../assets/fonts/LiberationSans-Bold.ttf"),
        "LiberationSans-Italic.ttf" => {
            include_bytes!("../../assets/fonts/LiberationSans-Italic.ttf")
        }
        "LiberationSans-BoldItalic.ttf" => {
            include_bytes!("../../assets/fonts/LiberationSans-BoldItalic.ttf")
        }
        "DejaVuSans.ttf" => include_bytes!("../../assets/fonts/DejaVuSans.ttf"),
        "DejaVuSans-Bold.ttf" => include_bytes!("../../assets/fonts/DejaVuSans-Bold.ttf"),
        _ => return None,
    })
}

/// Script font for a character, if it belongs to a script the
/// typeface families do not cover. Returns the file name; bold
/// falls back to the regular face where a family has no bold
/// (the caller then synthesises bold by stroking).
fn script_file(c: char, bold: bool, typeface: Typeface) -> Option<&'static str> {
    let cp = c as u32;
    // (regular, bold) pairs; bold == regular means no bold face.
    let pair: (&'static str, &'static str) = match cp {
        // CJK: unified ideographs, kana, hangul, fullwidth forms,
        // astral ideograph planes. Serif classification gets the
        // Serif CJK face, everything else Sans CJK.
        0x1100..=0x11FF | 0x2E80..=0x31EF | 0x31F0..=0x31FF
        | 0x3300..=0x9FFF | 0xA960..=0xA97F | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFF65..=0xFF9F | 0x20000..=0x2FA1F => {
            if typeface == Typeface::Serif {
                ("NotoSerifCJKsc-Regular.otf", "NotoSerifCJKsc-Bold.otf")
            } else {
                ("NotoSansCJKsc-Regular.otf", "NotoSansCJKsc-Bold.otf")
            }
        }
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => {
            ("NotoSansHebrew-Regular.ttf", "NotoSansHebrew-Bold.ttf")
        }
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF
        | 0xFE70..=0xFEFF => ("NotoSansArabic-Regular.ttf", "NotoSansArabic-Bold.ttf"),
        0x0700..=0x074F => ("NotoSansSyriac-Regular.ttf", "NotoSansSyriac-Regular.ttf"),
        0x0780..=0x07BF => ("NotoSansThaana-Regular.ttf", "NotoSansThaana-Bold.ttf"),
        0x07C0..=0x07FF => ("NotoSansNKo-Regular.ttf", "NotoSansNKo-Regular.ttf"),
        0x0800..=0x085F => ("NotoSansAdlam-Regular.ttf", "NotoSansAdlam-Bold.ttf"),
        0x0900..=0x097F | 0xA8E0..=0xA8FF => (
            "NotoSansDevanagari-Regular.ttf",
            "NotoSansDevanagari-Bold.ttf",
        ),
        0x0980..=0x09FF => ("NotoSansBengali-Regular.ttf", "NotoSansBengali-Bold.ttf"),
        0x0A00..=0x0A7F => ("NotoSansGurmukhi-Regular.ttf", "NotoSansGurmukhi-Bold.ttf"),
        0x0A80..=0x0AFF => ("NotoSansGujarati-Regular.ttf", "NotoSansGujarati-Bold.ttf"),
        0x0B00..=0x0B7F => ("NotoSansOriya-Regular.ttf", "NotoSansOriya-Bold.ttf"),
        0x0B80..=0x0BFF => ("NotoSansTamil-Regular.ttf", "NotoSansTamil-Bold.ttf"),
        0x0C00..=0x0C7F => ("NotoSansTelugu-Regular.ttf", "NotoSansTelugu-Bold.ttf"),
        0x0C80..=0x0CFF => ("NotoSansKannada-Regular.ttf", "NotoSansKannada-Bold.ttf"),
        0x0D00..=0x0D7F => (
            "NotoSansMalayalam-Regular.ttf",
            "NotoSansMalayalam-Bold.ttf",
        ),
        0x0D80..=0x0DFF => ("NotoSansSinhala-Regular.ttf", "NotoSansSinhala-Bold.ttf"),
        0x0E00..=0x0E7F => ("NotoSansThai-Regular.ttf", "NotoSansThai-Bold.ttf"),
        0x0E80..=0x0EFF => ("NotoSansLao-Regular.ttf", "NotoSansLao-Bold.ttf"),
        0x0F00..=0x0FFF => ("NotoSerifTibetan-Regular.ttf", "NotoSerifTibetan-Bold.ttf"),
        0x1000..=0x109F => ("NotoSansMyanmar-Regular.ttf", "NotoSansMyanmar-Bold.ttf"),
        0x10A0..=0x10FF | 0x1C90..=0x1CBF | 0x2D00..=0x2D2F => {
            ("NotoSansGeorgian-Regular.ttf", "NotoSansGeorgian-Bold.ttf")
        }
        0x1200..=0x137F | 0x1380..=0x139F | 0x2D80..=0x2DDF | 0xAB00..=0xAB2F => {
            ("NotoSansEthiopic-Regular.ttf", "NotoSansEthiopic-Bold.ttf")
        }
        0x13A0..=0x13FF | 0xAB70..=0xABBF => {
            ("NotoSansCherokee-Regular.ttf", "NotoSansCherokee-Bold.ttf")
        }
        0x1400..=0x167F | 0x18B0..=0x18FF => (
            "NotoSansCanadianAboriginal-Regular.ttf",
            "NotoSansCanadianAboriginal-Bold.ttf",
        ),
        0x1680..=0x169F | 0x16A0..=0x16FF => {
            // Ogham / Runic: DejaVu covers both.
            return None;
        }
        0x1780..=0x17FF => ("NotoSansKhmer-Regular.ttf", "NotoSansKhmer-Bold.ttf"),
        0x1800..=0x18AF => ("NotoSansMongolian-Regular.ttf", "NotoSansMongolian-Regular.ttf"),
        0x2D30..=0x2D7F => ("NotoSansTifinagh-Regular.ttf", "NotoSansTifinagh-Regular.ttf"),
        0x0530..=0x058F | 0xFB13..=0xFB17 => {
            ("NotoSansArmenian-Regular.ttf", "NotoSansArmenian-Bold.ttf")
        }
        // Emoji and pictographs (astral): monochrome Noto Emoji.
        0x1F000..=0x1FAFF => ("NotoEmoji-Regular.ttf", "NotoEmoji-Regular.ttf"),
        _ => return None,
    };
    Some(if bold { pair.1 } else { pair.0 })
}

/// True when the file is the family's bold face (so no synthetic
/// bold is needed for a bold run in it).
fn has_bold_face(file: &str) -> bool {
    file.contains("Bold")
}

/// Directories searched for the shipped font pack, in order.
fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = std::env::var("PAPERTRAIL_FONTS_DIR") {
        if !d.trim().is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.join("fonts"));
            // macOS app bundle: Contents/MacOS/<exe>, fonts in
            // Contents/Resources/fonts or Contents/Frameworks/fonts.
            dirs.push(dir.join("../Resources/fonts"));
            dirs.push(dir.join("../Frameworks/fonts"));
            dirs.push(dir.to_path_buf());
        }
    }
    // Development / tests: repo layout (cwd is repo root or rust/).
    dirs.push(PathBuf::from("assets/fonts"));
    dirs.push(PathBuf::from("../assets/fonts"));
    dirs.push(PathBuf::from("fonts"));
    dirs
}

fn load_font_bytes(file: &str) -> Result<Vec<u8>, String> {
    if let Some(bytes) = embedded_bytes(file) {
        return Ok(bytes.to_vec());
    }
    for dir in font_dirs() {
        let path = dir.join(file);
        if let Ok(bytes) = std::fs::read(&path) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
    }
    Err(format!(
        "bundled font {file} not found (searched the fonts/ folder beside the \
         executable and PAPERTRAIL_FONTS_DIR); the document needs it for its \
         script/typeface, so conversion stopped rather than dropping glyphs. \
         Reinstall PaperTrail, or run scripts/fetch-fonts.sh in a source checkout"
    ))
}

struct LoadedFont {
    reference: IndirectFontRef,
    /// Advance width per character, in ems. Presence in this map
    /// is also the glyph-coverage test used for routing.
    advances: HashMap<char, f32>,
}

impl LoadedFont {
    fn has(&self, c: char) -> bool {
        self.advances.contains_key(&c)
    }
    fn width_em(&self, c: char) -> f32 {
        self.advances.get(&c).copied().unwrap_or(0.6)
    }
}

/// All fonts a document needs, loaded into the PDF document.
pub struct FontSet {
    loaded: HashMap<&'static str, LoadedFont>,
}

impl FontSet {
    /// Scan every page's text, load exactly the faces needed
    /// (typeface families, script fonts, coverage fallbacks).
    pub fn prepare(doc: &PdfDocumentReference, pages: &[PreparedPage]) -> Result<FontSet, String> {
        // (char, typeface, bold, italic) for every drawn character.
        let mut needed: HashSet<&'static str> = HashSet::new();
        let mut chars: Vec<(char, Typeface, bool, bool)> = Vec::new();
        for page in pages {
            for block in &page.layout.blocks {
                if block.obscured {
                    continue;
                }
                let mut texts: Vec<&str> = vec![&block.text];
                for row in &block.rows {
                    for cell in row {
                        texts.push(cell);
                    }
                }
                for text in texts {
                    for line in text.lines() {
                        for c in shape_line(line).chars() {
                            chars.push((c, block.typeface, block.bold, block.italic));
                        }
                    }
                }
                // The family face is needed even for pure-script
                // blocks (digits/punctuation route to it).
                needed.insert(family_file(block.typeface, block.bold, block.italic));
                needed.insert(family_file(block.typeface, false, false));
            }
        }
        // Always-available base faces.
        needed.insert("LiberationSans-Regular.ttf");
        needed.insert("LiberationSans-Bold.ttf");
        needed.insert("DejaVuSans.ttf");
        needed.insert("DejaVuSans-Bold.ttf");
        for &(c, typeface, bold, _italic) in &chars {
            if let Some(file) = script_file(c, bold, typeface) {
                needed.insert(file);
            }
        }
        let mut set = FontSet {
            loaded: HashMap::new(),
        };
        for file in needed {
            set.load(doc, file)?;
        }
        // Coverage fallbacks for characters neither their script
        // font nor their typeface family can draw (symbols,
        // dingbats, astral signs...). Loaded only when needed.
        let mut extra: HashSet<&'static str> = HashSet::new();
        for &(c, typeface, bold, italic) in &chars {
            if set.route(c, typeface, bold, italic).is_none() {
                extra.insert("NotoSansSymbols2-Regular.ttf");
                extra.insert("NotoEmoji-Regular.ttf");
                extra.insert("NotoSansCJKsc-Regular.otf");
            }
        }
        for file in extra {
            // A missing fallback pack must not block a document
            // whose only uncovered character is exotic; routing
            // then leaves it to DejaVu and verification flags it.
            // Script/typeface fonts above are hard requirements.
            let _ = set.load(doc, file);
        }
        Ok(set)
    }

    fn load(&mut self, doc: &PdfDocumentReference, file: &'static str) -> Result<(), String> {
        if self.loaded.contains_key(file) {
            return Ok(());
        }
        let bytes = load_font_bytes(file)?;
        let reference = doc
            .add_external_font(Cursor::new(bytes.clone()))
            .map_err(|e| format!("bundled font {file} failed to load: {e}"))?;
        let advances = advance_map(&bytes);
        self.loaded.insert(
            file,
            LoadedFont {
                reference,
                advances,
            },
        );
        Ok(())
    }

    /// Which loaded font draws `c`, or None when no loaded font
    /// has the glyph.
    fn route(&self, c: char, typeface: Typeface, bold: bool, italic: bool) -> Option<&'static str> {
        if c == ' ' {
            return Some(family_file(typeface, bold, italic));
        }
        if let Some(file) = script_file(c, bold, typeface) {
            if self.loaded.get(file).map(|f| f.has(c)).unwrap_or(false) {
                return Some(file);
            }
            // Script font loaded but lacks this codepoint (rare
            // extension): fall through to coverage fallbacks.
        }
        let family = family_file(typeface, bold, italic);
        if self.loaded.get(family).map(|f| f.has(c)).unwrap_or(false) {
            return Some(family);
        }
        let dejavu = if bold { "DejaVuSans-Bold.ttf" } else { "DejaVuSans.ttf" };
        if self.loaded.get(dejavu).map(|f| f.has(c)).unwrap_or(false) {
            return Some(dejavu);
        }
        for file in [
            "NotoSansSymbols2-Regular.ttf",
            "NotoEmoji-Regular.ttf",
            "NotoSansCJKsc-Regular.otf",
            "NotoSerifCJKsc-Regular.otf",
        ] {
            if self.loaded.get(file).map(|f| f.has(c)).unwrap_or(false) {
                return Some(file);
            }
        }
        // Nothing has it: script font if there is one (its .notdef
        // at least marks the spot), else the family face. The
        // character will not extract, and verification reports it.
        script_file(c, bold, typeface).or(Some(family))
            .filter(|f| self.loaded.contains_key(f))
    }

    /// Split a shaped line into runs of one font. Each run also
    /// reports whether bold/italic must be synthesised (script
    /// families without a bold or any italic face).
    pub fn runs(
        &self,
        shaped: &str,
        typeface: Typeface,
        bold: bool,
        italic: bool,
    ) -> Vec<(String, &'static str, bool, bool)> {
        let mut out: Vec<(String, &'static str, bool, bool)> = Vec::new();
        for c in shaped.chars() {
            let file = self
                .route(c, typeface, bold, italic)
                .unwrap_or("LiberationSans-Regular.ttf");
            let synth_bold = bold && !has_bold_face(file) && !file.contains("Bold");
            // Italic exists only in the Latin families; script and
            // fallback faces get a synthetic oblique skew.
            let synth_italic = italic
                && !file.contains("Italic")
                && !matches!(
                    file,
                    "LiberationSans-Regular.ttf" | "LiberationSans-Bold.ttf"
                );
            match out.last_mut() {
                Some((text, f, sb, si)) if *f == file && *sb == synth_bold && *si == synth_italic => {
                    text.push(c)
                }
                _ => out.push((c.to_string(), file, synth_bold, synth_italic)),
            }
        }
        out
    }

    pub fn reference(&self, file: &str) -> &IndirectFontRef {
        &self
            .loaded
            .get(file)
            .unwrap_or_else(|| &self.loaded["LiberationSans-Regular.ttf"])
            .reference
    }

    /// Real advance width of a shaped line, in ems, from the
    /// fonts that will draw it (combining marks count their true
    /// zero advance, CJK a full em, mono a fixed pitch).
    pub fn width_em(&self, shaped: &str, typeface: Typeface, bold: bool, italic: bool) -> f32 {
        shaped
            .chars()
            .map(|c| {
                let file = self
                    .route(c, typeface, bold, italic)
                    .unwrap_or("LiberationSans-Regular.ttf");
                self.loaded
                    .get(file)
                    .map(|f| f.width_em(c))
                    .unwrap_or(0.6)
            })
            .sum()
    }
}

/// char -> advance (ems) for every codepoint in the font's cmap.
fn advance_map(bytes: &[u8]) -> HashMap<char, f32> {
    let mut map = HashMap::new();
    let Ok(face) = ttf_parser::Face::parse(bytes, 0) else {
        return map;
    };
    let upem = face.units_per_em() as f32;
    if upem <= 0.0 {
        return map;
    }
    if let Some(cmap) = face.tables().cmap {
        for subtable in cmap.subtables {
            if !subtable.is_unicode() {
                continue;
            }
            subtable.codepoints(|cp| {
                if let Ok(c) = char::try_from(cp) {
                    if let Some(gid) = subtable.glyph_index(cp) {
                        if gid.0 != 0 {
                            let adv = face.glyph_hor_advance(gid).unwrap_or(0) as f32 / upem;
                            map.entry(c).or_insert(adv);
                        }
                    }
                }
            });
        }
    }
    map
}

// ------------------------------------------------------------ shaping

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Ltr,
    Rtl,
    Neutral,
}

fn char_dir(c: char) -> Dir {
    match c as u32 {
        // Hebrew, Arabic (+ presentation forms), Syriac, Thaana,
        // N'Ko, Adlam, Samaritan, Mandaic.
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF => Dir::Rtl,
        _ if c.is_alphabetic() => Dir::Ltr,
        // European/Arabic-Indic digits order left-to-right inside
        // a number even in RTL text.
        _ if c.is_numeric() => Dir::Ltr,
        _ => Dir::Neutral,
    }
}

/// True when the line's first strong character is RTL.
pub fn is_rtl_text(s: &str) -> bool {
    for c in s.chars() {
        match char_dir(c) {
            Dir::Rtl => return true,
            Dir::Ltr => return false,
            Dir::Neutral => {}
        }
    }
    false
}

fn is_arabic_letter(c: char) -> bool {
    matches!(c as u32, 0x0620..=0x064A | 0x066E..=0x06D3 | 0x06D5..=0x06DC
        | 0x06E1..=0x06FC | 0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF)
        && !matches!(c as u32, 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06ED)
}

/// Transparent for joining: vowel marks and Qur'anic signs do not
/// break a join.
fn is_transparent(c: char) -> bool {
    matches!(c as u32, 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4
        | 0x06E7..=0x06E8 | 0x06EA..=0x06ED | 0x08D3..=0x0902)
}

fn arabic_forms(c: char) -> Option<[u32; 4]> {
    ARABIC_FORMS
        .iter()
        .find(|(base, _)| *base == c as u32)
        .map(|(_, forms)| *forms)
}

/// Joining class from the presentation-form table: dual-joining
/// letters have initial/medial forms, right-joining only
/// isolated/final, non-joining only isolated. Letters absent
/// from the table (rare extensions) are treated as dual-joining,
/// the common case for Arabic-script letters.
#[derive(PartialEq)]
enum Join {
    Dual,
    Right,
    None,
}

fn join_class(c: char) -> Join {
    match arabic_forms(c) {
        Some([_, _, 0, 0]) => {
            if arabic_forms(c).map(|f| f[1]).unwrap_or(0) == 0 {
                Join::None
            } else {
                Join::Right
            }
        }
        Some(_) => Join::Dual,
        None => Join::Dual,
    }
}

/// Shape one RTL segment (logical order) into visual order:
/// Arabic contextual forms + lam-alef, clusters (base + marks)
/// reversed. Non-Arabic RTL (Hebrew etc.) is just reversed.
fn shape_rtl_segment(segment: &[char]) -> Vec<char> {
    // Cluster: a base char plus following transparent marks.
    // ZWJ/ZWNJ are consumed as join controls.
    #[derive(Clone)]
    struct Cluster {
        base: char,
        marks: Vec<char>,
        force_join_prev: bool,
        break_join_prev: bool,
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    let mut pending_zwj = false;
    let mut pending_zwnj = false;
    for &c in segment {
        match c {
            '\u{200D}' => pending_zwj = true,
            '\u{200C}' => pending_zwnj = true,
            c if is_transparent(c) && !clusters.is_empty() => {
                clusters.last_mut().unwrap().marks.push(c);
            }
            c => {
                clusters.push(Cluster {
                    base: c,
                    marks: Vec::new(),
                    force_join_prev: pending_zwj,
                    break_join_prev: pending_zwnj,
                });
                pending_zwj = false;
                pending_zwnj = false;
            }
        }
    }
    // Lam-alef ligatures: merge ل + alef-variant clusters.
    let mut merged: Vec<Cluster> = Vec::new();
    let mut i = 0;
    while i < clusters.len() {
        if clusters[i].base == '\u{0644}'
            && i + 1 < clusters.len()
            && matches!(clusters[i + 1].base, '\u{0622}' | '\u{0623}' | '\u{0625}' | '\u{0627}')
            && !clusters[i + 1].break_join_prev
        {
            let lig = LAM_ALEF
                .iter()
                .find(|(pair, _)| *pair == (0x0644, clusters[i + 1].base as u32))
                .map(|(_, forms)| *forms);
            if let Some([isolated, final_]) = lig {
                // Placeholder base; final form chosen below once
                // we know whether the ligature joins to the
                // previous letter. Encode both in marks-free
                // sentinel chars: isolated in base, final stored
                // by swapping later via the pair table lookup on
                // the isolated form.
                let mut cl = clusters[i].clone();
                cl.base = char::from_u32(isolated).unwrap_or(cl.base);
                cl.marks.extend(clusters[i + 1].marks.iter().copied());
                // Remember the final form in a private-use slot
                // in marks; stripped when emitting.
                cl.marks.push(char::from_u32(final_).unwrap_or('\u{FEFC}'));
                merged.push(cl);
                i += 2;
                continue;
            }
        }
        merged.push(clusters[i].clone());
        i += 1;
    }
    let clusters = merged;
    let is_ligature = |c: char| ('\u{FEF5}'..='\u{FEFC}').contains(&c);
    // Decide joins between adjacent clusters (logical order).
    let joins = |idx: usize| -> bool {
        // Does cluster idx join to cluster idx-1?
        if idx == 0 || clusters[idx].break_join_prev {
            return false;
        }
        if clusters[idx].force_join_prev {
            return true;
        }
        let prev = clusters[idx - 1].base;
        let cur = clusters[idx].base;
        if is_ligature(cur) {
            // Ligature joins to previous like a right-joining
            // letter whose left side is lam (dual): it accepts a
            // join from the previous letter.
            return is_arabic_letter(prev) && join_class(prev) == Join::Dual;
        }
        if !is_arabic_letter(prev) || !is_arabic_letter(cur) {
            return false;
        }
        join_class(prev) == Join::Dual && join_class(cur) != Join::None
    };
    let mut shaped: Vec<Vec<char>> = Vec::with_capacity(clusters.len());
    for (idx, cl) in clusters.iter().enumerate() {
        let join_prev = joins(idx);
        let join_next = idx + 1 < clusters.len() && joins(idx + 1);
        let mut out: Vec<char> = Vec::new();
        if is_ligature(cl.base) {
            // marks[..len-1] are real marks; last is the final form.
            let (marks, final_form) = cl.marks.split_at(cl.marks.len().saturating_sub(1));
            out.push(if join_prev {
                final_form.first().copied().unwrap_or(cl.base)
            } else {
                cl.base
            });
            out.extend(marks.iter().copied());
        } else if is_arabic_letter(cl.base) {
            if let Some(forms) = arabic_forms(cl.base) {
                let form = match (join_prev, join_next) {
                    (true, true) => forms[3],
                    (true, false) => forms[1],
                    (false, true) => forms[2],
                    (false, false) => forms[0],
                };
                let form = if form == 0 { forms[0] } else { form };
                out.push(char::from_u32(form).unwrap_or(cl.base));
            } else {
                out.push(cl.base);
            }
            out.extend(cl.marks.iter().copied());
        } else {
            out.push(cl.base);
            out.extend(cl.marks.iter().copied());
        }
        shaped.push(out);
    }
    // Visual order: reverse clusters, marks stay with their base.
    shaped.iter().rev().flatten().copied().collect()
}

/// Indic pre-base vowel signs: written after their consonant in
/// logical order, rendered before it. Move each before the
/// consonant cluster (consonant (virama consonant)*) it follows.
fn reorder_indic(chars: &mut Vec<char>) {
    const PRE_BASE: &[u32] = &[
        0x093F, 0x09BF, 0x09C7, 0x09C8, 0x0A3F, 0x0ABF, 0x0AC7, 0x0AC8, 0x0B47, 0x0B48,
        0x0BBF, 0x0BC6, 0x0BC7, 0x0BC8, 0x0CBF, 0x0CC6, 0x0D46, 0x0D47, 0x0D48, 0x0DD9,
        0x0DDA, 0x0DDB, 0x0DDC, 0x1031, 0x103B, 0x103C,
    ];
    const VIRAMAS: &[u32] = &[
        0x094D, 0x09CD, 0x0A4D, 0x0ACD, 0x0B4D, 0x0BCD, 0x0C4D, 0x0CCD, 0x0D4D, 0x0DCA,
        0x1039, 0x103A,
    ];
    let mut i = 0;
    while i < chars.len() {
        if PRE_BASE.contains(&(chars[i] as u32)) && i > 0 {
            // Walk back over the cluster: base consonant, then
            // any (virama + consonant) pairs before it, plus
            // combining marks attached to those consonants.
            let mut start = i;
            loop {
                // One consonant (skip its trailing marks).
                let mut j = start;
                while j > 0 && is_combining_mark(chars[j - 1]) {
                    j -= 1;
                }
                if j == 0 {
                    break;
                }
                j -= 1; // the consonant itself
                start = j;
                // Virama before that consonant extends the cluster.
                if start > 0 && VIRAMAS.contains(&(chars[start - 1] as u32)) {
                    start -= 1;
                    continue;
                }
                break;
            }
            if start < i {
                let matra = chars.remove(i);
                chars.insert(start, matra);
            }
        }
        i += 1;
    }
}

fn is_combining_mark(c: char) -> bool {
    // Combining diacriticals + the mark ranges of the scripts we
    // reorder; enough for cluster walking.
    matches!(c as u32, 0x0300..=0x036F | 0x0900..=0x0903 | 0x093A..=0x094F
        | 0x0951..=0x0957 | 0x0962..=0x0963 | 0x0981..=0x0983 | 0x09BC
        | 0x09C1..=0x09C4 | 0x09CD | 0x09E2..=0x09E3 | 0x0A01..=0x0A03
        | 0x0A3C | 0x0A41..=0x0A4D | 0x0A51 | 0x0A70..=0x0A71 | 0x0A75
        | 0x0A81..=0x0A83 | 0x0ABC | 0x0AC1..=0x0AC9 | 0x0ACD | 0x0AE2..=0x0AE3
        | 0x0B01..=0x0B03 | 0x0B3C | 0x0B3F..=0x0B44 | 0x0B4D | 0x0B56..=0x0B57
        | 0x0B62..=0x0B63 | 0x0B82 | 0x0BC0 | 0x0BCD | 0x0C00..=0x0C04
        | 0x0C3E..=0x0C44 | 0x0C4A..=0x0C4D | 0x0C55..=0x0C56 | 0x0C62..=0x0C63
        | 0x0C81..=0x0C83 | 0x0CBC | 0x0CBF..=0x0CC4 | 0x0CCC..=0x0CCD
        | 0x0CE2..=0x0CE3 | 0x0D00..=0x0D03 | 0x0D3B..=0x0D3C | 0x0D41..=0x0D44
        | 0x0D4D | 0x0D62..=0x0D63 | 0x0D81..=0x0D83 | 0x0DCA | 0x0DD2..=0x0DD4
        | 0x0DD6 | 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E
        | 0x102D..=0x1030 | 0x1032..=0x103A | 0x103D..=0x103E | 0x1058..=0x1059
        | 0x105E..=0x1060 | 0x1071..=0x1074 | 0x1082 | 0x1085..=0x1086 | 0x108D
        | 0x109D | 0x17B4..=0x17B5 | 0x17B7..=0x17BD | 0x17C6 | 0x17C9..=0x17D3
        | 0x17DD | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F)
}

/// Logical-order line -> visual-order line ready to write into a
/// PDF text run. LTR text passes through (minus join controls
/// and variation selectors); RTL segments are shaped and
/// reversed; segment order follows the paragraph direction
/// (first strong character). This is a deliberately small bidi
/// implementation covering the document cases: pure RTL, pure
/// LTR, and embedded runs/numbers of the other direction.
pub fn shape_line(line: &str) -> String {
    let mut chars: Vec<char> = line
        .chars()
        .filter(|c| !matches!(c, '\u{FE0E}' | '\u{FE0F}'))
        .collect();
    reorder_indic(&mut chars);
    if !chars.iter().any(|&c| char_dir(c) == Dir::Rtl) {
        return chars
            .into_iter()
            .filter(|c| !matches!(c, '\u{200C}' | '\u{200D}'))
            .collect();
    }
    let base_rtl = is_rtl_text(line);
    // Segment by resolved direction: neutrals take the direction
    // of their neighbours when they agree, else the base.
    let dirs: Vec<Dir> = chars.iter().map(|&c| char_dir(c)).collect();
    let mut resolved = dirs.clone();
    let mut i = 0;
    while i < chars.len() {
        if dirs[i] == Dir::Neutral {
            let start = i;
            while i < chars.len() && dirs[i] == Dir::Neutral {
                i += 1;
            }
            let before = if start == 0 { None } else { Some(dirs[start - 1]) };
            let after = dirs.get(i).copied();
            let dir = match (before, after) {
                (Some(a), Some(b)) if a == b => a,
                _ if base_rtl => Dir::Rtl,
                _ => Dir::Ltr,
            };
            for slot in &mut resolved[start..i] {
                *slot = dir;
            }
        } else {
            i += 1;
        }
    }
    // Build segments in logical order, shape RTL ones.
    let mut segments: Vec<(Dir, Vec<char>)> = Vec::new();
    for (c, d) in chars.iter().zip(resolved.iter()) {
        match segments.last_mut() {
            Some((sd, text)) if *sd == *d => text.push(*c),
            _ => segments.push((*d, vec![*c])),
        }
    }
    let shaped: Vec<Vec<char>> = segments
        .iter()
        .map(|(d, text)| match d {
            Dir::Rtl => shape_rtl_segment(text),
            _ => text
                .iter()
                .copied()
                .filter(|c| !matches!(c, '\u{200C}' | '\u{200D}'))
                .collect(),
        })
        .collect();
    let mut out = String::new();
    if base_rtl {
        for seg in shaped.iter().rev() {
            out.extend(seg.iter());
        }
    } else {
        for seg in &shaped {
            out.extend(seg.iter());
        }
    }
    out
}

/// Presentation forms back to logical base letters (lam-alef
/// expanded), for verification: extracted text from a shaped run
/// compares equal to the layout's logical text.
pub fn unshape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let cp = c as u32;
        if let Some((pair, _)) = LAM_ALEF
            .iter()
            .find(|(_, forms)| forms.contains(&cp))
        {
            out.push(char::from_u32(pair.0).unwrap_or(c));
            out.push(char::from_u32(pair.1).unwrap_or(c));
            continue;
        }
        if let Some((base, _)) = ARABIC_FORMS
            .iter()
            .find(|(_, forms)| forms.contains(&cp))
        {
            out.push(char::from_u32(*base).unwrap_or(c));
            continue;
        }
        out.push(c);
    }
    out
}
/// Arabic presentation forms: base letter -> [isolated, final,
/// initial, medial] (0 = form does not exist; a letter with no
/// initial/medial form is right-joining, with only isolated
/// it does not join at all). Generated from the Unicode
/// decomposition mappings of U+FB50..U+FEFF.
static ARABIC_FORMS: &[(u32, [u32; 4])] = &[
    (0x0621, [0xFE80, 0, 0, 0]),
    (0x0622, [0xFE81, 0xFE82, 0, 0]),
    (0x0623, [0xFE83, 0xFE84, 0, 0]),
    (0x0624, [0xFE85, 0xFE86, 0, 0]),
    (0x0625, [0xFE87, 0xFE88, 0, 0]),
    (0x0626, [0xFE89, 0xFE8A, 0xFE8B, 0xFE8C]),
    (0x0627, [0xFE8D, 0xFE8E, 0, 0]),
    (0x0628, [0xFE8F, 0xFE90, 0xFE91, 0xFE92]),
    (0x0629, [0xFE93, 0xFE94, 0, 0]),
    (0x062A, [0xFE95, 0xFE96, 0xFE97, 0xFE98]),
    (0x062B, [0xFE99, 0xFE9A, 0xFE9B, 0xFE9C]),
    (0x062C, [0xFE9D, 0xFE9E, 0xFE9F, 0xFEA0]),
    (0x062D, [0xFEA1, 0xFEA2, 0xFEA3, 0xFEA4]),
    (0x062E, [0xFEA5, 0xFEA6, 0xFEA7, 0xFEA8]),
    (0x062F, [0xFEA9, 0xFEAA, 0, 0]),
    (0x0630, [0xFEAB, 0xFEAC, 0, 0]),
    (0x0631, [0xFEAD, 0xFEAE, 0, 0]),
    (0x0632, [0xFEAF, 0xFEB0, 0, 0]),
    (0x0633, [0xFEB1, 0xFEB2, 0xFEB3, 0xFEB4]),
    (0x0634, [0xFEB5, 0xFEB6, 0xFEB7, 0xFEB8]),
    (0x0635, [0xFEB9, 0xFEBA, 0xFEBB, 0xFEBC]),
    (0x0636, [0xFEBD, 0xFEBE, 0xFEBF, 0xFEC0]),
    (0x0637, [0xFEC1, 0xFEC2, 0xFEC3, 0xFEC4]),
    (0x0638, [0xFEC5, 0xFEC6, 0xFEC7, 0xFEC8]),
    (0x0639, [0xFEC9, 0xFECA, 0xFECB, 0xFECC]),
    (0x063A, [0xFECD, 0xFECE, 0xFECF, 0xFED0]),
    (0x0641, [0xFED1, 0xFED2, 0xFED3, 0xFED4]),
    (0x0642, [0xFED5, 0xFED6, 0xFED7, 0xFED8]),
    (0x0643, [0xFED9, 0xFEDA, 0xFEDB, 0xFEDC]),
    (0x0644, [0xFEDD, 0xFEDE, 0xFEDF, 0xFEE0]),
    (0x0645, [0xFEE1, 0xFEE2, 0xFEE3, 0xFEE4]),
    (0x0646, [0xFEE5, 0xFEE6, 0xFEE7, 0xFEE8]),
    (0x0647, [0xFEE9, 0xFEEA, 0xFEEB, 0xFEEC]),
    (0x0648, [0xFEED, 0xFEEE, 0, 0]),
    (0x0649, [0xFEEF, 0xFEF0, 0xFBE8, 0xFBE9]),
    (0x064A, [0xFEF1, 0xFEF2, 0xFEF3, 0xFEF4]),
    (0x0671, [0xFB50, 0xFB51, 0, 0]),
    (0x0677, [0xFBDD, 0, 0, 0]),
    (0x0679, [0xFB66, 0xFB67, 0xFB68, 0xFB69]),
    (0x067A, [0xFB5E, 0xFB5F, 0xFB60, 0xFB61]),
    (0x067B, [0xFB52, 0xFB53, 0xFB54, 0xFB55]),
    (0x067E, [0xFB56, 0xFB57, 0xFB58, 0xFB59]),
    (0x067F, [0xFB62, 0xFB63, 0xFB64, 0xFB65]),
    (0x0680, [0xFB5A, 0xFB5B, 0xFB5C, 0xFB5D]),
    (0x0683, [0xFB76, 0xFB77, 0xFB78, 0xFB79]),
    (0x0684, [0xFB72, 0xFB73, 0xFB74, 0xFB75]),
    (0x0686, [0xFB7A, 0xFB7B, 0xFB7C, 0xFB7D]),
    (0x0687, [0xFB7E, 0xFB7F, 0xFB80, 0xFB81]),
    (0x0688, [0xFB88, 0xFB89, 0, 0]),
    (0x068C, [0xFB84, 0xFB85, 0, 0]),
    (0x068D, [0xFB82, 0xFB83, 0, 0]),
    (0x068E, [0xFB86, 0xFB87, 0, 0]),
    (0x0691, [0xFB8C, 0xFB8D, 0, 0]),
    (0x0698, [0xFB8A, 0xFB8B, 0, 0]),
    (0x06A4, [0xFB6A, 0xFB6B, 0xFB6C, 0xFB6D]),
    (0x06A6, [0xFB6E, 0xFB6F, 0xFB70, 0xFB71]),
    (0x06A9, [0xFB8E, 0xFB8F, 0xFB90, 0xFB91]),
    (0x06AD, [0xFBD3, 0xFBD4, 0xFBD5, 0xFBD6]),
    (0x06AF, [0xFB92, 0xFB93, 0xFB94, 0xFB95]),
    (0x06B1, [0xFB9A, 0xFB9B, 0xFB9C, 0xFB9D]),
    (0x06B3, [0xFB96, 0xFB97, 0xFB98, 0xFB99]),
    (0x06BA, [0xFB9E, 0xFB9F, 0, 0]),
    (0x06BB, [0xFBA0, 0xFBA1, 0xFBA2, 0xFBA3]),
    (0x06BE, [0xFBAA, 0xFBAB, 0xFBAC, 0xFBAD]),
    (0x06C0, [0xFBA4, 0xFBA5, 0, 0]),
    (0x06C1, [0xFBA6, 0xFBA7, 0xFBA8, 0xFBA9]),
    (0x06C5, [0xFBE0, 0xFBE1, 0, 0]),
    (0x06C6, [0xFBD9, 0xFBDA, 0, 0]),
    (0x06C7, [0xFBD7, 0xFBD8, 0, 0]),
    (0x06C8, [0xFBDB, 0xFBDC, 0, 0]),
    (0x06C9, [0xFBE2, 0xFBE3, 0, 0]),
    (0x06CB, [0xFBDE, 0xFBDF, 0, 0]),
    (0x06CC, [0xFBFC, 0xFBFD, 0xFBFE, 0xFBFF]),
    (0x06D0, [0xFBE4, 0xFBE5, 0xFBE6, 0xFBE7]),
    (0x06D2, [0xFBAE, 0xFBAF, 0, 0]),
    (0x06D3, [0xFBB0, 0xFBB1, 0, 0]),
];

/// Lam-alef ligatures: (lam, alef-variant) -> [isolated, final].
static LAM_ALEF: &[((u32, u32), [u32; 2])] = &[
    ((0x0644, 0x0622), [0xFEF5, 0xFEF6]),
    ((0x0644, 0x0623), [0xFEF7, 0xFEF8]),
    ((0x0644, 0x0625), [0xFEF9, 0xFEFA]),
    ((0x0644, 0x0627), [0xFEFB, 0xFEFC]),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arabic_shaping_joins_and_reverses() {
        // السلام = ا ل س ل ا م : lam-alef ligature in the middle,
        // seen initial, meem isolated, alef isolated; visual
        // order is the reverse of logical.
        let shaped = shape_line("\u{0627}\u{0644}\u{0633}\u{0644}\u{0627}\u{0645}");
        let cps: Vec<u32> = shaped.chars().map(|c| c as u32).collect();
        assert_eq!(
            cps,
            vec![0xFEE1, 0xFEFC, 0xFEB4, 0xFEDF, 0xFE8D],
            "meem isolated, lam-alef final, seen medial, lam initial, alef isolated: {cps:04X?}"
        );
        // Unshaping recovers the logical letters (visual order).
        assert_eq!(
            unshape(&shaped),
            "\u{0645}\u{0644}\u{0627}\u{0633}\u{0644}\u{0627}"
        );
    }

    #[test]
    fn arabic_word_forms() {
        // كتاب: kaf initial, teh medial, alef final, beh isolated.
        let shaped = shape_line("\u{0643}\u{062A}\u{0627}\u{0628}");
        let cps: Vec<u32> = shaped.chars().map(|c| c as u32).collect();
        assert_eq!(cps, vec![0xFE8F, 0xFE8E, 0xFE98, 0xFEDB]);
        // Right-joining letters break the join: دار
        let shaped = shape_line("\u{062F}\u{0627}\u{0631}");
        let cps: Vec<u32> = shaped.chars().map(|c| c as u32).collect();
        assert_eq!(cps, vec![0xFEAD, 0xFE8D, 0xFEA9]);
        // Harakat stay with their base letter.
        let shaped = shape_line("\u{0628}\u{0650}\u{0633}\u{0652}\u{0645}");
        assert!(shaped.contains('\u{0650}') && shaped.contains('\u{0652}'));
        assert_eq!(shaped.chars().count(), 5);
    }

    #[test]
    fn bidi_mixed_lines() {
        // LTR paragraph with an Arabic word: word reversed in
        // place, Latin untouched.
        let shaped = shape_line("see \u{0643}\u{062A}\u{0627}\u{0628} now");
        assert!(shaped.starts_with("see "));
        assert!(shaped.ends_with(" now"));
        // RTL paragraph with a number: number keeps its order and
        // lands left of the Arabic word visually.
        let shaped = shape_line("\u{0635}\u{0641}\u{062D}\u{0629} 12");
        assert!(shaped.starts_with("12"), "shaped: {shaped:?}");
        // Hebrew reverses without presentation forms.
        let shaped = shape_line("\u{05E9}\u{05DC}\u{05D5}\u{05DD}");
        assert_eq!(shaped, "\u{05DD}\u{05D5}\u{05DC}\u{05E9}");
        assert!(is_rtl_text("\u{05E9}\u{05DC}\u{05D5}\u{05DD}"));
        assert!(!is_rtl_text("hello"));
    }

    #[test]
    fn indic_prebase_matra_moves_before_cluster() {
        // हिन्दी logical: ह ि न ् द ी ; i-matra renders first.
        let shaped = shape_line("\u{0939}\u{093F}\u{0928}\u{094D}\u{0926}\u{0940}");
        let cps: Vec<u32> = shaped.chars().map(|c| c as u32).collect();
        assert_eq!(cps[0], 0x093F, "matra first: {cps:04X?}");
        assert_eq!(cps[1], 0x0939);
        // कि with a conjunct: क ् ष ि -> ि क ् ष
        let shaped = shape_line("\u{0915}\u{094D}\u{0937}\u{093F}");
        let cps: Vec<u32> = shaped.chars().map(|c| c as u32).collect();
        assert_eq!(cps, vec![0x093F, 0x0915, 0x094D, 0x0937]);
    }

    #[test]
    fn script_routing_covers_named_scripts() {
        let f = |c: char| script_file(c, false, Typeface::Sans);
        assert_eq!(f('\u{4E2D}'), Some("NotoSansCJKsc-Regular.otf")); // CJK
        assert_eq!(f('\u{3042}'), Some("NotoSansCJKsc-Regular.otf")); // kana
        assert_eq!(f('\u{D55C}'), Some("NotoSansCJKsc-Regular.otf")); // hangul
        assert_eq!(
            script_file('\u{4E2D}', true, Typeface::Serif),
            Some("NotoSerifCJKsc-Bold.otf")
        );
        assert_eq!(f('\u{0915}'), Some("NotoSansDevanagari-Regular.ttf"));
        assert_eq!(f('\u{09AE}'), Some("NotoSansBengali-Regular.ttf"));
        assert_eq!(f('\u{0BA4}'), Some("NotoSansTamil-Regular.ttf"));
        assert_eq!(f('\u{0E01}'), Some("NotoSansThai-Regular.ttf"));
        assert_eq!(f('\u{0627}'), Some("NotoSansArabic-Regular.ttf"));
        assert_eq!(f('\u{05D0}'), Some("NotoSansHebrew-Regular.ttf"));
        assert_eq!(f('\u{1F600}'), Some("NotoEmoji-Regular.ttf"));
        assert_eq!(f('a'), None);
        assert_eq!(f('\u{03B1}'), None); // Greek: typeface family
    }

    #[test]
    fn typeface_parse_and_files() {
        assert_eq!(Typeface::parse("serif"), Some(Typeface::Serif));
        assert_eq!(Typeface::parse("Monospace"), Some(Typeface::Mono));
        assert_eq!(Typeface::parse("condensed"), Some(Typeface::Condensed));
        assert_eq!(Typeface::parse("script"), None);
        assert_eq!(
            family_file(Typeface::Serif, true, true),
            "LiberationSerif-BoldItalic.ttf"
        );
    }
}

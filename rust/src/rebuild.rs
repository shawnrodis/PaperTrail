//! Facsimile rebuild: draw each layout block at its original bbox
//! on a page of the original size.
//!
//! - text/badge/section_bar/table-cell text: native selectable
//!   text in the vision-classified typeface family (Liberation
//!   Sans/Serif/Mono, Noto Condensed) with per-script Noto
//!   fallback runs (CJK, Indic, Thai, Arabic shaped to
//!   presentation forms in visual order, Hebrew, emoji...; see
//!   `fonts`), embedded subsetted to the glyphs used, at the
//!   original position, sized to the bbox, with horizontal
//!   scaling (Tz) from real font advance widths so a line fills
//!   its original width instead of reflowing. Rotation, letter
//!   tracking, underline and strikethrough are honoured.
//! - section bars, boxes, rules, table grids, badges: vector
//!   shapes; gradient bars/boxes/badges get real PDF shading
//!   (axial ShadingType 2 or radial ShadingType 3, multi-stop
//!   stitching functions) clipped to the shape, under the text.
//! - links: explicit vision link targets plus URL/e-mail text
//!   detected in any block become clickable URI annotations.
//! - diagram/image/qr: the prepared crop embedded at the original
//!   bbox (300 dpi pixels in, same physical size out), compressed:
//!   bilevel/QR as packed 1-bit greyscale (lossless, crisp),
//!   small greyscale/colour crops lossless (Flate), large photos
//!   as JPEG (DCTDecode). A final pass Flate-compresses every
//!   unfiltered stream (content, font subsets, ToUnicode).

use crate::cleanup::PreparedPage;
use crate::fonts::{is_rtl_text, shape_line, FontSet, Typeface};
use crate::layout::{Align, BBox, Block, BlockKind, GradientKind, GradientStop};
use printpdf::{
    path::PaintMode, Actions, BorderArray, Color, ColorArray, HighlightingMode, Image,
    ImageFilter, ImageTransform, ImageXObject, Line, LinkAnnotation, Mm, PdfLayerReference,
    Point, Polygon, Px, Rect, Rgb, TextMatrix, TextRenderingMode,
};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

fn pt_to_mm(pt: f32) -> Mm {
    Mm(pt * 25.4 / 72.0)
}

fn rgb(c: (f32, f32, f32)) -> Color {
    Color::Rgb(Rgb::new(c.0, c.1, c.2, None))
}

const BLACK: (f32, f32, f32) = (0.0, 0.0, 0.0);
const WHITE: (f32, f32, f32) = (1.0, 1.0, 1.0);

/// Keep every character, astral included (emoji and CJK
/// extension planes have bundled fonts, and the ToUnicode pass
/// writes surrogate pairs so they extract correctly). Only
/// controls are stripped and tabs/nbsp normalized.
pub fn sanitize(line: &str) -> String {
    let mut s = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\t' => s.push_str("    "),
            '\u{00A0}' => s.push(' '),
            c if (c as u32) < 0x20 => {}
            c => s.push(c),
        }
    }
    s.trim_end().to_string()
}

/// Detect link targets in text: http(s) URLs, www. hosts, and
/// e-mail addresses. Returns (char_start, char_end, uri).
pub fn detect_links(text: &str) -> Vec<(usize, usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        // Token = run of non-space, non-bracket characters.
        if chars[i].is_whitespace()
            || matches!(chars[i], '(' | ')' | '[' | ']' | '<' | '>' | '"' | '|')
        {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len()
            && !chars[i].is_whitespace()
            && !matches!(chars[i], ')' | ']' | '>' | '"' | '|')
        {
            i += 1;
        }
        let mut end = i;
        // Trim trailing sentence punctuation.
        while end > start && matches!(chars[end - 1], '.' | ',' | ';' | ':' | '!' | '?') {
            end -= 1;
        }
        if end <= start {
            continue;
        }
        let token: String = chars[start..end].iter().collect();
        let lower = token.to_ascii_lowercase();
        let uri = if lower.starts_with("http://") || lower.starts_with("https://") {
            Some(token.clone())
        } else if lower.starts_with("www.") && token[4..].contains('.') {
            Some(format!("https://{token}"))
        } else if token.contains('@')
            && token.rsplit('@').next().map(|d| d.contains('.')).unwrap_or(false)
            && !token.starts_with('@')
        {
            Some(format!("mailto:{token}"))
        } else {
            None
        };
        if let Some(uri) = uri {
            out.push((start, end, uri));
        }
    }
    out
}

/// Normalize an explicit vision link target to a URI.
fn normalize_uri(raw: &str) -> Option<String> {
    let u = raw.trim();
    if u.is_empty() {
        return None;
    }
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
    {
        Some(u.to_string())
    } else if lower.starts_with("www.") {
        Some(format!("https://{u}"))
    } else if u.contains('@') && !u.contains(' ') {
        Some(format!("mailto:{u}"))
    } else if u.contains('.') && !u.contains(' ') {
        Some(format!("https://{u}"))
    } else {
        None
    }
}

/// Clickable link annotations this rebuild will emit (report count).
pub fn count_links(pages: &[PreparedPage]) -> usize {
    let mut n = 0;
    for page in pages {
        for block in &page.layout.blocks {
            if block.obscured {
                continue;
            }
            if block.link_url.as_deref().and_then(normalize_uri).is_some() {
                n += 1;
            } else {
                n += block.text.lines().map(|l| detect_links(l).len()).sum::<usize>();
                n += block
                    .rows
                    .iter()
                    .flatten()
                    .map(|c| detect_links(c).len())
                    .sum::<usize>();
            }
        }
    }
    n
}

/// Page-space rectangle in points, PDF origin (bottom-left).
struct RectPt {
    x: f32,
    y_bottom: f32,
    w: f32,
    h: f32,
}

fn rect_pt(bbox: &BBox, page_w: f32, page_h: f32) -> RectPt {
    RectPt {
        x: bbox.x0 * page_w,
        y_bottom: page_h - bbox.y1 * page_h,
        w: bbox.width() * page_w,
        h: bbox.height() * page_h,
    }
}

/// Style for one drawn line, gathered from its block.
struct LineStyle {
    typeface: Typeface,
    bold: bool,
    italic: bool,
    color: (f32, f32, f32),
    underline: bool,
    strikethrough: bool,
    letter_spacing_pt: f32,
    rotation_deg: f32,
}

impl LineStyle {
    fn from_block(block: &Block, default_color: (f32, f32, f32)) -> LineStyle {
        LineStyle {
            typeface: block.typeface,
            bold: block.bold,
            italic: block.italic,
            color: block.color.unwrap_or(default_color),
            underline: block.underline,
            strikethrough: block.strikethrough,
            letter_spacing_pt: block.letter_spacing_pt.unwrap_or(0.0),
            rotation_deg: block.rotation_deg,
        }
    }
}

/// Fit one line into `width` WITHOUT distorting glyphs.
/// The old fit stretched/squeezed every line to fill its box
/// (Tz 70..=115): a font estimated a size too large for its
/// line pitch was squeezed horizontally instead of shrunk,
/// so whole pages rendered tall and condensed with lines
/// overlapping vertically (self-test bundle 7249c106, all
/// six categories). Now Tz stays in 86..=100 — a line is
/// never stretched to fill its box (justification widens
/// word gaps, not glyphs), and overflow past Tz 86 shrinks
/// the font instead. Drawn text still never runs past its
/// box or the page edge.
/// Returns (effective font size, Tz percent, drawn width).
fn fit_line(natural_w: f32, width: f32, font_size: f32) -> (f32, f32, f32) {
    if natural_w <= 0.0 || width <= 0.0 || font_size <= 0.0 {
        return (font_size, 100.0, natural_w.max(0.0));
    }
    let mut font = font_size;
    let mut natural = natural_w;
    if natural > width / 0.86 {
        // Shrink the font so the line fits at Tz 92.
        let factor = width / (natural * 0.92);
        font *= factor;
        natural *= factor;
    }
    let scale = (width / natural * 100.0).clamp(86.0, 100.0);
    (font, scale, natural * scale / 100.0)
}

/// Word-wrap text to a line length at a font size, keeping
/// explicit line breaks. A single word longer than the line
/// stays whole; `fit_line` shrinks it at draw time.
fn wrap_text(fonts: &FontSet, text: &str, line_len: f32, font: f32,
             block: &Block) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.lines() {
        let mut cur = String::new();
        for word in raw.split_whitespace() {
            let trial = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            let w = fonts.width_em(&shape_line(&sanitize(&trial)),
                                   block.typeface, block.bold, block.italic)
                * font;
            if w > line_len * 0.98 && !cur.is_empty() {
                out.push(cur);
                cur = word.to_string();
            } else {
                cur = trial;
            }
        }
        out.push(cur);
    }
    if out.is_empty() { out.push(String::new()); }
    out
}

/// Draw one line of native text. `origin` is the left end of the
/// baseline in points (page origin bottom-left) before alignment;
/// the line runs `width` points in the rotation direction
/// (clockwise degrees). The text is shaped to visual order and
/// split into per-font runs; script faces without bold/italic
/// get synthetic bold (stroke) / oblique (skew).
#[allow(clippy::too_many_arguments)]
fn draw_line(
    layer: &PdfLayerReference,
    fonts: &FontSet,
    text: &str,
    origin: (f32, f32),
    width: f32,
    font_size: f32,
    style: &LineStyle,
    align: Align,
) {
    let clean = sanitize(text);
    if clean.trim().is_empty() || font_size <= 0.0 {
        return;
    }
    let shaped = shape_line(&clean);
    let spacing = style.letter_spacing_pt;
    let natural_w = fonts.width_em(&shaped, style.typeface, style.bold, style.italic)
        * font_size
        + spacing * shaped.chars().count().saturating_sub(1) as f32;
    let (font_size, mut scale, mut drawn_w) = fit_line(natural_w, width, font_size);
    // Justified body text (EONJOE bundle: source flush to both
    // column edges, output ragged): stretch the WORD GAPS to
    // the box width instead of Tz-stretching glyphs. Tw does
    // not apply to subsetted external fonts, so words are
    // positioned explicitly below. Last line of a paragraph
    // is passed as Left by the caller, as printed.
    let justify_extra = if align == Align::Justify
        && natural_w < width && natural_w > width * 0.55
        && !is_rtl_text(&clean) {
        let spaces = clean.matches(' ').count();
        if spaces > 0 {
            scale = scale.min(100.0);
            let extra = ((width - natural_w * scale / 100.0)
                / spaces as f32).clamp(0.0, font_size * 0.6);
            drawn_w = natural_w * scale / 100.0 + extra * spaces as f32;
            extra
        } else { 0.0 }
    } else { 0.0 };
    let theta = style.rotation_deg.to_radians();
    // Direction of travel and "up" in page coords (y up, rotation
    // clockwise as seen on the page).
    let dir = (theta.cos(), -theta.sin());
    let up = (theta.sin(), theta.cos());
    let align_offset = match align {
        Align::Left => 0.0,
        Align::Center => ((width - drawn_w) / 2.0).max(0.0),
        Align::Right => (width - drawn_w).max(0.0),
        Align::Justify => 0.0,
    };
    let start = (
        origin.0 + dir.0 * align_offset,
        origin.1 + dir.1 * align_offset,
    );
    layer.set_fill_color(rgb(style.color));
    layer.begin_text_section();
    layer.set_text_scaling(scale);
    if spacing.abs() > 0.001 {
        layer.set_character_spacing(spacing);
    }
    let mut advance = 0.0f32;
    // Segments: whole line normally; word+space pieces with a
    // justification gap after each when justified.
    let segments: Vec<(String, f32)> = if justify_extra > 0.0 {
        let words: Vec<&str> = clean.split(' ').filter(|w| !w.is_empty()).collect();
        let n = words.len();
        words.into_iter().enumerate().map(|(i, w)| {
            if i + 1 < n { (format!("{w} "), justify_extra) }
            else { (w.to_string(), 0.0) }
        }).collect()
    } else {
        vec![(shaped.clone(), 0.0)]
    };
    for (segment, gap_after) in &segments {
      let seg_shaped = shape_line(segment);
      for (run, file, synth_bold, synth_italic) in
        fonts.runs(&seg_shaped, style.typeface, style.bold, style.italic)
      {
        let font = fonts.reference(file);
        let run_w = fonts.width_em(&run, style.typeface, style.bold, style.italic)
            * font_size
            * scale
            / 100.0
            + spacing * run.chars().count() as f32;
        let skew = if synth_italic { 0.21 } else { 0.0 }; // ~12 degrees
        let pos = (start.0 + dir.0 * advance, start.1 + dir.1 * advance);
        layer.set_text_matrix(TextMatrix::Raw([
            dir.0,
            dir.1,
            up.0 + skew * dir.0,
            up.1 + skew * dir.1,
            pos.0,
            pos.1,
        ]));
        layer.set_font(font, font_size);
        if synth_bold {
            layer.set_outline_color(rgb(style.color));
            layer.set_outline_thickness((font_size * 0.035).max(0.3));
            layer.set_text_rendering_mode(TextRenderingMode::FillStroke);
        }
        layer.write_text(run, font);
        if synth_bold {
            layer.set_text_rendering_mode(TextRenderingMode::Fill);
        }
        advance += run_w;
      }
      advance += gap_after;
    }
    layer.end_text_section();
    // Underline / strikethrough along the line direction.
    for (enabled, lift) in [
        (style.underline, -font_size * 0.14),
        (style.strikethrough, font_size * 0.32),
    ] {
        if !enabled {
            continue;
        }
        layer.set_outline_color(rgb(style.color));
        layer.set_outline_thickness((font_size * 0.06).max(0.4));
        let a = (start.0 + up.0 * lift, start.1 + up.1 * lift);
        let b = (
            start.0 + dir.0 * drawn_w + up.0 * lift,
            start.1 + dir.1 * drawn_w + up.1 * lift,
        );
        layer.add_line(Line::from_iter(vec![
            (Point::new(pt_to_mm(a.0), pt_to_mm(a.1)), false),
            (Point::new(pt_to_mm(b.0), pt_to_mm(b.1)), false),
        ]));
    }
}

/// Draw a (possibly multi-line) text block inside its bbox. Line
/// slots divide the bbox height evenly, so lines stay at their
/// original vertical positions. Rotated blocks run along their
/// rotation direction around the bbox centre.
fn draw_text_block(
    layer: &PdfLayerReference,
    fonts: &FontSet,
    block: &Block,
    page_w: f32,
    page_h: f32,
    default_color: (f32, f32, f32),
    force_align: Option<Align>,
) {
    if block.obscured || block.text.trim().is_empty() {
        return;
    }
    let mut r = rect_pt(&block.bbox, page_w, page_h);
    // Never draw text to the physical page edge: model bboxes
    // often run to x=1.0, which overflowed the EONJOE card.
    if block.kind == BlockKind::Text {
        let inset = (page_w * 0.02).min(18.0);
        if r.x + r.w > page_w - inset { r.w = (page_w - inset - r.x).max(10.0); }
        if r.x < inset * 0.5 { r.w -= inset * 0.5 - r.x; r.x = inset * 0.5; }
    }
    // Ribbon banner: the title sits in the main body between
    // the tails (bbox includes tails), never over the notches.
    if block.kind == BlockKind::SectionBar
        && block.shape.as_deref() == Some("ribbon") {
        let tail = r.w * 0.09;
        r.x += tail;
        r.w -= tail * 2.0;
    }
    let rotated = block.rotation_deg.abs() > 0.5;
    let vertical = block.rotation_deg.to_radians().sin().abs() > 0.7;
    let (line_len, stack_len) = if vertical { (r.h, r.w) } else { (r.w, r.h) };
    // Wrap paragraph text to the bbox. The model often returns a
    // whole paragraph as one line; drawing it unwrapped shrank
    // it to microscopic single-line overflow (EONJOE bundle).
    // Section-bar/badge titles and short single-line labels
    // (captions, headings) never wrap: they shrink to fit on
    // one line instead of clipping or spilling over the bar.
    let explicit_lines = block.text.lines().count().max(1);
    let no_wrap = matches!(block.kind, BlockKind::SectionBar | BlockKind::Badge)
        || (explicit_lines == 1 && block.text.chars().count() <= 64);
    let wrap = |font: f32| -> Vec<String> {
        if no_wrap {
            block.text.lines().map(|l| l.to_string()).collect()
        } else {
            wrap_text(fonts, &block.text, line_len, font, block)
        }
    };
    let mut font_size = block.font_size_pt.unwrap_or_else(|| {
        if explicit_lines > 1 { (stack_len / explicit_lines as f32 * 0.78).clamp(4.0, 96.0) } else { 12.0 }
    }).clamp(3.0, 144.0);
    // Fit wrapped text into bbox height; grow modestly when the
    // model size leaves the box mostly empty, but never to slot
    // scale for plain text (that made 40pt headings).
    // An explicit bar/badge size is measured/shared upstream
    // (paired ribbon titles); growing it back to slot scale
    // undid the sharing — short title huge, long title small.
    let grow_cap = if matches!(block.kind, BlockKind::SectionBar | BlockKind::Badge) {
        if block.font_size_pt.is_some() {
            font_size
        } else {
            (stack_len * 0.62).max(font_size)
        }
    } else { font_size * 1.12 }; // bundle 7249c106: growing 1.5x into a tall model bbox made glyphs taller than their line pitch
    // Bounded: shrink/grow can oscillate when wrapping changes
    // line count across the thresholds — that loop hung a
    // conversion at "Rebuilding PDF 97%" forever. Cap iterations
    // and never revisit a size already tried.
    let mut seen_sizes = std::collections::HashSet::new();
    for _ in 0..40 {
        if !seen_sizes.insert((font_size * 100.0) as i64) { break; }
        let lines = wrap(font_size);
        let need = lines.len() as f32 * font_size * 1.22;
        if need > stack_len && font_size > 3.5 { font_size *= 0.92; continue; }
        if need < stack_len * 0.55 && font_size < grow_cap { font_size = (font_size * 1.08).min(grow_cap); continue; }
        break;
    }
    if no_wrap {
        // Shrink-to-fit: the longest line must fit the box
        // width (ribbon body / bar / caption segment) at a
        // sane Tz, on one line, inside the bar.
        let max_em = block.text.lines().map(|line| {
            fonts.width_em(&shape_line(&sanitize(line)),
                           block.typeface, block.bold, block.italic)
        }).fold(0.0f32, f32::max);
        if max_em > 0.0 {
            // Only a mild Tz squeeze (to ~88) may absorb
            // width before the font shrinks: allowing 72
            // kept titles a size too tall and squeezed them
            // condensed (bundle 7249c106 warranty/utility
            // headings).
            font_size = font_size.min(line_len * 0.96 / (max_em * 0.88));
        }
        font_size = font_size.max(3.0);
    }
    // Hard pitch cap: whatever size upstream estimated, a
    // multi-line block's glyphs must fit its line slots.
    // Bundle 7249c106 receipt/account lines drew ~1.4x
    // taller than their pitch and overlapped vertically;
    // the horizontal squeeze hid the size error instead of
    // correcting it.
    for _ in 0..8 {
        let n = wrap(font_size).len();
        if n <= 1 { break; }
        let cap = stack_len / (n as f32 * 1.18);
        if font_size <= cap { break; }
        font_size = cap.max(3.0);
    }
    let lines_owned = wrap(font_size);
    let lines: Vec<&str> = lines_owned.iter().map(|l| l.as_str()).collect();
    let n = lines.len().max(1) as f32;
    let slot = stack_len / n;
    let style = LineStyle::from_block(block, default_color);
    // RTL text with no reported alignment sits at the right edge,
    // where it started on the printed page.
    let align = force_align.unwrap_or(if block.align_explicit {
        block.align
    } else if is_rtl_text(&block.text) {
        Align::Right
    } else {
        block.align
    });
    // When the bbox is much taller than the text (section bar,
    // badge), centre the text vertically instead of pinning it to
    // the slot bottom.
    let text_h = font_size * 1.2 * n;
    let top_offset = if stack_len > text_h * 1.5
        && matches!(block.kind, BlockKind::SectionBar | BlockKind::Badge) {
        (stack_len - text_h) / 2.0
    } else {
        0.0
    };
    // Printed line pitch, not slot pitch, when the bbox is
    // taller than the wrapped lines need (prose whose printed
    // lines were shorter than the wrap): airy slot spacing
    // reads nothing like the original.
    let pitch = if slot > font_size * 1.5 {
        font_size * 1.25
    } else {
        slot
    };
    let theta = block.rotation_deg.to_radians();
    let dir = (theta.cos(), -theta.sin());
    let up = (theta.sin(), theta.cos());
    let centre = (r.x + r.w / 2.0, r.y_bottom + r.h / 2.0);
    for (i, line) in lines.iter().enumerate() {
        // Baseline sits ~80% down its line slot; `drop` is the
        // distance from the stack top to this baseline.
        let drop = if top_offset > 0.0 {
            top_offset + font_size * 1.2 * i as f32 + font_size * 0.85
        } else if pitch < slot {
            pitch * i as f32 + font_size * 0.95
        } else {
            slot * (i as f32 + 0.8)
        };
        let origin = if rotated {
            // Left end of the baseline, relative to bbox centre:
            // -line_len/2 along dir, (stack_len/2 - drop) along up.
            (
                centre.0 - dir.0 * line_len / 2.0 + up.0 * (stack_len / 2.0 - drop),
                centre.1 - dir.1 * line_len / 2.0 + up.1 * (stack_len / 2.0 - drop),
            )
        } else {
            (r.x, r.y_bottom + r.h - drop)
        };
        // A leading bullet stays black even when the heading
        // text is coloured (printed bullet + red heading),
        // and draws as a solid disc: the font's bullet glyph
        // renders far smaller than the printed disc.
        let bullet_split = if i == 0 && !rotated
            && matches!(align, Align::Left) {
            let trimmed = line.trim_start();
            trimmed.strip_prefix(['\u{25cf}', '\u{2022}'])
                .map(|rest| (trimmed.chars().next().unwrap(), rest))
        } else {
            None
        };
        if let Some((bullet, rest)) = bullet_split {
            let bullet_text = bullet.to_string();
            let disc = font_size * 0.72;
            let bullet_w = disc + font_size * 0.16;
            let mut bullet_style = LineStyle::from_block(block, BLACK);
            bullet_style.color = BLACK;
            // Glyph first (keeps the bullet selectable), disc
            // over it at printed size.
            draw_line(layer, fonts, &bullet_text, origin, bullet_w,
                      font_size, &bullet_style, Align::Left);
            let (cx, cy) = (origin.0 + disc / 2.0,
                            origin.1 + font_size * 0.32);
            layer.set_fill_color(rgb(BLACK));
            let mut poly = Polygon::from_iter((0..24).map(|k| {
                let a = k as f32 / 24.0 * std::f32::consts::TAU;
                (Point::new(pt_to_mm(cx + disc / 2.0 * a.cos()),
                            pt_to_mm(cy + disc / 2.0 * a.sin())), false)
            }));
            poly.mode = PaintMode::Fill;
            layer.add_polygon(poly);
            draw_line(layer, fonts, rest,
                      (origin.0 + bullet_w, origin.1),
                      (line_len - bullet_w).max(1.0),
                      font_size, &style, Align::Left);
        } else {
            // Justified paragraphs: every line but the last is
            // flush both edges; the last line stays left.
            let line_align = if align == Align::Justify
                && i + 1 >= lines.len() { Align::Left } else { align };
            draw_line(
                layer, fonts, line, origin, line_len, font_size, &style, line_align,
            );
        }
    }
    add_block_links(layer, fonts, block, &r);
}

fn add_block_links(layer: &PdfLayerReference, fonts: &FontSet, block: &Block, r: &RectPt) {
    if block.obscured {
        return;
    }
    if let Some(uri) = block.link_url.as_deref().and_then(normalize_uri) {
        add_link(layer, r.x, r.y_bottom, r.w, r.h, &uri);
        return;
    }
    let lines: Vec<&str> = block.text.lines().collect();
    let n = lines.len().max(1) as f32;
    let slot = r.h / n;
    for (i, line) in lines.iter().enumerate() {
        let width_of = |s: &str| {
            fonts.width_em(&shape_line(s), block.typeface, block.bold, block.italic)
        };
        for (start, end, uri) in detect_links(line) {
            let chars: Vec<char> = line.chars().collect();
            let total = width_of(line).max(0.01);
            let pre: String = chars[..start.min(chars.len())].iter().collect();
            let mid: String = chars[start.min(chars.len())..end.min(chars.len())]
                .iter()
                .collect();
            let x = r.x + r.w * (width_of(&pre) / total);
            let w = (r.w * (width_of(&mid) / total)).max(4.0);
            let y_top = r.y_bottom + r.h - slot * i as f32;
            add_link(layer, x, y_top - slot, w, slot, &uri);
        }
    }
}

fn add_link(layer: &PdfLayerReference, x: f32, y_bottom: f32, w: f32, h: f32, uri: &str) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    layer.add_link_annotation(LinkAnnotation::new(
        Rect::new(
            pt_to_mm(x),
            pt_to_mm(y_bottom),
            pt_to_mm(x + w),
            pt_to_mm(y_bottom + h),
        ),
        Some(BorderArray::Solid([0.0, 0.0, 0.0])),
        Some(ColorArray::Transparent),
        Actions::uri(uri.to_string()),
        Some(HighlightingMode::None),
    ));
}

fn fill_rect(layer: &PdfLayerReference, r: &RectPt, fill: (f32, f32, f32)) {
    layer.set_fill_color(rgb(fill));
    layer.add_rect(
        Rect::new(
            pt_to_mm(r.x),
            pt_to_mm(r.y_bottom),
            pt_to_mm(r.x + r.w),
            pt_to_mm(r.y_bottom + r.h),
        )
        .with_mode(PaintMode::Fill),
    );
}

fn stroke_rect(layer: &PdfLayerReference, r: &RectPt, stroke: (f32, f32, f32), width_pt: f32) {
    layer.set_outline_color(rgb(stroke));
    layer.set_outline_thickness(width_pt.max(0.25));
    layer.add_rect(
        Rect::new(
            pt_to_mm(r.x),
            pt_to_mm(r.y_bottom),
            pt_to_mm(r.x + r.w),
            pt_to_mm(r.y_bottom + r.h),
        )
        .with_mode(PaintMode::Stroke),
    );
}

/// Panel box with slightly rounded corners (manual panels are
/// usually rounded; a square corner is the visible tell).
fn rounded_box(
    layer: &PdfLayerReference,
    r: &RectPt,
    fill: Option<(f32, f32, f32)>,
    stroke: (f32, f32, f32),
    width_pt: f32,
    corner_radius_pt: Option<f32>,
) {
    let rad = corner_radius_pt
        .unwrap_or_else(|| (r.w.min(r.h) * 0.06).clamp(0.0, 7.0))
        .clamp(0.0, (r.w.min(r.h) / 2.0).max(0.0));
    if rad < 1.0 {
        if let Some(f) = fill {
            fill_rect(layer, r, f);
        }
        stroke_rect(layer, r, stroke, width_pt);
        return;
    }
    let corners = [
        (r.x + r.w - rad, r.y_bottom + rad, -90.0f32),
        (r.x + r.w - rad, r.y_bottom + r.h - rad, 0.0),
        (r.x + rad, r.y_bottom + r.h - rad, 90.0),
        (r.x + rad, r.y_bottom + rad, 180.0),
    ];
    let mut points: Vec<(Point, bool)> = Vec::new();
    for (cx, cy, start) in corners {
        for i in 0..=5 {
            let a = (start + i as f32 * 18.0).to_radians();
            points.push((
                Point::new(pt_to_mm(cx + rad * a.cos()), pt_to_mm(cy + rad * a.sin())),
                false,
            ));
        }
    }
    if let Some(f) = fill {
        layer.set_fill_color(rgb(f));
    }
    layer.set_outline_color(rgb(stroke));
    layer.set_outline_thickness(width_pt.max(0.25));
    let mut poly = Polygon::from_iter(points);
    poly.mode = if fill.is_some() {
        PaintMode::FillStroke
    } else {
        PaintMode::Stroke
    };
    layer.add_polygon(poly);
}

fn draw_rule(layer: &PdfLayerReference, block: &Block, page_w: f32, page_h: f32) {
    let r = rect_pt(&block.bbox, page_w, page_h);
    let thickness = block
        .line_width_pt
        .unwrap_or_else(|| r.w.min(r.h).clamp(0.4, 6.0));
    layer.set_outline_color(rgb(block.stroke.or(block.color).unwrap_or(BLACK)));
    layer.set_outline_thickness(thickness);
    let (a, b) = if r.w >= r.h {
        let y = r.y_bottom + r.h / 2.0;
        (
            Point::new(pt_to_mm(r.x), pt_to_mm(y)),
            Point::new(pt_to_mm(r.x + r.w), pt_to_mm(y)),
        )
    } else {
        let x = r.x + r.w / 2.0;
        (
            Point::new(pt_to_mm(x), pt_to_mm(r.y_bottom)),
            Point::new(pt_to_mm(x), pt_to_mm(r.y_bottom + r.h)),
        )
    };
    layer.add_line(Line::from_iter(vec![(a, false), (b, false)]));
}

fn draw_badge(
    layer: &PdfLayerReference,
    fonts: &FontSet,
    block: &Block,
    page_w: f32,
    page_h: f32,
    page_index: usize,
    gradients: &mut Vec<Gradient>,
) {
    let r = rect_pt(&block.bbox, page_w, page_h);
    let fill = block.fill.unwrap_or(BLACK);
    let aspect = if r.h > 0.0 { r.w / r.h } else { 1.0 };
    let shape = block.shape.as_deref().unwrap_or(if (0.7..=1.45).contains(&aspect) {
        "ellipse"
    } else if aspect > 1.45 {
        "pill"
    } else {
        "rect"
    });
    let (cx, cy) = (r.x + r.w / 2.0, r.y_bottom + r.h / 2.0);
    let poly_points: Option<Vec<(Point, bool)>> = match shape {
        "circle" | "ellipse" | "oval" => Some(
            (0..36)
                .map(|i| {
                    let a = i as f32 / 36.0 * std::f32::consts::TAU;
                    (
                        Point::new(
                            pt_to_mm(cx + (r.w / 2.0) * a.cos()),
                            pt_to_mm(cy + (r.h / 2.0) * a.sin()),
                        ),
                        false,
                    )
                })
                .collect(),
        ),
        "diamond" => Some(vec![
            (Point::new(pt_to_mm(cx), pt_to_mm(r.y_bottom + r.h)), false),
            (Point::new(pt_to_mm(r.x + r.w), pt_to_mm(cy)), false),
            (Point::new(pt_to_mm(cx), pt_to_mm(r.y_bottom)), false),
            (Point::new(pt_to_mm(r.x), pt_to_mm(cy)), false),
        ]),
        "triangle" => Some(vec![
            (Point::new(pt_to_mm(cx), pt_to_mm(r.y_bottom + r.h)), false),
            (Point::new(pt_to_mm(r.x + r.w), pt_to_mm(r.y_bottom)), false),
            (Point::new(pt_to_mm(r.x), pt_to_mm(r.y_bottom)), false),
        ]),
        "hexagon" => Some(
            (0..6)
                .map(|i| {
                    let a = i as f32 / 6.0 * std::f32::consts::TAU;
                    (
                        Point::new(
                            pt_to_mm(cx + (r.w / 2.0) * a.cos()),
                            pt_to_mm(cy + (r.h / 2.0) * a.sin()),
                        ),
                        false,
                    )
                })
                .collect(),
        ),
        _ => None,
    };
    let clip = match shape {
        "circle" | "ellipse" | "oval" => ClipShape::Ellipse,
        "pill" => ClipShape::Rounded(r.h / 2.0),
        "rounded" => ClipShape::Rounded(r.h * 0.25),
        "diamond" => ClipShape::Polygon(vec![
            (cx, r.y_bottom + r.h),
            (r.x + r.w, cy),
            (cx, r.y_bottom),
            (r.x, cy),
        ]),
        "triangle" => ClipShape::Polygon(vec![
            (cx, r.y_bottom + r.h),
            (r.x + r.w, r.y_bottom),
            (r.x, r.y_bottom),
        ]),
        "hexagon" => ClipShape::Polygon(
            (0..6)
                .map(|i| {
                    let a = i as f32 / 6.0 * std::f32::consts::TAU;
                    (cx + (r.w / 2.0) * a.cos(), cy + (r.h / 2.0) * a.sin())
                })
                .collect(),
        ),
        _ => ClipShape::Rect,
    };
    let has_gradient = match Gradient::from_block(page_index, block, &r, clip) {
        Some(g) => {
            gradients.push(g);
            true
        }
        None => false,
    };
    if has_gradient {
        // Shading pass paints the badge; only the label is drawn here.
    } else if let Some(points) = poly_points {
        layer.set_fill_color(rgb(fill));
        let mut poly = Polygon::from_iter(points);
        poly.mode = PaintMode::Fill;
        layer.add_polygon(poly);
    } else if shape == "pill" || shape == "rounded" {
        rounded_box(
            layer,
            &r,
            Some(fill),
            fill,
            0.25,
            Some(if shape == "pill" { r.h / 2.0 } else { r.h * 0.25 }),
        );
    } else {
        fill_rect(layer, &r, fill);
    }
    // Label centered in the badge, contrasting color by default.
    let lum = fill.0 * 0.299 + fill.1 * 0.587 + fill.2 * 0.114;
    let default_color = if lum < 0.55 { WHITE } else { BLACK };
    let mut label = block.clone();
    {
        // Always fit: a model-reported size for a badge label
        // is never trusted past the badge box.
        let em = fonts
            .width_em(&shape_line(&label.text), label.typeface, label.bold, label.italic)
            .max(0.5);
        let fit = (r.h * 0.55).min(r.w * 0.8 / em).clamp(3.0, 72.0);
        label.font_size_pt = Some(label.font_size_pt.map_or(fit, |fs| fs.min(fit)));
    }
    draw_text_block(layer, fonts, &label, page_w, page_h, default_color, Some(Align::Center));
}

/// Table cell font size from the cell height, not the
/// model's guess. The utility/manual tables drew tiny bold
/// text top-aligned in huge cells because the model size
/// (~11pt) was trusted under a 28pt slot cap (self-test
/// 54d57e75). Printed cell text fills ~2/3 of its row
/// height; the model size is kept only when it already
/// agrees with the slot, and the width fit of the longest
/// cell line bounds growth (a long cell wraps rather than
/// shrinking the whole table below 62% of slot size).
fn table_font_size(slot_cap: f32, model: Option<f32>,
                   width_fit: f32) -> f32 {
    let slot = slot_cap.clamp(5.0, 36.0);
    let base = match model {
        Some(m) if m >= slot * 0.72 && m <= slot * 1.15 => m,
        _ => slot,
    };
    base.min(width_fit.max(slot * 0.62)).clamp(4.0, 40.0)
}

fn draw_table(
    layer: &PdfLayerReference,
    fonts: &FontSet,
    block: &Block,
    page_w: f32,
    page_h: f32,
    page_index: usize,
    gradients: &mut Vec<Gradient>,
) {
    let r = rect_pt(&block.bbox, page_w, page_h);
    let rows = block.rows.len();
    let cols = block.rows.iter().map(|row| row.len()).max().unwrap_or(0);
    if rows == 0 || cols == 0 {
        // A cell-less table is a container/panel the model
        // mislabelled (EONJOE rounded cards): draw its border.
        rounded_box(layer, &r, block.fill, block.stroke.unwrap_or((0.35,0.65,0.1)), block.line_width_pt.unwrap_or(1.0), block.corner_radius_pt.or(Some(10.0)));
        return;
    }
    // Model boundaries are only trusted when every cell
    // keeps a sane share: a misread boundary set (page
    // coords read as within-table, or vice versa) collapsed
    // rows/columns onto each other and scrambled the cells
    // (bundle 7249c106 utility table). Otherwise divide
    // evenly — a plain grid beats a scrambled one.
    let sane_bounds = |b: &[f32], n: usize| -> bool {
        b.len() == n + 1
            && b.windows(2).all(|w| w[1] - w[0] >= 0.35 / n.max(1) as f32)
    };
    let col_bounds: Vec<f32> = if sane_bounds(&block.col_x, cols) {
        block.col_x.clone()
    } else {
        (0..=cols).map(|i| i as f32 / cols as f32).collect()
    };
    let row_bounds: Vec<f32> = if sane_bounds(&block.row_y, rows) {
        block.row_y.clone()
    } else {
        (0..=rows).map(|i| i as f32 / rows as f32).collect()
    };

    if let Some(fill) = block.fill {
        // Header row fill, when the layout reported one; a
        // reported gradient paints the header instead.
        let header = RectPt {
            x: r.x,
            y_bottom: r.y_bottom + r.h * (1.0 - row_bounds[1]),
            w: r.w,
            h: r.h * (row_bounds[1] - row_bounds[0]),
        };
        match Gradient::from_block(page_index, block, &header, ClipShape::Rect) {
            Some(g) => gradients.push(g),
            None => fill_rect(layer, &header, fill),
        }
    }
    if block.grid {
        let stroke = block.stroke.unwrap_or(BLACK);
        layer.set_outline_color(rgb(stroke));
        layer.set_outline_thickness(block.line_width_pt.unwrap_or(0.75).max(0.25));
        for &cx in &col_bounds {
            let x = r.x + cx * r.w;
            layer.add_line(Line::from_iter(vec![
                (Point::new(pt_to_mm(x), pt_to_mm(r.y_bottom)), false),
                (Point::new(pt_to_mm(x), pt_to_mm(r.y_bottom + r.h)), false),
            ]));
        }
        for &ry in &row_bounds {
            let y = r.y_bottom + r.h * (1.0 - ry);
            layer.add_line(Line::from_iter(vec![
                (Point::new(pt_to_mm(r.x), pt_to_mm(y)), false),
                (Point::new(pt_to_mm(r.x + r.w), pt_to_mm(y)), false),
            ]));
        }
    }

    // One uniform cell font for the table, from row height.
    let table_font = {
        let mut row_hs: Vec<f32> = row_bounds.windows(2)
            .map(|w| (w[1] - w[0]) * r.h).collect();
        row_hs.sort_by(|a, b| a.total_cmp(b));
        let median_row_h = row_hs.get(row_hs.len() / 2)
            .copied().unwrap_or(r.h / rows.max(1) as f32);
        let slot_cap = median_row_h * 0.66;
        let mut width_fit = f32::MAX;
        for row in block.rows.iter() {
            for (ci, cell) in row.iter().enumerate() {
                if cell.trim().is_empty() { continue; }
                let cell_w = (col_bounds[ci + 1] - col_bounds[ci]) * r.w;
                let pad = (cell_w * 0.04).clamp(1.5, 6.0);
                for line in cell.lines() {
                    let em = fonts.width_em(
                        &shape_line(&sanitize(line)),
                        block.typeface, block.bold, block.italic);
                    if em > 0.0 {
                        width_fit = width_fit.min(
                            (cell_w - 2.0 * pad) / (em * 0.92));
                    }
                }
            }
        }
        table_font_size(slot_cap, block.font_size_pt, width_fit)
    };

    // Cell text at its cell position, top-aligned in the cell.
    for (ri, row) in block.rows.iter().enumerate() {
        let cell_top = r.y_bottom + r.h * (1.0 - row_bounds[ri]);
        let cell_h = r.h * (row_bounds[ri + 1] - row_bounds[ri]);
        for (ci, cell) in row.iter().enumerate() {
            if cell.trim().is_empty() || block.obscured {
                continue;
            }
            let cell_x = r.x + col_bounds[ci] * r.w;
            let cell_w = (col_bounds[ci + 1] - col_bounds[ci]) * r.w;
            let pad = (cell_w * 0.04).clamp(1.5, 6.0);
            // Cell text wraps to the cell width and shrinks to
            // the cell height; it never squeezes into one
            // truncated line past the page edge.
            // Uniform table font (from row height), capped
            // per cell so a short row never overflows.
            let slot_cap = (cell_h / cell.lines().count().max(1) as f32
                * 0.80).clamp(4.0, 40.0);
            let mut font_size = table_font.min(slot_cap).clamp(3.0, 96.0);
            let mut lines = wrap_text(
                fonts, cell, (cell_w - 2.0 * pad).max(1.0), font_size, block);
            for _ in 0..24 {
                if lines.len() as f32 * font_size * 1.22 <= cell_h
                    || font_size <= 3.5 {
                    break;
                }
                font_size *= 0.92;
                lines = wrap_text(
                    fonts, cell, (cell_w - 2.0 * pad).max(1.0),
                    font_size, block);
            }
            let n = lines.len().max(1) as f32;
            let slot = cell_h / n;
            for (li, line) in lines.iter().enumerate() {
                // Top-align in tall cells; slot-align when the
                // text actually fills the cell height.
                let baseline = if slot > font_size * 1.8 {
                    cell_top - 4.0 - font_size * 0.85 - li as f32 * font_size * 1.2
                } else {
                    cell_top - slot * (li as f32 + 0.78)
                };
                let mut style = LineStyle::from_block(block, BLACK);
                style.bold = block.bold || ri == 0 && block.fill.is_some();
                style.rotation_deg = 0.0;
                let align = if block.align_explicit {
                    block.align
                } else if is_rtl_text(line) {
                    Align::Right
                } else {
                    block.align
                };
                draw_line(
                    layer,
                    fonts,
                    line,
                    (cell_x + pad, baseline),
                    (cell_w - 2.0 * pad).max(1.0),
                    font_size,
                    &style,
                    align,
                );
                for (_, _, uri) in detect_links(line) {
                    add_link(layer, cell_x + pad, baseline - font_size * 0.25, (cell_w - 2.0 * pad).max(4.0), font_size * 1.3, &uri);
                }
            }
        }
    }
}

/// Draw order: backgrounds/grids first, crops next, badges and text
/// last so native text is never buried under a crop.
fn draw_priority(kind: BlockKind) -> u8 {
    match kind {
        BlockKind::SectionBar => 0,
        BlockKind::Box => 1,
        BlockKind::Table => 2,
        BlockKind::Rule => 3,
        BlockKind::Diagram | BlockKind::Image | BlockKind::Qr => 4,
        BlockKind::Badge => 5,
        BlockKind::Text => 6,
    }
}

/// Encoded crop ready for ImageXObject: (bytes, colour space,
/// bits, filter, mode name). Bilevel/QR -> packed 1-bit greyscale
/// (lossless); everything else -> JPEG DCTDecode.
pub fn encode_crop(
    crop: &crate::cleanup::CropImage,
) -> (Vec<u8>, printpdf::ColorSpace, printpdf::ColorBits, Option<ImageFilter>, &'static str) {
    let (w, h) = (crop.width as usize, crop.height as usize);
    let near_bw = crop.rgb.chunks_exact(3).all(|p| {
        let lum = (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000;
        (lum < 48 || lum > 207)
            && (*p.iter().max().unwrap() as i32 - *p.iter().min().unwrap() as i32).abs() < 40
    });
    if near_bw {
        let row_bytes = w.div_ceil(8);
        let mut packed = vec![0u8; row_bytes * h];
        for y in 0..h {
            for x in 0..w {
                let p = &crop.rgb[(y * w + x) * 3..(y * w + x) * 3 + 3];
                let lum = (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000;
                if lum >= 128 {
                    packed[y * row_bytes + x / 8] |= 1 << (7 - (x % 8));
                }
            }
        }
        return (
            packed,
            printpdf::ColorSpace::Greyscale,
            printpdf::ColorBits::Bit1,
            None,
            "bit1",
        );
    }
    // Greyscale when the crop is (near-)grey, else RGB.
    let grey = crop
        .rgb
        .chunks_exact(3)
        .all(|p| (*p.iter().max().unwrap() as i32 - *p.iter().min().unwrap() as i32).abs() < 12);
    // Small crops stay lossless: raw samples here, Flate in the
    // post pass (diagrams and grey washes compress well). JPEG
    // is for large photo crops, where its loss is invisible at
    // print size and raw would bloat the file.
    if w * h <= 262_144 {
        if grey {
            let g: Vec<u8> = crop.rgb.chunks_exact(3).map(|p| p[0]).collect();
            return (
                g,
                printpdf::ColorSpace::Greyscale,
                printpdf::ColorBits::Bit8,
                None,
                "flate-grey",
            );
        }
        return (
            crop.rgb.clone(),
            printpdf::ColorSpace::Rgb,
            printpdf::ColorBits::Bit8,
            None,
            "flate-rgb",
        );
    }
    let mut buf = Vec::new();
    let quality = if grey { 92 } else { 88 };
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    use image::ImageEncoder;
    let (data, color, mode) = if grey {
        let g: Vec<u8> = crop.rgb.chunks_exact(3).map(|p| p[0]).collect();
        (g, image::ExtendedColorType::L8, "jpeg-grey")
    } else {
        (crop.rgb.clone(), image::ExtendedColorType::Rgb8, "jpeg-rgb")
    };
    match enc.write_image(&data, crop.width, crop.height, color) {
        Ok(()) if !buf.is_empty() => (
            buf,
            if grey {
                printpdf::ColorSpace::Greyscale
            } else {
                printpdf::ColorSpace::Rgb
            },
            printpdf::ColorBits::Bit8,
            Some(ImageFilter::DCT),
            mode,
        ),
        _ => (
            crop.rgb.clone(),
            printpdf::ColorSpace::Rgb,
            printpdf::ColorBits::Bit8,
            None,
            "raw-rgb",
        ),
    }
}

/// Clip shape for a gradient, in page points.
#[derive(Clone)]
enum ClipShape {
    Rect,
    Rounded(f32),
    Ellipse,
    Polygon(Vec<(f32, f32)>),
}

struct Gradient {
    page: usize,
    x: f32,
    y_bottom: f32,
    w: f32,
    h: f32,
    stops: Vec<GradientStop>,
    angle_deg: f32,
    kind: GradientKind,
    /// Radial centre in page points; None = bbox centre.
    center: Option<(f32, f32)>,
    clip: ClipShape,
}

impl Gradient {
    fn from_block(page: usize, block: &Block, r: &RectPt, clip: ClipShape) -> Option<Gradient> {
        let stops = block.effective_gradient_stops();
        if stops.len() < 2 {
            return None;
        }
        Some(Gradient {
            page,
            x: r.x,
            y_bottom: r.y_bottom,
            w: r.w,
            h: r.h,
            stops,
            angle_deg: block.gradient_angle_deg,
            kind: block.gradient_kind,
            center: block
                .gradient_center
                .map(|(cx, cy)| (r.x + cx * r.w, r.y_bottom + (1.0 - cy) * r.h)),
            clip,
        })
    }
}

/// PDF function for the stops: a single exponential (type 2) for
/// a plain two-stop 0->1 gradient, otherwise a stitching
/// function (type 3) of type-2 segments, with constant-colour
/// segments padding stops that do not reach 0 / 1.
fn gradient_function(stops: &[GradientStop]) -> lopdf::Dictionary {
    let type2 = |c0: (f32, f32, f32), c1: (f32, f32, f32)| {
        let mut f = lopdf::Dictionary::new();
        f.set("FunctionType", lopdf::Object::Integer(2));
        f.set("Domain", lopdf::Object::Array(vec![0.into(), 1.into()]));
        f.set(
            "C0",
            lopdf::Object::Array(vec![c0.0.into(), c0.1.into(), c0.2.into()]),
        );
        f.set(
            "C1",
            lopdf::Object::Array(vec![c1.0.into(), c1.1.into(), c1.2.into()]),
        );
        f.set("N", lopdf::Object::Integer(1));
        lopdf::Object::Dictionary(f)
    };
    let mut stops: Vec<GradientStop> = stops.to_vec();
    stops.sort_by(|a, b| a.offset.partial_cmp(&b.offset).unwrap_or(std::cmp::Ordering::Equal));
    if stops.len() == 2 && stops[0].offset <= 0.001 && stops[1].offset >= 0.999 {
        return match type2(stops[0].color, stops[1].color) {
            lopdf::Object::Dictionary(d) => d,
            _ => unreachable!(),
        };
    }
    if stops[0].offset > 0.0 {
        stops.insert(
            0,
            GradientStop {
                offset: 0.0,
                color: stops[0].color,
            },
        );
    }
    if stops[stops.len() - 1].offset < 1.0 {
        let last = stops[stops.len() - 1];
        stops.push(GradientStop {
            offset: 1.0,
            color: last.color,
        });
    }
    let mut functions = Vec::new();
    let mut bounds = Vec::new();
    let mut encode = Vec::new();
    for pair in stops.windows(2) {
        functions.push(type2(pair[0].color, pair[1].color));
        if pair[1].offset < 1.0 {
            bounds.push(lopdf::Object::Real(pair[1].offset));
        }
        encode.push(0.into());
        encode.push(1.into());
    }
    let mut f = lopdf::Dictionary::new();
    f.set("FunctionType", lopdf::Object::Integer(3));
    f.set("Domain", lopdf::Object::Array(vec![0.into(), 1.into()]));
    f.set("Functions", lopdf::Object::Array(functions));
    f.set("Bounds", lopdf::Object::Array(bounds));
    f.set("Encode", lopdf::Object::Array(encode));
    f
}

/// Clip path operators for a gradient shape (page points).
fn clip_path(g: &Gradient) -> String {
    match &g.clip {
        ClipShape::Rect => format!("{:.2} {:.2} {:.2} {:.2} re W n", g.x, g.y_bottom, g.w, g.h),
        ClipShape::Rounded(rad) => {
            let rad = rad.clamp(0.0, (g.w.min(g.h) / 2.0).max(0.0));
            if rad < 0.5 {
                return format!("{:.2} {:.2} {:.2} {:.2} re W n", g.x, g.y_bottom, g.w, g.h);
            }
            let k = rad * 0.5523;
            let (x0, y0, x1, y1) = (g.x, g.y_bottom, g.x + g.w, g.y_bottom + g.h);
            format!(
                "{:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                 {:.2} {:.2} l {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                 {:.2} {:.2} l {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                 {:.2} {:.2} l {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c h W n",
                x0 + rad, y0,
                x1 - rad, y0,
                x1 - rad + k, y0, x1, y0 + rad - k, x1, y0 + rad,
                x1, y1 - rad,
                x1, y1 - rad + k, x1 - rad + k, y1, x1 - rad, y1,
                x0 + rad, y1,
                x0 + rad - k, y1, x0, y1 - rad + k, x0, y1 - rad,
                x0, y0 + rad,
                x0, y0 + rad - k, x0 + rad - k, y0, x0 + rad, y0,
            )
        }
        ClipShape::Ellipse => {
            let (cx, cy) = (g.x + g.w / 2.0, g.y_bottom + g.h / 2.0);
            let (rx, ry) = (g.w / 2.0, g.h / 2.0);
            let (kx, ky) = (rx * 0.5523, ry * 0.5523);
            format!(
                "{:.2} {:.2} m {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                 {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                 {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                 {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c h W n",
                cx + rx, cy,
                cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry,
                cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy,
                cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry,
                cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy,
            )
        }
        ClipShape::Polygon(points) => {
            let mut s = String::new();
            for (i, (x, y)) in points.iter().enumerate() {
                s.push_str(&format!("{x:.2} {y:.2} {} ", if i == 0 { "m" } else { "l" }));
            }
            s.push_str("h W n");
            s
        }
    }
}

/// Prepend real shading paint ops to each gradient page.
/// Prepending keeps the gradient under text/strokes already drawn;
/// the flat fill was skipped for these blocks in the main pass.
fn apply_gradients(doc: &mut lopdf::Document, gradients: &[Gradient]) -> Result<(), String> {
    let page_ids: Vec<lopdf::ObjectId> = doc.get_pages().values().cloned().collect();
    for (gi, g) in gradients.iter().enumerate() {
        let Some(&page_id) = page_ids.get(g.page) else { continue };
        let mut shading = lopdf::Dictionary::new();
        shading.set("ColorSpace", lopdf::Object::Name(b"DeviceRGB".to_vec()));
        shading.set(
            "Function",
            lopdf::Object::Dictionary(gradient_function(&g.stops)),
        );
        shading.set(
            "Extend",
            lopdf::Object::Array(vec![true.into(), true.into()]),
        );
        shading.set("AntiAlias", lopdf::Object::Boolean(true));
        match g.kind {
            GradientKind::Axial => {
                let a = g.angle_deg.to_radians();
                // Angle 0 = left->right, 90 = top->bottom (page coords y up).
                let (dx, dy) = (a.cos(), -a.sin());
                let (cx, cy) = (g.x + g.w / 2.0, g.y_bottom + g.h / 2.0);
                let half = ((g.w * dx.abs()) + (g.h * dy.abs())) / 2.0;
                shading.set("ShadingType", lopdf::Object::Integer(2));
                shading.set(
                    "Coords",
                    lopdf::Object::Array(vec![
                        (cx - dx * half).into(),
                        (cy - dy * half).into(),
                        (cx + dx * half).into(),
                        (cy + dy * half).into(),
                    ]),
                );
            }
            GradientKind::Radial => {
                let (cx, cy) = g
                    .center
                    .unwrap_or((g.x + g.w / 2.0, g.y_bottom + g.h / 2.0));
                // Rim radius: farthest bbox corner, so the end
                // stop reaches the corners.
                let radius = [
                    (g.x, g.y_bottom),
                    (g.x + g.w, g.y_bottom),
                    (g.x, g.y_bottom + g.h),
                    (g.x + g.w, g.y_bottom + g.h),
                ]
                .iter()
                .map(|(x, y)| ((x - cx).powi(2) + (y - cy).powi(2)).sqrt())
                .fold(0.0f32, f32::max)
                .max(1.0);
                shading.set("ShadingType", lopdf::Object::Integer(3));
                shading.set(
                    "Coords",
                    lopdf::Object::Array(vec![
                        cx.into(),
                        cy.into(),
                        0.into(),
                        cx.into(),
                        cy.into(),
                        radius.into(),
                    ]),
                );
            }
        }
        let shading_id = doc.add_object(lopdf::Object::Dictionary(shading));
        let name = format!("PTGrad{gi}");
        // Page Resources/Shading/name -> shading (handle direct
        // and indirect Resources dictionaries).
        let resources_id = {
            let page = doc.get_object_mut(page_id).map_err(|e| e.to_string())?;
            let dict = page.as_dict_mut().map_err(|e| e.to_string())?;
            match dict.get(b"Resources") {
                Ok(lopdf::Object::Reference(id)) => Some(*id),
                _ => None,
            }
        };
        let set_shading = |dict: &mut lopdf::Dictionary| {
            let mut shading_dict = match dict.get(b"Shading") {
                Ok(lopdf::Object::Dictionary(d)) => d.clone(),
                _ => lopdf::Dictionary::new(),
            };
            shading_dict.set(name.clone(), lopdf::Object::Reference(shading_id));
            dict.set("Shading", lopdf::Object::Dictionary(shading_dict));
        };
        if let Some(rid) = resources_id {
            let res = doc.get_object_mut(rid).map_err(|e| e.to_string())?;
            if let Ok(d) = res.as_dict_mut() {
                set_shading(d);
            }
        } else {
            let page = doc.get_object_mut(page_id).map_err(|e| e.to_string())?;
            if let Ok(dict) = page.as_dict_mut() {
                let mut res = match dict.get(b"Resources") {
                    Ok(lopdf::Object::Dictionary(d)) => d.clone(),
                    _ => lopdf::Dictionary::new(),
                };
                set_shading(&mut res);
                dict.set("Resources", lopdf::Object::Dictionary(res));
            }
        }
        let content = format!("q {} /{} sh Q\n", clip_path(g), name);
        let stream_id = doc.add_object(lopdf::Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            content.into_bytes(),
        )));
        let page = doc.get_object_mut(page_id).map_err(|e| e.to_string())?;
        if let Ok(dict) = page.as_dict_mut() {
            let old = dict.get(b"Contents").cloned().unwrap_or(lopdf::Object::Null);
            let mut arr = vec![lopdf::Object::Reference(stream_id)];
            match old {
                lopdf::Object::Array(items) => arr.extend(items),
                lopdf::Object::Null => {}
                other => arr.push(other),
            }
            dict.set("Contents", lopdf::Object::Array(arr));
        }
    }
    Ok(())
}

/// Compatibility codepoints that share a glyph with the
/// unified character in the bundled fonts; ToUnicode
/// destinations in these ranges are remapped to the
/// unified form so extraction returns the typed text
/// (e.g. U+2F42 KANGXI RADICAL SCRIPT -> U+6587).
static COMPAT_REMAP: &[(u32, u32)] = &[
    (0x2E9F, 0x6BCD),
    (0x2EF3, 0x9F9F),
    (0x2F00, 0x4E00),
    (0x2F01, 0x4E28),
    (0x2F02, 0x4E36),
    (0x2F03, 0x4E3F),
    (0x2F04, 0x4E59),
    (0x2F05, 0x4E85),
    (0x2F06, 0x4E8C),
    (0x2F07, 0x4EA0),
    (0x2F08, 0x4EBA),
    (0x2F09, 0x513F),
    (0x2F0A, 0x5165),
    (0x2F0B, 0x516B),
    (0x2F0C, 0x5182),
    (0x2F0D, 0x5196),
    (0x2F0E, 0x51AB),
    (0x2F0F, 0x51E0),
    (0x2F10, 0x51F5),
    (0x2F11, 0x5200),
    (0x2F12, 0x529B),
    (0x2F13, 0x52F9),
    (0x2F14, 0x5315),
    (0x2F15, 0x531A),
    (0x2F16, 0x5338),
    (0x2F17, 0x5341),
    (0x2F18, 0x535C),
    (0x2F19, 0x5369),
    (0x2F1A, 0x5382),
    (0x2F1B, 0x53B6),
    (0x2F1C, 0x53C8),
    (0x2F1D, 0x53E3),
    (0x2F1E, 0x56D7),
    (0x2F1F, 0x571F),
    (0x2F20, 0x58EB),
    (0x2F21, 0x5902),
    (0x2F22, 0x590A),
    (0x2F23, 0x5915),
    (0x2F24, 0x5927),
    (0x2F25, 0x5973),
    (0x2F26, 0x5B50),
    (0x2F27, 0x5B80),
    (0x2F28, 0x5BF8),
    (0x2F29, 0x5C0F),
    (0x2F2A, 0x5C22),
    (0x2F2B, 0x5C38),
    (0x2F2C, 0x5C6E),
    (0x2F2D, 0x5C71),
    (0x2F2E, 0x5DDB),
    (0x2F2F, 0x5DE5),
    (0x2F30, 0x5DF1),
    (0x2F31, 0x5DFE),
    (0x2F32, 0x5E72),
    (0x2F33, 0x5E7A),
    (0x2F34, 0x5E7F),
    (0x2F35, 0x5EF4),
    (0x2F36, 0x5EFE),
    (0x2F37, 0x5F0B),
    (0x2F38, 0x5F13),
    (0x2F39, 0x5F50),
    (0x2F3A, 0x5F61),
    (0x2F3B, 0x5F73),
    (0x2F3C, 0x5FC3),
    (0x2F3D, 0x6208),
    (0x2F3E, 0x6236),
    (0x2F3F, 0x624B),
    (0x2F40, 0x652F),
    (0x2F41, 0x6534),
    (0x2F42, 0x6587),
    (0x2F43, 0x6597),
    (0x2F44, 0x65A4),
    (0x2F45, 0x65B9),
    (0x2F46, 0x65E0),
    (0x2F47, 0x65E5),
    (0x2F48, 0x66F0),
    (0x2F49, 0x6708),
    (0x2F4A, 0x6728),
    (0x2F4B, 0x6B20),
    (0x2F4C, 0x6B62),
    (0x2F4D, 0x6B79),
    (0x2F4E, 0x6BB3),
    (0x2F4F, 0x6BCB),
    (0x2F50, 0x6BD4),
    (0x2F51, 0x6BDB),
    (0x2F52, 0x6C0F),
    (0x2F53, 0x6C14),
    (0x2F54, 0x6C34),
    (0x2F55, 0x706B),
    (0x2F56, 0x722A),
    (0x2F57, 0x7236),
    (0x2F58, 0x723B),
    (0x2F59, 0x723F),
    (0x2F5A, 0x7247),
    (0x2F5B, 0x7259),
    (0x2F5C, 0x725B),
    (0x2F5D, 0x72AC),
    (0x2F5E, 0x7384),
    (0x2F5F, 0x7389),
    (0x2F60, 0x74DC),
    (0x2F61, 0x74E6),
    (0x2F62, 0x7518),
    (0x2F63, 0x751F),
    (0x2F64, 0x7528),
    (0x2F65, 0x7530),
    (0x2F66, 0x758B),
    (0x2F67, 0x7592),
    (0x2F68, 0x7676),
    (0x2F69, 0x767D),
    (0x2F6A, 0x76AE),
    (0x2F6B, 0x76BF),
    (0x2F6C, 0x76EE),
    (0x2F6D, 0x77DB),
    (0x2F6E, 0x77E2),
    (0x2F6F, 0x77F3),
    (0x2F70, 0x793A),
    (0x2F71, 0x79B8),
    (0x2F72, 0x79BE),
    (0x2F73, 0x7A74),
    (0x2F74, 0x7ACB),
    (0x2F75, 0x7AF9),
    (0x2F76, 0x7C73),
    (0x2F77, 0x7CF8),
    (0x2F78, 0x7F36),
    (0x2F79, 0x7F51),
    (0x2F7A, 0x7F8A),
    (0x2F7B, 0x7FBD),
    (0x2F7C, 0x8001),
    (0x2F7D, 0x800C),
    (0x2F7E, 0x8012),
    (0x2F7F, 0x8033),
    (0x2F80, 0x807F),
    (0x2F81, 0x8089),
    (0x2F82, 0x81E3),
    (0x2F83, 0x81EA),
    (0x2F84, 0x81F3),
    (0x2F85, 0x81FC),
    (0x2F86, 0x820C),
    (0x2F87, 0x821B),
    (0x2F88, 0x821F),
    (0x2F89, 0x826E),
    (0x2F8A, 0x8272),
    (0x2F8B, 0x8278),
    (0x2F8C, 0x864D),
    (0x2F8D, 0x866B),
    (0x2F8E, 0x8840),
    (0x2F8F, 0x884C),
    (0x2F90, 0x8863),
    (0x2F91, 0x897E),
    (0x2F92, 0x898B),
    (0x2F93, 0x89D2),
    (0x2F94, 0x8A00),
    (0x2F95, 0x8C37),
    (0x2F96, 0x8C46),
    (0x2F97, 0x8C55),
    (0x2F98, 0x8C78),
    (0x2F99, 0x8C9D),
    (0x2F9A, 0x8D64),
    (0x2F9B, 0x8D70),
    (0x2F9C, 0x8DB3),
    (0x2F9D, 0x8EAB),
    (0x2F9E, 0x8ECA),
    (0x2F9F, 0x8F9B),
    (0x2FA0, 0x8FB0),
    (0x2FA1, 0x8FB5),
    (0x2FA2, 0x9091),
    (0x2FA3, 0x9149),
    (0x2FA4, 0x91C6),
    (0x2FA5, 0x91CC),
    (0x2FA6, 0x91D1),
    (0x2FA7, 0x9577),
    (0x2FA8, 0x9580),
    (0x2FA9, 0x961C),
    (0x2FAA, 0x96B6),
    (0x2FAB, 0x96B9),
    (0x2FAC, 0x96E8),
    (0x2FAD, 0x9751),
    (0x2FAE, 0x975E),
    (0x2FAF, 0x9762),
    (0x2FB0, 0x9769),
    (0x2FB1, 0x97CB),
    (0x2FB2, 0x97ED),
    (0x2FB3, 0x97F3),
    (0x2FB4, 0x9801),
    (0x2FB5, 0x98A8),
    (0x2FB6, 0x98DB),
    (0x2FB7, 0x98DF),
    (0x2FB8, 0x9996),
    (0x2FB9, 0x9999),
    (0x2FBA, 0x99AC),
    (0x2FBB, 0x9AA8),
    (0x2FBC, 0x9AD8),
    (0x2FBD, 0x9ADF),
    (0x2FBE, 0x9B25),
    (0x2FBF, 0x9B2F),
    (0x2FC0, 0x9B32),
    (0x2FC1, 0x9B3C),
    (0x2FC2, 0x9B5A),
    (0x2FC3, 0x9CE5),
    (0x2FC4, 0x9E75),
    (0x2FC5, 0x9E7F),
    (0x2FC6, 0x9EA5),
    (0x2FC7, 0x9EBB),
    (0x2FC8, 0x9EC3),
    (0x2FC9, 0x9ECD),
    (0x2FCA, 0x9ED1),
    (0x2FCB, 0x9EF9),
    (0x2FCC, 0x9EFD),
    (0x2FCD, 0x9F0E),
    (0x2FCE, 0x9F13),
    (0x2FCF, 0x9F20),
    (0x2FD0, 0x9F3B),
    (0x2FD1, 0x9F4A),
    (0x2FD2, 0x9F52),
    (0x2FD3, 0x9F8D),
    (0x2FD4, 0x9F9C),
    (0x2FD5, 0x9FA0),
    (0xFE49, 0x203E),
    (0xFE4A, 0x203E),
    (0xFE4B, 0x203E),
    (0xFE4C, 0x203E),
    (0xFE4D, 0x005F),
    (0xFE4E, 0x005F),
    (0xFE4F, 0x005F),
];

/// printpdf's ToUnicode CMaps omit the standard trailer and carry
/// comment lines strict parsers (lopdf, used by verification)
/// reject, and astral codepoints come out as bare 5-digit hex.
/// Rewrite each CMap stream in canonical form, preserving every
/// bfchar mapping and encoding astral destinations as UTF-16
/// surrogate pairs, so text extraction works everywhere.
fn fix_tounicode(doc: &mut lopdf::Document) {
    for object in doc.objects.values_mut() {
        let lopdf::Object::Stream(stream) = object else { continue };
        let Ok(content) = stream
            .decompressed_content()
            .or_else(|_| Ok::<_, lopdf::Error>(stream.content.clone()))
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&content);
        if !text.contains("begincmap") || !text.contains("beginbfchar") {
            continue;
        }
        // Collect <src> <dst> pairs from bfchar sections.
        let mut pairs: Vec<(String, String)> = Vec::new();
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() == 2
                && parts[0].starts_with('<')
                && parts[0].ends_with('>')
                && parts[1].starts_with('<')
                && parts[1].ends_with('>')
                && parts[0].len() == 6
            {
                let dst_hex = &parts[1][1..parts[1].len() - 1];
                let dst = u32::from_str_radix(dst_hex, 16)
                    .ok()
                    .map(|cp| {
                        COMPAT_REMAP
                            .iter()
                            .find(|(from, _)| *from == cp)
                            .map(|(_, to)| *to)
                            .unwrap_or(cp)
                    })
                    .and_then(char::from_u32)
                    .map(|c| {
                        let mut buf = [0u16; 2];
                        c.encode_utf16(&mut buf)
                            .iter()
                            .map(|u| format!("{u:04X}"))
                            .collect::<String>()
                    })
                    .unwrap_or_else(|| dst_hex.to_string());
                pairs.push((parts[0].to_string(), format!("<{dst}>")));
            }
        }
        if pairs.is_empty() {
            continue;
        }
        let mut cmap = String::from(
            "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
             /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
             /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
             1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
        );
        for chunk in pairs.chunks(100) {
            cmap.push_str(&format!("{} beginbfchar\n", chunk.len()));
            for (src, dst) in chunk {
                cmap.push_str(&format!("{src} {dst}\n"));
            }
            cmap.push_str("endbfchar\n");
        }
        cmap.push_str(
            "endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n",
        );
        stream.set_plain_content(cmap.into_bytes());
    }
}

/// Final pass over the saved PDF: gradient shading, ToUnicode
/// repair, and Flate compression of every unfiltered stream
/// (printpdf writes content/font/image streams raw; compressing
/// is lossless and shrinks output several-fold).
fn post_pass(output: &Path, gradients: &[Gradient]) -> Result<(), String> {
    let mut doc = lopdf::Document::load(output)
        .map_err(|e| format!("post pass could not re-open PDF: {e}"))?;
    apply_gradients(&mut doc, gradients)?;
    fix_tounicode(&mut doc);
    for object in doc.objects.values_mut() {
        if let lopdf::Object::Stream(stream) = object {
            if stream.dict.get(b"Filter").is_err() && stream.content.len() > 128 {
                let _ = stream.compress();
            }
        }
    }
    doc.save(output)
        .map_err(|e| format!("post pass save failed: {e}"))?;
    Ok(())
}


/// Guaranteed selectable-text safety net. If the rebuilt PDF's
/// text does not extract (font subset/encoding fault), append an
/// invisible (render mode 3) standard-font text layer carrying
/// the layout text at its block positions, so the output is
/// always searchable/selectable. Returns chars injected (0 when
/// extraction already works). Visible glyphs are untouched.
pub fn ensure_selectable_text(output: &Path, pages: &[PreparedPage])
    -> Result<usize, String> {
    let layout_chars: usize = pages.iter()
        .map(|p| p.layout.expected_text().chars().count()).sum();
    if layout_chars == 0 { return Ok(0); }
    // Char count alone is fooled by glyph-ID cipher text (the
    // EONJOE output extracted as many chars, none of them the
    // layout words, when its ToUnicode stream was unreadable).
    // Require actual token overlap with the layout text.
    let extracted_text: String = lopdf::Document::load(output)
        .map(|doc| (1..=pages.len() as u32)
            .map(|n| doc.extract_text(&[n]).unwrap_or_default())
            .collect::<Vec<_>>().join("\n"))
        .unwrap_or_default();
    let layout_text: String = pages.iter()
        .map(|p| p.layout.expected_text()).collect::<Vec<_>>().join("\n");
    let (recall, ..) = crate::verify::text_diff(&layout_text, &extracted_text);
    if recall >= 0.5 { return Ok(0); }

    let mut doc = lopdf::Document::load(output)
        .map_err(|e| format!("selectable-text pass could not re-open PDF: {e}"))?;
    let mut font_dict = lopdf::Dictionary::new();
    font_dict.set("Type", "Font");
    font_dict.set("Subtype", "Type1");
    font_dict.set("BaseFont", "Helvetica");
    font_dict.set("Encoding", "WinAnsiEncoding");
    let font_id = doc.add_object(lopdf::Object::Dictionary(font_dict));
    let page_ids: Vec<lopdf::ObjectId> = doc.get_pages().values().cloned().collect();
    let mut injected = 0usize;
    for (i, page) in pages.iter().enumerate() {
        let Some(&page_id) = page_ids.get(i) else { break };
        let mut content: Vec<u8> = b"BT 3 Tr\n".to_vec();
        let mut page_injected = 0usize;
        for block in &page.layout.blocks {
            if block.obscured { continue; }
            let mut texts: Vec<String> = Vec::new();
            if !block.text.trim().is_empty() { texts.push(block.text.clone()); }
            for row in &block.rows {
                let joined = row.join(" ");
                if !joined.trim().is_empty() { texts.push(joined); }
            }
            if texts.is_empty() { continue; }
            let r = rect_pt(&block.bbox, page.width_pt, page.height_pt);
            let lines: Vec<String> = texts.iter()
                .flat_map(|t| t.lines().map(|l| l.to_string()).collect::<Vec<_>>())
                .collect();
            let n = lines.len().max(1) as f32;
            let size = (r.h / n * 0.78).clamp(4.0, 72.0);
            for (li, line) in lines.iter().enumerate() {
                let y = r.y_bottom + r.h - (r.h / n) * (li as f32 + 0.8);
                content.extend_from_slice(format!(
                    "/PTInvisible {size:.1} Tf 1 0 0 1 {:.1} {y:.1} Tm (",
                    r.x).as_bytes());
                content.extend_from_slice(&escape_winansi(line));
                content.extend_from_slice(b") Tj\n");
                page_injected += line.chars().count();
            }
        }
        content.extend_from_slice(b"ET\n");
        if page_injected == 0 { continue; }
        injected += page_injected;
        let stream_id = doc.add_object(lopdf::Object::Stream(
            lopdf::Stream::new(lopdf::Dictionary::new(), content)));
        // Clone existing Resources/Contents first (may be references).
        let (mut res, old_contents) = {
            let page_obj = doc.get_object(page_id).map_err(|e| e.to_string())?;
            let dict = page_obj.as_dict().map_err(|e| e.to_string())?;
            let res = match dict.get(b"Resources") {
                Ok(lopdf::Object::Dictionary(d)) => d.clone(),
                Ok(lopdf::Object::Reference(id)) => doc.get_object(*id)
                    .ok().and_then(|o| o.as_dict().ok().cloned())
                    .unwrap_or_default(),
                _ => lopdf::Dictionary::new(),
            };
            (res, dict.get(b"Contents").cloned().unwrap_or(lopdf::Object::Null))
        };
        let mut fonts = match res.get(b"Font") {
            Ok(lopdf::Object::Dictionary(d)) => d.clone(),
            Ok(lopdf::Object::Reference(id)) => doc.get_object(*id)
                .ok().and_then(|o| o.as_dict().ok().cloned())
                .unwrap_or_default(),
            _ => lopdf::Dictionary::new(),
        };
        fonts.set("PTInvisible", lopdf::Object::Reference(font_id));
        res.set("Font", lopdf::Object::Dictionary(fonts));
        let mut arr = match old_contents {
            lopdf::Object::Array(items) => items,
            lopdf::Object::Null => Vec::new(),
            other => vec![other],
        };
        arr.push(lopdf::Object::Reference(stream_id));
        let page_obj = doc.get_object_mut(page_id).map_err(|e| e.to_string())?;
        let dict = page_obj.as_dict_mut().map_err(|e| e.to_string())?;
        dict.set("Resources", lopdf::Object::Dictionary(res));
        dict.set("Contents", lopdf::Object::Array(arr));
    }
    if injected > 0 {
        doc.save(output).map_err(|e| format!("selectable-text save failed: {e}"))?;
    }
    Ok(injected)
}

/// Escape a line for a WinAnsi literal string as raw bytes.
/// Characters outside WinAnsi become '?' in this safety-net
/// layer only (the visible native text keeps full Unicode).
/// Pushing a Latin-1 char into a Rust String would UTF-8-encode
/// it (degree sign -> two bytes), which WinAnsi readers then
/// extract as mojibake, so this works in bytes throughout.
fn escape_winansi(line: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for c in sanitize(line).chars() {
        match c {
            '(' | ')' | '\\' => { out.push(b'\\'); out.push(c as u8); }
            c if (c as u32) < 0x20 => out.push(b' '),
            '\u{2022}' => out.push(0x95), // bullet
            '\u{2013}' => out.push(0x96), // en dash
            '\u{2014}' => out.push(0x97), // em dash
            '\u{2018}' => out.push(0x91),
            '\u{2019}' => out.push(0x92),
            '\u{201C}' => out.push(0x93),
            '\u{201D}' => out.push(0x94),
            '\u{2026}' => out.push(0x85), // ellipsis
            c if (c as u32) <= 0xFF => out.push(c as u8),
            _ => out.push(b'?'),
        }
    }
    out
}

/// Rebuild the whole document. One output page per source page, at
/// the source page size — no reflow, no continuation pages.
pub fn rebuild_pdf(pages: &[PreparedPage], output: &Path, title: &str) -> Result<usize, String> {
    use printpdf::PdfDocument;
    if pages.is_empty() {
        return Err("no pages to rebuild".to_string());
    }
    let first = &pages[0];
    let (doc, mut page_idx, mut layer_idx) = PdfDocument::new(
        title,
        pt_to_mm(first.width_pt),
        pt_to_mm(first.height_pt),
        "Layer 1",
    );
    // Typeface families + script fonts for exactly the text in
    // this document (see fonts.rs); a missing font file errors
    // here, before any output is written.
    let fonts = FontSet::prepare(&doc, pages)?;
    let mut gradients: Vec<Gradient> = Vec::new();

    for (i, page) in pages.iter().enumerate() {
        if i > 0 {
            let (p, l) = doc.add_page(pt_to_mm(page.width_pt), pt_to_mm(page.height_pt), "Layer 1");
            page_idx = p;
            layer_idx = l;
        }
        let layer = doc.get_page(page_idx).get_layer(layer_idx);
        let (pw, ph) = (page.width_pt, page.height_pt);

        // Section bars of similar height share one title size
        // (the smallest shrink-to-fit among them), so paired
        // ribbon banners match instead of each fitting alone.
        let bar_fits: Vec<(usize, f32, f32)> = page.layout.blocks.iter()
            .enumerate()
            .filter(|(_, b)| b.kind == BlockKind::SectionBar
                && !b.text.trim().is_empty())
            .map(|(bi, b)| {
                let r = rect_pt(&b.bbox, pw, ph);
                let avail = if b.shape.as_deref() == Some("ribbon") {
                    r.w * 0.82
                } else {
                    r.w
                };
                let max_em = b.text.lines().map(|line| {
                    fonts.width_em(&shape_line(&sanitize(line)),
                                   b.typeface, b.bold, b.italic)
                }).fold(0.0f32, f32::max);
                let base = b.font_size_pt
                    .unwrap_or_else(|| (r.h * 0.62).clamp(5.0, 72.0));
                let fit = if max_em > 0.0 {
                    base.min(avail * 0.96 / (max_em * 0.88))
                } else {
                    base
                };
                (bi, r.h, fit)
            }).collect();
        let bar_font = |bi: usize| -> Option<f32> {
            let (_, h, _) = bar_fits.iter().find(|(i, _, _)| *i == bi)?;
            bar_fits.iter()
                .filter(|(_, bh, _)| (bh / h - 1.0).abs() < 0.25)
                .map(|(_, _, fit)| *fit)
                .fold(None, |acc: Option<f32>, fit| {
                    Some(acc.map_or(fit, |a: f32| a.min(fit)))
                })
        };
        let mut order: Vec<usize> = (0..page.layout.blocks.len()).collect();
        order.sort_by_key(|&bi| draw_priority(page.layout.blocks[bi].kind));
        for bi in order {
            let block = &page.layout.blocks[bi];
            let r = rect_pt(&block.bbox, pw, ph);
            match block.kind {
                BlockKind::SectionBar => {
                    if let Some(g) = Gradient::from_block(
                        i,
                        block,
                        &r,
                        block
                            .corner_radius_pt
                            .map(ClipShape::Rounded)
                            .unwrap_or(ClipShape::Rect),
                    ) {
                        gradients.push(g);
                    } else if block.shape.as_deref() == Some("ribbon") {
                        let f = block.fill.unwrap_or(BLACK);
                        layer.set_fill_color(rgb(f));
                        let (x,y,w,h)=(r.x,r.y_bottom,r.w,r.h);
                        let tail=w*0.09; let notch=h*0.28;
                        let pts=[(x,y+h*0.18),(x+tail,y+h*0.18),(x+tail,y+h),(x+w-tail,y+h),(x+w-tail,y+h*0.18),(x+w,y+h*0.18),(x+w-notch,y+h*0.5),(x+w,y+h*0.82),(x+w-tail,y+h*0.82),(x+w-tail,y),(x+tail,y),(x+tail,y+h*0.82),(x,y+h*0.82),(x+notch,y+h*0.5)];
                        let mut poly=Polygon::from_iter(pts.iter().map(|&(px,py)|(Point::new(pt_to_mm(px),pt_to_mm(py)),false)));
                        poly.mode=PaintMode::Fill; layer.add_polygon(poly);
                    } else {
                        fill_rect(&layer, &r, block.fill.unwrap_or(BLACK));
                    }
                    let lum = block.fill.map(|f| f.0 * 0.299 + f.1 * 0.587 + f.2 * 0.114);
                    let default_color = if lum.unwrap_or(0.0) < 0.55 { WHITE } else { BLACK };
                    let mut text_block = block.clone();
                    if let Some(shared) = bar_font(bi) {
                        text_block.font_size_pt = Some(shared);
                    } else if text_block.font_size_pt.is_none() {
                        text_block.font_size_pt = Some((r.h * 0.62).clamp(5.0, 72.0));
                    }
                    // Inset the title a little from the bar edge.
                    text_block.bbox.x0 += (4.0 / pw).min(block.bbox.width() * 0.1);
                    if !text_block.align_explicit {
                        text_block.align = Align::Center;
                        text_block.align_explicit = true;
                    }
                    draw_text_block(&layer, &fonts, &text_block, pw, ph, default_color, None);
                }
                BlockKind::Box => {
                    let gradient = Gradient::from_block(
                        i,
                        block,
                        &r,
                        ClipShape::Rounded(
                            block
                                .corner_radius_pt
                                .unwrap_or_else(|| (r.w.min(r.h) * 0.06).clamp(0.0, 7.0)),
                        ),
                    );
                    let has_gradient = gradient.is_some();
                    if let Some(g) = gradient {
                        gradients.push(g);
                    }
                    rounded_box(
                        &layer,
                        &r,
                        if has_gradient { None } else { block.fill },
                        block.stroke.unwrap_or(BLACK),
                        block.line_width_pt.unwrap_or(0.9),
                        block.corner_radius_pt,
                    );
                    // Box text inset from the border (amount-due
                    // text sat flush against the left edge).
                    let mut inner = block.clone();
                    let inset_x = (7.0 / pw).min(block.bbox.width() * 0.08);
                    let inset_y = (5.0 / ph).min(block.bbox.height() * 0.12);
                    inner.bbox.x0 += inset_x;
                    inner.bbox.x1 -= inset_x * 0.6;
                    inner.bbox.y0 += inset_y;
                    inner.bbox.y1 -= inset_y * 0.6;
                    draw_text_block(&layer, &fonts, &inner, pw, ph, BLACK, None);
                }
                BlockKind::Table => draw_table(&layer, &fonts, block, pw, ph, i, &mut gradients),
                BlockKind::Rule => {
                    draw_rule(&layer, block, pw, ph);
                    draw_text_block(&layer, &fonts, block, pw, ph, BLACK, None);
                }
                BlockKind::Diagram | BlockKind::Image | BlockKind::Qr => {
                    if let Some(crop) = &page.crops[bi] {
                        let (data, color_space, bits, filter, _mode) = encode_crop(crop);
                        let image = Image::from(ImageXObject {
                            width: Px(crop.width as usize),
                            height: Px(crop.height as usize),
                            color_space,
                            bits_per_component: bits,
                            interpolate: block.kind != BlockKind::Qr,
                            image_data: data,
                            image_filter: filter,
                            smask: None,
                            clipping_bbox: None,
                        });
                        // dpi 300 + scale to the exact bbox: the crop
                        // lands at its original physical size/place.
                        let scale_x = r.w / (crop.width as f32 * 72.0 / 300.0);
                        let scale_y = r.h / (crop.height as f32 * 72.0 / 300.0);
                        image.add_to_layer(
                            layer.clone(),
                            ImageTransform {
                                translate_x: Some(pt_to_mm(r.x)),
                                translate_y: Some(pt_to_mm(r.y_bottom)),
                                rotate: None,
                                scale_x: Some(scale_x),
                                scale_y: Some(scale_y),
                                dpi: Some(300.0),
                            },
                        );
                    }
                    // Caption text attached to a crop belongs
                    // under it, visible, not painted over artwork.
                    if !block.text.trim().is_empty() {
                        let mut cap = block.clone();
                        cap.kind = BlockKind::Text;
                        cap.align = Align::Center; cap.align_explicit = true;
                        cap.font_size_pt = Some(block.font_size_pt.unwrap_or(11.0).min(14.0));
                        let cap_h = 0.045f32.min((1.0-block.bbox.y1).max(0.02));
                        cap.bbox.y0 = block.bbox.y1; cap.bbox.y1 = (block.bbox.y1+cap_h).min(1.0);
                        draw_text_block(&layer, &fonts, &cap, pw, ph, BLACK, Some(Align::Center));
                    }
                }
                BlockKind::Badge => draw_badge(&layer, &fonts, block, pw, ph, i, &mut gradients),
                BlockKind::Text => draw_text_block(&layer, &fonts, block, pw, ph, BLACK, None),
            }
        }
    }

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create output folder: {e}"))?;
        }
    }
    let file = File::create(output)
        .map_err(|e| format!("could not create '{}': {e}", output.display()))?;
    doc.save(&mut BufWriter::new(file))
        .map_err(|e| format!("could not save PDF: {e}"))?;
    post_pass(output, &gradients)?;
    Ok(pages.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::{CropImage, PageTimings};
    use crate::layout::parse_layout;
    use crate::render::InkMask;

    fn prepared(layout_json: &str) -> PreparedPage {
        let layout = parse_layout(layout_json).unwrap();
        let crops = layout
            .blocks
            .iter()
            .map(|b| {
                if b.kind.is_crop() {
                    Some(CropImage {
                        width: 4,
                        height: 4,
                        rgb: vec![0u8; 4 * 4 * 3],
                        mode: "bilevel",
                        edge_ink_fraction: 0.0,
                    })
                } else {
                    None
                }
            })
            .collect();
        PreparedPage {
            index: 0,
            width_pt: 612.0,
            height_pt: 792.0,
            layout,
            crops,
            source_mask: InkMask {
                width: 1,
                height: 1,
                bits: vec![0],
                ink_fraction: 0.0,
                edge_ink_fraction: 0.0,
            },
            timings: PageTimings::default(),
            geometry_notes: Vec::new(),
            repair_notes: Vec::new(),
        }
    }

    #[test]
    fn text_on_crop_block_still_extracts() {
        // EONJOE regression: all text attached to diagram blocks
        // rebuilt to a PDF with zero selectable text.
        let page = prepared(
            r##"{"blocks":[
              {"kind":"diagram","bbox":[80,80,920,500],
               "text":"EONJOE one pager instructions here"},
              {"kind":"rule","bbox":[80,540,920,560],"text":"Footer line"}
            ]}"##,
        );
        let dir = std::env::temp_dir().join("papertrail-crop-text-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out.pdf");
        rebuild_pdf(std::slice::from_ref(&page), &out, "t").unwrap();
        ensure_selectable_text(&out, std::slice::from_ref(&page)).unwrap();
        let doc = lopdf::Document::load(&out).unwrap();
        let text = doc.extract_text(&[1]).unwrap();
        assert!(text.contains("EONJOE"), "{text:?}");
        assert!(text.contains("Footer"), "{text:?}");
    }

    #[test]
    fn rebuilds_facsimile_page_with_selectable_text() {
        let page = prepared(
            r##"{"blocks":[
              {"kind":"section_bar","bbox":[0,0,1000,50],"text":"PARTS","fill":"#1f6fb2","color":"#ffffff"},
              {"kind":"text","bbox":[80,80,920,160],"text":"Attach the side panel\nwith four bolts.","font_size_pt":11},
              {"kind":"diagram","bbox":[80,200,500,500]},
              {"kind":"qr","bbox":[700,200,920,420]},
              {"kind":"badge","bbox":[80,540,120,580],"text":"A","fill":"#000000","color":"#ffffff"},
              {"kind":"rule","bbox":[80,620,920,623]},
              {"kind":"box","bbox":[80,650,920,760]},
              {"kind":"table","bbox":[80,780,920,950],"rows":[["Part","Qty"],["Bolt","4"]],
               "col_x":[80,700,920],"row_y":[780,865,950]}
            ]}"##,
        );
        let dir = std::env::temp_dir().join("papertrail-rebuild-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("facsimile.pdf");
        assert_eq!(rebuild_pdf(&[page], &out, "test").unwrap(), 1);
        let doc = lopdf::Document::load(&out).unwrap();
        assert_eq!(doc.get_pages().len(), 1);
        let text = doc.extract_text(&[1]).unwrap();
        for expect in ["PARTS", "Attach the side panel", "Bolt", "A"] {
            assert!(text.contains(expect), "missing '{expect}' in: {text}");
        }
    }


    #[test]
    fn justified_paragraph_extracts_with_spaces() {
        // EONJOE bundle ea7b1e9f: source body justified flush
        // to both edges, output ragged. Word-gap justification
        // must keep every word selectable with spaces.
        let page = prepared(
            r##"{"blocks":[
              {"kind":"text","bbox":[80,80,920,300],
               "text":"We guarantee one hundred percent satisfaction and will provide you with a satisfactory solution for every single item purchased",
               "font_size_pt":12,"align":"justify"}
            ]}"##,
        );
        assert_eq!(page.layout.blocks[0].align, Align::Justify);
        let dir = std::env::temp_dir().join("papertrail-justify-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out.pdf");
        rebuild_pdf(std::slice::from_ref(&page), &out, "t").unwrap();
        let text = lopdf::Document::load(&out).unwrap()
            .extract_text(&[1]).unwrap();
        for w in ["guarantee", "satisfaction", "satisfactory", "purchased"] {
            assert!(text.contains(w), "missing {w}: {text:?}");
        }
    }

    #[test]
    fn line_fitting_never_extreme_squeeze() {
        // Bundle 7249c106: every line was Tz-stretched or
        // squeezed to fill its box (70..=115), so pages
        // rendered tall-condensed with overlapping lines.
        // Glyphs now keep their proportions: Tz 86..=100,
        // overflow shrinks the font, short lines are never
        // stretched to fill the box.
        let (font, scale, drawn) = fit_line(400.0, 100.0, 12.0);
        assert!(font < 12.0, "font {font}");
        assert!((86.0..=100.0).contains(&scale), "Tz {scale}");
        assert!(drawn <= 100.5, "drawn {drawn}");
        // Slightly wide line: font shrinks a little instead
        // of a hard squeeze.
        let (font, scale, drawn) = fit_line(120.0, 100.0, 12.0);
        assert!(font < 12.0 && font > 10.0, "font {font}");
        assert!((86.0..=100.0).contains(&scale));
        assert!(drawn <= 100.5);
        // Title near body width: drawn inside the box.
        let (_, scale, drawn) = fit_line(230.0, 234.0, 17.0);
        assert!(drawn <= 234.5, "drawn {drawn} scale {scale}");
        assert_eq!(scale, 100.0);
        // Narrow line in a wide box: natural width, no stretch.
        let (font, scale, drawn) = fit_line(50.0, 100.0, 12.0);
        assert_eq!(font, 12.0);
        assert_eq!(scale, 100.0);
        assert_eq!(drawn, 50.0);
    }

    #[test]
    fn table_font_comes_from_cell_height_not_model_guess() {
        // Utility table: ~47pt rows, model said 11pt, cells
        // drew tiny in huge cells. Slot size wins.
        let f = table_font_size(47.0 * 0.66, Some(11.0), 60.0);
        assert!(f > 26.0, "font {f}");
        // Model size agreeing with the slot is kept.
        assert_eq!(table_font_size(20.0, Some(18.0), 60.0), 18.0);
        // Longest cell bounds growth, but never below 62%
        // of slot (that cell wraps instead).
        let f = table_font_size(30.0, None, 10.0);
        assert!((f - 18.6).abs() < 0.01, "font {f}");
        let f = table_font_size(30.0, None, 24.0);
        assert_eq!(f, 24.0);
    }

    #[test]
    fn ribbon_title_shrinks_to_one_line_inside_bar() {
        // Bundle flaw: "EONJOE Product Warranty Card" wrapped
        // and clipped over the ribbon tails at bar-height font.
        let page = prepared(
            r##"{"blocks":[
              {"kind":"section_bar","bbox":[50,50,450,110],
               "text":"EONJOE Product Warranty Card","fill":"#7ac74f",
               "color":"#ffffff","shape":"ribbon","font_size_pt":28},
              {"kind":"section_bar","bbox":[50,130,450,190],
               "text":"Instructions for Use","fill":"#7ac74f",
               "color":"#ffffff","shape":"ribbon","font_size_pt":28},
              {"kind":"table","bbox":[80,250,400,450],"font_size_pt":12,
               "rows":[["Glass products are fragile, please handle with care and contact us immediately for a replacement or refund."]]}
            ]}"##,
        );
        let dir = std::env::temp_dir().join("papertrail-ribbon-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out.pdf");
        rebuild_pdf(std::slice::from_ref(&page), &out, "t").unwrap();
        let doc = lopdf::Document::load(&out).unwrap();
        let text = doc.extract_text(&[1]).unwrap();
        assert!(text.contains("EONJOE Product Warranty Card"), "{text:?}");
        assert!(text.contains("Instructions for Use"), "{text:?}");
        assert!(text.contains("replacement or"), "{text:?}");
        assert!(text.contains("refund."), "{text:?}");
    }

    #[test]
    fn winansi_escape_is_single_bytes() {
        // Degree sign must be one WinAnsi byte 0xB0, not UTF-8.
        assert_eq!(escape_winansi("5\u{b0}C \u{2022} ok"),
                   vec![b'5', 0xB0, b'C', b' ', 0x95, b' ', b'o', b'k']);
    }

    #[test]
    fn tounicode_stream_not_plain_under_flate_filter() {
        // EONJOE regression: ToUnicode CMap written plain while
        // its stream dict claimed FlateDecode -> extractors got
        // glyph-ID cipher, recall 0%.
        let page = prepared(
            r#"{"blocks":[{"kind":"text","bbox":[80,80,920,200],
               "text":"Instructions for Use, handle with care 5\u00b0C",
               "font_size_pt":11}]}"#);
        let dir = std::env::temp_dir().join("papertrail-tounicode-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out.pdf");
        rebuild_pdf(std::slice::from_ref(&page), &out, "t").unwrap();
        let raw = std::fs::read(&out).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("begincmap"),
            "plain CMap visible in file: stream filter mismatch");
        let doc = lopdf::Document::load(&out).unwrap();
        let extracted = doc.extract_text(&[1]).unwrap();
        assert!(extracted.contains("Instructions"), "{extracted:?}");
    }

    #[test]
    fn sanitize_keeps_unicode() {
        // WinAnsi ceiling is gone: symbols, Greek, CJK chars all
        // survive sanitizing (glyph coverage decides rendering).
        assert_eq!(sanitize("a\u{2019}b\u{2022}c\u{4E2D}\u{2709}\u{3B1}"), "a\u{2019}b\u{2022}c\u{4E2D}\u{2709}\u{3B1}");
        // Astral characters survive too (emoji/CJK ext planes).
        assert_eq!(sanitize("a\u{1F600}b"), "a\u{1F600}b");
    }

    #[test]
    fn detects_links_in_text() {
        let links = detect_links("See https://example.com/a. Mail bob@example.org or www.example.net/x");
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].2, "https://example.com/a");
        assert_eq!(links[1].2, "mailto:bob@example.org");
        assert_eq!(links[2].2, "https://www.example.net/x");
        assert!(detect_links("no links here, just 1.5 mm").is_empty());
        // Closing brackets must not stall the token scanner.
        assert!(detect_links("mono_code(); (see fig. 3) [x]").is_empty());
        assert_eq!(detect_links("(www.example.com)").len(), 1);
    }

    #[test]
    fn unicode_text_and_link_annotation_land_in_pdf() {
        let page = prepared(
            r##"{"blocks":[
              {"kind":"text","bbox":[80,80,920,140],"text":"Mail \u2709 bob@example.org \u03b1\u03b2 \u2713","font_size_pt":12},
              {"kind":"text","bbox":[80,160,920,220],"text":"Manual site","link":"www.example.com/manual","underline":true},
              {"kind":"section_bar","bbox":[0,240,1000,300],"text":"GRAD","fill":"#102030","fill2":"#4080c0","color":"#ffffff"}
            ]}"##,
        );
        let dir = std::env::temp_dir().join("papertrail-unicode-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("unicode.pdf");
        rebuild_pdf(&[page], &out, "test").unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("mailto:bob@example.org"), "email annot");
        assert!(text.contains("https://www.example.com/manual"), "explicit annot");
        assert!(text.contains("ShadingType"), "gradient shading");
        assert!(text.contains("PTGrad"), "gradient paint op");
        let doc = lopdf::Document::load(&out).unwrap();
        let extracted = doc.extract_text(&[1]).unwrap();
        assert!(extracted.contains("bob@example.org"), "text layer: {extracted}");
    }

    #[test]
    fn crop_encoding_compresses() {
        use crate::cleanup::CropImage;
        // Bilevel diagram: packed 1-bit, 24x smaller than raw RGB.
        let mut rgb = vec![255u8; 100 * 100 * 3];
        for i in (0..100 * 100).step_by(7) {
            rgb[i * 3] = 0; rgb[i * 3 + 1] = 0; rgb[i * 3 + 2] = 0;
        }
        let crop = CropImage { width: 100, height: 100, rgb, mode: "bilevel", edge_ink_fraction: 0.0 };
        let (data, _, bits, _, mode) = encode_crop(&crop);
        assert_eq!(mode, "bit1");
        assert!(matches!(bits, printpdf::ColorBits::Bit1));
        assert!(data.len() < 100 * 100 * 3 / 10);
        // Small colour crop: lossless raw (Flate in post pass).
        let mut rgb = Vec::new();
        for y in 0..100u32 {
            for x in 0..100u32 {
                rgb.extend_from_slice(&[(x * 2) as u8, (y * 2) as u8, 128]);
            }
        }
        let crop = CropImage { width: 100, height: 100, rgb: rgb.clone(), mode: "colour-white-bg", edge_ink_fraction: 0.0 };
        let (data, _, _, filter, mode) = encode_crop(&crop);
        assert_eq!(mode, "flate-rgb");
        assert!(filter.is_none());
        assert_eq!(data, rgb, "lossless samples");
        // Large photo crop: JPEG.
        let mut rgb = Vec::new();
        for y in 0..600u32 {
            for x in 0..600u32 {
                rgb.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128]);
            }
        }
        let crop = CropImage { width: 600, height: 600, rgb, mode: "colour-white-bg", edge_ink_fraction: 0.0 };
        let (data, _, _, filter, mode) = encode_crop(&crop);
        assert_eq!(mode, "jpeg-rgb");
        assert!(matches!(filter, Some(ImageFilter::DCT)));
        assert_eq!(&data[0..2], &[0xFF, 0xD8], "JPEG magic");
        assert!(data.len() < 600 * 600 * 3 / 3, "jpeg {} bytes", data.len());
    }

    #[test]
    fn multilingual_typefaces_and_gradients_land_in_pdf() {
        // Needs the downloaded font pack (scripts/fetch-fonts.sh;
        // CI fetches before testing). Skip cleanly without it.
        if !std::path::Path::new("../assets/fonts/NotoSansCJKsc-Regular.otf").exists() {
            eprintln!("font pack not fetched; skipping multilingual rebuild test");
            return;
        }
        let page = prepared(
            r##"{"blocks":[
              {"kind":"text","bbox":[80,40,920,90],"text":"中文日本語한국어","font_size_pt":16},
              {"kind":"text","bbox":[80,100,920,150],"text":"हिन्दी বাংলা தமிழ்","font_size_pt":16},
              {"kind":"text","bbox":[80,160,920,210],"text":"ภาษาไทย","font_size_pt":16},
              {"kind":"text","bbox":[80,220,920,270],"text":"السلام كتاب","font_size_pt":16},
              {"kind":"text","bbox":[80,280,920,330],"text":"שלום","font_size_pt":16},
              {"kind":"text","bbox":[80,340,920,390],"text":"Serif heading","typeface":"serif","bold":true,"font_size_pt":16},
              {"kind":"text","bbox":[80,400,920,450],"text":"mono_code();","typeface":"mono","font_size_pt":14},
              {"kind":"text","bbox":[80,460,920,510],"text":"CONDENSED HEAD","typeface":"condensed","font_size_pt":16},
              {"kind":"text","bbox":[80,520,920,570],"text":"emoji 😀 done","font_size_pt":16},
              {"kind":"text","bbox":[80,580,920,630],"text":"spine","rotation_deg":90,"font_size_pt":12},
              {"kind":"section_bar","bbox":[0,650,1000,710],"text":"MULTI","color":"#ffffff",
               "fill":"#102030",
               "gradient_stops":[{"offset":0,"color":"#102030"},{"offset":0.5,"color":"#4080c0"},{"offset":1,"color":"#ffffff"}]},
              {"kind":"box","bbox":[80,730,920,900],"fill":"#203040",
               "gradient_type":"radial","gradient_center":[500,500],
               "gradient_stops":[[0,"#ffffff"],[1,"#203040"]],"corner_radius_pt":12},
              {"kind":"badge","bbox":[80,920,220,970],"text":"B","fill":"#102030","color":"#ffffff",
               "shape":"ellipse",
               "gradient_stops":[[0,"#4080c0"],[1,"#102030"]]}
            ]}"##,
        );
        let dir = std::env::temp_dir().join("papertrail-multilingual-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("multi.pdf");
        rebuild_pdf(&[page], &out, "test").unwrap();
        let doc = lopdf::Document::load(&out).unwrap();
        let extracted = doc.extract_text(&[1]).unwrap();
        for expect in ["中文", "日本語", "한국어", "ภาษาไทย", "Serif heading", "mono_code", "CONDENSED", "😀", "spine"] {
            assert!(extracted.contains(expect), "missing '{expect}' in: {extracted}");
        }
        // Indic glyphs land (matra order in extraction follows
        // visual order, so check characters, not the string).
        for expect in ['\u{0939}', '\u{093F}', '\u{09AC}', '\u{0BA4}'] {
            assert!(extracted.contains(expect), "missing U+{:04X} in: {extracted}", expect as u32);
        }
        // Arabic extracts as presentation forms; unshaped it is
        // the logical letters in visual order.
        let unshaped = crate::fonts::unshape(&extracted);
        assert!(unshaped.contains('\u{0645}'), "arabic meem: {unshaped}");
        assert!(unshaped.contains('\u{0643}'), "arabic kaf: {unshaped}");
        assert!(extracted.contains('\u{05E9}'), "hebrew: {extracted}");
        // Gradient machinery: stitching function + radial shading.
        let mut all = String::new();
        for object in doc.objects.values() {
            all.push_str(&format!("{object:?}"));
        }
        assert!(all.contains("FunctionType"), "gradient function");
        assert!(all.contains("Bounds"), "multi-stop stitching bounds");
        // Streams are Flate-compressed in the post pass.
        let bytes = std::fs::read(&out).unwrap();
        assert!(
            String::from_utf8_lossy(&bytes).contains("FlateDecode"),
            "compressed streams"
        );
        // Subsetting keeps the file small despite CJK faces.
        assert!(bytes.len() < 2_000_000, "output {} bytes", bytes.len());
    }

    #[test]
    fn bundle7249_visual_check() {
        // Oversized model fonts + genuine table + bar:
        // glyphs must shrink, not squeeze/overlap.
        let mut page = prepared(r##"{"blocks":[
          {"kind":"section_bar","bbox":[30,30,970,110],"text":"CITY POWER AND WATER","fill":"#1e3c6e","color":"#ffffff","font_size_pt":30,"align":"center"},
          {"kind":"text","bbox":[40,140,420,230],"font_size_pt":20,"text":"Account holder: J. Example\nService address: 12 Sample Street\nAccount number: 0042-8817-03"},
          {"kind":"box","bbox":[600,140,950,260],"stroke":"#1e3c6e","text":"AMOUNT DUE $87.40\nDue date: January 15\nPay online or by mail","font_size_pt":16,"bold":true},
          {"kind":"table","bbox":[40,320,960,620],"grid":true,"font_size_pt":20,"rows":[["Service","Usage","Charge"],["Electric","412 kWh","$61.20"],["Water","9 units","$38.55"],["Sewer","9 units","$27.10"],["Taxes and fees","","$15.33"]]},
          {"kind":"text","bbox":[40,660,960,820],"font_size_pt":18,"text":"This synthetic document was generated locally by PaperTrail for self testing. Every printed word on this page is known in advance, so the conversion can be scored exactly instead of judged by eye."}
        ]}"##);
        page.height_pt = 612.0;
        let out = std::env::var("PT_VISUAL_OUT")
            .unwrap_or_else(|_| "/tmp/pt-visual.pdf".into());
        rebuild_pdf(std::slice::from_ref(&page),
            std::path::Path::new(&out), "visual").unwrap();
        let doc = lopdf::Document::load(&out).unwrap();
        let text = doc.extract_text(&[1]).unwrap();
        assert!(text.contains("Electric") && text.contains("412 kWh"));
    }
}

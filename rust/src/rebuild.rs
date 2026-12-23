//! Facsimile rebuild: draw each layout block at its original bbox
//! on a page of the original size.
//!
//! - text/badge/section_bar/table-cell text: native selectable
//!   text in embedded, subsetted Liberation Sans (regular/bold/
//!   italic/bold-italic, SIL OFL, in assets/fonts) with DejaVu Sans
//!   fallback runs for symbols/scripts Liberation lacks (✉ ✓ ★,
//!   Arabic, Armenian, Georgian...), at the original position,
//!   sized to the bbox, with horizontal scaling (Tz) so a line
//!   fills its original width instead of reflowing. No WinAnsi
//!   ceiling: any BMP character with a glyph in either font lands
//!   in the text layer.
//! - section bars, boxes, rules, table grids, badges: vector
//!   shapes; gradient bars/boxes get a real PDF axial shading
//!   (ShadingType 2) under the text, panel corner radius and badge
//!   shape come from the layout when reported.
//! - links: explicit vision link targets plus URL/e-mail text
//!   detected in any block become clickable URI annotations.
//! - diagram/image/qr: the prepared crop embedded at the original
//!   bbox (300 dpi pixels in, same physical size out), compressed:
//!   bilevel/QR as packed 1-bit greyscale (lossless, crisp),
//!   greyscale/colour as JPEG (DCTDecode).

use crate::cleanup::PreparedPage;
use crate::layout::{Align, BBox, Block, BlockKind};
use printpdf::{
    path::PaintMode, Actions, BorderArray, Color, ColorArray, HighlightingMode, Image,
    ImageFilter, ImageTransform, ImageXObject, IndirectFontRef, Line, LinkAnnotation, Mm,
    PdfLayerReference, Point, Polygon, Px, Rect, Rgb,
};
use std::io::Cursor;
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

/// Embedded Unicode fonts: keep every BMP character (glyph
/// coverage is Liberation + DejaVu fallback; a character in
/// neither is dropped by the font layer and reported by
/// verification as missing text). Only controls are stripped and
/// tabs/nbsp normalized. Astral characters are dropped: printpdf's
/// ToUnicode maps are BMP-only, so they could not round-trip.
pub fn sanitize(line: &str) -> String {
    let mut s = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\t' => s.push_str("    "),
            '\u{00A0}' => s.push(' '),
            c if (c as u32) < 0x20 => {}
            c if (c as u32) > 0xFFFF => {}
            c => s.push(c),
        }
    }
    s.trim_end().to_string()
}

/// Characters Liberation Sans lacks but DejaVu Sans has: dingbats/
/// symbols, arrows beyond the basics, Arabic, Armenian, Georgian,
/// box/block/geometric shapes, supplemental punctuation.
fn needs_fallback(c: char) -> bool {
    matches!(c as u32,
        0x0530..=0x058F | 0x0600..=0x06FF | 0x10A0..=0x10FF
        | 0x1D00..=0x1D7F | 0x2070..=0x209F | 0x20A0..=0x20BF
        | 0x2100..=0x214F | 0x2190..=0x2BFF | 0x2C60..=0x2C7F
        | 0xA720..=0xA7FF | 0xFB00..=0xFB4F | 0xFE00..=0xFE6F
        | 0xFF00..=0xFFEF)
        && !matches!(c, '•' | '–' | '—' | '‘' | '’' | '“' | '”' | '…')
}

/// Split a line into (text, use_fallback_font) runs.
fn font_runs(s: &str) -> Vec<(String, bool)> {
    let mut runs: Vec<(String, bool)> = Vec::new();
    for c in s.chars() {
        let fb = needs_fallback(c);
        match runs.last_mut() {
            Some((text, f)) if *f == fb => text.push(c),
            _ => runs.push((c.to_string(), fb)),
        }
    }
    runs
}

/// Detect link targets in text: http(s) URLs, www. hosts, and
/// e-mail addresses. Returns (char_start, char_end, uri).
pub fn detect_links(text: &str) -> Vec<(usize, usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        // Token = run of non-space, non-bracket characters.
        if chars[i].is_whitespace() || matches!(chars[i], '(' | '[' | '<' | '"') {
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

/// Rough Helvetica advance width in ems, per character class. Only
/// used for alignment and horizontal scaling, not layout.
fn text_width_em(s: &str) -> f32 {
    s.chars()
        .map(|c| match c {
            ' ' => 0.278,
            'i' | 'j' | 'l' | 'I' | '.' | ',' | ':' | ';' | '\'' | '|' | '!' => 0.28,
            'f' | 't' | 'r' | '(' | ')' | '[' | ']' | '-' => 0.36,
            'm' | 'w' | 'M' | 'W' => 0.89,
            c if c.is_ascii_uppercase() => 0.67,
            c if c.is_ascii_digit() => 0.556,
            c if (c as u32) >= 0x1100 => 1.0, // CJK/wide
            _ => 0.52,
        })
        .sum()
}

struct Fonts {
    regular: IndirectFontRef,
    bold: IndirectFontRef,
    italic: IndirectFontRef,
    bold_italic: IndirectFontRef,
    fallback: IndirectFontRef,
    fallback_bold: IndirectFontRef,
}

impl Fonts {
    fn pick(&self, bold: bool, italic: bool) -> &IndirectFontRef {
        match (bold, italic) {
            (true, true) => &self.bold_italic,
            (true, false) => &self.bold,
            (false, true) => &self.italic,
            (false, false) => &self.regular,
        }
    }
    fn pick_run(&self, bold: bool, italic: bool, fallback: bool) -> &IndirectFontRef {
        if fallback {
            if bold { &self.fallback_bold } else { &self.fallback }
        } else {
            self.pick(bold, italic)
        }
    }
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

/// Draw one line of native text with its baseline at `baseline_y`
/// (points from page bottom), inside `[x, x + width]`.
#[allow(clippy::too_many_arguments)]
fn draw_line(
    layer: &PdfLayerReference,
    fonts: &Fonts,
    text: &str,
    x: f32,
    width: f32,
    baseline_y: f32,
    font_size: f32,
    bold: bool,
    italic: bool,
    align: Align,
    color: (f32, f32, f32),
    underline: bool,
) {
    let clean = sanitize(text);
    if clean.trim().is_empty() || font_size <= 0.0 {
        return;
    }
    let natural_w = text_width_em(&clean) * font_size;
    // Fit the original line width by horizontal scaling, clamped so
    // a bad bbox estimate cannot produce absurd glyphs.
    let scale = if natural_w > 0.0 && width > 0.0 {
        (width / natural_w * 100.0).clamp(50.0, 115.0)
    } else {
        100.0
    };
    let drawn_w = natural_w * scale / 100.0;
    let start_x = match align {
        Align::Left => x,
        Align::Center => x + ((width - drawn_w) / 2.0).max(0.0),
        Align::Right => x + (width - drawn_w).max(0.0),
    };
    layer.set_fill_color(rgb(color));
    layer.begin_text_section();
    layer.set_text_scaling(scale);
    layer.set_text_cursor(pt_to_mm(start_x), pt_to_mm(baseline_y));
    for (run, fallback) in font_runs(&clean) {
        let font = fonts.pick_run(bold, italic, fallback);
        layer.set_font(font, font_size);
        layer.write_text(run, font);
    }
    layer.end_text_section();
    if underline {
        layer.set_outline_color(rgb(color));
        layer.set_outline_thickness((font_size * 0.06).max(0.4));
        layer.add_line(Line::from_iter(vec![
            (Point::new(pt_to_mm(start_x), pt_to_mm(baseline_y - font_size * 0.14)), false),
            (
                Point::new(pt_to_mm(start_x + drawn_w), pt_to_mm(baseline_y - font_size * 0.14)),
                false,
            ),
        ]));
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

/// Draw a (possibly multi-line) text block inside its bbox. Line
/// slots divide the bbox height evenly, so lines stay at their
/// original vertical positions.
fn draw_text_block(
    layer: &PdfLayerReference,
    fonts: &Fonts,
    block: &Block,
    page_w: f32,
    page_h: f32,
    default_color: (f32, f32, f32),
    force_align: Option<Align>,
) {
    if block.obscured || block.text.trim().is_empty() {
        return;
    }
    let r = rect_pt(&block.bbox, page_w, page_h);
    let lines: Vec<&str> = block.text.lines().collect();
    let n = lines.len().max(1) as f32;
    let slot = r.h / n;
    let font_size = block
        .font_size_pt
        .unwrap_or_else(|| (slot * 0.78).clamp(4.0, 96.0))
        .clamp(3.0, 144.0);
    let color = block.color.unwrap_or(default_color);
    // When the bbox is much taller than the text (section bar,
    // badge), centre the text vertically instead of pinning it to
    // the slot bottom.
    let text_h = font_size * 1.2 * n;
    let top_offset = if r.h > text_h * 1.5 {
        (r.h - text_h) / 2.0
    } else {
        0.0
    };
    for (i, line) in lines.iter().enumerate() {
        // Baseline sits ~80% down its line slot.
        let baseline = if top_offset > 0.0 {
            r.y_bottom + r.h - top_offset - font_size * 1.2 * i as f32 - font_size * 0.85
        } else {
            r.y_bottom + r.h - slot * (i as f32 + 0.8)
        };
        draw_line(
            layer,
            fonts,
            line,
            r.x,
            r.w,
            baseline,
            font_size,
            block.bold,
            block.italic,
            force_align.unwrap_or(block.align),
            color,
            block.underline,
        );
    }
    add_block_links(layer, block, &r);
}

fn add_block_links(layer: &PdfLayerReference, block: &Block, r: &RectPt) {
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
        for (start, end, uri) in detect_links(line) {
            let chars: Vec<char> = line.chars().collect();
            let total = text_width_em(line).max(0.01);
            let pre: String = chars[..start.min(chars.len())].iter().collect();
            let mid: String = chars[start.min(chars.len())..end.min(chars.len())]
                .iter()
                .collect();
            let x = r.x + r.w * (text_width_em(&pre) / total);
            let w = (r.w * (text_width_em(&mid) / total)).max(4.0);
            let y_top = r.y_bottom + r.h - slot * i as f32;
            add_link(layer, x, y_top - slot, w, slot, &uri);
        }
    }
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
    fonts: &Fonts,
    block: &Block,
    page_w: f32,
    page_h: f32,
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
    if let Some(points) = poly_points {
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
    if label.font_size_pt.is_none() {
        let em = text_width_em(&label.text).max(0.5);
        label.font_size_pt = Some((r.h * 0.55).min(r.w * 0.8 / em).clamp(4.0, 72.0));
    }
    draw_text_block(layer, fonts, &label, page_w, page_h, default_color, Some(Align::Center));
}

fn draw_table(
    layer: &PdfLayerReference,
    fonts: &Fonts,
    block: &Block,
    page_w: f32,
    page_h: f32,
) {
    let r = rect_pt(&block.bbox, page_w, page_h);
    let rows = block.rows.len();
    let cols = block.rows.iter().map(|row| row.len()).max().unwrap_or(0);
    if rows == 0 || cols == 0 {
        if block.grid {
            stroke_rect(layer, &r, block.stroke.unwrap_or(BLACK), 0.75);
        }
        return;
    }
    let col_bounds: Vec<f32> = if block.col_x.len() == cols + 1 {
        block.col_x.clone()
    } else {
        (0..=cols).map(|i| i as f32 / cols as f32).collect()
    };
    let row_bounds: Vec<f32> = if block.row_y.len() == rows + 1 {
        block.row_y.clone()
    } else {
        (0..=rows).map(|i| i as f32 / rows as f32).collect()
    };

    if let Some(fill) = block.fill {
        // Header row fill, when the layout reported one.
        let header = RectPt {
            x: r.x,
            y_bottom: r.y_bottom + r.h * (1.0 - row_bounds[1]),
            w: r.w,
            h: r.h * (row_bounds[1] - row_bounds[0]),
        };
        fill_rect(layer, &header, fill);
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
            let lines: Vec<&str> = cell.lines().collect();
            let n = lines.len().max(1) as f32;
            let slot = cell_h / n;
            let font_size = block
                .font_size_pt
                // Tall cells with one line are common; without a
                // reported size, assume body-text scale, not
                // cell-height scale.
                .unwrap_or_else(|| (slot * 0.62).clamp(4.0, 16.0))
                .clamp(3.0, 96.0);
            for (li, line) in lines.iter().enumerate() {
                // Top-align in tall cells; slot-align when the
                // text actually fills the cell height.
                let baseline = if slot > font_size * 1.8 {
                    cell_top - 4.0 - font_size * 0.85 - li as f32 * font_size * 1.2
                } else {
                    cell_top - slot * (li as f32 + 0.78)
                };
                draw_line(
                    layer,
                    fonts,
                    line,
                    cell_x + pad,
                    (cell_w - 2.0 * pad).max(1.0),
                    baseline,
                    font_size,
                    block.bold || ri == 0 && block.fill.is_some(),
                    block.italic,
                    block.align,
                    block.color.unwrap_or(BLACK),
                    false,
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
    // JPEG: greyscale when the crop is (near-)grey, else RGB.
    let grey = crop
        .rgb
        .chunks_exact(3)
        .all(|p| (*p.iter().max().unwrap() as i32 - *p.iter().min().unwrap() as i32).abs() < 12);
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

struct Gradient {
    page: usize,
    x: f32,
    y_bottom: f32,
    w: f32,
    h: f32,
    from: (f32, f32, f32),
    to: (f32, f32, f32),
    angle_deg: f32,
}

/// Prepend real axial-shading paint ops to each gradient page.
/// Prepending keeps the gradient under text/strokes already drawn;
/// the flat fill was skipped for these blocks in the main pass.
fn apply_gradients(output: &Path, gradients: &[Gradient]) -> Result<(), String> {
    if gradients.is_empty() {
        return Ok(());
    }
    let mut doc = lopdf::Document::load(output)
        .map_err(|e| format!("gradient pass could not re-open PDF: {e}"))?;
    let page_ids: Vec<lopdf::ObjectId> = doc.get_pages().values().cloned().collect();
    for (gi, g) in gradients.iter().enumerate() {
        let Some(&page_id) = page_ids.get(g.page) else { continue };
        let a = g.angle_deg.to_radians();
        // Angle 0 = left->right, 90 = top->bottom (page coords y up).
        let (dx, dy) = (a.cos(), -a.sin());
        let (cx, cy) = (g.x + g.w / 2.0, g.y_bottom + g.h / 2.0);
        let half = ((g.w * dx.abs()) + (g.h * dy.abs())) / 2.0;
        let mut func = lopdf::Dictionary::new();
        func.set("FunctionType", lopdf::Object::Integer(2));
        func.set("Domain", lopdf::Object::Array(vec![0.into(), 1.into()]));
        func.set("C0", lopdf::Object::Array(vec![g.from.0.into(), g.from.1.into(), g.from.2.into()]));
        func.set("C1", lopdf::Object::Array(vec![g.to.0.into(), g.to.1.into(), g.to.2.into()]));
        func.set("N", lopdf::Object::Integer(1));
        let mut shading = lopdf::Dictionary::new();
        shading.set("ShadingType", lopdf::Object::Integer(2));
        shading.set("ColorSpace", lopdf::Object::Name(b"DeviceRGB".to_vec()));
        shading.set("Coords", lopdf::Object::Array(vec![
            (cx - dx * half).into(), (cy - dy * half).into(),
            (cx + dx * half).into(), (cy + dy * half).into(),
        ]));
        shading.set("Function", lopdf::Object::Dictionary(func));
        shading.set("Extend", lopdf::Object::Array(vec![true.into(), true.into()]));
        shading.set("AntiAlias", lopdf::Object::Boolean(true));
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
        let content = format!(
            "q {:.2} {:.2} {:.2} {:.2} re W n /{} sh Q\n",
            g.x, g.y_bottom, g.w, g.h, name
        );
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
    doc.save(output).map_err(|e| format!("gradient pass save failed: {e}"))?;
    Ok(())
}

/// printpdf's ToUnicode CMaps omit the standard trailer and carry
/// comment lines strict parsers (lopdf, used by verification)
/// reject. Rewrite each CMap stream in canonical form, preserving
/// every bfchar mapping, so text extraction works everywhere.
fn fix_tounicode(output: &Path) -> Result<(), String> {
    let mut doc = lopdf::Document::load(output)
        .map_err(|e| format!("ToUnicode pass could not re-open PDF: {e}"))?;
    let mut changed = false;
    for object in doc.objects.values_mut() {
        let lopdf::Object::Stream(stream) = object else { continue };
        let Ok(content) = stream.decompressed_content().or_else(|_| Ok::<_, lopdf::Error>(stream.content.clone())) else {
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
                pairs.push((parts[0].to_string(), parts[1].to_string()));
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
        stream.set_content(cmap.into_bytes());
        changed = true;
    }
    if changed {
        doc.save(output)
            .map_err(|e| format!("ToUnicode pass save failed: {e}"))?;
    }
    Ok(())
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
    // Embedded Unicode fonts (assets/fonts, OFL/permissive; see
    // LICENSE files there). printpdf subsets them to used glyphs.
    let load = |bytes: &'static [u8]| {
        doc.add_external_font(Cursor::new(bytes))
            .map_err(|e| format!("embedded font failed to load: {e}"))
    };
    let fonts = Fonts {
        regular: load(include_bytes!("../../assets/fonts/LiberationSans-Regular.ttf"))?,
        bold: load(include_bytes!("../../assets/fonts/LiberationSans-Bold.ttf"))?,
        italic: load(include_bytes!("../../assets/fonts/LiberationSans-Italic.ttf"))?,
        bold_italic: load(include_bytes!("../../assets/fonts/LiberationSans-BoldItalic.ttf"))?,
        fallback: load(include_bytes!("../../assets/fonts/DejaVuSans.ttf"))?,
        fallback_bold: load(include_bytes!("../../assets/fonts/DejaVuSans-Bold.ttf"))?,
    };
    let mut gradients: Vec<Gradient> = Vec::new();

    for (i, page) in pages.iter().enumerate() {
        if i > 0 {
            let (p, l) = doc.add_page(pt_to_mm(page.width_pt), pt_to_mm(page.height_pt), "Layer 1");
            page_idx = p;
            layer_idx = l;
        }
        let layer = doc.get_page(page_idx).get_layer(layer_idx);
        let (pw, ph) = (page.width_pt, page.height_pt);

        let mut order: Vec<usize> = (0..page.layout.blocks.len()).collect();
        order.sort_by_key(|&bi| draw_priority(page.layout.blocks[bi].kind));
        for bi in order {
            let block = &page.layout.blocks[bi];
            let r = rect_pt(&block.bbox, pw, ph);
            match block.kind {
                BlockKind::SectionBar => {
                    if let (Some(from), Some(to)) = (block.fill, block.fill2) {
                        gradients.push(Gradient {
                            page: i,
                            x: r.x,
                            y_bottom: r.y_bottom,
                            w: r.w,
                            h: r.h,
                            from,
                            to,
                            angle_deg: block.gradient_angle_deg,
                        });
                    } else {
                        fill_rect(&layer, &r, block.fill.unwrap_or(BLACK));
                    }
                    let lum = block.fill.map(|f| f.0 * 0.299 + f.1 * 0.587 + f.2 * 0.114);
                    let default_color = if lum.unwrap_or(0.0) < 0.55 { WHITE } else { BLACK };
                    let mut text_block = block.clone();
                    if text_block.font_size_pt.is_none() {
                        text_block.font_size_pt = Some((r.h * 0.62).clamp(5.0, 72.0));
                    }
                    // Inset the title a little from the bar edge.
                    text_block.bbox.x0 += (4.0 / pw).min(block.bbox.width() * 0.1);
                    draw_text_block(&layer, &fonts, &text_block, pw, ph, default_color, None);
                }
                BlockKind::Box => {
                    if let (Some(from), Some(to)) = (block.fill, block.fill2) {
                        gradients.push(Gradient {
                            page: i,
                            x: r.x,
                            y_bottom: r.y_bottom,
                            w: r.w,
                            h: r.h,
                            from,
                            to,
                            angle_deg: block.gradient_angle_deg,
                        });
                    }
                    rounded_box(
                        &layer,
                        &r,
                        if block.fill2.is_some() { None } else { block.fill },
                        block.stroke.unwrap_or(BLACK),
                        block.line_width_pt.unwrap_or(0.9),
                        block.corner_radius_pt,
                    );
                    draw_text_block(&layer, &fonts, block, pw, ph, BLACK, None);
                }
                BlockKind::Table => draw_table(&layer, &fonts, block, pw, ph),
                BlockKind::Rule => draw_rule(&layer, block, pw, ph),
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
                }
                BlockKind::Badge => draw_badge(&layer, &fonts, block, pw, ph),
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
    fix_tounicode(output)?;
    apply_gradients(output, &gradients)?;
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
    fn sanitize_keeps_unicode() {
        // WinAnsi ceiling is gone: symbols, Greek, CJK chars all
        // survive sanitizing (glyph coverage decides rendering).
        assert_eq!(sanitize("a\u{2019}b\u{2022}c\u{4E2D}\u{2709}\u{3B1}"), "a\u{2019}b\u{2022}c\u{4E2D}\u{2709}\u{3B1}");
        assert!(needs_fallback('\u{2709}'));
        assert!(!needs_fallback('a'));
    }

    #[test]
    fn detects_links_in_text() {
        let links = detect_links("See https://example.com/a. Mail bob@example.org or www.example.net/x");
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].2, "https://example.com/a");
        assert_eq!(links[1].2, "mailto:bob@example.org");
        assert_eq!(links[2].2, "https://www.example.net/x");
        assert!(detect_links("no links here, just 1.5 mm").is_empty());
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
        // Colour photo-ish crop: JPEG.
        let mut rgb = Vec::new();
        for y in 0..100u32 {
            for x in 0..100u32 {
                rgb.extend_from_slice(&[(x * 2) as u8, (y * 2) as u8, 128]);
            }
        }
        let crop = CropImage { width: 100, height: 100, rgb, mode: "colour-white-bg", edge_ink_fraction: 0.0 };
        let (data, _, _, filter, mode) = encode_crop(&crop);
        assert_eq!(mode, "jpeg-rgb");
        assert!(matches!(filter, Some(ImageFilter::DCT)));
        assert_eq!(&data[0..2], &[0xFF, 0xD8], "JPEG magic");
        assert!(data.len() < 100 * 100 * 3 / 3, "jpeg {} bytes", data.len());
    }
}

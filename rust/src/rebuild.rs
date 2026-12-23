//! Facsimile rebuild: draw each layout block at its original bbox
//! on a page of the original size.
//!
//! - text/badge/section_bar/table-cell text: native selectable
//!   Helvetica at the original position, sized to the bbox, with
//!   horizontal scaling (Tz) so a line fills its original width
//!   instead of reflowing.
//! - section bars, boxes, rules, table grids, badges: vector shapes.
//! - diagram/image/qr: the prepared crop embedded at the original
//!   bbox (300 dpi pixels in, same physical size out; QR pixels
//!   untouched and uninterpolated).

use crate::cleanup::PreparedPage;
use crate::layout::{Align, BBox, Block, BlockKind};
use printpdf::{
    path::PaintMode, BuiltinFont, Color, Image, ImageTransform, ImageXObject, IndirectFontRef,
    Line, Mm, PdfLayerReference, Point, Polygon, Px, Rect, Rgb,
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

/// Builtin Helvetica is WinAnsi-encoded; map common punctuation and
/// drop anything it cannot represent instead of emitting mojibake.
/// (Verification reports the dropped characters as missing text.)
pub fn sanitize(line: &str) -> String {
    let mut s = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\t' => s.push_str("    "),
            '\u{2018}' | '\u{2019}' => s.push('\''),
            '\u{201C}' | '\u{201D}' => s.push('"'),
            '\u{2013}' | '\u{2014}' => s.push('-'),
            '\u{2022}' => s.push('-'),
            '\u{00A0}' => s.push(' '),
            '\u{00D7}' => s.push('x'),
            c if (c as u32) < 0x20 => {}
            c if (c as u32) <= 0xFF => s.push(c),
            _ => {}
        }
    }
    s.trim_end().to_string()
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
            _ => 0.52,
        })
        .sum()
}

struct Fonts {
    regular: IndirectFontRef,
    bold: IndirectFontRef,
    italic: IndirectFontRef,
    bold_italic: IndirectFontRef,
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
    layer.set_font(fonts.pick(bold, italic), font_size);
    layer.set_text_scaling(scale);
    layer.set_text_cursor(pt_to_mm(start_x), pt_to_mm(baseline_y));
    layer.write_text(clean, fonts.pick(bold, italic));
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
) {
    let rad = (r.w.min(r.h) * 0.06).clamp(0.0, 7.0);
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
    if (0.7..=1.45).contains(&aspect) {
        // Near-square badge = circled number/letter: ellipse polygon.
        let (cx, cy) = (r.x + r.w / 2.0, r.y_bottom + r.h / 2.0);
        let points: Vec<(Point, bool)> = (0..28)
            .map(|i| {
                let a = i as f32 / 28.0 * std::f32::consts::TAU;
                (
                    Point::new(
                        pt_to_mm(cx + (r.w / 2.0) * a.cos()),
                        pt_to_mm(cy + (r.h / 2.0) * a.sin()),
                    ),
                    false,
                )
            })
            .collect();
        layer.set_fill_color(rgb(fill));
        let mut poly = Polygon::from_iter(points);
        poly.mode = PaintMode::Fill;
        layer.add_polygon(poly);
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
    let fonts = Fonts {
        regular: doc.add_builtin_font(BuiltinFont::Helvetica).map_err(|e| format!("font: {e}"))?,
        bold: doc.add_builtin_font(BuiltinFont::HelveticaBold).map_err(|e| format!("font: {e}"))?,
        italic: doc
            .add_builtin_font(BuiltinFont::HelveticaOblique)
            .map_err(|e| format!("font: {e}"))?,
        bold_italic: doc
            .add_builtin_font(BuiltinFont::HelveticaBoldOblique)
            .map_err(|e| format!("font: {e}"))?,
    };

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
                    fill_rect(&layer, &r, block.fill.unwrap_or(BLACK));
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
                    rounded_box(
                        &layer,
                        &r,
                        block.fill,
                        block.stroke.unwrap_or(BLACK),
                        block.line_width_pt.unwrap_or(0.9),
                    );
                    draw_text_block(&layer, &fonts, block, pw, ph, BLACK, None);
                }
                BlockKind::Table => draw_table(&layer, &fonts, block, pw, ph),
                BlockKind::Rule => draw_rule(&layer, block, pw, ph),
                BlockKind::Diagram | BlockKind::Image | BlockKind::Qr => {
                    if let Some(crop) = &page.crops[bi] {
                        let image = Image::from(ImageXObject {
                            width: Px(crop.width as usize),
                            height: Px(crop.height as usize),
                            color_space: printpdf::ColorSpace::Rgb,
                            bits_per_component: printpdf::ColorBits::Bit8,
                            interpolate: block.kind != BlockKind::Qr,
                            image_data: crop.rgb.clone(),
                            image_filter: None,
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
    fn sanitize_maps_punctuation() {
        assert_eq!(sanitize("a\u{2019}b\u{2022}c\u{4E2D}"), "a'b-c");
    }
}

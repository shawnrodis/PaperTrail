//! Deterministic auto-repair of vision layout defects, applied
//! before rebuild (and re-checked by verification afterwards).
//! Repairs never invent content: they remove duplicates the model
//! emitted twice, drop a text block wholly contained in an
//! identical larger one, shrink an absurd font size to its bbox,
//! and split a text block that overlaps a QR code by moving the
//! text bbox off the code when it only grazes it. Anything that
//! cannot be repaired safely stays and is flagged by verification.

use crate::layout::{BlockKind, PageLayout};

fn norm_text(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Repair in place; returns human-readable repair notes (also
/// appended to layout warnings by the caller).
pub fn repair_layout(layout: &mut PageLayout) -> Vec<String> {
    repair_layout_page(layout, 792.0)
}

fn is_near_white(c: Option<(f32, f32, f32)>) -> bool {
    c.map(|(r, g, b)| r > 0.92 && g > 0.92 && b > 0.92).unwrap_or(false)
}

/// Panel-table flattening. The model sometimes boxes a whole
/// bordered panel (rounded card containing captions, artwork
/// and paragraphs) as a "table" whose cells hold that content.
/// Drawing it as a table invents a black grid, squeezes prose
/// into narrow cells and puts captions above the artwork.
/// Deterministic triggers, any one of which flattens:
///   - a cell with long prose (>60 chars): data cells are short
///   - cells holding captions/diagram labels (a cell repeats a
///     diagram's attached text, or short cells share the box
///     with diagram artwork inside it)
///   - the table covers >20% of the page with few rows or many
///     empty cells (a layout container, not a data grid)
/// A genuine data table (many rows of short cells, no artwork
/// inside) keeps its grid even when large. Flattening emits a
/// rounded panel box (border colour sampled from the source
/// ink during snap) plus one text block per non-empty cell;
/// ink-snap then places those texts on real ink line segments.
fn flatten_panel_tables(layout: &mut PageLayout, notes: &mut Vec<String>) {
    let crop_boxes: Vec<crate::layout::BBox> = layout.blocks.iter()
        .filter(|b| b.kind.is_crop()).map(|b| b.bbox).collect();
    let crop_texts: Vec<String> = layout.blocks.iter()
        .filter(|b| b.kind.is_crop() && !b.text.trim().is_empty())
        .map(|b| norm_text(&b.text)).collect();
    let mut out: Vec<crate::layout::Block> = Vec::with_capacity(layout.blocks.len());
    for block in std::mem::take(&mut layout.blocks) {
        if block.kind != BlockKind::Table || block.obscured {
            out.push(block);
            continue;
        }
        let rows = block.rows.len();
        let cols = block.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        let cells: Vec<&String> = block.rows.iter().flatten().collect();
        let nonempty: Vec<&&String> = cells.iter()
            .filter(|c| !c.trim().is_empty()).collect();
        let longest = nonempty.iter().map(|c| c.chars().count()).max().unwrap_or(0);
        let empty_frac = if cells.is_empty() { 1.0 } else {
            1.0 - nonempty.len() as f32 / cells.len() as f32
        };
        let area = block.bbox.area();
        let contains_artwork = crop_boxes.iter().any(|cb| {
            let (cx, cy) = ((cb.x0 + cb.x1) / 2.0, (cb.y0 + cb.y1) / 2.0);
            cx > block.bbox.x0 - 0.01 && cx < block.bbox.x1 + 0.01
                && cy > block.bbox.y0 - 0.01 && cy < block.bbox.y1 + 0.01
        });
        let caption_cell = nonempty.iter().any(|c| {
            crop_texts.contains(&norm_text(c))
                || (contains_artwork && c.chars().count() <= 40)
        });
        let prose = longest > 60;
        let genuine_data = rows >= 8 && longest <= 40 && cols >= 2 && !contains_artwork;
        let panel = !genuine_data && (prose || caption_cell
            || (area > 0.20 && (rows <= 6 || empty_frac > 0.25 || contains_artwork)));
        if nonempty.is_empty() {
            // Cell-less table = mislabelled panel container.
            let mut panel_box = block.clone();
            panel_box.kind = BlockKind::Box;
            panel_box.text = String::new();
            panel_box.rows = Vec::new();
            panel_box.grid = false;
            if panel_box.stroke.is_none() { panel_box.stroke = panel_box.fill; }
            panel_box.fill = None;
            panel_box.from_panel_table = true;
            if panel_box.corner_radius_pt.is_none() {
                panel_box.corner_radius_pt = Some(12.0);
            }
            notes.push("auto-repair: cell-less table converted to panel box (border drawn)".into());
            out.push(panel_box);
            continue;
        }
        if !panel {
            out.push(block);
            continue;
        }
        let col_bounds: Vec<f32> = if block.col_x.len() == cols + 1 {
            block.col_x.clone()
        } else {
            (0..=cols).map(|i| i as f32 / cols.max(1) as f32).collect()
        };
        let row_bounds: Vec<f32> = if block.row_y.len() == rows + 1 {
            block.row_y.clone()
        } else {
            (0..=rows).map(|i| i as f32 / rows.max(1) as f32).collect()
        };
        let mut panel_box = block.clone();
        panel_box.kind = BlockKind::Box;
        panel_box.text = String::new();
        panel_box.rows = Vec::new();
        panel_box.grid = false;
        if panel_box.stroke.is_none() { panel_box.stroke = panel_box.fill; }
        panel_box.fill = None;
        panel_box.from_panel_table = true;
        if panel_box.corner_radius_pt.is_none() {
            panel_box.corner_radius_pt = Some(12.0);
        }
        out.push(panel_box);
        let mut n_texts = 0usize;
        for (ri, row) in block.rows.iter().enumerate() {
            for (ci, cell) in row.iter().enumerate() {
                if cell.trim().is_empty() { continue; }
                let mut text_block = block.clone();
                text_block.kind = BlockKind::Text;
                text_block.text = cell.clone();
                text_block.rows = Vec::new();
                text_block.grid = false;
                text_block.fill = None;
                text_block.from_panel_table = true;
                if is_near_white(text_block.color) { text_block.color = None; }
                text_block.bbox = crate::layout::BBox {
                    x0: block.bbox.x0 + col_bounds[ci] * block.bbox.width(),
                    x1: block.bbox.x0 + col_bounds[ci + 1] * block.bbox.width(),
                    y0: block.bbox.y0 + row_bounds[ri] * block.bbox.height(),
                    y1: block.bbox.y0 + row_bounds[ri + 1] * block.bbox.height(),
                };
                if contains_artwork && cell.chars().count() <= 40 {
                    // Caption-like cell: centred under its artwork
                    // once ink-snap places it.
                    text_block.align = crate::layout::Align::Center;
                    text_block.align_explicit = true;
                }
                out.push(text_block);
                n_texts += 1;
            }
        }
        let mut reasons = Vec::new();
        if area > 0.20 { reasons.push(format!("covers {:.0}% of page", area * 100.0)); }
        if prose { reasons.push(format!("longest cell {longest} chars")); }
        if caption_cell { reasons.push("caption/diagram-label cells".to_string()); }
        if contains_artwork { reasons.push("artwork inside".to_string()); }
        notes.push(format!(
            "auto-repair: panel table flattened to rounded panel box + {n_texts} text block(s) ({}); no internal grid",
            reasons.join(", ")));
    }
    layout.blocks = out;
}

/// Duplicate removal beyond exact bbox twins: a caption emitted
/// both as a text block and attached to its diagram, a caption
/// repeated as the first line of a prose block, and identical
/// text blocks overlapping (the copy over artwork / in white /
/// outside the panel is the victim, never the panel copy).
fn dedupe_blocks(layout: &mut PageLayout, notes: &mut Vec<String>) {
    // Caption duplicated as diagram-attached text: keep the
    // standalone text block (positioned under the artwork),
    // clear the attached copy so it is not drawn twice.
    let text_norms: Vec<String> = layout.blocks.iter()
        .filter(|b| b.kind == BlockKind::Text && !b.text.trim().is_empty())
        .map(|b| norm_text(&b.text)).collect();
    for block in layout.blocks.iter_mut() {
        if block.kind.is_crop() && !block.text.trim().is_empty()
            && text_norms.contains(&norm_text(&block.text)) {
            notes.push(format!(
                "auto-repair: dropped duplicate caption attached to {} block (kept the text block under the artwork)",
                block.kind.as_str()));
            block.text = String::new();
        }
    }
    // Caption repeated as the explicit first line of a longer
    // prose block: strip that line, keep the prose.
    let short_texts: Vec<String> = layout.blocks.iter()
        .filter(|b| b.kind == BlockKind::Text)
        .map(|b| norm_text(&b.text))
        .filter(|t| !t.is_empty() && t.chars().count() <= 48)
        .collect();
    for block in layout.blocks.iter_mut() {
        if block.kind != BlockKind::Text { continue; }
        let mut lines = block.text.lines();
        let Some(first) = lines.next() else { continue };
        let rest: Vec<&str> = lines.collect();
        if rest.is_empty() { continue; }
        let rest_text = rest.join("\n");
        if rest_text.chars().count() > 40
            && short_texts.contains(&norm_text(first))
            && norm_text(first) != norm_text(&block.text) {
            notes.push(
                "auto-repair: stripped duplicated caption line from the top of a prose block".into());
            block.text = rest_text;
        }
    }

    let crop_boxes: Vec<crate::layout::BBox> = layout.blocks.iter()
        .filter(|b| b.kind.is_crop()).map(|b| b.bbox).collect();
    let overlaps_crop = |b: &crate::layout::Block| {
        crop_boxes.iter().any(|cb| {
            b.bbox.intersection_area(cb) > 0.25 * b.bbox.area().max(f32::EPSILON)
        })
    };
    let keep_score = |b: &crate::layout::Block| -> f32 {
        let mut s = b.bbox.area().min(0.5);
        if b.from_panel_table { s += 3.0; }
        if b.kind == BlockKind::Text && !is_near_white(b.color) { s += 2.0; }
        if b.color.is_some() && !is_near_white(b.color) { s += 0.5; }
        if !overlaps_crop(b) { s += 2.0; }
        s
    };
    let mut drop = vec![false; layout.blocks.len()];
    for i in 0..layout.blocks.len() {
        if drop[i] { continue; }
        for j in (i + 1)..layout.blocks.len() {
            if drop[j] { continue; }
            let (a, b) = (&layout.blocks[i], &layout.blocks[j]);
            if (a.kind != b.kind && !(a.kind.is_crop() && b.kind.is_crop()))
                || a.obscured || b.obscured {
                continue;
            }
            let same_text = !a.text.trim().is_empty()
                && norm_text(&a.text) == norm_text(&b.text);
            let same_crop = a.kind.is_crop() && b.kind.is_crop();
            if !same_text && !same_crop { continue; }
            let inter = a.bbox.intersection_area(&b.bbox);
            let smaller = a.bbox.area().min(b.bbox.area()).max(f32::EPSILON);
            let centre_inside = |inner: &crate::layout::Block,
                                 outer: &crate::layout::Block| {
                let (cx, cy) = ((inner.bbox.x0 + inner.bbox.x1) / 2.0,
                                (inner.bbox.y0 + inner.bbox.y1) / 2.0);
                cx >= outer.bbox.x0 && cx <= outer.bbox.x1
                    && cy >= outer.bbox.y0 && cy <= outer.bbox.y1
            };
            let threshold = if same_crop {
                0.35
            } else if a.from_panel_table || b.from_panel_table
                || is_near_white(a.color) || is_near_white(b.color)
                || overlaps_crop(a) || overlaps_crop(b) {
                0.20
            } else {
                0.6
            };
            let area_ratio = smaller / a.bbox.area().max(b.bbox.area()).max(f32::EPSILON);
            let duplicate = (inter / smaller > threshold
                && (!same_crop || area_ratio > 0.35))
                || (same_text && a.text.chars().count() >= 12
                    && (centre_inside(a, b) || centre_inside(b, a)));
            if duplicate {
                let victim = if keep_score(a) >= keep_score(b) { j } else { i };
                drop[victim] = true;
                notes.push(format!(
                    "auto-repair: dropped duplicate {} block {victim} (same content as block {})",
                    a.kind.as_str(),
                    if victim == i { j } else { i }
                ));
                if victim == i { break; }
            }
        }
    }
    if drop.iter().any(|d| *d) {
        let mut idx = 0;
        layout.blocks.retain(|_| {
            let keep = !drop[idx];
            idx += 1;
            keep
        });
    }
}

/// As `repair_layout`, with the real page height for font/pitch
/// maths (a 397pt landscape card is not Letter: assuming 792
/// let 10pt text keep a 6pt slot).
pub fn repair_layout_page(layout: &mut PageLayout, page_h_pt: f32) -> Vec<String> {
    let mut notes = Vec::new();

    // 0. Zero-added-content audit: placeholders for obscured text
    //    ([?], [illegible], ...) never belong in the document —
    //    obscured is flagged in the report only. Strip them; drop
    //    blocks that were nothing but a placeholder/annotation.
    const PLACEHOLDERS: &[&str] = &["[?]", "[illegible]", "[unreadable]",
        "[obscured]", "[text illegible]", "(illegible)", "�"];
    for block in layout.blocks.iter_mut() {
        for ph in PLACEHOLDERS {
            if block.text.contains(ph) {
                block.text = block.text.replace(ph, "").trim().to_string();
                notes.push(format!(
                    "auto-repair: stripped added placeholder {ph} from {} block (obscured belongs in the report, not the document)",
                    block.kind.as_str()));
            }
        }
        for row in block.rows.iter_mut() {
            for cell in row.iter_mut() {
                for ph in PLACEHOLDERS {
                    if cell.contains(ph) {
                        *cell = cell.replace(ph, "").trim().to_string();
                    }
                }
            }
        }
    }
    let before = layout.blocks.len();
    layout.blocks.retain(|b| !(b.kind == BlockKind::Text
        && b.text.trim().is_empty() && !b.obscured));
    if layout.blocks.len() < before {
        notes.push(format!(
            "auto-repair: dropped {} empty/placeholder-only text block(s)",
            before - layout.blocks.len()));
    }

    // 1. Oversized / wordy badges: a badge is a SMALL marker.
    //    The EONJOE seals came back as giant green ellipses
    //    labelled SAFE/DISHWASHER because the model boxed the
    //    whole seal as a badge. A badge covering >1.2% of the
    //    page (or >18% in either axis) is artwork: convert to
    //    a diagram crop so the original seal is carried over.
    //    A badge with a sentence is plain text. Runs before
    //    flattening/dedupe so converted blocks take part.
    for block in layout.blocks.iter_mut() {
        if block.kind != BlockKind::Badge { continue; }
        let words = block.text.split_whitespace().count();
        if block.text.chars().count() > 24 || words > 3 {
            block.kind = BlockKind::Text;
            block.fill = None; block.shape = None;
            notes.push("auto-repair: wordy badge converted to text".into());
        } else if block.bbox.area() > 0.012
            || block.bbox.width() > 0.18 || block.bbox.height() > 0.18 {
            block.kind = BlockKind::Diagram;
            block.text.clear(); block.fill = None; block.shape = None;
            notes.push(format!(
                "auto-repair: oversized badge ({:.0}% of page) converted to diagram crop — seals/icons are artwork, not badges",
                block.bbox.area() * 100.0));
        }
    }

    // 2. Panel tables (bordered cards mislabelled as tables,
    //    with or without cells) flatten to panel box + texts.
    flatten_panel_tables(layout, &mut notes);

    // 3. Duplicates: identical text/crop blocks, captions also
    //    attached to their diagram, caption lines atop prose.
    dedupe_blocks(layout, &mut notes);

    // 4. Caption ordering + white-on-white text. A short text
    //    block overlapping artwork (caption drawn over/above
    //    the diagram) moves under the artwork; ink-snap then
    //    refines panel captions onto their real ink segment.
    //    Near-white text colour on a plain page is a model
    //    error (white caption over a diagram): clear it so the
    //    ink colour can be sampled / default black used.
    let crop_boxes: Vec<crate::layout::BBox> = layout.blocks.iter()
        .filter(|b| b.kind.is_crop()).map(|b| b.bbox).collect();
    for block in layout.blocks.iter_mut() {
        if block.kind != BlockKind::Text { continue; }
        if is_near_white(block.color) {
            block.color = None;
            notes.push(
                "auto-repair: cleared near-white text colour on plain background (ink colour sampled instead)".into());
        }
        if block.text.chars().count() > 48 { continue; }
        for cb in &crop_boxes {
            let inter = block.bbox.intersection_area(cb);
            let text_cy = (block.bbox.y0 + block.bbox.y1) / 2.0;
            let crop_cy = (cb.y0 + cb.y1) / 2.0;
            if inter > 0.35 * block.bbox.area().max(f32::EPSILON)
                && text_cy < crop_cy + cb.height() * 0.25
                && block.bbox.y1 > cb.y0 {
                let h = block.bbox.height().clamp(0.025, 0.06);
                block.bbox = crate::layout::BBox {
                    x0: (cb.x0 - 0.02).max(0.0),
                    x1: (cb.x1 + 0.02).min(1.0),
                    y0: (cb.y1 + 0.006).min(0.97),
                    y1: (cb.y1 + 0.006 + h).min(1.0),
                };
                block.align = crate::layout::Align::Center;
                block.align_explicit = true;
                notes.push(
                    "auto-repair: caption moved under its artwork (was overlapping it)".into());
                break;
            }
        }
    }

    // 5. Text grazing a QR code: shrink the text bbox off the code
    //    (only when the overlap is a graze, <40% of the text area;
    //    a text block mostly over a QR is left for verification).
    let qr_boxes: Vec<_> = layout
        .blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Qr)
        .map(|b| b.bbox)
        .collect();
    for block in layout.blocks.iter_mut() {
        if block.kind != BlockKind::Text {
            continue;
        }
        for qr in &qr_boxes {
            let inter = block.bbox.intersection_area(qr);
            if inter <= 0.0 || inter / block.bbox.area().max(f32::EPSILON) > 0.4 {
                continue;
            }
            let overlaps_x = block.bbox.x0 < qr.x0 + qr.width() && block.bbox.x1 > qr.x0;
            let overlaps_y = block.bbox.y0 < qr.y0 + qr.height() && block.bbox.y1 > qr.y0;
            if overlaps_x && overlaps_y {
                if block.bbox.x0 < qr.x0 && block.bbox.x1 > qr.x0 {
                    block.bbox.x1 = qr.x0;
                } else if block.bbox.x1 > qr.x1 && block.bbox.x0 < qr.x1 {
                    block.bbox.x0 = qr.x1;
                } else if block.bbox.y0 < qr.y0 && block.bbox.y1 > qr.y0 {
                    block.bbox.y1 = qr.y0;
                } else if block.bbox.y1 > qr.y1 && block.bbox.y0 < qr.y1 {
                    block.bbox.y0 = qr.y1;
                }
                notes.push(
                    "auto-repair: moved text bbox off QR code it grazed".to_string(),
                );
            }
        }
    }

    // 6. Absurd font sizes: a reported size whose line height
    //    exceeds the bbox slot by >2.5x would bury neighbouring
    //    blocks; clamp to the slot, using the real page height.
    //    Panel cell text is exempt: ink-snap fits its size to
    //    the real ink pitch, and its bbox is a tight segment.
    for block in layout.blocks.iter_mut() {
        if block.from_panel_table && block.kind == BlockKind::Text { continue; }
        if let Some(fs) = block.font_size_pt {
            let lines = block.text.lines().count().max(1) as f32;
            let slot_pt = block.bbox.height() * page_h_pt / lines;
            if slot_pt > 4.0 && fs > slot_pt * 1.15 {
                block.font_size_pt = Some((slot_pt * 0.85).clamp(3.0, 144.0));
                notes.push(format!(
                    "auto-repair: clamped {} font size {fs:.0}pt to bbox slot",
                    block.kind.as_str()
                ));
            }
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::parse_layout;

    #[test]
    fn strips_added_placeholders() {
        let mut l = parse_layout(
            r#"{"blocks":[
              {"kind":"text","bbox":[100,100,900,200],"text":"Serial [?] number"},
              {"kind":"text","bbox":[100,300,900,400],"text":"[illegible]"}
            ]}"#).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks.len(), 1);
        assert_eq!(l.blocks[0].text, "Serial  number");
        assert!(!notes.is_empty());
    }

    #[test]
    fn drops_duplicate_text_and_crop_blocks() {
        let mut l = parse_layout(
            r#"{"blocks":[
              {"kind":"text","bbox":[100,100,900,200],"text":"Attach the panel"},
              {"kind":"text","bbox":[110,105,890,195],"text":"Attach  the panel"},
              {"kind":"diagram","bbox":[100,300,500,600]},
              {"kind":"diagram","bbox":[105,305,495,595]},
              {"kind":"text","bbox":[100,700,900,760],"text":"Different line"}
            ]}"#,
        )
        .unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks.len(), 3, "notes: {notes:?}");
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn moves_text_off_qr_and_clamps_font() {
        let mut l = parse_layout(
            r#"{"blocks":[
              {"kind":"text","bbox":[100,100,760,140],"text":"Scan me","font_size_pt":90},
              {"kind":"qr","bbox":[700,80,950,330]}
            ]}"#,
        )
        .unwrap();
        let notes = repair_layout(&mut l);
        assert!(l.blocks[0].bbox.x1 <= 0.7 + f32::EPSILON);
        assert!(l.blocks[0].font_size_pt.unwrap() < 90.0);
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn oversized_badge_becomes_diagram() {
        // EONJOE seal: badge bbox 130x200/1000 = 2.6% of page.
        let mut l = parse_layout(
            r##"{"blocks":[
              {"kind":"badge","bbox":[200,200,330,400],"text":"SAFE","fill":"#66cc66","shape":"ellipse"},
              {"kind":"badge","bbox":[100,100,140,140],"text":"A","fill":"#000000"}
            ]}"##).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks[0].kind, BlockKind::Diagram);
        assert!(l.blocks[0].text.is_empty());
        assert_eq!(l.blocks[1].kind, BlockKind::Badge);
        assert!(!notes.is_empty());
    }

    #[test]
    fn bundle_flaws_dedupe_and_panel() {
        // EONJOE bundle: duplicate seals after ink-snap, cell-less tables.
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"diagram","bbox":[69,191,208,388]},
          {"kind":"diagram","bbox":[31,182,173,436]},
          {"kind":"table","bbox":[0,130,596,855],"rows":[]},
          {"kind":"image","bbox":[75,503,199,688],"text":"Prohibit microwave heating"}
        ]}"#).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks.iter().filter(|b| b.kind==BlockKind::Diagram).count(), 1, "{notes:?}");
        assert!(l.blocks.iter().any(|b| b.kind==BlockKind::Box));
    }
    #[test]
    fn panel_table_with_cells_flattens() {
        // Training bundle: two panel-sized tables WITH cells.
        // The cell-less repair never fired; output was a black
        // grid with captions above seals and squeezed prose.
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[0,30,596,130],"text":"Instructions for Use","shape":"ribbon"},
          {"kind":"table","bbox":[0,130,596,997],"font_size_pt":12,"rows":[
            ["Dishwasher safe","Fridge safe"],
            ["Prohibit microwave heating","Prohibition freezing"],
            ["To extend the lifespan of the glass jar, please avoid using it in sudden temperature changes.",""]]},
          {"kind":"table","bbox":[601,130,1000,997],"font_size_pt":12,"rows":[
            ["Thank you for choosing EONJOE!","",""],
            ["Important Notice:","Glass products are fragile, please handle with care. If you receive damaged items, please contact us immediately.",""]]},
          {"kind":"diagram","bbox":[100,180,240,320]},
          {"kind":"badge","bbox":[100,520,240,660],"text":"Prohibit microwave heating","color":"#ffffff"},
          {"kind":"diagram","bbox":[340,520,480,660],"text":"Prohibition freezing"}
        ]}"##).unwrap();
        let notes = repair_layout_page(&mut l, 397.0);
        assert_eq!(l.count(BlockKind::Table), 0, "{notes:?}");
        assert_eq!(l.count(BlockKind::Box), 2, "{notes:?}");
        assert!(l.blocks.iter().filter(|b| b.kind == BlockKind::Box)
            .all(|b| b.from_panel_table && b.corner_radius_pt.is_some()));
        let texts: Vec<&str> = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Text)
            .map(|b| b.text.as_str()).collect();
        // Duplicate captions (wordy badge + diagram-attached)
        // kept exactly once, as panel text.
        assert_eq!(texts.iter().filter(|t| **t == "Prohibit microwave heating").count(), 1, "{texts:?}");
        assert_eq!(texts.iter().filter(|t| **t == "Prohibition freezing").count(), 1, "{texts:?}");
        assert!(texts.iter().any(|t| t.starts_with("Glass products")));
        assert!(l.blocks.iter().filter(|b| b.kind == BlockKind::Text)
            .all(|b| b.from_panel_table));
        assert!(notes.iter().any(|n| n.contains("panel table flattened")), "{notes:?}");
        // Idempotent: a second repair pass changes nothing.
        let notes2 = repair_layout_page(&mut l, 397.0);
        assert_eq!(l.count(BlockKind::Table), 0);
        assert!(!notes2.iter().any(|n| n.contains("flattened")), "{notes2:?}");
    }

    #[test]
    fn genuine_data_tables_keep_grid() {
        // Small data table and a large many-row data table with
        // short cells are real tables, not panels.
        let mut rows = String::from(r#"[["Part","Qty","Price"]"#);
        for i in 0..12 {
            rows.push_str(&format!(r#",["Bolt {i}","4","1.00"]"#));
        }
        rows.push(']');
        let json = format!(r#"{{"blocks":[
          {{"kind":"table","bbox":[100,100,500,300],"rows":[["A","B"],["1","2"]]}},
          {{"kind":"table","bbox":[50,350,950,980],"rows":{rows}}}
        ]}}"#);
        let mut l = parse_layout(&json).unwrap();
        let notes = repair_layout_page(&mut l, 792.0);
        assert_eq!(l.count(BlockKind::Table), 2, "{notes:?}");
        assert_eq!(l.count(BlockKind::Box), 0);
    }

    #[test]
    fn duplicate_caption_attached_to_diagram_dropped() {
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"diagram","bbox":[100,100,400,400],"text":"Figure 1: panel"},
          {"kind":"text","bbox":[100,410,400,450],"text":"Figure 1: panel"}
        ]}"#).unwrap();
        let notes = repair_layout_page(&mut l, 792.0);
        assert!(l.blocks[0].text.is_empty(), "{notes:?}");
        assert_eq!(l.blocks[1].text, "Figure 1: panel");
    }

    #[test]
    fn clean_layout_untouched() {
        let mut l = parse_layout(
            r#"{"blocks":[{"kind":"text","bbox":[100,100,900,200],"text":"Hello","font_size_pt":11}]}"#,
        )
        .unwrap();
        assert!(repair_layout(&mut l).is_empty());
        assert_eq!(l.blocks.len(), 1);
    }
}

// ------------------------------------------------------------ ink snap
//
// The vision model sometimes returns an invented grid instead of
// measured boxes (EONJOE card, 596x397 landscape: text lines at a
// uniform 15/1000 pitch = 6pt for 10pt text, columns at x
// 100-596 / 700-1000 while the real cards sit at 35-485 /
// 525-965). The source raster knows where the ink actually is,
// so layout boxes are snapped to it deterministically:
//   - section bars -> filled colour bands
//   - boxes -> long border lines enclosing the model centre
//   - diagrams/images -> connected ink components
//   - suspicious text clusters (line pitch far below the font
//     size) -> real ink line bands in the same column, in order
// Snapping only moves boxes; it never invents or drops content.

use crate::layout::BBox;
use image::RgbImage;

fn lum(p: [u8; 3]) -> u32 {
    (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000
}
fn is_dark(p: [u8; 3]) -> bool { lum(p) < 130 }
fn is_coloured(p: [u8; 3]) -> bool {
    let mx = p.iter().max().copied().unwrap_or(0) as i32;
    let mn = p.iter().min().copied().unwrap_or(0) as i32;
    mx - mn > 45 && lum(p) < 225
}
fn is_ink_any(p: [u8; 3]) -> bool { lum(p) < 200 || is_coloured(p) }

#[derive(Clone, Copy)]
struct Band { y0: f32, y1: f32, x0: f32, x1: f32 }

/// Row bands of pixels matching `pred` inside x range [xa,xb]
/// (normalized), with per-band ink x extent. Rows need at least
/// `min_frac` of the range width matching; gaps up to
/// `gap_frac` of height are merged.
fn row_bands(img: &RgbImage, xa: f32, xb: f32, pred: fn([u8;3]) -> bool,
             min_frac: f32, gap_frac: f32) -> Vec<Band> {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let (x_lo, x_hi) = ((xa * w) as u32, ((xb * w) as u32).min(img.width()));
    if x_hi <= x_lo || img.height() == 0 { return Vec::new(); }
    let step = 2u32;
    let min_count = ((x_hi - x_lo) as f32 * min_frac / step as f32).max(1.0);
    let mut rows: Vec<Option<(u32, u32)>> = Vec::with_capacity(img.height() as usize);
    for y in 0..img.height() {
        let (mut count, mut mn, mut mx) = (0u32, u32::MAX, 0u32);
        let mut x = x_lo;
        while x < x_hi {
            if pred(img.get_pixel(x, y).0) {
                count += 1; mn = mn.min(x); mx = mx.max(x);
            }
            x += step;
        }
        rows.push(if count as f32 >= min_count { Some((mn, mx)) } else { None });
    }
    let gap = (h * gap_frac) as usize;
    let mut bands = Vec::new();
    let mut y = 0usize;
    while y < rows.len() {
        if rows[y].is_none() { y += 1; continue; }
        let start = y;
        let (mut mn, mut mx) = rows[y].unwrap();
        let mut last = y;
        let mut g = 0usize;
        while y < rows.len() {
            match rows[y] {
                Some((a, b)) => { mn = mn.min(a); mx = mx.max(b); last = y; g = 0; }
                None => { g += 1; if g > gap { break; } }
            }
            y += 1;
        }
        bands.push(Band {
            y0: start as f32 / h, y1: (last + 1) as f32 / h,
            x0: mn as f32 / w, x1: (mx + step) as f32 / w,
        });
        y = last + 1;
    }
    bands
}

/// Long straight lines: columns/rows where ink covers at least
/// `min_frac` of the page dimension, grouped into line positions
/// (normalized centres). Used for box borders.
fn line_positions(img: &RgbImage, vertical: bool, min_frac: f32) -> Vec<f32> {
    let (w, h) = (img.width(), img.height());
    let (n, m) = if vertical { (w, h) } else { (h, w) };
    let step = 2u32;
    let mut hits = vec![false; n as usize];
    for i in 0..n {
        // Longest CONTIGUOUS ink run: a border is one unbroken
        // line, while text rows / bars stack up separated ink
        // in the same column and must not qualify.
        let (mut run, mut best) = (0u32, 0u32);
        let mut j = 0;
        while j < m {
            let p = if vertical { img.get_pixel(i, j).0 } else { img.get_pixel(j, i).0 };
            if is_ink_any(p) { run += 1; best = best.max(run); }
            else { run = 0; }
            j += step;
        }
        hits[i as usize] = best as f32 >= m as f32 * min_frac / step as f32;
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < hits.len() {
        if !hits[i] { i += 1; continue; }
        let start = i;
        while i < hits.len() && hits[i] { i += 1; }
        out.push((start + i) as f32 / 2.0 / n as f32);
    }
    out
}

/// Connected ink components (bbox + pixel count + coloured
/// pixel count) on a 2x downsampled mask, largest first.
fn ink_components(img: &RgbImage) -> Vec<(BBox, usize, usize)> {
    let step = 2u32;
    let (gw, gh) = ((img.width() / step).max(1), (img.height() / step).max(1));
    let mut mask = vec![false; (gw * gh) as usize];
    for gy in 0..gh {
        for gx in 0..gw {
            mask[(gy * gw + gx) as usize] =
                is_ink_any(img.get_pixel(gx * step, gy * step).0);
        }
    }
    let mut seen = vec![false; mask.len()];
    let mut comps = Vec::new();
    for start in 0..mask.len() {
        if !mask[start] || seen[start] { continue; }
        let (mut mnx, mut mny, mut mxx, mut mxy, mut count, mut coloured) =
            (u32::MAX, u32::MAX, 0u32, 0u32, 0usize, 0usize);
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(idx) = stack.pop() {
            let (x, y) = ((idx as u32) % gw, (idx as u32) / gw);
            mnx = mnx.min(x); mny = mny.min(y);
            mxx = mxx.max(x); mxy = mxy.max(y);
            count += 1;
            if is_coloured(img.get_pixel(x * step, y * step).0) {
                coloured += 1;
            }
            for (nx, ny) in [(x.wrapping_sub(1), y), (x + 1, y),
                             (x, y.wrapping_sub(1)), (x, y + 1)] {
                if nx < gw && ny < gh {
                    let nidx = (ny * gw + nx) as usize;
                    if mask[nidx] && !seen[nidx] {
                        seen[nidx] = true;
                        stack.push(nidx);
                    }
                }
            }
        }
        comps.push((BBox {
            x0: mnx as f32 / gw as f32, y0: mny as f32 / gh as f32,
            x1: (mxx + 1) as f32 / gw as f32, y1: (mxy + 1) as f32 / gh as f32,
        }, count, coloured));
    }
    comps.sort_by_key(|c| std::cmp::Reverse(c.1));
    comps
}

fn is_text_ink(p: [u8; 3]) -> bool { lum(p) < 170 || is_coloured(p) }

/// Dominant coloured ink colour inside a bbox, when coloured
/// pixels are a large share of the ink (a red heading, not a
/// black paragraph with a coloured bullet). Core pixels only
/// (strong saturation) so anti-aliased edges do not wash the
/// colour out. Returns (colour, coloured share of ink).
fn sample_text_colour(img: &RgbImage, bbox: BBox) -> Option<((f32, f32, f32), f32)> {
    let (x, y, w, h) = bbox.to_pixels(img.width(), img.height());
    let (mut ink, mut coloured, mut core) = (0u64, 0u64, 0u64);
    let mut sum = [0u64; 3];
    let (mut deep_core, mut deep_sum) = (0u64, [0u64; 3]);
    let mut yy = y;
    while yy < y + h {
        let mut xx = x;
        while xx < x + w {
            let p = img.get_pixel(xx, yy).0;
            if is_ink_any(p) {
                ink += 1;
                if is_coloured(p) {
                    coloured += 1;
                    let sat = *p.iter().max().unwrap() as i32
                        - *p.iter().min().unwrap() as i32;
                    if sat > 80 {
                        core += 1;
                        for i in 0..3 { sum[i] += p[i] as u64; }
                    }
                    if sat > 130 && lum(p) < 195 {
                        deep_core += 1;
                        for i in 0..3 { deep_sum[i] += p[i] as u64; }
                    }
                }
            }
            xx += 2;
        }
        yy += 2;
    }
    if ink < 40 || core < 20 { return None; }
    let share = coloured as f32 / ink as f32;
    if share < 0.35 { return None; }
    let (sum, core) = if deep_core >= 20 {
        (deep_sum, deep_core)
    } else {
        (sum, core)
    };
    Some((
        (sum[0] as f32 / core as f32 / 255.0,
         sum[1] as f32 / core as f32 / 255.0,
         sum[2] as f32 / core as f32 / 255.0),
        share,
    ))
}

/// Ink colour along a panel border: dominant ink cluster in a
/// thin ring around the bbox perimeter (the rounded green
/// card border, not a black grid).
fn sample_border_colour(img: &RgbImage, bbox: BBox) -> Option<(f32, f32, f32)> {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let ring = 0.0035f32;
    let mut clusters: std::collections::HashMap<(u8, u8, u8), (u64, [u64; 3])> =
        std::collections::HashMap::new();
    let (mut sampled, mut ink) = (0u64, 0u64);
    let mut yy = ((bbox.y0 - ring) * h).max(0.0) as u32;
    let y_end = (((bbox.y1 + ring) * h) as u32).min(img.height());
    while yy < y_end {
        let fy = yy as f32 / h;
        let mut xx = ((bbox.x0 - ring) * w).max(0.0) as u32;
        let x_end = (((bbox.x1 + ring) * w) as u32).min(img.width());
        while xx < x_end {
            let fx = xx as f32 / w;
            let on_ring = (fx - bbox.x0).abs() < ring || (fx - bbox.x1).abs() < ring
                || (fy - bbox.y0).abs() < ring || (fy - bbox.y1).abs() < ring;
            if on_ring {
                sampled += 1;
                let p = img.get_pixel(xx, yy).0;
                if is_ink_any(p) {
                    ink += 1;
                    let key = (p[0] / 32, p[1] / 32, p[2] / 32);
                    let e = clusters.entry(key).or_insert((0, [0; 3]));
                    e.0 += 1;
                    for i in 0..3 { e.1[i] += p[i] as u64; }
                }
            }
            xx += 2;
        }
        yy += 2;
    }
    if sampled == 0 || ink as f32 / sampled as f32 > 0.85 { return None; }
    let (count, sum) = clusters.values().max_by_key(|(c, _)| *c)?;
    if *count < 30 { return None; }
    Some((
        sum[0] as f32 / *count as f32 / 255.0,
        sum[1] as f32 / *count as f32 / 255.0,
        sum[2] as f32 / *count as f32 / 255.0,
    ))
}

/// Ink fraction inside a bbox (bold-density estimate).
fn ink_density(img: &RgbImage, bbox: BBox) -> f32 {
    let (x, y, w, h) = bbox.to_pixels(img.width(), img.height());
    let (mut ink, mut total) = (0u64, 0u64);
    let mut yy = y;
    while yy < y + h {
        let mut xx = x;
        while xx < x + w {
            total += 1;
            if is_ink_any(img.get_pixel(xx, yy).0) { ink += 1; }
            xx += 1;
        }
        yy += 1;
    }
    if total == 0 { 0.0 } else { ink as f32 / total as f32 }
}

/// A printed bullet at the left edge of a text segment: a dense
/// dark blob about one line-height wide, a clear gap, then the
/// heading text. The model often drops the bullet character;
/// it is printed content, so it is restored deterministically.
fn segment_starts_with_bullet(img: &RgbImage, seg: Band) -> bool {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let (y_lo, y_hi) = ((seg.y0 * h) as u32, ((seg.y1 * h) as u32).min(img.height()));
    if y_hi <= y_lo { return false; }
    let band_h = y_hi - y_lo;
    let col_dark = |x: u32| -> u32 {
        (y_lo..y_hi).filter(|&y| is_dark(img.get_pixel(x, y).0)).count() as u32
    };
    let x_start = (seg.x0 * w) as u32;
    let x_limit = (((seg.x0 + (seg.y1 - seg.y0) * 2.2) * w) as u32).min(img.width());
    // Dense blob columns first. A bullet is round: most
    // columns across its width are dense, unlike a letter
    // stem (P, D, R) where only the stem column is dense.
    let mut x = x_start;
    let mut blob_start = None;
    let mut blob_end = x_start;
    let mut dense_cols = 0u32;
    while x < x_limit {
        let dark = col_dark(x) as f32;
        if dark > band_h as f32 * 0.45 {
            if blob_start.is_none() { blob_start = Some(x); }
            blob_end = x;
            dense_cols += 1;
            x += 1;
        } else if blob_start.is_some() && dark > band_h as f32 * 0.15 {
            // Round edge of the bullet, still part of the blob.
            blob_end = x;
            x += 1;
        } else if blob_start.is_some() {
            break;
        } else {
            x += 1;
        }
    }
    let Some(blob_start) = blob_start else { return false };
    let blob_w = blob_end.saturating_sub(blob_start) as f32 + 1.0;
    if blob_w < band_h as f32 * 0.35 || blob_w > band_h as f32 * 1.5 {
        return false;
    }
    if dense_cols as f32 / blob_w < 0.55 {
        return false;
    }
    // Clear gap (sparse anti-aliasing allowed), then the
    // heading text itself.
    let need_gap = ((w * 0.004) as u32).max(3);
    let mut sparse_run = 0u32;
    let mut gx = blob_end + 1;
    let text_limit = ((seg.x1 * w) as u32).min(img.width());
    while gx < text_limit {
        if col_dark(gx) as f32 <= band_h as f32 * 0.15 {
            sparse_run += 1;
        } else if sparse_run >= need_gap {
            return true;
        } else {
            return false;
        }
        gx += 1;
    }
    false
}

/// Text line segments inside a panel: row bands of `pred` ink
/// split by horizontal gaps (side-by-side captions stay
/// separate; justified word spacing does not split a line),
/// excluding artwork, bars and the panel border itself. Each
/// segment's y extent is refined to the ink rows inside its
/// own x range, so artwork sharing the band (a heart beside
/// a sign-off line) does not stretch the text box.
fn panel_text_segments(img: &RgbImage, panel: BBox,
                       crop_boxes: &[BBox], bar_boxes: &[BBox],
                       page_h_pt: f32,
                       pred: fn([u8; 3]) -> bool) -> Vec<Band> {
    let (iw, ih) = (img.width() as f32, img.height() as f32);
    let mut segments: Vec<Band> = Vec::new();
    for band in row_bands(img, panel.x0 + 0.004, panel.x1 - 0.004,
                          pred, 0.010, 0.0015) {
        let band_h_pt = (band.y1 - band.y0) * page_h_pt;
        if !(3.0..=36.0).contains(&band_h_pt) { continue; }
        let (y_lo, y_hi) = ((band.y0 * ih) as u32,
                            ((band.y1 * ih) as u32).min(img.height()));
        let (x_lo, x_hi) = (((panel.x0 + 0.004) * iw) as u32,
                            (((panel.x1 - 0.004) * iw) as u32).min(img.width()));
        let col_has_ink = |x: u32| {
            (y_lo..y_hi).step_by(2)
                .any(|y| is_text_ink(img.get_pixel(x, y).0))
        };
        let gap_px = (iw * 0.024) as u32;
        let mut x = x_lo;
        while x < x_hi {
            if !col_has_ink(x) { x += 2; continue; }
            let start = x;
            let mut last = x;
            let mut gap = 0u32;
            while x < x_hi {
                if col_has_ink(x) { last = x; gap = 0; }
                else {
                    gap += 2;
                    if gap > gap_px { break; }
                }
                x += 2;
            }
            // Refine y to ink rows inside this segment's x range.
            let (mut ry0, mut ry1) = (y_hi, y_lo);
            for y in y_lo..y_hi {
                let mut xx = start;
                let mut row_ink = false;
                while xx <= last {
                    if is_text_ink(img.get_pixel(xx, y).0) {
                        row_ink = true;
                        break;
                    }
                    xx += 2;
                }
                if row_ink {
                    ry0 = ry0.min(y);
                    ry1 = ry1.max(y);
                }
            }
            if ry1 < ry0 { continue; }
            let seg = Band {
                y0: ry0 as f32 / ih, y1: (ry1 + 1) as f32 / ih,
                x0: start as f32 / iw, x1: (last + 2) as f32 / iw,
            };
            let (cx, cy) = ((seg.x0 + seg.x1) / 2.0,
                            (seg.y0 + seg.y1) / 2.0);
            let seg_bbox = BBox { x0: seg.x0, y0: seg.y0,
                                  x1: seg.x1, y1: seg.y1 };
            let in_crop = crop_boxes.iter().any(|cb| {
                (cx >= cb.x0 && cx <= cb.x1 && cy >= cb.y0 && cy <= cb.y1)
                    || seg_bbox.intersection_area(cb)
                        > 0.5 * seg_bbox.area().max(f32::EPSILON)
            });
            let in_bar = bar_boxes.iter().any(|cb| {
                cy >= cb.y0 - 0.01 && cy <= cb.y1 + 0.01
            });
            let border_line = seg.x1 - seg.x0 > panel.width() * 0.7
                && (band_h_pt < 4.0
                    || seg.y0 <= panel.y0 + 0.012
                    || seg.y1 >= panel.y1 - 0.012);
            if seg.x1 - seg.x0 >= 0.025 && !in_crop && !in_bar
                && !border_line
                && cy > panel.y0 + 0.002 && cy < panel.y1 - 0.002 {
                segments.push(seg);
            }
        }
    }
    segments.sort_by(|a, b| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)));
    segments
}

/// Snap layout boxes to source ink. `page_h_pt` is the real page
/// height (font/pitch maths must not assume Letter).
pub fn snap_layout_to_ink(layout: &mut PageLayout, img: &RgbImage,
                          page_w_pt: f32, page_h_pt: f32) -> Vec<String> {
    let mut notes = Vec::new();
    if img.width() < 50 || img.height() < 50 { return notes; }

    // Section bars: filled colour bands, assigned in order.
    // Side-by-side bars share rows, so each colour band is
    // split into x segments by column projection within it.
    let mut bar_bands: Vec<Band> = Vec::new();
    for band in row_bands(img, 0.0, 1.0, is_coloured, 0.18, 0.002) {
        if !(0.02..=0.14).contains(&(band.y1 - band.y0)) { continue; }
        let (w, h) = (img.width(), img.height());
        let (y_lo, y_hi) = ((band.y0 * h as f32) as u32,
                            ((band.y1 * h as f32) as u32).min(h));
        let mut x = 0u32;
        while x < w {
            let col_hit = |x: u32| {
                let mut c = 0u32;
                let mut y = y_lo;
                while y < y_hi {
                    if is_coloured(img.get_pixel(x, y).0) { c += 1; }
                    y += 2;
                }
                c as f32 > (y_hi - y_lo) as f32 * 0.3
            };
            if !col_hit(x) { x += 2; continue; }
            let start = x;
            let mut gap = 0u32;
            while x < w {
                if col_hit(x) { gap = 0; } else {
                    gap += 2;
                    if gap > w / 50 { break; }
                }
                x += 2;
            }
            let end = x.saturating_sub(gap);
            if (end - start) as f32 / w as f32 > 0.18 {
                bar_bands.push(Band {
                    y0: band.y0, y1: band.y1,
                    x0: start as f32 / w as f32,
                    x1: end as f32 / w as f32,
                });
            }
        }
    }
    let bar_idx: Vec<usize> = layout.blocks.iter().enumerate()
        .filter(|(_, b)| b.kind == BlockKind::SectionBar)
        .map(|(i, _)| i).collect();
    if !bar_bands.is_empty() && bar_bands.len() >= bar_idx.len() {
        // Pair each bar with the nearest band by centre distance.
        let mut used = vec![false; bar_bands.len()];
        for &bi in &bar_idx {
            let c = layout.blocks[bi].bbox;
            let (cx, cy) = ((c.x0 + c.x1) / 2.0, (c.y0 + c.y1) / 2.0);
            let best = bar_bands.iter().enumerate()
                .filter(|(i, _)| !used[*i])
                .min_by_key(|(_, b)| {
                    let d = ((b.x0 + b.x1) / 2.0 - cx).powi(2)
                        + ((b.y0 + b.y1) / 2.0 - cy).powi(2);
                    (d * 1e6) as i64
                });
            if let Some((i, b)) = best {
                used[i] = true;
                let old = layout.blocks[bi].bbox;
                layout.blocks[bi].bbox = BBox { x0: b.x0, y0: b.y0, x1: b.x1, y1: b.y1 };
                if (old.x0 - b.x0).abs() > 0.02 || (old.y0 - b.y0).abs() > 0.02 {
                    notes.push(format!(
                        "ink-snap: section_bar {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}]",
                        old.x0, old.y0, old.x1, old.y1, b.x0, b.y0, b.x1, b.y1));
                }
            }
        }
    }

    // Boxes: nearest enclosing rectangle from long border lines.
    let vlines = line_positions(img, true, 0.28);
    let hlines = line_positions(img, false, 0.18);
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        if block.kind != BlockKind::Box { continue; }
        let c = block.bbox;
        let (cx, cy) = ((c.x0 + c.x1) / 2.0, (c.y0 + c.y1) / 2.0);
        let left = vlines.iter().filter(|&&x| x < cx).max_by(|a, b| a.total_cmp(b));
        let right = vlines.iter().filter(|&&x| x > cx).min_by(|a, b| a.total_cmp(b));
        let top = hlines.iter().filter(|&&y| y < cy).max_by(|a, b| a.total_cmp(b));
        let bottom = hlines.iter().filter(|&&y| y > cy).min_by(|a, b| a.total_cmp(b));
        if let (Some(&x0), Some(&x1), Some(&y0), Some(&y1)) = (left, right, top, bottom) {
            if x1 - x0 > 0.08 && y1 - y0 > 0.08 {
                if (c.x0 - x0).abs() > 0.015 || (c.x1 - x1).abs() > 0.015
                    || (c.y0 - y0).abs() > 0.015 || (c.y1 - y1).abs() > 0.015 {
                    notes.push(format!(
                        "ink-snap: box {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{x0:.3},{y0:.3},{x1:.3},{y1:.3}]",
                        c.x0, c.y0, c.x1, c.y1));
                }
                block.bbox = BBox { x0, y0, x1, y1 };
            }
        }
    }

    // Diagrams/images: nearest sizeable ink component that is not
    // a bar/box frame (those span most of the page).
    let comps: Vec<(BBox, usize, usize)> = ink_components(img).into_iter()
        .filter(|(b, _, _)| b.area() > 0.0015 && b.area() < 0.22
            && b.width() < 0.62 && b.height() < 0.62
            // Long thin components are panel borders / rules,
            // never artwork: snapping a diagram to the panel's
            // bottom border drew a green line as a "diagram".
            && !(b.width() > 0.25 && b.height() < 0.02)
            && !(b.height() > 0.25 && b.width() < 0.02))
        .collect();
    let mut used_comp = vec![false; comps.len()];
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        if !matches!(block.kind, BlockKind::Diagram | BlockKind::Image) { continue; }
        let c = block.bbox;
        let (cx, cy) = ((c.x0 + c.x1) / 2.0, (c.y0 + c.y1) / 2.0);
        let best = comps.iter().enumerate()
            .filter(|(i, _)| !used_comp[*i])
            .filter(|(_, (b, _, _))| {
                let (bcx, bcy) = ((b.x0 + b.x1) / 2.0, (b.y0 + b.y1) / 2.0);
                c.intersection_area(b) > 0.3 * b.area().max(f32::EPSILON)
                    || (bcx >= c.x0 - 0.10 && bcx <= c.x1 + 0.10
                        && bcy >= c.y0 - 0.10 && bcy <= c.y1 + 0.10)
            })
            .map(|(i, (b, _, _))| {
                let d = ((b.x0 + b.x1) / 2.0 - cx).powi(2)
                    + ((b.y0 + b.y1) / 2.0 - cy).powi(2);
                (i, d - c.intersection_area(b))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, score)) = best {
            if score < 0.09 {
                used_comp[i] = true;
                let b = comps[i].0;
                if (c.x0 - b.x0).abs() > 0.02 || (c.y0 - b.y0).abs() > 0.02
                    || (c.x1 - b.x1).abs() > 0.02 || (c.y1 - b.y1).abs() > 0.02 {
                    notes.push(format!(
                        "ink-snap: {} {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}]",
                        block.kind.as_str(), c.x0, c.y0, c.x1, c.y1,
                        b.x0, b.y0, b.x1, b.y1));
                }
                block.bbox = b;
            }
        }
    }

    // Panel border colour from source ink: a flattened panel
    // gets its real (e.g. rounded green) border, never a
    // default black grid.
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        if block.kind != BlockKind::Box { continue; }
        if !block.from_panel_table && block.stroke.is_some() { continue; }
        if let Some(colour) = sample_border_colour(img, block.bbox) {
            let differs = block.stroke.map(|s| {
                (s.0 - colour.0).abs() + (s.1 - colour.1).abs()
                    + (s.2 - colour.2).abs() > 0.25
            }).unwrap_or(true);
            if differs {
                notes.push(format!(
                    "ink-snap: panel box {bi} border colour sampled from source ink (#{:02x}{:02x}{:02x})",
                    (colour.0 * 255.0) as u8, (colour.1 * 255.0) as u8,
                    (colour.2 * 255.0) as u8));
            }
            block.stroke = Some(colour);
        } else if block.from_panel_table {
            notes.push(format!(
                "warning: panel box {bi} border colour could not be sampled from source ink"));
        }
    }

    // Diagram crop sanity: a huge diagram box that crosses a
    // panel border, covers text, or contains almost no artwork
    // component of its own is a wrong crop (it drew vertical
    // panel-border lines and duplicated caption text). Re-snap
    // it to the largest unclaimed coloured artwork component
    // on the page (the small heart the model boxed wrongly);
    // with no such component, drop it with a warning rather
    // than paint a wrong crop over the text.
    {
        let panel_boxes: Vec<BBox> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::Box && b.from_panel_table)
            .map(|b| b.bbox).collect();
        let mut drop_diagram = vec![false; layout.blocks.len()];
        for bi in 0..layout.blocks.len() {
            let block = &layout.blocks[bi];
            if !matches!(block.kind, BlockKind::Diagram | BlockKind::Image) {
                continue;
            }
            let c = block.bbox;
            if c.area() <= 0.03 { continue; }
            let crosses_panel = panel_boxes.iter().any(|p| {
                c.intersection_area(p) > 0.0
                    && !(c.x0 >= p.x0 - 0.02 && c.x1 <= p.x1 + 0.02
                        && c.y0 >= p.y0 - 0.02 && c.y1 <= p.y1 + 0.02)
                    && !(p.x0 >= c.x0 && p.x1 <= c.x1
                        && p.y0 >= c.y0 && p.y1 <= c.y1)
            });
            let covers_text = layout.blocks.iter().enumerate().any(|(ti, t)| {
                ti != bi && t.kind == BlockKind::Text && !t.from_panel_table
                    && c.intersection_area(&t.bbox)
                        > 0.3 * t.bbox.area().max(f32::EPSILON)
            });
            let mut union: Option<BBox> = None;
            for (comp, _, _) in comps.iter() {
                let (cx, cy) = ((comp.x0 + comp.x1) / 2.0, (comp.y0 + comp.y1) / 2.0);
                if cx >= c.x0 && cx <= c.x1 && cy >= c.y0 && cy <= c.y1 {
                    union = Some(match union {
                        None => *comp,
                        Some(u) => BBox {
                            x0: u.x0.min(comp.x0), y0: u.y0.min(comp.y0),
                            x1: u.x1.max(comp.x1), y1: u.y1.max(comp.y1),
                        },
                    });
                }
            }
            let sparse = c.area() > 0.05
                && union.map(|u| u.area() < 0.20 * c.area()).unwrap_or(true);
            if !crosses_panel && !covers_text && !sparse { continue; }
            // Rescue candidate: unclaimed coloured artwork.
            let other_crops: Vec<BBox> = layout.blocks.iter().enumerate()
                .filter(|(i, b)| *i != bi && b.kind.is_crop())
                .map(|(_, b)| b.bbox).collect();
            let bar_boxes: Vec<BBox> = layout.blocks.iter()
                .filter(|b| b.kind == BlockKind::SectionBar)
                .map(|b| b.bbox).collect();
            let candidate = comps.iter().enumerate()
                .filter(|(i, _)| !used_comp[*i])
                .filter(|(_, (comp, count, coloured))| {
                    let (cx, cy) = ((comp.x0 + comp.x1) / 2.0,
                                    (comp.y0 + comp.y1) / 2.0);
                    comp.width() >= 0.02 && comp.width() <= 0.30
                        && comp.height() >= 0.02 && comp.height() <= 0.30
                        && comp.area() >= 0.0008 && comp.area() <= 0.04
                        && *count > 0
                        && *coloured as f32 / *count as f32 > 0.35
                        && !other_crops.iter().any(|o| {
                            cx >= o.x0 - 0.08 && cx <= o.x1 + 0.08
                                && cy >= o.y0 - 0.08 && cy <= o.y1 + 0.08
                        })
                        && !bar_boxes.iter().any(|o| {
                            cx >= o.x0 && cx <= o.x1 && cy >= o.y0 && cy <= o.y1
                        })
                })
                .max_by_key(|(_, (_, count, _))| *count);
            match candidate {
                Some((ci, (comp, _, _))) => {
                    used_comp[ci] = true;
                    let pad_x = comp.width() * 0.08;
                    let pad_y = comp.height() * 0.08;
                    let new_bbox = BBox {
                        x0: (comp.x0 - pad_x).max(0.0),
                        y0: (comp.y0 - pad_y).max(0.0),
                        x1: (comp.x1 + pad_x).min(1.0),
                        y1: (comp.y1 + pad_y).min(1.0),
                    };
                    notes.push(format!(
                        "ink-snap: diagram {bi} huge crop [{:.3},{:.3},{:.3},{:.3}] overlapped panel/text; re-snapped to unclaimed artwork component [{:.3},{:.3},{:.3},{:.3}]",
                        c.x0, c.y0, c.x1, c.y1,
                        new_bbox.x0, new_bbox.y0, new_bbox.x1, new_bbox.y1));
                    layout.blocks[bi].bbox = new_bbox;
                }
                None => {
                    drop_diagram[bi] = true;
                    notes.push(format!(
                        "warning: dropped huge diagram {bi} [{:.3},{:.3},{:.3},{:.3}] overlapping panel/text; no artwork component found to re-snap to",
                        c.x0, c.y0, c.x1, c.y1));
                }
            }
        }
        if drop_diagram.iter().any(|d| *d) {
            let mut idx = 0;
            layout.blocks.retain(|_| {
                let keep = !drop_diagram[idx];
                idx += 1;
                keep
            });
        }
    }

    // Panel cell text onto real ink line segments. Flattened
    // cell bboxes are the model's invented grid; the source
    // ink knows where captions, headings and prose lines
    // actually sit inside each panel. Segments are dark/
    // coloured text-ink row bands inside the panel, split by
    // horizontal gaps (side-by-side captions), excluding
    // artwork and bars; cell texts consume them in reading
    // order, distributed by estimated wrapped line count.
    {
        let panel_idx: Vec<usize> = layout.blocks.iter().enumerate()
            .filter(|(_, b)| b.kind == BlockKind::Box && b.from_panel_table)
            .map(|(i, _)| i).collect();
        for &pi in &panel_idx {
            let panel = layout.blocks[pi].bbox;
            let text_idx: Vec<usize> = layout.blocks.iter().enumerate()
                .filter(|(_, b)| b.kind == BlockKind::Text
                    && b.from_panel_table && !b.obscured
                    && !b.text.trim().is_empty())
                .filter(|(_, b)| {
                    let (cx, cy) = ((b.bbox.x0 + b.bbox.x1) / 2.0,
                                    (b.bbox.y0 + b.bbox.y1) / 2.0);
                    cx >= panel.x0 - 0.02 && cx <= panel.x1 + 0.02
                        && cy >= panel.y0 - 0.02 && cy <= panel.y1 + 0.02
                })
                .map(|(i, _)| i).collect();
            if text_idx.is_empty() { continue; }
            let crop_boxes: Vec<BBox> = layout.blocks.iter()
                .filter(|b| b.kind.is_crop()).map(|b| b.bbox).collect();
            let bar_boxes: Vec<BBox> = layout.blocks.iter()
                .filter(|b| b.kind == BlockKind::SectionBar)
                .map(|b| b.bbox).collect();
            // Dark-ink bands separate printed lines cleanly
            // (coloured artwork/borders do not merge them);
            // fall back to any text ink for pale headings.
            let mut segments = panel_text_segments(
                img, panel, &crop_boxes, &bar_boxes, page_h_pt, is_dark);
            if segments.len() < text_idx.len() {
                segments = panel_text_segments(
                    img, panel, &crop_boxes, &bar_boxes, page_h_pt,
                    is_text_ink);
            }
            if std::env::var("PT_SNAP_DEBUG").is_ok() {
                eprintln!("snap-debug panel [{:.3},{:.3},{:.3},{:.3}] {} segment(s): {:?}",
                    panel.x0, panel.y0, panel.x1, panel.y1, segments.len(),
                    segments.iter().map(|s| (format!("{:.3}", s.x0),
                        format!("{:.3}", s.y0), format!("{:.3}", s.x1),
                        format!("{:.3}", s.y1))).collect::<Vec<_>>());
            }
            if segments.len() < text_idx.len() {
                notes.push(format!(
                    "warning: panel text ink-snap found {} ink segment(s) for {} cell text block(s); cell positions kept",
                    segments.len(), text_idx.len()));
                continue;
            }
            // Estimated wrapped lines per cell text.
            let inner_w_pt = (panel.width() - 0.03) * page_w_pt;
            let est_lines: Vec<usize> = text_idx.iter().map(|&bi| {
                let b = &layout.blocks[bi];
                let font = b.font_size_pt.unwrap_or(11.0).max(6.0);
                let chars_per_line = (inner_w_pt / (font * 0.50)).max(8.0);
                // Sentences often start new printed lines even
                // when the model omitted the line breaks, so
                // estimate per sentence, not per paragraph.
                b.text.lines().map(|line| {
                    let mut est = 0usize;
                    let mut sentence = String::new();
                    for ch in line.chars() {
                        sentence.push(ch);
                        if matches!(ch, '.' | '!' | '?') {
                            est += ((sentence.chars().count() as f32
                                / chars_per_line).ceil() as usize).max(1);
                            sentence = String::new();
                        }
                    }
                    if !sentence.trim().is_empty() {
                        est += ((sentence.chars().count() as f32
                            / chars_per_line).ceil() as usize).max(1);
                    }
                    est.max(1)
                }).sum::<usize>().max(1)
            }).collect();
            // Assign segments to cell texts by dynamic
            // programming: cost is squared deviation from the
            // estimated line count, with a bonus for block
            // boundaries at large vertical gaps (paragraph /
            // heading breaks) and a penalty for boundaries at
            // ordinary line pitch. Same-band boundaries
            // (side-by-side captions) are neutral. This keeps
            // a heading with its prose group even when the
            // prose line estimate is off by one.
            let lines_per: Vec<usize> = {
                let nb = text_idx.len();
                let ns = segments.len();
                let mut tops: Vec<f32> = segments.windows(2)
                    .map(|w| w[1].y0 - w[0].y0)
                    .filter(|p| *p > 0.005).collect();
                tops.sort_by(|a, b| a.total_cmp(b));
                let median_top = if tops.is_empty() { 0.033 }
                    else { tops[tops.len() / 2] };
                let boundary_cost = |s: usize| -> f32 {
                    if s == 0 { return 0.0; }
                    let gap = segments[s].y0 - segments[s - 1].y0;
                    if gap > median_top * 1.6 { -2.5 }
                    else if gap < median_top * 0.5 { 0.0 }
                    else { 1.0 }
                };
                // dp[b][s] = min cost assigning first b blocks
                // to first s segments; choice[b][s] = segments
                // taken by block b-1.
                let inf = f32::INFINITY;
                let mut dp = vec![vec![inf; ns + 1]; nb + 1];
                let mut choice = vec![vec![0usize; ns + 1]; nb + 1];
                dp[0][0] = 0.0;
                for b in 1..=nb {
                    for s in b..=ns - (nb - b) {
                        let mut best = inf;
                        let mut best_k = 1usize;
                        for k in 1..=(s - (b - 1)) {
                            let prev = dp[b - 1][s - k];
                            if !prev.is_finite() { continue; }
                            let dev = k as f32 - est_lines[b - 1] as f32;
                            // A heading/caption (est 1) swallowing
                            // a prose line is worse than prose
                            // taking one segment too many.
                            let heading_penalty = if est_lines[b - 1] == 1
                                && k > 1 {
                                2.0 * (k - 1) as f32
                            } else { 0.0 };
                            let cost = prev + dev * dev + heading_penalty
                                + boundary_cost(s - k);
                            if cost < best {
                                best = cost;
                                best_k = k;
                            }
                        }
                        dp[b][s] = best;
                        choice[b][s] = best_k;
                    }
                }
                let mut lines = vec![1usize; nb];
                let mut s = ns;
                for b in (1..=nb).rev() {
                    let k = choice[b][s].max(1);
                    lines[b - 1] = k;
                    s -= k;
                }
                lines
            };
            // Median segment pitch for font sizing.
            let mut pitches: Vec<f32> = segments.windows(2)
                .map(|w| (w[1].y0 - w[0].y0) * page_h_pt)
                .filter(|p| *p > 6.0 && *p < 40.0).collect();
            pitches.sort_by(|a, b| a.total_cmp(b));
            let median_pitch_pt = if pitches.is_empty() { 13.0 }
                else { pitches[pitches.len() / 2] };
            let mut si = 0usize;
            for (ti, &bi) in text_idx.iter().enumerate() {
                let n = lines_per[ti];
                let segs = &segments[si..si + n];
                si += n;
                let first = segs[0];
                let last = segs[n - 1];
                let pitch = median_pitch_pt / page_h_pt;
                let x0 = segs.iter().map(|s| s.x0).fold(f32::MAX, f32::min);
                let x1 = segs.iter().map(|s| s.x1).fold(0.0f32, f32::max);
                let old = layout.blocks[bi].bbox;
                let new_bbox = BBox {
                    x0: x0.max(panel.x0 + 0.002),
                    x1: (x1 + 0.004).min(panel.x1 - 0.002),
                    y0: (first.y0 - pitch * 0.15).max(panel.y0 + 0.002),
                    y1: (last.y1 + pitch * 0.25).min(panel.y1 - 0.002),
                };
                // Font from real pitch (multi-segment) or the
                // panel median pitch (single line).
                let font = if n >= 2 && last.y0 > first.y0 {
                    ((last.y0 - first.y0) * page_h_pt / (n - 1) as f32) / 1.22
                } else {
                    median_pitch_pt / 1.22
                }.clamp(6.0, 28.0);
                let orig_font = layout.blocks[bi].font_size_pt;
                layout.blocks[bi].font_size_pt = Some(match orig_font {
                    Some(of) => font.clamp(of * 0.7, of * 1.5),
                    None => font,
                });
                layout.blocks[bi].bbox = new_bbox;
                // Bullet + heading colour + bold from the ink.
                if n == 1 {
                    let seg_bbox = BBox { x0: first.x0, y0: first.y0,
                                          x1: first.x1, y1: first.y1 };
                    if !layout.blocks[bi].text.trim_start()
                            .starts_with(['\u{2022}', '\u{25cf}'])
                        && segment_starts_with_bullet(img, first) {
                        layout.blocks[bi].text =
                            format!("\u{25cf}{}", layout.blocks[bi].text.trim_start());
                        notes.push(format!(
                            "ink-snap: panel text {bi} printed bullet restored from source ink"));
                    }
                    if let Some((colour, share)) =
                        sample_text_colour(img, seg_bbox) {
                        if layout.blocks[bi].color.is_none() {
                            layout.blocks[bi].color = Some(colour);
                            notes.push(format!(
                                "ink-snap: panel text {bi} heading colour sampled from source ink ({:.0}% coloured ink)",
                                share * 100.0));
                        }
                    } else if !layout.blocks[bi].bold
                        && ink_density(img, seg_bbox) > 0.32 {
                        layout.blocks[bi].bold = true;
                        notes.push(format!(
                            "ink-snap: panel text {bi} bold from ink density"));
                    }
                }
                notes.push(format!(
                    "ink-snap: panel text {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}] ({n} ink segment(s))",
                    old.x0, old.y0, old.x1, old.y1,
                    new_bbox.x0, new_bbox.y0, new_bbox.x1, new_bbox.y1));
            }
        }
    }

    // Heading colour for ordinary text blocks the model left
    // colourless (or white): sample the ink in the tight bbox.
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        if block.kind != BlockKind::Text || block.obscured { continue; }
        if block.color.is_some() && !is_near_white(block.color) { continue; }
        if block.bbox.area() > 0.12 || block.text.chars().count() > 80 {
            continue;
        }
        if let Some((colour, share)) = sample_text_colour(img, block.bbox) {
            block.color = Some(colour);
            notes.push(format!(
                "ink-snap: text {bi} colour sampled from source ink ({:.0}% coloured ink)",
                share * 100.0));
        } else if is_near_white(block.color) {
            block.color = None;
        }
    }

    // Phantom rules: a rule with no continuous ink along it in
    // the source (table row lines the model invented across a
    // panel, panel-edge duplicates) is dropped, not drawn.
    {
        let panel_boxes: Vec<BBox> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::Box && b.from_panel_table)
            .map(|b| b.bbox).collect();
        let mut drop_rule = vec![false; layout.blocks.len()];
        for (bi, block) in layout.blocks.iter().enumerate() {
            if block.kind != BlockKind::Rule { continue; }
            let c = block.bbox;
            let horizontal = c.width() >= c.height();
            let edge_duplicate = panel_boxes.iter().any(|p| {
                if horizontal {
                    ((c.y0 + c.y1) / 2.0 - p.y0).abs() < 0.012
                        || ((c.y0 + c.y1) / 2.0 - p.y1).abs() < 0.012
                } else {
                    ((c.x0 + c.x1) / 2.0 - p.x0).abs() < 0.012
                        || ((c.x0 + c.x1) / 2.0 - p.x1).abs() < 0.012
                }
            });
            // Best ink fraction over small perpendicular offsets
            // (the model centre may miss a thin printed rule).
            let (iw, ih) = (img.width() as f32, img.height() as f32);
            let mut best = 0.0f32;
            for off in [-0.008f32, -0.004, 0.0, 0.004, 0.008] {
                let (mut ink, mut total) = (0u64, 0u64);
                let steps = 200;
                for s in 0..=steps {
                    let t = s as f32 / steps as f32;
                    let (fx, fy) = if horizontal {
                        (c.x0 + t * c.width(), (c.y0 + c.y1) / 2.0 + off)
                    } else {
                        ((c.x0 + c.x1) / 2.0 + off, c.y0 + t * c.height())
                    };
                    if fx < 0.0 || fx >= 1.0 || fy < 0.0 || fy >= 1.0 { continue; }
                    total += 1;
                    let p = img.get_pixel((fx * iw) as u32, (fy * ih) as u32).0;
                    if lum(p) < 215 || is_coloured(p) { ink += 1; }
                }
                if total > 0 {
                    best = best.max(ink as f32 / total as f32);
                }
            }
            let at_page_edge = (c.x0 <= 0.002 || c.x1 >= 0.998
                || c.y0 <= 0.002 || c.y1 >= 0.998)
                && c.width().max(c.height()) > 0.25;
            let edge_hugging = ((c.y0 + c.y1) / 2.0 > 0.996
                || (c.y0 + c.y1) / 2.0 < 0.004
                || (c.x0 + c.x1) / 2.0 > 0.996
                || (c.x0 + c.x1) / 2.0 < 0.004)
                && c.width().max(c.height()) > 0.25;
            if edge_duplicate || best < 0.30 || edge_hugging
                || (at_page_edge && best < 0.80) {
                drop_rule[bi] = true;
                notes.push(format!(
                    "ink-snap: dropped phantom rule {bi} [{:.3},{:.3},{:.3},{:.3}] (source ink along it {:.0}%)",
                    c.x0, c.y0, c.x1, c.y1, best * 100.0));
            }
        }
        if drop_rule.iter().any(|d| *d) {
            let mut idx = 0;
            layout.blocks.retain(|_| {
                let keep = !drop_rule[idx];
                idx += 1;
                keep
            });
        }
    }

    // Text clusters with impossible pitch: consecutive text
    // blocks in one column whose line pitch is far below their
    // font size are on an invented grid. Reassign them, in
    // order, to real dark-ink line bands in that column.
    // Column split at the widest low-ink vertical gutter.
    let gutter = {
        // Widest near-empty vertical strip in the middle of the
        // page by column ink projection.
        let (w, h) = (img.width(), img.height());
        let mut empty = vec![false; w as usize];
        for x in 0..w {
            let mut count = 0u32;
            let mut y = 0;
            while y < h {
                if is_ink_any(img.get_pixel(x, y).0) { count += 1; }
                y += 2;
            }
            empty[x as usize] = (count as f32) < h as f32 * 0.01;
        }
        let (mut best_mid, mut best_w) = (0.5f32, 0.0f32);
        let mut x = (w as f32 * 0.2) as usize;
        let x_end = (w as f32 * 0.8) as usize;
        while x < x_end {
            if !empty[x] { x += 1; continue; }
            let start = x;
            while x < x_end && empty[x] { x += 1; }
            let width = (x - start) as f32 / w as f32;
            if width > best_w {
                best_w = width;
                best_mid = (start + x) as f32 / 2.0 / w as f32;
            }
        }
        if best_w > 0.015 { Some(best_mid) } else { None }
    };
    let columns: Vec<(f32, f32)> = match gutter {
        Some(g) => vec![(0.0, g), (g, 1.0)],
        None => vec![(0.0, 1.0)],
    };
    for &(xa, xb) in &columns {
        // Text blocks whose centre sits in this column, in order.
        let mut idx: Vec<usize> = layout.blocks.iter().enumerate()
            .filter(|(_, b)| b.kind == BlockKind::Text && !b.obscured
                && !b.from_panel_table
                && !b.text.trim().is_empty())
            .filter(|(_, b)| {
                let cx = (b.bbox.x0 + b.bbox.x1) / 2.0;
                cx >= xa && cx < xb
            })
            .map(|(i, _)| i).collect();
        idx.sort_by(|&a, &b| layout.blocks[a].bbox.y0
            .total_cmp(&layout.blocks[b].bbox.y0));
        // Clusters of >=3 blocks with tight, uniform pitch.
        let mut clusters: Vec<Vec<usize>> = Vec::new();
        for &bi in &idx {
            let join = clusters.last().and_then(|c: &Vec<usize>| c.last())
                .map(|&prev| {
                    let (a, b) = (&layout.blocks[prev], &layout.blocks[bi]);
                    let pitch_pt = (b.bbox.y0 - a.bbox.y0) * page_h_pt;
                    let font = b.font_size_pt.or(a.font_size_pt).unwrap_or(10.0);
                    pitch_pt > 0.0 && pitch_pt < font * 1.05
                        && (a.bbox.x0 - b.bbox.x0).abs() < 0.05
                }).unwrap_or(false);
            if join { clusters.last_mut().unwrap().push(bi); }
            else { clusters.push(vec![bi]); }
        }
        for cluster in clusters.into_iter().filter(|c| c.len() >= 3) {
            // Estimated printed lines per block: explicit breaks,
            // else wrap estimate at the column text width.
            let col_w_pt = (xb - xa) * page_w_pt;
            let est_lines: Vec<usize> = cluster.iter().map(|&bi| {
                let b = &layout.blocks[bi];
                let explicit = b.text.lines().count();
                if explicit > 1 { return explicit; }
                let font = b.font_size_pt.unwrap_or(10.0);
                let text_w = b.text.chars().count() as f32 * font * 0.48;
                ((text_w / (col_w_pt * 0.86)).ceil() as usize).max(1)
            }).collect();
            let total_lines: usize = est_lines.iter().sum();
            // Real text bands in this column.
            let bands: Vec<Band> = row_bands(img, xa, xb, is_dark, 0.012, 0.0015)
                .into_iter()
                .filter(|b| {
                    let h_pt = (b.y1 - b.y0) * page_h_pt;
                    (4.0..=30.0).contains(&h_pt) && b.x1 - b.x0 > 0.03
                }).collect();
            if std::env::var("PT_SNAP_DEBUG").is_ok() {
                eprintln!("snap-debug col [{xa:.3},{xb:.3}] cluster {cluster:?} est {est_lines:?} total {total_lines} bands {} {:?}",
                    bands.len(), bands.iter().map(|b| (b.y0, b.y1)).collect::<Vec<_>>());
            }
            // Candidate bands: all text bands in the column
            // except those inside a section bar. When the
            // cluster is every text block in the column, it
            // owns all of them (estimated wrap counts are too
            // unreliable to choose a subsequence by); otherwise
            // bands after the previous non-cluster text block.
            let bar_ranges: Vec<(f32, f32)> = layout.blocks.iter()
                .filter(|b| b.kind == BlockKind::SectionBar)
                .map(|b| (b.bbox.y0, b.bbox.y1)).collect();
            let cluster_set: std::collections::HashSet<usize> =
                cluster.iter().copied().collect();
            let prev_y = idx.iter()
                .filter(|i| !cluster_set.contains(i))
                .map(|&i| layout.blocks[i].bbox.y1)
                .filter(|&y| y < layout.blocks[cluster[0]].bbox.y0 + 0.05)
                .fold(0.0f32, f32::max);
            let cand: Vec<&Band> = bands.iter()
                .filter(|b| !bar_ranges.iter()
                    .any(|&(y0, y1)| b.y0 >= y0 - 0.01 && b.y1 <= y1 + 0.01))
                .filter(|b| prev_y == 0.0 || b.y0 > prev_y)
                .collect();
            // Distribute candidate bands: one per block, extras
            // to the longest blocks (they wrapped to more lines).
            let (sub_owned, lines_per_block): (Vec<Band>, Vec<usize>) =
                if cand.len() >= cluster.len()
                    && cand.len() <= cluster.len() * 2 + 4 {
                    let mut lines = vec![1usize; cluster.len()];
                    let mut extra = cand.len() - cluster.len();
                    while extra > 0 {
                        let pick = (0..cluster.len()).max_by_key(|&ci| {
                            let chars = layout.blocks[cluster[ci]]
                                .text.chars().count();
                            chars / lines[ci]
                        }).unwrap();
                        lines[pick] += 1;
                        extra -= 1;
                    }
                    (cand.iter().map(|b| Band {
                        y0: b.y0, y1: b.y1, x0: b.x0, x1: b.x1,
                    }).collect(), lines)
                } else {
                    if bands.len() < total_lines { continue; }
                    let font = cluster.iter()
                        .filter_map(|&bi| layout.blocks[bi].font_size_pt)
                        .next().unwrap_or(10.0);
                    let mut best: Option<(f32, usize)> = None;
                    for start in 0..=(bands.len() - total_lines) {
                        let sub = &bands[start..start + total_lines];
                        let pitches: Vec<f32> = sub.windows(2)
                            .map(|w| (w[1].y0 - w[0].y0) * page_h_pt).collect();
                        if pitches.iter().any(|&p| p < font * 0.9 || p > font * 4.2) {
                            continue;
                        }
                        let mean = pitches.iter().sum::<f32>()
                            / pitches.len().max(1) as f32;
                        let var = pitches.iter()
                            .map(|p| (p - mean).powi(2)).sum::<f32>()
                            / pitches.len().max(1) as f32;
                        let band_h = sub.iter()
                            .map(|b| (b.y1 - b.y0) * page_h_pt)
                            .sum::<f32>() / sub.len() as f32;
                        let score = (var.sqrt() / mean.max(1.0)).min(0.6)
                            + ((band_h - font * 0.95).abs() / font) * 0.5;
                        if best.map_or(true, |(bs, _)| score < bs) {
                            best = Some((score, start));
                        }
                    }
                    let Some((score, start)) = best else { continue };
                    if score > 0.85 { continue; }
                    (bands[start..start + total_lines].iter().map(|b| Band {
                        y0: b.y0, y1: b.y1, x0: b.x0, x1: b.x1,
                    }).collect(), est_lines.clone())
                };
            let total_lines = sub_owned.len();
            let est_lines = lines_per_block;
            let sub = &sub_owned[..];
            let font = cluster.iter()
                .filter_map(|&bi| layout.blocks[bi].font_size_pt)
                .next().unwrap_or(10.0);
            let mut li = 0usize;
            for (ci, &bi) in cluster.iter().enumerate() {
                let n = est_lines[ci];
                let first = &sub[li];
                let last = &sub[li + n - 1];
                let pitch = if total_lines > 1 {
                    (sub[1].y0 - sub[0].y0).max(0.01)
                } else { (first.y1 - first.y0) * 1.3 };
                let old = layout.blocks[bi].bbox;
                let x0 = sub[li..li + n].iter().map(|b| b.x0)
                    .fold(f32::MAX, f32::min);
                let x1 = sub[li..li + n].iter().map(|b| b.x1)
                    .fold(0.0f32, f32::max);
                let (mut x0, mut x1) = (x0.max(0.002), x1.min(0.995));
                for b in layout.blocks.iter() {
                    if b.kind == BlockKind::Box
                        && old.x0 > b.bbox.x0 - 0.1 && old.x1 < b.bbox.x1 + 0.1 {
                        x0 = x0.max(b.bbox.x0 + 0.004);
                        x1 = x1.min(b.bbox.x1 - 0.004);
                    }
                }
                layout.blocks[bi].bbox = BBox {
                    x0, x1,
                    y0: (first.y0 - pitch * 0.18).max(0.0),
                    y1: (last.y1 + pitch * 0.30).min(1.0),
                };
                // Font from real band height (cap+ascender ink
                // is roughly 0.85em), bounded near the estimate.
                let band_h_pt = (first.y1 - first.y0) * page_h_pt;
                layout.blocks[bi].font_size_pt =
                    Some((band_h_pt / 0.85).clamp(font * 0.75, font * 1.6));
                notes.push(format!(
                    "ink-snap: text {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}] (invented-grid pitch, {n} line(s))",
                    old.x0, old.y0, old.x1, old.y1,
                    layout.blocks[bi].bbox.x0, layout.blocks[bi].bbox.y0,
                    layout.blocks[bi].bbox.x1, layout.blocks[bi].bbox.y1));
                li += n;
            }
        }
    }
    notes
}

#[cfg(test)]
mod snap_tests {
    use super::*;
    use crate::layout::parse_layout;
    use image::{Rgb, RgbImage};

    #[test]
    fn ink_snap_fixes_invented_grid() {
        // EONJOE-shaped page: 1200x800 (596x397pt), two cards,
        // green bars, bordered boxes, seal, right-column text
        // lines at real pitch; model layout on an invented grid.
        let mut img = RgbImage::from_pixel(1200, 800, Rgb([255, 255, 255]));
        let green = Rgb([140, 200, 60]);
        let black = Rgb([0, 0, 0]);
        let rect = |img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, c: Rgb<u8>| {
            for y in y0..y1 { for x in x0..x1 { img.put_pixel(x, y, c); } }
        };
        rect(&mut img, 30, 30, 580, 95, green);       // left bar
        rect(&mut img, 620, 30, 1160, 95, green);     // right bar
        // Box borders.
        for (x0, x1) in [(40u32, 580u32), (630, 1160)] {
            rect(&mut img, x0, 110, x1, 114, green);
            rect(&mut img, x0, 760, x1, 764, green);
            rect(&mut img, x0, 110, x0 + 4, 764, green);
            rect(&mut img, x1 - 4, 110, x1, 764, green);
        }
        rect(&mut img, 90, 150, 230, 300, green);     // seal
        // Right text lines: 8 lines, pitch 27px (~13pt), h 20px.
        for i in 0..8u32 {
            rect(&mut img, 660, 170 + i * 27, 1120, 190 + i * 27, black);
        }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[100,35,596,100],"text":"Instructions","fill":"#66cc66"},
          {"kind":"section_bar","bbox":[700,35,1000,100],"text":"Warranty","fill":"#66cc66"},
          {"kind":"box","bbox":[100,100,596,996],"stroke":"#66cc66"},
          {"kind":"box","bbox":[700,100,1000,996],"stroke":"#66cc66"},
          {"kind":"diagram","bbox":[40,10,359,389]},
          {"kind":"text","bbox":[700,100,1000,115],"text":"Thank you for choosing us today","font_size_pt":10},
          {"kind":"text","bbox":[700,115,1000,130],"text":"Important notice about glass care","font_size_pt":10},
          {"kind":"text","bbox":[700,130,1000,145],"text":"Glass products are fragile please","font_size_pt":10},
          {"kind":"text","bbox":[700,145,1000,160],"text":"handle with care and contact us","font_size_pt":10},
          {"kind":"text","bbox":[700,160,1000,175],"text":"We guarantee satisfaction always","font_size_pt":10},
          {"kind":"text","bbox":[700,175,1000,190],"text":"Product replacement refund policy","font_size_pt":10},
          {"kind":"text","bbox":[700,190,1000,205],"text":"If damaged within six months","font_size_pt":10},
          {"kind":"text","bbox":[700,205,1000,220],"text":"Thank you for your support team","font_size_pt":10}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 596.0, 397.0);
        assert!(!notes.is_empty(), "expected snap notes");
        // Bars snapped to real extents.
        assert!(l.blocks[0].bbox.x0 < 0.05, "{:?}", l.blocks[0].bbox);
        assert!(l.blocks[1].bbox.x0 > 0.48 && l.blocks[1].bbox.x0 < 0.55,
            "{:?}", l.blocks[1].bbox);
        // Boxes snapped to borders.
        assert!(l.blocks[2].bbox.x0 < 0.05 && l.blocks[2].bbox.x1 < 0.52,
            "{:?}", l.blocks[2].bbox);
        assert!(l.blocks[3].bbox.x0 > 0.50 && l.blocks[3].bbox.x0 < 0.55,
            "{:?}", l.blocks[3].bbox);
        // Seal snapped to component.
        assert!(l.blocks[4].bbox.x0 > 0.05 && l.blocks[4].bbox.x1 < 0.22,
            "{:?}", l.blocks[4].bbox);
        // Text lines on real bands: first near y=170/800, pitch real.
        let t0 = l.blocks[5].bbox;
        let t1 = l.blocks[6].bbox;
        assert!(t0.y0 > 0.17 && t0.y0 < 0.24, "{t0:?}");
        assert!((t1.y0 - t0.y0) * 397.0 > 10.0, "pitch {:?} {:?}", t0, t1);
        assert!(t0.x0 > 0.52 && t0.x0 < 0.58, "{t0:?}");
        assert!(l.blocks[5].font_size_pt.unwrap() > 10.0);
    }

    #[test]
    fn panel_snap_bullet_heading_heart_and_phantom_rule() {
        // Synthetic bundle-shaped page: green panels, caption
        // under a seal, bullet + red heading, prose lines,
        // pink heart artwork, huge wrong diagram, phantom rule.
        let mut img = RgbImage::from_pixel(1200, 800, Rgb([255, 255, 255]));
        let green = Rgb([140, 200, 60]);
        let black = Rgb([0, 0, 0]);
        let red = Rgb([220, 60, 50]);
        let pink = Rgb([240, 150, 190]);
        let rect = |img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, c: Rgb<u8>| {
            for y in y0..y1 { for x in x0..x1 { img.put_pixel(x, y, c); } }
        };
        for (x0, x1) in [(40u32, 580u32), (630, 1160)] {
            rect(&mut img, x0, 110, x1, 114, green);
            rect(&mut img, x0, 760, x1, 764, green);
            rect(&mut img, x0, 110, x0 + 4, 764, green);
            rect(&mut img, x1 - 4, 110, x1, 764, green);
        }
        rect(&mut img, 90, 150, 230, 300, green);      // seal
        // Text lines as word dashes (solid bars would look
        // like border lines to the box snap).
        let text_line = |img: &mut RgbImage, x0: u32, x1: u32,
                         y: u32, c: Rgb<u8>| {
            let mut x = x0;
            while x < x1 {
                rect(img, x, y, (x + 40).min(x1), y + 15, c);
                x += 55;
            }
        };
        text_line(&mut img, 90, 240, 330, black);      // caption
        text_line(&mut img, 60, 550, 600, black);      // prose
        text_line(&mut img, 60, 550, 630, black);
        rect(&mut img, 640, 168, 655, 187, black);     // bullet
        text_line(&mut img, 660, 850, 170, red);       // red heading
        text_line(&mut img, 660, 1120, 210, black);    // prose
        text_line(&mut img, 660, 1120, 240, black);
        text_line(&mut img, 660, 1120, 270, black);
        rect(&mut img, 1050, 650, 1130, 720, pink);    // heart
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"table","bbox":[33,137,483,955],"font_size_pt":12,"rows":[
            ["Caption here"],
            ["Long prose sentence that keeps going and going with many words to wrap across the panel width for sure."]]},
          {"kind":"table","bbox":[525,137,967,955],"font_size_pt":12,"rows":[
            ["Important Notice:"],
            ["Glass products are fragile and need careful handling at all times during shipping and storage."]]},
          {"kind":"diagram","bbox":[75,187,192,375]},
          {"kind":"diagram","bbox":[280,570,540,890]},
          {"kind":"rule","bbox":[33,875,483,877]}
        ]}"#).unwrap();
        let mut notes = repair_layout_page(&mut l, 397.0);
        notes.extend(snap_layout_to_ink(&mut l, &img, 596.0, 397.0));
        notes.extend(repair_layout_page(&mut l, 397.0));
        assert_eq!(l.count(BlockKind::Table), 0, "{notes:?}");
        assert_eq!(l.count(BlockKind::Rule), 0, "phantom rule: {notes:?}");
        let caption = l.blocks.iter().find(|b| b.text == "Caption here").unwrap();
        assert!(caption.bbox.y0 > 0.38 && caption.bbox.y0 < 0.46,
            "caption under seal: {:?}", caption.bbox);
        let heading = l.blocks.iter()
            .find(|b| b.text.contains("Important Notice")).unwrap();
        assert!(heading.text.starts_with('\u{25cf}'), "bullet: {:?}", heading.text);
        let hc = heading.color.expect("heading colour sampled");
        assert!(hc.0 > 0.6 && hc.1 < 0.45, "red heading: {hc:?}");
        let heart = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Diagram)
            .find(|b| b.bbox.x0 > 0.80)
            .expect("huge diagram re-snapped to heart");
        assert!(heart.bbox.y0 > 0.75, "heart: {:?}", heart.bbox);
        for b in l.blocks.iter().filter(|b| b.kind == BlockKind::Box) {
            let stroke = b.stroke.expect("border colour sampled");
            assert!(stroke.1 > stroke.0, "green border: {stroke:?}");
        }
    }
}

#[cfg(test)]
mod snap_real {
    use super::*;
    use crate::layout::parse_layout;
    /// Manual check against a real page raster:
    /// PT_SNAP_IMG=/tmp/eon-1.png cargo test snap_real -- --ignored --nocapture
    #[test]
    #[ignore]
    fn snap_real_page() {
        let path = std::env::var("PT_SNAP_IMG").unwrap();
        let img = image::open(&path).unwrap().to_rgb8();
        // EONJOE layout exactly as logged 2026-12-23.
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[100,35,596,100],"text":"Instructions for Use","fill":"#66cc66"},
          {"kind":"box","bbox":[100,100,596,996],"stroke":"#66cc66"},
          {"kind":"diagram","bbox":[40,10,359,389]},
          {"kind":"diagram","bbox":[240,10,656,389]},
          {"kind":"text","bbox":[100,300,596,315],"text":"Dishwasher safe","font_size_pt":10},
          {"kind":"diagram","bbox":[100,315,299,414]},
          {"kind":"diagram","bbox":[300,315,596,414]},
          {"kind":"text","bbox":[100,415,596,430],"text":"Fridge safe","font_size_pt":10},
          {"kind":"diagram","bbox":[100,430,299,529],"text":"Prohibit microwave heating"},
          {"kind":"diagram","bbox":[285,407,611,552],"text":"Prohibition freezing"},
          {"kind":"text","bbox":[100,530,596,545],"text":"Prohibit microwave heating","font_size_pt":10},
          {"kind":"text","bbox":[100,545,596,560],"text":"Prohibition freezing","font_size_pt":10},
          {"kind":"text","bbox":[100,560,596,575],"text":"To extend the lifespan of the glass jar, please avoid using it in sudden temperature changes.","font_size_pt":10},
          {"kind":"text","bbox":[100,575,596,590],"text":"The optimal temperature range is 5C to 80C;","font_size_pt":10},
          {"kind":"text","bbox":[100,590,596,605],"text":"otherwise, it may cause the jar to break.","font_size_pt":10},
          {"kind":"section_bar","bbox":[700,35,1000,100],"text":"EONJOE Product Warranty Card","fill":"#66cc66"},
          {"kind":"box","bbox":[700,100,1000,996],"stroke":"#66cc66"},
          {"kind":"text","bbox":[700,100,1000,115],"text":"Thank you for choosing EONJOE!","font_size_pt":10},
          {"kind":"text","bbox":[700,115,1000,130],"text":"Important Notice:","font_size_pt":10},
          {"kind":"text","bbox":[700,130,1000,145],"text":"Glass products are fragile, please handle with care.","font_size_pt":10},
          {"kind":"text","bbox":[700,145,1000,160],"text":"If you receive damaged items or any product defects caused by any reason, please","font_size_pt":10},
          {"kind":"text","bbox":[700,160,1000,175],"text":"contact us through Amazon immediately.","font_size_pt":10},
          {"kind":"text","bbox":[700,175,1000,190],"text":"We guarantee 100% satisfaction and will provide you with a satisfactory solution.","font_size_pt":10},
          {"kind":"text","bbox":[700,190,1000,205],"text":"Product replacement/refund policy:","font_size_pt":10},
          {"kind":"text","bbox":[700,205,1000,220],"text":"If your product is intact but damaged within six months of purchase,","font_size_pt":10},
          {"kind":"text","bbox":[700,220,1000,235],"text":"You can still contact us for replacement or refund.","font_size_pt":10},
          {"kind":"text","bbox":[700,235,1000,250],"text":"Thank you for your understanding and support!","font_size_pt":10},
          {"kind":"text","bbox":[700,250,1000,265],"text":"EONJOE Team/Sincere Greetings","font_size_pt":10}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 596.0, 397.0);
        for n in &notes { println!("{n}"); }
        for (i, b) in l.blocks.iter().enumerate() {
            println!("{i} {} [{:.3},{:.3},{:.3},{:.3}] font {:?} {}",
                b.kind.as_str(), b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1,
                b.font_size_pt, b.text.chars().take(40).collect::<String>());
        }
    }
    /// Training-bundle replica (panel tables with cells,
    /// duplicate caption, huge diagram, phantom rules) against
    /// the real source raster:
    /// PT_SNAP_IMG=/tmp/pt-src-1.png cargo test snap_bundle -- --ignored --nocapture
    #[test]
    #[ignore]
    fn snap_bundle_panel_tables() {
        let path = std::env::var("PT_SNAP_IMG").unwrap();
        let img = image::open(&path).unwrap().to_rgb8();
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[0,30,596,130],"text":"Instructions for Use","fill":"#7ac74f","color":"#ffffff","shape":"ribbon"},
          {"kind":"section_bar","bbox":[601,30,1000,130],"text":"EONJOE Product Warranty Card","fill":"#7ac74f","color":"#ffffff","shape":"ribbon"},
          {"kind":"table","bbox":[0,130,596,997],"font_size_pt":12,"rows":[
            ["Dishwasher safe","Fridge safe"],
            ["Prohibit microwave heating","Prohibition freezing"],
            ["To extend the lifespan of the glass jar, please avoid using it in sudden temperature changes. The optimal temperature range is 5°C to 80°C; otherwise, it may cause the jar to break.",""]]},
          {"kind":"table","bbox":[601,130,1000,997],"font_size_pt":12,"rows":[
            ["Thank you for choosing EONJOE!","",""],
            ["Important Notice:","Glass products are fragile, please handle with care. If you receive damaged items or any product defects caused by any reason, please contact us through Amazon immediately. We guarantee 100% satisfaction and will provide you with a satisfactory solution.",""],
            ["Product replacement/refund policy:","If your product is intact but damaged within six months of purchase, You can still contact us for replacement or refund. Thank you for your understanding and support!",""],
            ["EONJOE Team/Sincere Greetings","",""]]},
          {"kind":"diagram","bbox":[100,180,240,320]},
          {"kind":"diagram","bbox":[340,180,480,320]},
          {"kind":"badge","bbox":[100,520,240,660],"text":"Prohibit microwave heating","fill":"#ffffff","color":"#ffffff"},
          {"kind":"diagram","bbox":[340,520,480,660],"text":"Prohibition freezing"},
          {"kind":"badge","bbox":[100,660,240,800],"text":"SAFE","fill":"#cc3333"},
          {"kind":"diagram","bbox":[280,570,540,890],"font_size_pt":12},
          {"kind":"rule","bbox":[0,799,596,801]},
          {"kind":"rule","bbox":[601,799,1000,801]},
          {"kind":"rule","bbox":[0,997,596,1000]},
          {"kind":"rule","bbox":[601,997,1000,1000]}
        ]}"##).unwrap();
        let mut notes = repair_layout_page(&mut l, 397.0);
        notes.extend(snap_layout_to_ink(&mut l, &img, 596.0, 397.0));
        notes.extend(repair_layout_page(&mut l, 397.0));
        for n in &notes { println!("{n}"); }
        for (i, b) in l.blocks.iter().enumerate() {
            println!("{i} {} [{:.3},{:.3},{:.3},{:.3}] font {:?} color {:?} stroke {:?} bold {} {}",
                b.kind.as_str(), b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1,
                b.font_size_pt, b.color, b.stroke, b.bold,
                b.text.chars().take(50).collect::<String>());
        }
        assert_eq!(l.count(BlockKind::Table), 0, "panel tables flattened");
        assert_eq!(l.count(BlockKind::Box), 2);
        let texts: Vec<&str> = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Text)
            .map(|b| b.text.as_str()).collect();
        assert_eq!(texts.iter().filter(|t| t.contains("Prohibit microwave")).count(), 1,
            "duplicate caption kept once: {texts:?}");
        assert_eq!(texts.iter().filter(|t| t.contains("Prohibition freezing")).count(), 1);
        let caption = l.blocks.iter()
            .find(|b| b.text == "Dishwasher safe").unwrap();
        assert!(caption.bbox.y0 > 0.38 && caption.bbox.y0 < 0.46,
            "caption under seal: {:?}", caption.bbox);
        let heading = l.blocks.iter()
            .find(|b| b.text.contains("Important Notice")).unwrap();
        assert!(heading.text.starts_with('\u{25cf}'), "bullet: {:?}", heading.text);
        let hc = heading.color.expect("heading colour sampled");
        assert!(hc.0 > 0.6 && hc.1 < 0.45, "red heading: {hc:?}");
        let heart = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Diagram)
            .find(|b| b.bbox.x0 > 0.80)
            .expect("huge diagram re-snapped to heart artwork");
        assert!(heart.bbox.y0 > 0.75, "heart: {:?}", heart.bbox);
        for b in l.blocks.iter().filter(|b| b.kind == BlockKind::Box) {
            let s = b.stroke.expect("panel border colour sampled");
            assert!(s.1 > s.0 && s.1 > s.2, "green panel border: {s:?}");
            assert!(b.bbox.x0 > 0.01 && b.bbox.x1 < 0.99, "panel snapped: {:?}", b.bbox);
        }
        assert_eq!(l.count(BlockKind::Rule), 0, "phantom rules dropped");
        let prose = l.blocks.iter()
            .find(|b| b.text.starts_with("Glass products")).unwrap();
        assert!(prose.bbox.x0 > 0.52 && prose.bbox.x1 < 0.97
            && prose.bbox.y0 > 0.28 && prose.bbox.y1 < 0.55,
            "right prose on ink: {:?}", prose.bbox);
        // Optional visual check: PT_FIXED_OUT=/tmp/pt-fixed.pdf
        if let Ok(out) = std::env::var("PT_FIXED_OUT") {
            let crops = crate::cleanup::prepare_crops_with(&img, &mut l, 0.04);
            let page = crate::cleanup::PreparedPage {
                index: 0,
                width_pt: 596.0,
                height_pt: 397.0,
                layout: l,
                crops,
                source_mask: crate::render::InkMask {
                    width: 1, height: 1, bits: vec![0],
                    ink_fraction: 0.0, edge_ink_fraction: 0.0,
                },
                timings: crate::cleanup::PageTimings::default(),
                geometry_notes: Vec::new(),
                repair_notes: notes,
            };
            crate::rebuild::rebuild_pdf(
                std::slice::from_ref(&page),
                std::path::Path::new(&out), "PaperTrail fixed check").unwrap();
            crate::rebuild::ensure_selectable_text(
                std::path::Path::new(&out),
                std::slice::from_ref(&page)).unwrap();
            println!("wrote {out}");
        }
    }
}

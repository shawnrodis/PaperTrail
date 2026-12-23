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

    // 1. Exact/near duplicates: same kind, same text, bboxes
    //    overlapping >60% of the smaller. Keep the larger bbox.
    let mut drop = vec![false; layout.blocks.len()];
    for i in 0..layout.blocks.len() {
        if drop[i] {
            continue;
        }
        for j in (i + 1)..layout.blocks.len() {
            if drop[j] {
                continue;
            }
            let (a, b) = (&layout.blocks[i], &layout.blocks[j]);
            if a.kind != b.kind || a.obscured || b.obscured {
                continue;
            }
            let same_text = !a.text.trim().is_empty()
                && norm_text(&a.text) == norm_text(&b.text);
            let same_crop = a.kind.is_crop();
            if !same_text && !same_crop {
                continue;
            }
            let inter = a.bbox.intersection_area(&b.bbox);
            let smaller = a.bbox.area().min(b.bbox.area()).max(f32::EPSILON);
            if inter / smaller > 0.6 {
                let victim = if a.bbox.area() >= b.bbox.area() { j } else { i };
                drop[victim] = true;
                notes.push(format!(
                    "auto-repair: dropped duplicate {} block {victim} (same content as block {})",
                    a.kind.as_str(),
                    if victim == i { j } else { i }
                ));
                if victim == i {
                    break;
                }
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

    // 2. Text grazing a QR code: shrink the text bbox off the code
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
            // Push the nearest text edge out of the QR box.
            let overlaps_x = block.bbox.x0 < qr.x1 && block.bbox.x1 > qr.x0;
            let overlaps_y = block.bbox.y0 < qr.y1 && block.bbox.y1 > qr.y0;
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

    // 2b. Oversized / wordy badges: a badge is a SMALL marker.
    //     The EONJOE seals came back as giant green ellipses
    //     labelled SAFE/DISHWASHER because the model boxed the
    //     whole seal as a badge. A badge covering >1.2% of the
    //     page (or >18% in either axis) is artwork: convert to
    //     a diagram crop so the original seal is carried over.
    //     A badge with a sentence is plain text.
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

    // 3. Absurd font sizes: a reported size whose line height
    //    exceeds the bbox slot by >2.5x would bury neighbouring
    //    blocks; clamp to the slot. (Page height unknown here, so
    //    use relative units: bbox height fraction of a nominal
    //    792pt page.)
    for block in layout.blocks.iter_mut() {
        if let Some(fs) = block.font_size_pt {
            let lines = block.text.lines().count().max(1) as f32;
            let slot_pt = block.bbox.height() * 792.0 / lines;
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
    fn clean_layout_untouched() {
        let mut l = parse_layout(
            r#"{"blocks":[{"kind":"text","bbox":[100,100,900,200],"text":"Hello","font_size_pt":11}]}"#,
        )
        .unwrap();
        assert!(repair_layout(&mut l).is_empty());
        assert_eq!(l.blocks.len(), 1);
    }
}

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

/// Token equality tolerant of strip-edge truncation: recovery
/// strips cut words at chunk edges ("1. Unpac the w",
/// "2. Conne", "VICES LLC" from SERVICES), so exact-token
/// containment missed those fragments and they survived as
/// doubled garble over the full text (self-test seed 22269).
/// A token matches when equal or when one is a prefix/suffix
/// of the other (a truncation keeps an edge, never the
/// middle: interior substring matching made the form label
/// "Date:" a duplicate of "Send me updates by email" —
/// "date" inside "updates" — and the label dropped,
/// 2026-12-27 self-test).
fn token_matches(a: &str, b: &str) -> bool {
    if a == b { return true; }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if (short.len() >= 3 && long.starts_with(short))
        // Left-edge truncation keeps the suffix: "UP GUIDE"
        // from "SETUP GUIDE" (seed 58138).
        || (short.len() >= 2 && long.ends_with(short))
    {
        return true;
    }
    // One-edit typo in a longer word: a recovery strip read
    // the sideways title as "SIDWAYS" and the duplicate
    // title survived dedupe on that one letter (7249c106).
    // Only ever used inside overlap/band-guarded dedupe.
    if short.len() >= 5 && long.len() - short.len() <= 1 {
        let (a, b): (Vec<char>, Vec<char>) =
            (short.chars().collect(), long.chars().collect());
        let mut edits = 0usize;
        let (mut i, mut j) = (0usize, 0usize);
        while i < a.len() && j < b.len() {
            if a[i] == b[j] { i += 1; j += 1; }
            else {
                edits += 1;
                if edits > 1 { return false; }
                if a.len() == b.len() { i += 1; j += 1; }
                else { j += 1; }
            }
        }
        return edits + (b.len() - j) <= 1;
    }
    false
}

fn word_tokens(s: &str) -> Vec<String> {
    norm_text(s).split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1).map(|w| w.to_string()).collect()
}

/// Fraction of `small`'s tokens matched (truncation-tolerant,
/// each big token used once) in `big`.
fn token_containment(small: &[String], big: &[String]) -> f32 {
    if small.is_empty() { return 0.0; }
    let mut pool: Vec<&str> = big.iter().map(|t| t.as_str()).collect();
    let mut matched = 0usize;
    for t in small {
        if let Some(pos) = pool.iter().position(|p| token_matches(t, p)) {
            pool.remove(pos);
            matched += 1;
        }
    }
    matched as f32 / small.len() as f32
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
        // A short-cell grid is a data table even when it is
        // large or artwork sits inside its (oversized) bbox:
        // the utility-bill and owners-manual tables (5x3 and
        // 4x3, longest cell 13 chars) were flattened into
        // panel boxes, their cells re-placed by panel snap
        // in scrambled order at panel-pitch font size, and
        // the real grid then coverage-cropped underneath
        // (bundle 7249c106). Only prose/caption cells flatten.
        let caption_exact = nonempty.iter()
            .any(|c| crop_texts.contains(&norm_text(c)));
        let genuine_data = rows >= 3 && cols >= 2 && longest <= 40
            && empty_frac <= 0.34 && !caption_exact;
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
    // Stray section-bar slab: a bar whose fill covers a text
    // block and whose own text is empty or only a fragment of
    // that text ("VICES LLC" black slab over the invoice
    // header, form-title slab, seed 22269). A real band
    // carries its full title and no separate text block
    // underneath, so it is untouched.
    for i in 0..layout.blocks.len() {
        if drop[i] || layout.blocks[i].kind != BlockKind::SectionBar
            || layout.blocks[i].obscured { continue; }
        let bar = &layout.blocks[i];
        let bar_toks = word_tokens(&bar.text);
        for j in 0..layout.blocks.len() {
            if i == j || drop[j]
                || layout.blocks[j].kind != BlockKind::Text { continue; }
            let t = &layout.blocks[j];
            let inter = bar.bbox.intersection_area(&t.bbox);
            if inter <= 0.40 * bar.bbox.area().max(f32::EPSILON) {
                continue;
            }
            let t_toks = word_tokens(&t.text);
            if bar_toks.is_empty()
                || (token_containment(&bar_toks, &t_toks) >= 0.85
                    && t_toks.len() > bar_toks.len()) {
                drop[i] = true;
                notes.push(format!(
                    "auto-repair: dropped stray section-bar slab {i} \
                     covering text block {j}"));
                break;
            }
        }
    }
    // Bare label duplicate: "Signature:" emitted once bare
    // above the checkboxes and again with its field line
    // below (form, 54d57e75). The bare copy (no underscore,
    // no rule in its band) drops; the field copy survives.
    // Two real signature fields both carry a line, so both
    // survive.
    {
        let rule_boxes: Vec<BBox> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::Rule).map(|b| b.bbox).collect();
        let has_rule = |b: &crate::layout::Block| rule_boxes.iter().any(|r| {
            let cy = (r.y0 + r.y1) / 2.0;
            cy >= b.bbox.y0 - 0.01 && cy <= b.bbox.y1 + 0.01
                && r.x1 > b.bbox.x0 && r.x0 < b.bbox.x1
        });
        for i in 0..layout.blocks.len() {
            if drop[i] { continue; }
            let a = &layout.blocks[i];
            if a.kind != BlockKind::Text || a.obscured { continue; }
            let t = a.text.trim();
            if !t.ends_with(':') || t.contains('_')
                || word_tokens(t).len() > 3 || has_rule(a) {
                continue;
            }
            let label = norm_text(t);
            let field_copy = layout.blocks.iter().enumerate().any(|(j, b)| {
                j != i && !drop[j] && b.kind == BlockKind::Text
                    && norm_text(&b.text).starts_with(&label)
                    && b.text.trim().chars().count()
                        > t.chars().count() + 3
                    && (b.text.contains('_') || has_rule(b))
            });
            if field_copy {
                drop[i] = true;
                notes.push(format!(
                    "auto-repair: dropped bare label duplicate {i} ({t:?}; the field copy with its line survives)"));
            }
        }
    }
    // Near-duplicate copies across kinds/scales (self-test
    // seed 6477): recovery strips and whole-page asks both
    // transcribe the same lines, leaving a truncated fragment
    // ("1. Unpac") over the full step, a table's cells again
    // as loose text, a miniature footer above the real one,
    // "AP" over "APPLICATION FORM". Exact-text/overlap dedupe
    // above misses all of those. A block whose tokens are
    // >=85% contained in another block is the copy when it
    // overlaps it, shares its line band, or is an exact copy
    // at a wildly different scale; the fuller block survives.
    {
        let block_text = |b: &crate::layout::Block| -> String {
            if b.kind == BlockKind::Table {
                b.rows.iter().flatten().cloned()
                    .collect::<Vec<_>>().join(" ")
            } else { b.text.clone() }
        };
        let toks = |t: &str| -> Vec<String> {
            norm_text(t).split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.len() > 1).map(|w| w.to_string())
                .collect()
        };
        let texts: Vec<String> = layout.blocks.iter().map(&block_text).collect();
        let token_sets: Vec<Vec<String>> = texts.iter().map(|t| toks(t)).collect();
        for i in 0..layout.blocks.len() {
            if drop[i] || layout.blocks[i].obscured { continue; }
            let a = &layout.blocks[i];
            if !matches!(a.kind, BlockKind::Text | BlockKind::SectionBar
                | BlockKind::Badge | BlockKind::Table) { continue; }
            // Short fragments count too ("present", "3. Press"
            // as black slabs over the full step, seed 22269);
            // the overlap/band condition below guards legit
            // short labels elsewhere on the page.
            if texts[i].trim().chars().count() < 4
                || token_sets[i].is_empty() { continue; }
            for j in 0..layout.blocks.len() {
                if i == j || drop[j] || layout.blocks[j].obscured { continue; }
                let b = &layout.blocks[j];
                if !matches!(b.kind, BlockKind::Text | BlockKind::SectionBar
                    | BlockKind::Badge | BlockKind::Table) { continue; }
                // Only the smaller (or equal, once) copy can drop.
                let same_band_exact_pre = norm_text(&texts[i])
                        == norm_text(&texts[j])
                    && ((a.bbox.y0 + a.bbox.y1) / 2.0
                        - (b.bbox.y0 + b.bbox.y1) / 2.0).abs() < 0.03;
                // A spacing-collapsed copy has FEWER tokens
                // than the spaced original ("EXAMPLESERVICESLLC"
                // is one token), so the smaller-copy guard
                // must let a squash-contained, shorter block
                // through to the containment check below.
                let squash_contained = {
                    let squash = |t: &str| -> String {
                        t.to_lowercase().chars()
                            .filter(|c| c.is_alphanumeric()).collect()
                    };
                    let (si, sj) = (squash(&texts[i]), squash(&texts[j]));
                    si.len() >= 8 && si.len() < sj.len()
                        && sj.contains(&si)
                };
                if (token_sets[i].len() > token_sets[j].len()
                        && !squash_contained)
                    || (token_sets[i].len() == token_sets[j].len() && i > j
                        && !(a.kind == BlockKind::SectionBar
                             && b.kind == BlockKind::Text)
                        && !same_band_exact_pre) {
                    continue;
                }
                // Equal copies: a section-bar slab over a text
                // block is the victim, never the text (form
                // title black slab, seed 22269).
                if token_sets[i].len() == token_sets[j].len()
                    && a.kind == BlockKind::Text
                    && b.kind == BlockKind::SectionBar {
                    continue;
                }
                let mut contained = token_containment(
                    &token_sets[i], &token_sets[j]);
                if contained < 0.85 {
                    // Spacing-collapsed copy: a recovery strip
                    // returned the invoice header as
                    // "EXAMPLESERVICESLLC / Invoice1042", so
                    // token containment against the staged
                    // "EXAMPLE SERVICES LLC / Invoice 1042"
                    // stopped at 4/5 and both headers stayed
                    // (2026-12-28 self-test). Alphanumeric-only
                    // containment sees through the lost spaces;
                    // the position/scale guards below still
                    // decide whether it is really a copy.
                    let squash = |t: &str| -> String {
                        t.to_lowercase().chars()
                            .filter(|c| c.is_alphanumeric()).collect()
                    };
                    let (si, sj) = (squash(&texts[i]), squash(&texts[j]));
                    if si.len() >= 8 && sj.contains(&si) {
                        contained = 1.0;
                    } else {
                        continue;
                    }
                }
                // A section bar / badge whose title words also
                // occur in the body text below it is printed
                // structure, not a copy: "LIMITED WARRANTY"
                // over a paragraph starting "This limited
                // warranty covers..." dropped all three
                // warranty bars as column tails and the bars
                // came back as image-only coverage crops
                // (2026-12-27 self-test). Slab bars are
                // handled by the covering/oversized/exact
                // paths; only an exact-equal title drops here.
                if matches!(a.kind, BlockKind::SectionBar
                        | BlockKind::Badge)
                    && b.kind == BlockKind::Text
                    && token_sets[i].len() < token_sets[j].len()
                    && norm_text(&texts[i]) != norm_text(&texts[j]) {
                    continue;
                }
                // A single-token block contained only fuzzily
                // (prefix/suffix) in a distant block is a
                // label, not a copy: "Date:" matched "updates"
                // and dropped on scale alone. It needs exact
                // token evidence or position evidence
                // (overlap / same band, checked below).
                let single_fuzzy = token_sets[i].len() == 1
                    && !token_sets[j].contains(&token_sets[i][0])
                    && norm_text(&texts[i]) != norm_text(&texts[j]);
                let matched = (contained * token_sets[i].len() as f32)
                    .round() as usize;
                let inter = a.bbox.intersection_area(&b.bbox);
                let smaller_area = a.bbox.area().min(b.bbox.area())
                    .max(f32::EPSILON);
                // Same line band AND same part of the page: a
                // legit repeat in another column shares the
                // band but sits far away horizontally.
                let y_band = ((a.bbox.y0 + a.bbox.y1) / 2.0
                    - (b.bbox.y0 + b.bbox.y1) / 2.0).abs() < 0.03
                    && ((a.bbox.x0 + a.bbox.x1) / 2.0
                    - (b.bbox.x0 + b.bbox.x1) / 2.0).abs() < 0.30;
                let exact = norm_text(&texts[i]) == norm_text(&texts[j]);
                let area_ratio = a.bbox.area().max(b.bbox.area())
                    / smaller_area;
                let font_ratio = match (a.font_size_pt, b.font_size_pt) {
                    (Some(x), Some(y)) if x > 0.0 && y > 0.0 =>
                        x.max(y) / x.min(y),
                    _ => 1.0,
                };
                // A table's cells re-emitted as loose text:
                // keep the table (grid + placement), drop copy.
                let table_copy = b.kind == BlockKind::Table
                    && a.kind != BlockKind::Table;
                // Fragment title copies sit a line or two off
                // the real title ("UP GUIDE" slab above
                // "WIDGET X200 - SETUP GUIDE", seed 58138):
                // same x span, y centres within a few lines.
                let x_overlap = (a.bbox.x1.min(b.bbox.x1)
                    - a.bbox.x0.max(b.bbox.x0)).max(0.0);
                let y_diff = ((a.bbox.y0 + a.bbox.y1) / 2.0
                    - (b.bbox.y0 + b.bbox.y1) / 2.0).abs();
                let near_band = y_diff < 0.085
                    && x_overlap > 0.30
                        * a.bbox.width().min(b.bbox.width());
                // Equal copies: keep the wider one (the full
                // title span), drop the narrower fragment when
                // its turn comes.
                if token_sets[i].len() == token_sets[j].len()
                    && a.kind == b.kind
                    && a.bbox.width() > b.bbox.width() * 1.35 {
                    continue;
                }
                // Exact copies on the same line band at
                // different scales (warranty slogan drawn
                // three times side by side, 7249c106): the
                // x-centre guard in y_band let the outer
                // copies survive.
                let same_band_exact = exact
                    && texts[i].trim().chars().count() >= 16
                    && y_diff < 0.03
                    && (font_ratio > 1.3 || area_ratio > 1.5
                        || x_overlap > 0.0);
                // Column tail: a recovery fragment repeating
                // the last lines of the column above it, in
                // the same column, a few lines below where
                // near_band reaches (warranty columns).
                let y_gap = (a.bbox.y0 - b.bbox.y1)
                    .max(b.bbox.y0 - a.bbox.y1);
                let column_tail = token_sets[i].len() < token_sets[j].len()
                    && y_gap < 0.08
                    && x_overlap > 0.5
                        * a.bbox.width().min(b.bbox.width())
                    && a.bbox.height() <= b.bbox.height();
                // Scale duplicate anywhere on the page: a
                // miniature copy under the real line or a
                // fragment at wild scale (receipt thank-you /
                // barcode digits, form assistance line,
                // 54d57e75). A short heading that prefixes the
                // longer block at larger size is printed
                // structure, not a copy, and survives.
                let heading_prefix = texts[i].trim().chars().count() <= 24
                    && norm_text(&texts[j]).starts_with(
                        norm_text(&texts[i]).trim_end_matches(':'))
                    && a.font_size_pt.unwrap_or(0.0)
                        > b.font_size_pt.unwrap_or(0.0) * 1.15;
                // Short fragments at wild scale, or a
                // miniature copy of a longer text. A full
                // paragraph contained in a combined block at
                // larger area is legit structure, not a copy.
                if heading_prefix { continue; }
                // Area ratio alone is not scale evidence: a
                // caption under a photo is a small box whose
                // words mostly occur in the article above it
                // ("The new reading room on opening day." —
                // 6 of 7 tokens in the body), and dropping it
                // on area ratio lost the caption entirely
                // (2026-12-28 self-test newsletter). A real
                // miniature/fragment copy is at a wildly
                // different font size, or short.
                let scale_dup = !heading_prefix
                    && texts[i].trim().chars().count() >= 4
                    && (font_ratio > 1.7
                        || (token_sets[i].len() <= 6
                            && area_ratio > 3.0));
                if inter > 0.10 * smaller_area || y_band || near_band
                    || (!single_fuzzy && (table_copy
                        || same_band_exact || column_tail
                        || scale_dup))
                    || (exact && texts[i].trim().chars().count() >= 12
                        && (area_ratio > 1.8 || font_ratio > 1.6)) {
                    drop[i] = true;
                    notes.push(format!(
                        "auto-repair: dropped near-duplicate {} block {i} \
                         ({}% of its text already in block {j})",
                        a.kind.as_str(),
                        (matched as f32 / token_sets[i].len() as f32
                            * 100.0) as u32));
                    break;
                }
            }
        }
    }
    // Contained miniature duplicate: the model sometimes emits
    // the real paragraph blocks AND one extra block holding a
    // whole column's text again, which ink-snap squeezes into a
    // gap at miniature size (bundle d0875a72 page 1). A long
    // text block whose tokens are >=85% contained in the other
    // text blocks, at far higher chars-per-area than them (or
    // overlapping them), is that duplicate — drop it. A legit
    // repeated long disclaimer in another column sits at normal
    // density and does not overlap, so it survives.
    {
        let toks = |t: &str| -> Vec<String> {
            norm_text(t).split_whitespace()
                .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
                .filter(|w| !w.is_empty()).collect()
        };
        let densities: Vec<f32> = layout.blocks.iter().enumerate()
            .filter(|(i, b)| !drop[*i] && b.kind == BlockKind::Text
                && b.text.chars().count() >= 120)
            .map(|(_, b)| b.text.chars().count() as f32
                / b.bbox.area().max(f32::EPSILON)).collect();
        let mut sorted = densities.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let median_density = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
        for i in 0..layout.blocks.len() {
            if drop[i] { continue; }
            let victim = &layout.blocks[i];
            if victim.kind != BlockKind::Text || victim.obscured
                || victim.text.chars().count() < 240 { continue; }
            let vt = toks(&victim.text);
            if vt.len() < 40 { continue; }
            let mut pool: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            let mut contributors = 0usize;
            let mut overlap_frac = 0.0f32;
            for (j, b) in layout.blocks.iter().enumerate() {
                if j == i || drop[j] || b.kind != BlockKind::Text
                    || b.text.trim().is_empty() { continue; }
                let bt = toks(&b.text);
                if bt.iter().any(|t| vt.contains(t)) { contributors += 1; }
                for t in bt { *pool.entry(t).or_default() += 1; }
                overlap_frac += victim.bbox.intersection_area(&b.bbox)
                    / victim.bbox.area().max(f32::EPSILON);
            }
            if contributors < 2 { continue; }
            let mut matched = 0usize;
            for t in &vt {
                if let Some(n) = pool.get_mut(t) {
                    if *n > 0 { *n -= 1; matched += 1; }
                }
            }
            let contained = matched as f32 / vt.len() as f32;
            let density = victim.text.chars().count() as f32
                / victim.bbox.area().max(f32::EPSILON);
            if contained >= 0.85
                && (overlap_frac > 0.20
                    || (median_density > 0.0 && density > median_density * 2.5)) {
                drop[i] = true;
                notes.push(format!(
                    "auto-repair: dropped contained miniature duplicate text block {i} ({:.0}% of its text already in other blocks)",
                    contained * 100.0));
            }
        }
    }
    // Crop mostly covered by native blocks: the crop is
    // the scanned copy of content already redrawn (title
    // bar crop + native bar, table crop + native table,
    // slogan crop + native slogan, seed 58138). Masking in
    // cleanup handles partial overlap; a crop that is
    // mostly native area has nothing of its own to carry.
    // QR codes are never dropped this way.
    {
        // Text/bar/badge only: artwork legitimately sits
        // inside panel boxes and table containers, so those
        // never count as covering a crop. Dropped duplicate
        // bars/text still count — the survivor redraws the
        // same content, and the crop would double it.
        let native: Vec<BBox> = layout.blocks.iter()
            .filter(|b| matches!(b.kind,
                BlockKind::Text | BlockKind::SectionBar
                | BlockKind::Badge | BlockKind::Table) && !b.obscured)
            .map(|b| b.bbox).collect();
        for i in 0..layout.blocks.len() {
            if drop[i] { continue; }
            let b = &layout.blocks[i];
            if !b.kind.is_crop() || b.kind == BlockKind::Qr
                || b.obscured { continue; }
            let covered: f32 = native.iter()
                .map(|n| b.bbox.intersection_area(n)).sum::<f32>()
                / b.bbox.area().max(f32::EPSILON);
            // A text-line-shaped crop needs less coverage:
            // the uncovered remainder is the glyph fringe
            // around the native line, and keeping it left
            // clipped duplicate fragments around receipt /
            // caption lines (54d57e75).
            let threshold = if b.bbox.height() <= 0.08 { 0.35 } else { 0.55 };
            if covered > threshold {
                drop[i] = true;
                notes.push(format!(
                    "auto-repair: dropped {} crop {i} ({:.0}% covered by native blocks; scanned copy of redrawn content)",
                    b.kind.as_str(), covered * 100.0));
            }
        }
    }
    // Oversized section-bar slab carrying the same title
    // as a text block (form title black slab, seed 58138):
    // the bar's fill is far larger than the title it
    // carries, so the text block is the real title.
    for i in 0..layout.blocks.len() {
        if drop[i] || layout.blocks[i].kind != BlockKind::SectionBar
            || layout.blocks[i].obscured { continue; }
        let bar = &layout.blocks[i];
        if bar.text.trim().chars().count() < 4 { continue; }
        let bar_toks = word_tokens(&bar.text);
        for j in 0..layout.blocks.len() {
            if i == j || drop[j]
                || layout.blocks[j].kind != BlockKind::Text { continue; }
            let t = &layout.blocks[j];
            if bar.bbox.area() < 2.2 * t.bbox.area().max(f32::EPSILON) {
                continue;
            }
            let y_close = ((bar.bbox.y0 + bar.bbox.y1) / 2.0
                - (t.bbox.y0 + t.bbox.y1) / 2.0).abs() < 0.08;
            if y_close
                && token_containment(&bar_toks, &word_tokens(&t.text)) >= 0.85 {
                drop[i] = true;
                notes.push(format!(
                    "auto-repair: dropped oversized section-bar slab {i} duplicating text block {j}"));
                break;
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

    // 0b. Form-field underscores transcribed into the label
    //     ("Full name: _") while the printed line itself is
    //     also emitted as a rule block: the underscore draws
    //     as a stray mark before the rule (bundle 7249c106
    //     form). Strip a trailing underscore run only when a
    //     rule actually covers that block, and never a
    //     segmented date field ("____ / ____ / ________").
    {
        let rule_boxes: Vec<crate::layout::BBox> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::Rule).map(|b| b.bbox).collect();
        if !rule_boxes.is_empty() {
            for block in layout.blocks.iter_mut() {
                if block.kind != BlockKind::Text { continue; }
                let covered = rule_boxes.iter().any(|r| {
                    let cy = (r.y0 + r.y1) / 2.0;
                    cy >= block.bbox.y0 - 0.01 && cy <= block.bbox.y1 + 0.01
                        && r.x1 > block.bbox.x0 && r.x0 < block.bbox.x1
                });
                if !covered { continue; }
                let mut changed = false;
                let lines: Vec<String> = block.text.lines().map(|line| {
                    // Single-underscore token after a label,
                    // mid-line ("Signature: _  Date: _").
                    let mut line = line.to_string();
                    for pat in [": _ ", ": __ "] {
                        if line.contains(pat) {
                            line = line.replace(pat, ": ");
                            changed = true;
                        }
                    }
                    let line = line.as_str();
                    let t = line.trim_end();
                    let run = t.chars().rev()
                        .take_while(|c| *c == '_').count();
                    if run == 0 { return line.to_string(); }
                    let head = t[..t.len() - run].trim_end();
                    if head.is_empty() || !head.contains(':')
                        || head.contains('/') {
                        return line.to_string();
                    }
                    changed = true;
                    head.to_string()
                }).collect();
                if changed {
                    block.text = lines.join("\n");
                    notes.push(
                        "auto-repair: stripped transcribed form-field underscores (the rule block draws the line)".into());
                }
            }
        }
    }

    // 0c. Barcode digit caption + unit confusable.
    //     EAN-13 human-readable digits print grouped
    //     ("8 901234 567890"); OCR joins them into one
    //     13-digit token, which is neither the printed text
    //     nor searchable as printed (2026-12-28 thermal /
    //     narrow receipts). Only a standalone 13-digit block
    //     directly under a crop (the barcode) is regrouped —
    //     a 13-digit number in prose is left alone. And a
    //     standalone "Ib" after a number is the OCR reading
    //     of "lb" (shipping label "2 Ib").
    {
        let crop_boxes: Vec<crate::layout::BBox> = layout.blocks.iter()
            .filter(|b| b.kind.is_crop()).map(|b| b.bbox).collect();
        for block in layout.blocks.iter_mut() {
            if block.kind != BlockKind::Text { continue; }
            let t = block.text.trim();
            if t.len() == 13 && t.chars().all(|c| c.is_ascii_digit()) {
                let under_crop = crop_boxes.iter().any(|c| {
                    block.bbox.y0 >= c.y1 - 0.01
                        && block.bbox.y0 - c.y1 < 0.06
                        && block.bbox.x1 > c.x0
                        && block.bbox.x0 < c.x1
                });
                if under_crop {
                    block.text = format!(
                        "{} {} {}", &t[..1], &t[1..7], &t[7..]);
                    notes.push(
                        "auto-repair: regrouped EAN-13 barcode digits as printed (1-6-6)".into());
                }
            }
            if block.text.contains(" Ib") {
                let mut toks: Vec<&str> =
                    block.text.split(' ').collect();
                let mut changed = false;
                for i in 1..toks.len() {
                    if toks[i] == "Ib"
                        && toks[i - 1].chars().last()
                            .is_some_and(|c| c.is_ascii_digit()) {
                        toks[i] = "lb";
                        changed = true;
                    }
                }
                if changed {
                    block.text = toks.join(" ");
                    notes.push(
                        "auto-repair: read unit \"Ib\" after a number as \"lb\"".into());
                }
            }
        }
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

    // 2b. Receipt arithmetic proven by the document itself.
    receipt_arithmetic(layout, &mut notes);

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
    fn drops_crop_covered_by_native_and_bar_slab_and_fragment() {
        // Seed 58138: diagram crop of the title bar over the
        // native bar, oversized black bar slab duplicating
        // the form title, fragment title above the real one.
        let mut l = parse_layout(
            r##"{"blocks":[
              {"kind":"section_bar","bbox":[100,50,900,120],"text":"APPLICATION FORM","fill":"#000000"},
              {"kind":"text","bbox":[300,60,700,110],"text":"APPLICATION FORM"},
              {"kind":"diagram","bbox":[110,55,890,115]},
              {"kind":"text","bbox":[100,200,500,240],"text":"UP GUIDE"},
              {"kind":"text","bbox":[100,250,900,300],"text":"WIDGET X200 - SETUP GUIDE"},
              {"kind":"diagram","bbox":[100,400,400,700]},
              {"kind":"text","bbox":[100,750,900,800],"text":"Body text stays"}
            ]}"##,
        )
        .unwrap();
        let notes = repair_layout(&mut l);
        let texts: Vec<&str> = l.blocks.iter()
            .map(|b| b.text.as_str()).collect();
        assert_eq!(texts.iter()
            .filter(|t| **t == "APPLICATION FORM").count(), 1,
            "{texts:?} {notes:?}");
        assert!(!texts.contains(&"UP GUIDE"), "{texts:?}");
        assert!(texts.contains(&"WIDGET X200 - SETUP GUIDE"));
        // Title crop dropped, real artwork crop kept.
        assert_eq!(l.count(BlockKind::Diagram), 1, "{notes:?}");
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
    fn contained_miniature_duplicate_dropped_legit_repeat_kept() {
        // Bundle d0875a72 p1: real paragraphs plus one extra
        // block repeating the whole column, squeezed miniature.
        let para_a = "The warranty covers manufacturing defects present before first use and any abnormal deterioration of the internal core component including feather fibre foam and the cover material itself.";
        let para_b = "If a warranty problem occurs our customer service department is here to assist you simply call the toll free number during business hours with your original receipt and proof of purchase ready.";
        let json = format!(r#"{{"blocks":[
          {{"kind":"text","bbox":[20,100,320,300],"text":"{para_a}"}},
          {{"kind":"text","bbox":[20,320,320,520],"text":"{para_b}"}},
          {{"kind":"text","bbox":[20,540,320,580],"text":"{para_a} {para_b}"}},
          {{"kind":"text","bbox":[680,100,980,300],"text":"{para_a}"}}
        ]}}"#);
        let mut l = parse_layout(&json).unwrap();
        let notes = repair_layout_page(&mut l, 792.0);
        // Miniature contained copy dropped; the same-size
        // repeat in the other column (legit) survives.
        assert_eq!(l.blocks.len(), 3, "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("miniature duplicate")), "{notes:?}");
    }

#[test]
    fn receipt_arithmetic_corrects_only_proven_digit() {
        // 54d57e75 receipt: items sum 26.53, model read
        // Subtotal 25.53; tax+sum proves TOTAL 28.12.
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[300,100,700,400],"text":"Milk 1 gallon 4.29\nEggs dozen 3.99\nCoffee beans 11.50\nPaper towels 6.75\nSubtotal 25.53\nTax 1.59\nTOTAL 28.12\nCash 30.00\nChange 1.88"}
        ]}"#).unwrap();
        let notes = repair_layout(&mut l);
        assert!(l.blocks[0].text.contains("Subtotal 26.53"),
            "{:?} {notes:?}", l.blocks[0].text);
        assert!(l.blocks[0].text.contains("TOTAL 28.12"));
        // Ambiguous numbers stay exactly as transcribed.
        let mut l2 = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[300,100,700,400],"text":"Milk 4.29\nEggs 3.99\nSubtotal 9.99\nTax 0.50\nTOTAL 20.00"}
        ]}"#).unwrap();
        repair_layout(&mut l2);
        assert!(l2.blocks[0].text.contains("Subtotal 9.99"),
            "{:?}", l2.blocks[0].text);
    }

    #[test]
    fn bare_label_duplicate_dropped_field_copy_kept() {
        // Form 54d57e75: bare "Signature:" above the
        // checkboxes plus the real field line below.
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[50,200,200,240],"text":"Signature:"},
          {"kind":"text","bbox":[50,300,450,340],"text":"[ ] I agree to the terms"},
          {"kind":"text","bbox":[50,700,700,740],"text":"Signature: ____________   Date: ____________"}
        ]}"#).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks.len(), 2, "{notes:?}");
        assert!(l.blocks.iter().any(|b| b.text.contains("Date:")));
        // Two real fields (both with lines) both survive.
        let mut l2 = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[50,200,700,240],"text":"Signature: ____________"},
          {"kind":"text","bbox":[50,700,700,740],"text":"Signature: ____________   Date: ____________"}
        ]}"#).unwrap();
        repair_layout(&mut l2);
        assert_eq!(l2.blocks.len(), 2);
    }

    #[test]
    fn scale_fragment_duplicate_dropped_heading_kept() {
        // Receipt thank-you fragment at normal size plus a
        // miniature full copy far below: fragment drops.
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[400,500,600,540],"text":"you for","font_size_pt":14},
          {"kind":"text","bbox":[400,800,560,820],"text":"Thank you for shopping","font_size_pt":5}
        ]}"#).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.blocks.len(), 1, "{notes:?}");
        assert!(l.blocks[0].text.contains("Thank you"));
        // A larger heading prefixing its paragraph survives.
        let mut l2 = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[50,100,300,150],"text":"WARNING","font_size_pt":20},
          {"kind":"text","bbox":[50,200,900,400],"text":"WARNING: Keep the widget away from water and do not open the casing at all","font_size_pt":11}
        ]}"#).unwrap();
        repair_layout(&mut l2);
        assert_eq!(l2.blocks.len(), 2);
    }

    #[test]
    fn overlap_resolution_clips_columns_and_drops_copies() {
        // Warranty columns bleeding together: side-by-side
        // blocks clip at the gutter, neither drops.
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[20,100,520,400],"text":"Esta garantia limitada cubre cualquier defecto de fabricacion presente"},
          {"kind":"text","bbox":[400,100,900,400],"text":"Cette garantie limitee couvre tout defaut de fabrication present"}
        ]}"#).unwrap();
        let mut notes = Vec::new();
        resolve_text_overlaps(&mut l, &mut notes);
        assert_eq!(l.blocks.len(), 2, "{notes:?}");
        assert!(l.blocks[0].bbox.x1 <= l.blocks[1].bbox.x0,
            "{:?} {:?}", l.blocks[0].bbox, l.blocks[1].bbox);
        // Contained copy overlapping its original drops.
        let mut l2 = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[100,100,700,300],"text":"Thank you for shopping with us today"},
          {"kind":"text","bbox":[200,150,500,220],"text":"Thank you for shopping"}
        ]}"#).unwrap();
        resolve_text_overlaps(&mut l2, &mut notes);
        assert_eq!(l2.blocks.len(), 1);
    }

    #[test]
    fn dedupe_keeps_bar_titles_and_date_label() {
        // 2026-12-27 self-test: warranty bars dropped as
        // column tails of the paragraphs under them (title
        // words occur in the body), and the form "Date:"
        // label dropped as a scale duplicate of "Send me
        // updates by email" ("date" inside "updates").
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[20,60,330,110],"text":"LIMITED WARRANTY","fill":"#023866","color":"#ffffff"},
          {"kind":"text","bbox":[30,140,320,340],"text":"This limited warranty covers any manufacturing defect present prior to the time of use. Keep this warranty card as proof of purchase."},
          {"kind":"section_bar","bbox":[345,60,655,110],"text":"GARANTIA LIMITADA","fill":"#023866","color":"#ffffff"},
          {"kind":"text","bbox":[355,140,645,340],"text":"Esta garantia limitada cubre cualquier defecto de fabricacion presente antes del momento de uso."},
          {"kind":"text","bbox":[85,330,360,355],"text":"Send me updates by email"},
          {"kind":"text","bbox":[590,410,660,435],"text":"Date:"}
        ]}"##).unwrap();
        let notes = repair_layout(&mut l);
        assert_eq!(l.count(BlockKind::SectionBar), 2,
            "bars kept: {notes:?}");
        assert!(l.blocks.iter().any(|b| b.text == "Date:"),
            "Date label kept: {notes:?}");
    }

    #[test]
    fn body_font_normalization_pulls_outliers_and_widens() {
        // Form 54d57e75: labels at body size, assistance
        // line microscopic in a narrow bbox.
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[50,100,500,140],"text":"Full name of applicant here","font_size_pt":12},
          {"kind":"text","bbox":[50,200,500,240],"text":"Email address of applicant","font_size_pt":12.5},
          {"kind":"text","bbox":[50,300,500,340],"text":"I agree to the terms and conditions","font_size_pt":11.5},
          {"kind":"text","bbox":[50,400,500,440],"text":"Send me updates by email please","font_size_pt":12},
          {"kind":"text","bbox":[50,500,220,520],"text":"I need assistance completing this form","font_size_pt":4},
          {"kind":"text","bbox":[50,600,300,660],"text":"TITLE","font_size_pt":28}
        ]}"#).unwrap();
        let mut notes = Vec::new();
        let median = normalize_body_fonts(&mut l, 612.0, 792.0, &mut notes);
        assert!(median.is_some(), "{notes:?}");
        let assist = l.blocks.iter()
            .find(|b| b.text.contains("assistance")).unwrap();
        assert!(assist.font_size_pt.unwrap() > 9.0,
            "{:?}", assist.font_size_pt);
        assert!(assist.bbox.width() > 0.25,
            "bbox widened for restored size: {:?}", assist.bbox);
        let title = l.blocks.iter()
            .find(|b| b.text == "TITLE").unwrap();
        assert_eq!(title.font_size_pt, Some(28.0),
            "short heading keeps display size");
    }

    #[test]
    fn gutter_and_recovery_gates() {
        // Centred receipt: ink/blocks one side only.
        assert!(!gutter_split_ok(0.9, 0.1, 8, 0));
        assert!(!gutter_split_ok(0.5, 0.5, 8, 1));
        assert!(gutter_split_ok(0.5, 0.5, 4, 4));
        // Unclaimed ink with no region to re-ask does not
        // trigger futile recovery; with a region it does.
        let mut d = PageDefects {
            unclaimed_ink_frac: 0.5,
            ..Default::default()
        };
        assert!(d.needs_recovery().is_none(), "{d:?}");
        d.unclaimed_regions.push(crate::layout::BBox {
            x0: 0.1, y0: 0.8, x1: 0.9, y1: 0.85,
        });
        assert!(d.needs_recovery().is_some(), "{d:?}");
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
    // Longest contiguous ink run per column/row, as a
    // fraction of the page dimension: a border is one
    // unbroken line, while text rows stack up separated
    // ink in the same column and must not qualify.
    let mut runs = vec![0.0f32; n as usize];
    for i in 0..n {
        let (mut run, mut best) = (0u32, 0u32);
        let mut j = 0;
        while j < m {
            let p = if vertical { img.get_pixel(i, j).0 } else { img.get_pixel(j, i).0 };
            if is_ink_any(p) { run += 1; best = best.max(run); }
            else { run = 0; }
            j += step;
        }
        runs[i as usize] = best as f32 * step as f32 / m as f32;
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < runs.len() {
        if runs[i] < min_frac { i += 1; continue; }
        let start = i;
        while i < runs.len() && runs[i] >= min_frac { i += 1; }
        if (i - start) as f32 / n as f32 <= 0.025 {
            out.push((start + i) as f32 / 2.0 / n as f32);
            continue;
        }
        // Wide group: a filled bar's whole width qualifies
        // column-by-column at low run thresholds and merges
        // with the real border columns at its edges. The
        // border columns' runs are far longer than the bar
        // interior's, so extract run-length peaks inside
        // the group instead of one fake centre line
        // (54d57e75 box snap).
        let group_max = runs[start..i].iter()
            .fold(0.0f32, |a, &b| a.max(b));
        let peak = (min_frac * 1.6).max(group_max * 0.55);
        let mut k = start;
        while k < i {
            if runs[k] < peak { k += 1; continue; }
            let ps = k;
            while k < i && runs[k] >= peak { k += 1; }
            if (k - ps) as f32 / n as f32 <= 0.04 {
                out.push((ps + k) as f32 / 2.0 / n as f32);
            }
        }
    }
    out
}


/// Column regions from boundary x positions (0..1): valid only
/// when every resulting column is a plausible text column.
fn regions_from_boundaries(bounds: &[f32]) -> Option<Vec<BBox>> {
    if bounds.is_empty() || bounds.len() > 3 { return None; }
    let mut edges = vec![0.0f32];
    edges.extend_from_slice(bounds);
    edges.push(1.0);
    let regions: Vec<BBox> = edges.windows(2).map(|w| BBox {
        x0: w[0], y0: 0.0, x1: w[1], y1: 1.0,
    }).collect();
    if regions.iter().all(|r| (0.16..=0.60).contains(&r.width())) {
        Some(regions)
    } else { None }
}

/// Multi-column page detection (Soft-Tex trilingual card,
/// bundle e1c99082): three text columns separated by printed
/// divider/panel borders, so there is no empty gutter to find
/// and the old widest-gutter split made two regions — one
/// holding two columns, whose line segments merged across the
/// divider and every paragraph stretched full width,
/// overlapping its neighbours. Columns come from, in order:
/// long vertical divider lines in the source ink; a narrow
/// panel tiled across the page (its width is one column);
/// side-by-side snapped section bars; model text-block centre
/// clusters (equal columns — model x is often compressed).
fn column_regions(img: &RgbImage, layout: &PageLayout) -> Option<Vec<BBox>> {
    let mut bounds: Vec<f32> = line_positions(img, true, 0.22)
        .into_iter().filter(|x| (0.15..=0.85).contains(x))
        // A data table's vertical borders are long lines too:
        // the invoice table (borders spanning 28% of the page
        // height) read as four text columns, recovery then
        // re-asked the page as four column strips and merged
        // duplicated header/table fragments back in
        // (2026-12-28 self-test, 60s page). Bounds inside a
        // short table's span are its cell borders, not column
        // dividers; a tall table keeps them (it may BE the
        // column structure).
        .filter(|x| !layout.blocks.iter().any(|b| {
            b.kind == BlockKind::Table
                && b.bbox.height() < 0.55
                && *x > b.bbox.x0 && *x < b.bbox.x1
        }))
        .collect();
    bounds.dedup_by(|a, b| (*a - *b).abs() < 0.15);
    if let Some(r) = regions_from_boundaries(&bounds) { return Some(r); }
    // Narrow panel = one column; tile it across the page.
    for b in layout.blocks.iter().filter(|b| b.kind == BlockKind::Box) {
        let w = b.bbox.width();
        if (0.20..=0.45).contains(&w) && b.bbox.area() > 0.04 {
            let mut tiled = Vec::new();
            let mut x = b.bbox.x0;
            while x > 0.01 { x -= w; }
            while x < 0.99 {
                tiled.push(BBox { x0: x.max(0.0), y0: 0.0,
                                  x1: (x + w).min(1.0), y1: 1.0 });
                x += w;
            }
            if (2..=4).contains(&tiled.len())
                && tiled.iter().all(|r| r.width() > 0.14) {
                return Some(tiled);
            }
        }
    }
    // Side-by-side section bars mark the columns.
    let mut bars: Vec<BBox> = layout.blocks.iter()
        .filter(|b| b.kind == BlockKind::SectionBar
            && (0.15..=0.60).contains(&b.bbox.width()))
        .map(|b| b.bbox).collect();
    bars.sort_by(|a, b| a.x0.total_cmp(&b.x0));
    bars.dedup_by(|a, b| ((a.x0 + a.x1) - (b.x0 + b.x1)).abs() < 0.30);
    if bars.len() >= 2 {
        let bounds: Vec<f32> = bars.windows(2)
            .map(|w| (w[0].x1 + w[1].x0) / 2.0).collect();
        if let Some(r) = regions_from_boundaries(&bounds) { return Some(r); }
    }
    // One long paragraph per column at the same height is a
    // column layout even when the bars above them came back
    // as pictures (no section bars to mark the columns) and
    // each centre cluster holds a single block, which the
    // cluster rule below rejects. Without regions the snap
    // DP assigned each warranty paragraph to row-major
    // segments spanning all three columns, and rebuild
    // shrank its ten explicit lines into that short wide
    // box at miniature size (2026-12-27 self-test).
    {
        let mut long: Vec<&crate::layout::Block> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::Text
                && b.bbox.width() < 0.62
                && b.text.trim().chars().count() >= 80)
            .collect();
        long.sort_by(|a, b| {
            let ca = (a.bbox.x0 + a.bbox.x1) / 2.0;
            let cb = (b.bbox.x0 + b.bbox.x1) / 2.0;
            ca.total_cmp(&cb)
        });
        let same_band = long.len() >= 2 && {
            let ys: Vec<f32> = long.iter().map(|b| b.bbox.y0).collect();
            ys.iter().fold(f32::MIN, |a, &b| a.max(b))
                - ys.iter().fold(f32::MAX, |a, &b| a.min(b)) < 0.10
        };
        let centres: Vec<f32> = long.iter()
            .map(|b| (b.bbox.x0 + b.bbox.x1) / 2.0).collect();
        let spread = centres.windows(2)
            .all(|w| w[1] - w[0] >= 0.18);
        if (2..=4).contains(&long.len()) && same_band && spread {
            let bounds: Vec<f32> = centres.windows(2)
                .map(|w| (w[0] + w[1]) / 2.0).collect();
            if let Some(r) = regions_from_boundaries(&bounds) {
                return Some(r);
            }
        }
    }
    // Model text centres cluster per column.
    let mut centres: Vec<f32> = layout.blocks.iter()
        .filter(|b| b.kind == BlockKind::Text && b.bbox.width() < 0.62
            && !b.text.trim().is_empty())
        .map(|b| (b.bbox.x0 + b.bbox.x1) / 2.0).collect();
    centres.sort_by(|a, b| a.total_cmp(b));
    let mut clusters: Vec<Vec<f32>> = Vec::new();
    for c in centres {
        match clusters.last_mut() {
            Some(last) if c - *last.last().unwrap() < 0.12 => last.push(c),
            _ => clusters.push(vec![c]),
        }
    }
    let clusters: Vec<_> = clusters.into_iter()
        .filter(|c| c.len() >= 3).collect();
    if (2..=4).contains(&clusters.len()) {
        // Bounds midway between cluster centres, not equal
        // spacing: model x is compressed/shifted, and equal
        // thirds put the boundary through a column when the
        // centres were not at the column centres.
        let means: Vec<f32> = clusters.iter()
            .map(|c| c.iter().sum::<f32>() / c.len() as f32).collect();
        let bounds: Vec<f32> = means.windows(2)
            .map(|w| (w[0] + w[1]) / 2.0).collect();
        if let Some(r) = regions_from_boundaries(&bounds) { return Some(r); }
        let n = clusters.len() as f32;
        let bounds: Vec<f32> = (1..clusters.len())
            .map(|i| i as f32 / n).collect();
        if let Some(r) = regions_from_boundaries(&bounds) { return Some(r); }
    }
    None
}

/// Column-major model order: a new group starts when a text
/// block's y jumps back up (next column). Full-width template
/// bboxes carry no column signal in their centre, but the
/// group sequence does.
fn text_column_groups(layout: &PageLayout, text_idx: &[usize])
    -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut prev_y = f32::MIN;
    for &bi in text_idx {
        let y = layout.blocks[bi].bbox.y0;
        if groups.is_empty() || y < prev_y - 0.05 {
            groups.push(Vec::new());
        }
        groups.last_mut().unwrap().push(bi);
        prev_y = y;
    }
    groups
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
    // Cluster coloured core pixels by hue bucket and take the
    // DOMINANT cluster only. Averaging every coloured pixel in
    // a wide model bbox mixed the green panel border / seal
    // artwork into black captions and red headings, painting
    // them green (and one black body line red from the
    // prohibition icon it overlapped). Callers now sample
    // inside the snapped ink segment, and a colour is only
    // accepted when one hue clearly dominates the ink.
    let (x, y, w, h) = bbox.to_pixels(img.width(), img.height());
    let (mut ink, mut coloured) = (0u64, 0u64);
    // (count, sum, deep count, deep sum) per hue family.
    let mut clusters: std::collections::HashMap<(u8, u8, u8),
        (u64, [u64; 3], u64, [u64; 3])> = std::collections::HashMap::new();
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
                        // Hue family: dominant/min channel.
                        // RGB buckets split one red heading
                        // into rival clusters and the dominance
                        // guard rejected its own colour.
                        let max_i = (0..3).max_by_key(|&i| p[i]).unwrap() as u8;
                        let key = (max_i, 0, 0);
                        let e = clusters.entry(key)
                            .or_insert((0, [0; 3], 0, [0; 3]));
                        e.0 += 1;
                        for i in 0..3 { e.1[i] += p[i] as u64; }
                        if sat > 130 && lum(p) < 200 {
                            e.2 += 1;
                            for i in 0..3 { e.3[i] += p[i] as u64; }
                        }
                    }
                }
            }
            xx += 2;
        }
        yy += 2;
    }
    if ink < 40 { return None; }
    let mut ranked: Vec<(u64, [u64; 3], u64, [u64; 3])> =
        clusters.into_values().collect();
    ranked.sort_by_key(|c| std::cmp::Reverse(c.0));
    let (core, sum, deep_core, deep_sum) = *ranked.first()?;
    // Deep-core average: anti-aliased edge pixels wash the
    // colour out (pale pink instead of the printed red).
    let (core, sum) = if deep_core >= 20 {
        (deep_core, deep_sum)
    } else {
        (core, sum)
    };
    if core < 20 { return None; }
    let share = coloured as f32 / ink as f32;
    let dominant_share = ranked[0].0 as f32 / ink as f32;
    let second = ranked.get(1).map(|c| c.0).unwrap_or(0);
    if share < 0.35 || dominant_share < 0.30
        || (second > 0 && ranked[0].0 < second * 2) {
        return None;
    }
    Some((
        (sum[0] as f32 / core as f32 / 255.0,
         sum[1] as f32 / core as f32 / 255.0,
         sum[2] as f32 / core as f32 / 255.0),
        share,
    ))
}

/// True when the ink inside a (snapped, tight) bbox is mostly
/// neutral dark — black text, whatever colour the model
/// claimed. Used to clear wrong model colours after snapping.
fn ink_is_neutral_dark(img: &RgbImage, bbox: BBox) -> bool {
    let (x, y, w, h) = bbox.to_pixels(img.width(), img.height());
    let (mut ink, mut neutral) = (0u64, 0u64);
    let mut yy = y;
    while yy < y + h {
        let mut xx = x;
        while xx < x + w {
            let p = img.get_pixel(xx, yy).0;
            if is_ink_any(p) {
                ink += 1;
                if !is_coloured(p) { neutral += 1; }
            }
            xx += 2;
        }
        yy += 2;
    }
    ink >= 40 && neutral as f32 / ink as f32 > 0.65
}

/// Dominant filled colour inside a bar body (the actual
/// ribbon green, not the model's bright guess), ignoring the
/// white title text. Core coloured pixels, dominant cluster.
fn sample_fill_colour(img: &RgbImage, bbox: BBox) -> Option<(f32, f32, f32)> {
    let (x, y, w, h) = bbox.to_pixels(img.width(), img.height());
    let mut clusters: std::collections::HashMap<(u8, u8, u8), (u64, [u64; 3])> =
        std::collections::HashMap::new();
    let mut yy = y;
    while yy < y + h {
        let mut xx = x;
        while xx < x + w {
            let p = img.get_pixel(xx, yy).0;
            if is_coloured(p) {
                let sat = *p.iter().max().unwrap() as i32
                    - *p.iter().min().unwrap() as i32;
                if sat > 60 {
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
    let (count, sum) = clusters.into_values().max_by_key(|c| c.0)?;
    if count < 100 { return None; }
    Some((
        sum[0] as f32 / count as f32 / 255.0,
        sum[1] as f32 / count as f32 / 255.0,
        sum[2] as f32 / count as f32 / 255.0,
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

/// Fraction of a bbox interior (border inset excluded) that
/// is actually filled — not paper-white. A real section bar
/// / filled panel is mostly fill with glyph holes; an
/// invented slab over printed text on white is mostly paper
/// with glyph ink. This is the ground truth the model's
/// fill claim is checked against (bundle 7249c106: black
/// slab invented behind the form title, red slab under the
/// sideways title, navy fill inside the white amount-due
/// box — while the real black owners-manual title bar was
/// demoted for being wide).
fn filled_fraction(img: &RgbImage, bbox: BBox) -> f32 {
    let inset_x = bbox.width() * 0.06;
    let inset_y = bbox.height() * 0.10;
    let inner = BBox {
        x0: bbox.x0 + inset_x, x1: bbox.x1 - inset_x,
        y0: bbox.y0 + inset_y, y1: bbox.y1 - inset_y,
    };
    if inner.width() <= 0.0 || inner.height() <= 0.0 { return 0.0; }
    let (x, y, w, h) = inner.to_pixels(img.width(), img.height());
    let (mut filled, mut total) = (0u64, 0u64);
    let mut yy = y;
    while yy < y + h {
        let mut xx = x;
        while xx < x + w {
            let p = img.get_pixel(xx, yy).0;
            total += 1;
            let sat = *p.iter().max().unwrap() as i32
                - *p.iter().min().unwrap() as i32;
            if lum(p) < 215 || sat > 40 { filled += 1; }
            xx += 2;
        }
        yy += 2;
    }
    if total == 0 { 0.0 } else { filled as f32 / total as f32 }
}

fn fill_is_light(f: Option<(f32, f32, f32)>) -> bool {
    f.map(|c| c.0 * 0.299 + c.1 * 0.587 + c.2 * 0.114 > 0.85)
        .unwrap_or(false)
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
    // A bullet disc/square is about as wide as it is tall;
    // a bold capital blob (the S of "SHIP TO:" on a
    // shipping label, 2026-12-28 self-test: 35px wide,
    // 48px tall) is markedly narrower than tall.
    let (mut ink_top, mut ink_bot) = (y_hi, y_lo);
    for x in blob_start..=blob_end {
        for y in y_lo..y_hi {
            if is_dark(img.get_pixel(x, y).0) {
                ink_top = ink_top.min(y);
                ink_bot = ink_bot.max(y);
            }
        }
    }
    if ink_bot >= ink_top
        && blob_w < (ink_bot + 1 - ink_top) as f32 * 0.85 {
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

/// Text line segments in a region with artwork/bar/border ink
/// masked OUT before projection. The panel segment finder
/// filtered segments after the fact, so a caption sharing a
/// row band with the icon above it (dark rows continuous
/// from icon into caption) vanished with the tall band.
/// Masking crop interiors first leaves the caption rows.
fn text_segments_masked(img: &RgbImage, region: BBox,
                        crop_boxes: &[BBox], bar_boxes: &[BBox],
                        box_boxes: &[BBox],
                        page_h_pt: f32) -> Vec<Band> {
    let (iw, ih) = (img.width() as f32, img.height() as f32);
    let inset = 0.004;
    let (rx0, ry0) = (region.x0 + inset, region.y0 + inset);
    let (rx1, ry1) = (region.x1 - inset, region.y1 - inset);
    if rx1 <= rx0 || ry1 <= ry0 { return Vec::new(); }
    let masked = |fx: f32, fy: f32| -> bool {
        // Panel border ring.
        if (fx - region.x0).abs() < 0.006 || (fx - region.x1).abs() < 0.006
            || (fy - region.y0).abs() < 0.006
            || (fy - region.y1).abs() < 0.006 {
            return true;
        }
        if crop_boxes.iter().chain(bar_boxes.iter()).any(|b| {
            fx >= b.x0 - 0.002 && fx <= b.x1 + 0.002
                && fy >= b.y0 - 0.002 && fy <= b.y1 + 0.002
        }) {
            return true;
        }
        // Any panel border ring (internal dividers included):
        // border columns otherwise make every row a text row.
        box_boxes.iter().any(|b| {
            fx >= b.x0 - 0.006 && fx <= b.x1 + 0.006
                && fy >= b.y0 - 0.006 && fy <= b.y1 + 0.006
                && ((fx - b.x0).abs() < 0.006 || (fx - b.x1).abs() < 0.006
                    || (fy - b.y0).abs() < 0.006
                    || (fy - b.y1).abs() < 0.006)
        })
    };
    let candidate = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y).0;
        // Faded print sits at lum 130-165: the old is_dark
        // (<130) candidate saw only glyph cores, the last
        // body line fragmented into 2px bands, snap gave the
        // paragraph a 4-line box for 5 lines and rebuild
        // shrank it to fit (2026-12-28 self-test
        // noisy-low-contrast, ink ratio 0.77). The row-hit
        // minimum below keeps speckle noise out.
        (lum(p) < 165 || (is_coloured(p) && lum(p) < 175))
            && !masked(x as f32 / iw, y as f32 / ih)
    };
    let (x_lo, x_hi) = ((rx0 * iw) as u32, ((rx1 * iw) as u32).min(img.width()));
    let (y_lo, y_hi) = ((ry0 * ih) as u32, ((ry1 * ih) as u32).min(img.height()));
    if x_hi <= x_lo || y_hi <= y_lo { return Vec::new(); }
    // Row bands of candidate ink.
    let min_row = ((x_hi - x_lo) as f32 * 0.010).max(3.0);
    let mut row_hit = vec![false; (y_hi - y_lo) as usize];
    for y in y_lo..y_hi {
        let mut count = 0u32;
        let mut x = x_lo;
        while x < x_hi {
            if candidate(x, y) { count += 1; }
            x += 2;
        }
        row_hit[(y - y_lo) as usize] = count as f32 >= min_row;
    }
    let gap_merge = ((ih * 0.0025) as usize).max(1);
    let mut bands: Vec<(u32, u32)> = Vec::new();
    let mut y = 0usize;
    while y < row_hit.len() {
        if !row_hit[y] { y += 1; continue; }
        let start = y;
        let mut last = y;
        let mut gap = 0usize;
        while y < row_hit.len() {
            if row_hit[y] { last = y; gap = 0; }
            else {
                gap += 1;
                if gap > gap_merge { break; }
            }
            y += 1;
        }
        bands.push((y_lo + start as u32, y_lo + last as u32 + 1));
        y = last + 1;
    }
    if std::env::var("PT_SNAP_DEBUG").is_ok() {
        eprintln!("snap-debug masked region [{:.3},{:.3},{:.3},{:.3}] x {x_lo}..{x_hi} y {y_lo}..{y_hi} bands {bands:?} crops {crop_boxes:?} bars {bar_boxes:?}",
            region.x0, region.y0, region.x1, region.y1);
    }
    let mut segments: Vec<Band> = Vec::new();
    for (by0, by1) in bands {
        let band_h_pt = (by1 - by0) as f32 / ih * page_h_pt;
        if !(3.5..=34.0).contains(&band_h_pt) { continue; }
        let col_has = |x: u32| (by0..by1).step_by(2).any(|yy| candidate(x, yy));
        // Column divider gap is ~0.02 of page width; a wider
        // merge gap fused neighbouring columns into one segment.
        let gap_px = (iw * 0.017) as u32;
        let mut x = x_lo;
        while x < x_hi {
            if !col_has(x) { x += 2; continue; }
            let start = x;
            let mut last = x;
            let mut gap = 0u32;
            while x < x_hi {
                if col_has(x) { last = x; gap = 0; }
                else {
                    gap += 2;
                    if gap > gap_px { break; }
                }
                x += 2;
            }
            // Refine y to ink rows inside this segment's x range.
            let (mut sy0, mut sy1) = (by1, by0);
            for yy in by0..by1 {
                let mut xx = start;
                let mut hit = false;
                while xx <= last {
                    if candidate(xx, yy) { hit = true; break; }
                    xx += 2;
                }
                if hit { sy0 = sy0.min(yy); sy1 = sy1.max(yy); }
            }
            if sy1 < sy0 { continue; }
            let seg = Band {
                y0: sy0 as f32 / ih, y1: (sy1 + 1) as f32 / ih,
                x0: start as f32 / iw, x1: (last + 2) as f32 / iw,
            };
            let seg_h_pt = (seg.y1 - seg.y0) * page_h_pt;
            let border_line = seg.x1 - seg.x0 > region.width() * 0.85
                && seg_h_pt < 4.5;
            if seg.x1 - seg.x0 >= 0.018 && seg_h_pt >= 3.0 && !border_line {
                segments.push(seg);
            }
        }
    }
    segments.sort_by(|a, b| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)));
    segments
}

/// Ink coverage along one rectangle side (sampled between the
/// corners, so rounded corners do not count against it).
fn side_coverage(img: &RgbImage, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let (iw, ih) = (img.width() as f32, img.height() as f32);
    let steps = 120;
    let (mut ink, mut total) = (0u32, 0u32);
    for s in 0..=steps {
        let t = 0.06 + 0.88 * s as f32 / steps as f32;
        let fx = x0 + (x1 - x0) * t;
        let fy = y0 + (y1 - y0) * t;
        // Small perpendicular search: the line position is a
        // grouped centre and may sit a pixel off the stroke.
        let mut hit = false;
        for off in [-0.003f32, -0.0015, 0.0, 0.0015, 0.003] {
            let (px, py) = if (x1 - x0).abs() > (y1 - y0).abs() {
                (fx, fy + off)
            } else {
                (fx + off, fy)
            };
            if px < 0.0 || px >= 1.0 || py < 0.0 || py >= 1.0 { continue; }
            if is_ink_any(img.get_pixel((px * iw) as u32, (py * ih) as u32).0) {
                hit = true;
                break;
            }
        }
        total += 1;
        if hit { ink += 1; }
    }
    ink as f32 / total.max(1) as f32
}

/// Synthesize panel boxes from source border lines when the
/// model emitted no box/table for a bordered panel (this
/// bundle: rounded green card borders completely missing).
/// A candidate rectangle from long border lines must have
/// ink along all four sides and near all four corners, must
/// not duplicate an existing box/table, and must contain
/// existing content. Border colour is sampled afterwards by
/// the panel-box path (from_panel_table is set).
fn synthesize_panels(layout: &mut PageLayout, img: &RgbImage,
                     notes: &mut Vec<String>) {
    // Short boxes count: the amount-due box is ~11% of page
    // height and the office-use box ~15%, so a 22% vertical
    // run threshold never saw their sides and both borders
    // went missing (54d57e75). Side-coverage / inside-paper
    // / divided checks below reject the extra candidates.
    let vlines = line_positions(img, true, 0.07);
    let hlines = line_positions(img, false, 0.10);
    if std::env::var("PT_SNAP_DEBUG").is_ok() {
        eprintln!("snap-debug synthesize vlines {vlines:?} hlines {hlines:?}");
    }
    if vlines.len() < 2 || hlines.len() < 2 { return; }
    let existing: Vec<BBox> = layout.blocks.iter()
        .filter(|b| matches!(b.kind, BlockKind::Box | BlockKind::Table))
        .map(|b| b.bbox).collect();
    let iou = |a: &BBox, b: &BBox| {
        let inter = a.intersection_area(b);
        inter / (a.area() + b.area() - inter).max(f32::EPSILON)
    };
    let mut candidates: Vec<(f32, BBox)> = Vec::new();
    for (xi, &x0) in vlines.iter().enumerate() {
        for &x1 in &vlines[xi + 1..] {
            if !(0.12..=0.97).contains(&(x1 - x0)) { continue; }
            for (yi, &y0) in hlines.iter().enumerate() {
                for &y1 in &hlines[yi + 1..] {
                    if !(0.05..=0.99).contains(&(y1 - y0)) { continue; }
                    let rect = BBox { x0, y0, x1, y1 };
                    if existing.iter().any(|e| iou(&rect, e) > 0.30) {
                        continue;
                    }
                    // A genuine table inside is not a panel.
                    let table_inside = layout.blocks.iter().any(|b| {
                        b.kind == BlockKind::Table
                            && b.bbox.area() > 0.4 * rect.area()
                            && b.bbox.x0 >= x0 - 0.02 && b.bbox.x1 <= x1 + 0.02
                            && b.bbox.y0 >= y0 - 0.02 && b.bbox.y1 <= y1 + 0.02
                    });
                    if table_inside { continue; }
                    let contained_early = layout.blocks.iter()
                        .filter(|b| !matches!(b.kind,
                            BlockKind::Box | BlockKind::Table))
                        .filter(|b| {
                            let (cx, cy) = ((b.bbox.x0 + b.bbox.x1) / 2.0,
                                            (b.bbox.y0 + b.bbox.y1) / 2.0);
                            cx > x0 && cx < x1 && cy > y0 && cy < y1
                        }).count();
                    if contained_early < 1 { continue; }
                    let sides = [
                        side_coverage(img, x0, y0, x1, y0),
                        side_coverage(img, x0, y1, x1, y1),
                        side_coverage(img, x0, y0, x0, y1),
                        side_coverage(img, x1, y0, x1, y1),
                    ];
                    if std::env::var("PT_SNAP_DEBUG").is_ok()
                        && rect.width() > 0.3 && rect.height() > 0.5 {
                        eprintln!("snap-debug panel candidate [{:.3},{:.3},{:.3},{:.3}] sides {sides:?}",
                            rect.x0, rect.y0, rect.x1, rect.y1);
                    }
                    if sides.iter().any(|s| *s < 0.88) { continue; }
                    let mean = sides.iter().sum::<f32>() / 4.0;
                    if mean < 0.92 { continue; }
                    // A panel border is a thin stroke: just
                    // inside each side is mostly paper. This
                    // rejects rectangles assembled from a bar
                    // edge + panel sides + a text line, whose
                    // "sides" have solid fill inside them.
                    let inside = [
                        side_coverage(img, x0, y0 + 0.012, x1, y0 + 0.012),
                        side_coverage(img, x0, y1 - 0.012, x1, y1 - 0.012),
                        side_coverage(img, x0 + 0.012, y0, x0 + 0.012, y1),
                        side_coverage(img, x1 - 0.012, y0, x1 - 0.012, y1),
                    ];
                    if std::env::var("PT_SNAP_DEBUG").is_ok() {
                        eprintln!("snap-debug panel [{:.3},{:.3},{:.3},{:.3}] inside {inside:?}",
                            rect.x0, rect.y0, rect.x1, rect.y1);
                    }
                    if inside.iter().any(|s| *s > 0.45) { continue; }
                    // Two side-by-side panels also form an
                    // outer rectangle; a full border line
                    // dividing the interior means it is two
                    // panels, not one.
                    let divided = vlines.iter().any(|&vx| {
                        vx > x0 + 0.03 && vx < x1 - 0.03
                            && side_coverage(img, vx, y0, vx, y1) > 0.85
                    }) || hlines.iter().any(|&hy| {
                        hy > y0 + 0.03 && hy < y1 - 0.03
                            && side_coverage(img, x0, hy, x1, hy) > 0.85
                    });
                    if divided { continue; }
                    // Panels do not swallow a section bar.
                    let swallows_bar = layout.blocks.iter().any(|b| {
                        b.kind == BlockKind::SectionBar
                            && rect.intersection_area(&b.bbox)
                                > 0.10 * rect.area()
                    });
                    if swallows_bar { continue; }
                    // Ink near each corner: a rounded arc
                    // passes through the corner square even
                    // though the corner point itself is white;
                    // a bar top edge + panel sides rectangle
                    // has empty top corners and is rejected.
                    let corner_ok = [(x0, y0), (x1, y0), (x0, y1), (x1, y1)]
                        .iter().all(|&(cx, cy)| {
                            let (iw, ih) = (img.width() as f32,
                                            img.height() as f32);
                            let (mut ink, mut total) = (0u32, 0u32);
                            let mut fy = cy - 0.025;
                            while fy < cy + 0.025 {
                                let mut fx = cx - 0.025;
                                while fx < cx + 0.025 {
                                    if fx >= 0.0 && fx < 1.0
                                        && fy >= 0.0 && fy < 1.0 {
                                        total += 1;
                                        if is_ink_any(img.get_pixel(
                                            (fx * iw) as u32,
                                            (fy * ih) as u32).0) {
                                            ink += 1;
                                        }
                                    }
                                    fx += 0.0025;
                                }
                                fy += 0.0025;
                            }
                            total > 0 && ink as f32 / total as f32 > 0.008
                        });
                    if !corner_ok { continue; }
                    let contained = layout.blocks.iter()
                        .filter(|b| !matches!(b.kind,
                            BlockKind::Box | BlockKind::Table))
                        .filter(|b| {
                            let (cx, cy) = ((b.bbox.x0 + b.bbox.x1) / 2.0,
                                            (b.bbox.y0 + b.bbox.y1) / 2.0);
                            cx > x0 && cx < x1 && cy > y0 && cy < y1
                        }).count();
                    if std::env::var("PT_SNAP_DEBUG").is_ok() {
                        eprintln!("snap-debug panel [{:.3},{:.3},{:.3},{:.3}] divided {divided} swallows {swallows_bar} corner {corner_ok} contained {contained}",
                            rect.x0, rect.y0, rect.x1, rect.y1);
                    }
                    // One block inside is enough: amount-due /
                    // office-use boxes hold a single text block.
                    if contained < 1 { continue; }
                    let edge_sides = [x0 < 0.004, x1 > 0.996,
                                      y0 < 0.004, y1 > 0.996]
                        .iter().filter(|e| **e).count() as f32;
                    candidates.push((
                        mean.powi(4) * rect.area() - 0.05 * edge_sides,
                        rect));
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut accepted: Vec<BBox> = Vec::new();
    for (_, rect) in candidates {
        if accepted.iter().any(|a| iou(&rect, a) > 0.45) { continue; }
        accepted.push(rect);
        if accepted.len() >= 6 { break; }
    }
    if accepted.is_empty() { return; }
    let template = layout.blocks.first().cloned();
    for rect in accepted {
        let Some(mut block) = template.clone() else { break };
        block.kind = BlockKind::Box;
        block.bbox = rect;
        block.text = String::new();
        block.rows = Vec::new();
        block.grid = false;
        block.fill = None;
        block.fill2 = None;
        block.gradient_stops = Vec::new();
        block.stroke = None;
        block.shape = None;
        block.color = None;
        block.font_size_pt = None;
        block.obscured = false;
        block.from_panel_table = true;
        block.corner_radius_pt = Some(10.0);
        block.line_width_pt = Some(1.0);
        notes.push(format!(
            "ink-snap: synthesized panel box [{:.3},{:.3},{:.3},{:.3}] from source border lines (model emitted no box/table)",
            rect.x0, rect.y0, rect.x1, rect.y1));
        layout.blocks.push(block);
    }
}

/// Coverage completion: significant source ink not covered by
/// any block becomes a cleaned diagram crop, so nothing
/// silently drops (the heart artwork and the "support!" line
/// the model omitted). Covered = crop/bar/text/badge/table
/// bboxes plus panel border rings. Nearby unclaimed
/// components merge (letters of a missed word, heart+orbit).
fn coverage_completion(layout: &mut PageLayout, img: &RgbImage,
                       notes: &mut Vec<String>) {
    let step = 2u32;
    let (gw, gh) = ((img.width() / step).max(1), (img.height() / step).max(1));
    let mut covered = vec![false; (gw * gh) as usize];
    let fill_rect = |covered: &mut Vec<bool>, b: BBox, pad: f32| {
        let x0 = (((b.x0 - pad) * gw as f32) as i32).max(0) as u32;
        let y0 = (((b.y0 - pad) * gh as f32) as i32).max(0) as u32;
        let x1 = (((b.x1 + pad) * gw as f32).ceil() as i32)
            .clamp(0, gw as i32) as u32;
        let y1 = (((b.y1 + pad) * gh as f32).ceil() as i32)
            .clamp(0, gh as i32) as u32;
        for gy in y0..y1.min(gh) {
            for gx in x0..x1.min(gw) {
                covered[(gy * gw + gx) as usize] = true;
            }
        }
    };
    for b in &layout.blocks {
        match b.kind {
            BlockKind::Box => {
                // Border ring only; the interior must still
                // account for its own content.
                let ring = 0.008;
                fill_rect(&mut covered, BBox {
                    x0: b.bbox.x0, y0: b.bbox.y0,
                    x1: b.bbox.x1, y1: b.bbox.y0 + ring }, 0.002);
                fill_rect(&mut covered, BBox {
                    x0: b.bbox.x0, y0: b.bbox.y1 - ring,
                    x1: b.bbox.x1, y1: b.bbox.y1 }, 0.002);
                fill_rect(&mut covered, BBox {
                    x0: b.bbox.x0, y0: b.bbox.y0,
                    x1: b.bbox.x0 + ring, y1: b.bbox.y1 }, 0.002);
                fill_rect(&mut covered, BBox {
                    x0: b.bbox.x1 - ring, y0: b.bbox.y0,
                    x1: b.bbox.x1, y1: b.bbox.y1 }, 0.002);
                if !b.text.trim().is_empty() {
                    fill_rect(&mut covered, b.bbox, 0.004);
                }
            }
            BlockKind::Text => fill_rect(&mut covered, b.bbox, 0.005),
            _ => fill_rect(&mut covered, b.bbox, 0.003),
        }
    }
    // Unclaimed ink components.
    let mut mask = vec![false; (gw * gh) as usize];
    for gy in 0..gh {
        for gx in 0..gw {
            let idx = (gy * gw + gx) as usize;
            mask[idx] = !covered[idx]
                && is_ink_any(img.get_pixel(gx * step, gy * step).0);
        }
    }
    let mut seen = vec![false; mask.len()];
    let mut comps: Vec<(BBox, usize)> = Vec::new();
    for start in 0..mask.len() {
        if !mask[start] || seen[start] { continue; }
        let (mut mnx, mut mny, mut mxx, mut mxy, mut count) =
            (u32::MAX, u32::MAX, 0u32, 0u32, 0usize);
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(idx) = stack.pop() {
            let (x, y) = ((idx as u32) % gw, (idx as u32) / gw);
            mnx = mnx.min(x); mny = mny.min(y);
            mxx = mxx.max(x); mxy = mxy.max(y);
            count += 1;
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
            x1: (mxx + 1) as f32 / gw as f32,
            y1: (mxy + 1) as f32 / gh as f32,
        }, count));
    }
    // Merge nearby components into groups.
    let n = comps.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut Vec<usize>, mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..n {
        for j in (i + 1)..n {
            let (a, b) = (comps[i].0, comps[j].0);
            let gap_x = (a.x0 - b.x1).max(b.x0 - a.x1);
            let gap_y = (a.y0 - b.y1).max(b.y0 - a.y1);
            if gap_x < 0.018 && gap_y < 0.014 {
                let (ra, rb) = (find(&mut parent, i), find(&mut parent, j));
                if ra != rb { parent[ra] = rb; }
            }
        }
    }
    let mut groups: std::collections::HashMap<usize, (BBox, usize)> =
        std::collections::HashMap::new();
    for (i, (bbox, count)) in comps.into_iter().enumerate() {
        let root = find(&mut parent, i);
        let e = groups.entry(root).or_insert((bbox, 0));
        e.0 = BBox {
            x0: e.0.x0.min(bbox.x0), y0: e.0.y0.min(bbox.y0),
            x1: e.0.x1.max(bbox.x1), y1: e.0.y1.max(bbox.y1),
        };
        e.1 += count;
    }
    let box_boxes: Vec<BBox> = layout.blocks.iter()
        .filter(|b| b.kind == BlockKind::Box).map(|b| b.bbox).collect();
    let mut additions: Vec<(usize, BBox)> = Vec::new();
    for (bbox, count) in groups.into_values() {
        if count < 50 { continue; }
        // Tiny stray marks (form page top, 54d57e75) are scan
        // noise, not content: a very small crop needs real ink.
        if bbox.area() < 0.0012 && count < 140 { continue; }
        if bbox.width() < 0.018 && bbox.height() < 0.018 { continue; }
        if bbox.area() > 0.30 {
            // A whole missing column merges with its neighbours
            // (bars/dividers) into one huge group; skipping it
            // dropped the Spanish/French columns entirely when
            // vision truncated (bundle d0875a72 page 3). Split
            // by detected columns (else thirds) and crop each
            // slice that still holds unclaimed ink; the
            // covered-fraction check below rejects slices that
            // duplicate native blocks.
            let slices: Vec<BBox> = match column_regions(img, layout) {
                Some(cols) => cols,
                None => (0..3).map(|i| BBox {
                    x0: i as f32 / 3.0, y0: 0.0,
                    x1: (i + 1) as f32 / 3.0, y1: 1.0 }).collect(),
            };
            for col in slices {
                let tile = BBox {
                    x0: bbox.x0.max(col.x0), y0: bbox.y0,
                    x1: bbox.x1.min(col.x1), y1: bbox.y1 };
                if tile.width() < 0.05 || tile.height() < 0.05 { continue; }
                let (tx0, ty0) = ((tile.x0 * gw as f32) as u32,
                                  (tile.y0 * gh as f32) as u32);
                let (tx1, ty1) = (((tile.x1 * gw as f32).ceil() as u32).min(gw),
                                  ((tile.y1 * gh as f32).ceil() as u32).min(gh));
                let mut tile_ink = 0usize;
                for gy in ty0..ty1 {
                    for gx in tx0..tx1 {
                        if mask[(gy * gw + gx) as usize] { tile_ink += 1; }
                    }
                }
                if tile_ink >= 50 {
                    additions.push((tile_ink, tile));
                }
            }
            continue;
        }
        let density = count as f32
            / (bbox.width() * gw as f32 * bbox.height() * gh as f32).max(1.0);
        if density < 0.06 { continue; }
        // Thin remnants hugging a panel border (rounded
        // corners, anti-aliased edge) are the border itself.
        let thin = (bbox.width() > 0.18 && bbox.height() < 0.012)
            || (bbox.height() > 0.18 && bbox.width() < 0.012);
        let near_border = box_boxes.iter().any(|p| {
            let cx = (bbox.x0 + bbox.x1) / 2.0;
            let cy = (bbox.y0 + bbox.y1) / 2.0;
            ((cx - p.x0).abs() < 0.014 || (cx - p.x1).abs() < 0.014)
                && cy > p.y0 - 0.02 && cy < p.y1 + 0.02
                || ((cy - p.y0).abs() < 0.014 || (cy - p.y1).abs() < 0.014)
                    && cx > p.x0 - 0.02 && cx < p.x1 + 0.02
        });
        if thin && near_border { continue; }
        // Scan-edge strips along the page boundary are not
        // document content.
        let edge_strip = (bbox.height() < 0.012
                && (bbox.y0 < 0.004 || bbox.y1 > 0.996))
            || (bbox.width() < 0.012
                && (bbox.x0 < 0.004 || bbox.x1 > 0.996));
        if edge_strip { continue; }
        if near_border && bbox.width() < 0.045 && bbox.height() < 0.045
            && count < 250 {
            continue;
        }
        additions.push((count, bbox));
    }
    additions.sort_by_key(|a| std::cmp::Reverse(a.0));
    let template = layout.blocks.first().cloned();
    let existing_boxes: Vec<BBox> = layout.blocks.iter()
        .filter(|b| b.kind != BlockKind::Box)
        .map(|b| b.bbox).collect();
    let native_structure: Vec<BBox> = layout.blocks.iter()
        .filter(|b| matches!(b.kind,
            BlockKind::Table | BlockKind::SectionBar))
        .map(|b| b.bbox).collect();
    for (count, bbox) in additions.into_iter().take(14) {
        // Ink inside a native table/bar is redrawn by it
        // (grid, cells, fill, title); cropping it doubles
        // the table/bar as scanned image under/over the
        // native copy (7249c106 owners-manual table crop
        // over the native slab). Masking cannot save this
        // when the native bbox sits a few percent off.
        if native_structure.iter().any(|s| {
            bbox.intersection_area(s) > 0.35 * bbox.area().max(f32::EPSILON)
        }) {
            notes.push(format!(
                "ink-snap: coverage crop [{:.3},{:.3},{:.3},{:.3}] skipped (inside a native table/bar)",
                bbox.x0, bbox.y0, bbox.x1, bbox.y1));
            continue;
        }
        // A coverage bbox mostly covered by existing blocks
        // would duplicate content already drawn (miniature
        // duplicate text columns); the unclaimed ink inside
        // it is the gaps between those blocks, not a drop.
        // Padded: native bboxes sit off the scanned glyphs,
        // and a group bbox spanning native lines between
        // unclaimed bits duplicates those lines as image
        // (seed 58138). 0.6 let most of those through.
        let covered_frac: f32 = existing_boxes.iter()
            .map(|b| bbox.intersection_area(&BBox {
                x0: (b.x0 - 0.008).max(0.0),
                y0: (b.y0 - 0.006).max(0.0),
                x1: (b.x1 + 0.008).min(1.0),
                y1: (b.y1 + 0.006).min(1.0),
            })).sum::<f32>()
            / bbox.area().max(f32::EPSILON);
        if covered_frac > 0.35 {
            notes.push(format!(
                "ink-snap: coverage crop [{:.3},{:.3},{:.3},{:.3}] skipped ({:.0}% already covered by existing blocks)",
                bbox.x0, bbox.y0, bbox.x1, bbox.y1, covered_frac * 100.0));
            continue;
        }
        let Some(mut block) = template.clone() else { break };
        let padded = BBox {
            x0: (bbox.x0 - 0.004).max(0.0),
            y0: (bbox.y0 - 0.004).max(0.0),
            x1: (bbox.x1 + 0.004).min(1.0),
            y1: (bbox.y1 + 0.004).min(1.0),
        };
        block.kind = BlockKind::Diagram;
        block.bbox = padded;
        block.text = String::new();
        block.rows = Vec::new();
        block.grid = false;
        block.fill = None;
        block.fill2 = None;
        block.gradient_stops = Vec::new();
        block.stroke = None;
        block.shape = None;
        block.color = None;
        block.font_size_pt = None;
        block.obscured = false;
        block.from_panel_table = false;
        block.from_coverage = true;
        block.corner_radius_pt = None;
        notes.push(format!(
            "ink-snap: coverage crop added for unclaimed ink [{:.3},{:.3},{:.3},{:.3}] ({count} ink samples; model omitted it)",
            padded.x0, padded.y0, padded.x1, padded.y1));
        layout.blocks.push(block);
    }
}


/// Receipt arithmetic: a misread digit in Subtotal/TOTAL is
/// corrected only when the document's own numbers prove it
/// — item amounts sum to a different subtotal and that sum
/// plus tax equals the printed total (or subtotal+tax
/// proves the total). Anything ambiguous is left exactly as
/// transcribed (54d57e75: Subtotal 25.53, items sum 26.53,
/// tax 1.59, TOTAL 28.12).
fn receipt_arithmetic(layout: &mut PageLayout, notes: &mut Vec<String>) {
    // (block, line, label, amount, amount text)
    let mut found: Vec<(usize, usize, &'static str, f32, String)> = Vec::new();
    let mut items: Vec<f32> = Vec::new();
    for (bi, block) in layout.blocks.iter().enumerate() {
        if block.kind != BlockKind::Text || block.obscured { continue; }
        for (li, line) in block.text.lines().enumerate() {
            let lower = line.to_lowercase();
            let amounts: Vec<(f32, String)> = {
                let mut out = Vec::new();
                let chars: Vec<char> = line.chars().collect();
                let mut i = 0;
                while i < chars.len() {
                    if chars[i].is_ascii_digit() {
                        let start = i;
                        while i < chars.len()
                            && (chars[i].is_ascii_digit() || chars[i] == '.'
                                || chars[i] == ',') { i += 1; }
                        let tok: String = chars[start..i].iter().collect();
                        let clean = tok.replace(',', "");
                        if clean.matches('.').count() == 1
                            && clean.split('.').nth(1)
                                .map(|f| f.len() == 2).unwrap_or(false) {
                            if let Ok(v) = clean.parse::<f32>() {
                                out.push((v, tok));
                            }
                        }
                    } else { i += 1; }
                }
                out
            };
            let Some((amount, amount_text)) = amounts.last().cloned()
            else { continue };
            let label = if lower.contains("subtotal")
                || lower.contains("sub total") {
                "subtotal"
            } else if lower.contains("total") {
                "total"
            } else if lower.contains("tax") {
                "tax"
            } else if lower.contains("cash") || lower.contains("change")
                || lower.contains("balance") || lower.contains("due") {
                "other"
            } else {
                "item"
            };
            if label == "item" {
                // Only item lines above a subtotal count; the
                // caller order is reading order, so items
                // after the subtotal are not summed (checked
                // by only summing until subtotal seen below).
                if !found.iter().any(|f| f.2 == "subtotal") {
                    items.push(amount);
                }
            } else if label != "other" {
                found.push((bi, li, label, amount, amount_text));
            }
        }
    }
    let get = |label: &str| found.iter().find(|f| f.2 == label);
    let (Some(sub), Some(tax), Some(total)) =
        (get("subtotal"), get("tax"), get("total")) else { return };
    if items.len() < 2 { return; }
    let sum: f32 = items.iter().sum();
    let cents = |v: f32| (v * 100.0).round() as i64;
    let rewrite = |layout: &mut PageLayout,
                   entry: &(usize, usize, &'static str, f32, String),
                   value: f32, notes: &mut Vec<String>| {
        let (bi, li, label, old, old_text) = entry.clone();
        let new_text = format!("{value:.2}");
        let block = &mut layout.blocks[bi];
        let mut lines: Vec<String> =
            block.text.lines().map(|l| l.to_string()).collect();
        if li < lines.len() && lines[li].contains(&old_text) {
            lines[li] = lines[li].replacen(&old_text, &new_text, 1);
            block.text = lines.join("\n");
            notes.push(format!(
                "auto-repair: receipt {label} {old:.2} -> {new_text} (item amounts sum to {sum:.2}, tax {:.2}, total {:.2})",
                tax.3, total.3));
        }
    };
    if cents(sum) != cents(sub.3)
        && cents(sum + tax.3) == cents(total.3) {
        let entry = sub.clone();
        rewrite(layout, &entry, sum, notes);
    } else if cents(sub.3) == cents(sum)
        && cents(sub.3 + tax.3) != cents(total.3) {
        let entry = total.clone();
        let value = sub.3 + tax.3;
        rewrite(layout, &entry, value, notes);
    }
}

/// Post-snap overlap resolution. Snapping can land two text
/// blocks on top of each other (receipt fragments, warranty
/// columns bleeding together, 54d57e75): a contained copy
/// drops, side-by-side blocks clip at the gutter between
/// them, and a stacked block shifts down into free space.
/// Blocks are never shifted up or left over a neighbour.
fn resolve_text_overlaps(layout: &mut PageLayout, notes: &mut Vec<String>) {
    let mut drop = vec![false; layout.blocks.len()];
    for i in 0..layout.blocks.len() {
        if drop[i] { continue; }
        for j in (i + 1)..layout.blocks.len() {
            if drop[j] { continue; }
            let (a, b) = (&layout.blocks[i], &layout.blocks[j]);
            if a.kind != BlockKind::Text || b.kind != BlockKind::Text
                || a.obscured || b.obscured
                || a.text.trim().is_empty() || b.text.trim().is_empty() {
                continue;
            }
            let inter = a.bbox.intersection_area(&b.bbox);
            let smaller = a.bbox.area().min(b.bbox.area())
                .max(f32::EPSILON);
            if inter <= 0.15 * smaller { continue; }
            let (ta, tb) = (word_tokens(&a.text), word_tokens(&b.text));
            let contained = token_containment(&ta, &tb)
                .max(token_containment(&tb, &ta));
            if contained >= 0.6 && ta.len() != tb.len() {
                let victim = if ta.len() < tb.len() { i } else { j };
                drop[victim] = true;
                notes.push(format!(
                    "ink-snap: dropped overlapping duplicate text {victim} ({:.0}% of its text in the block it covered)",
                    contained * 100.0));
                if victim == i { break; }
                continue;
            }
            let y_close = ((a.bbox.y0 + a.bbox.y1) / 2.0
                - (b.bbox.y0 + b.bbox.y1) / 2.0).abs() < 0.025;
            if y_close {
                // Side-by-side: clip at the gutter midpoint
                // between the two left edges' owners.
                let (left, right) = if a.bbox.x0 <= b.bbox.x0 {
                    (i, j)
                } else { (j, i) };
                let boundary = layout.blocks[right].bbox.x0 - 0.004;
                let lw = layout.blocks[left].bbox.width();
                if boundary > layout.blocks[left].bbox.x0 + lw * 0.4
                    && layout.blocks[left].bbox.x1 > boundary {
                    layout.blocks[left].bbox.x1 = boundary;
                    notes.push(format!(
                        "ink-snap: text {left} clipped at column gutter {boundary:.3} (was overlapping text {right})"));
                }
                continue;
            }
            // Stacked: shift the lower block down clear of
            // the upper one when the move is small.
            let (upper, lower) = if a.bbox.y0 <= b.bbox.y0 {
                (i, j)
            } else { (j, i) };
            let shift = layout.blocks[upper].bbox.y1 + 0.003
                - layout.blocks[lower].bbox.y0;
            if shift > 0.0 && shift <= 0.05
                && layout.blocks[lower].bbox.y1 + shift <= 1.0 {
                layout.blocks[lower].bbox.y0 += shift;
                layout.blocks[lower].bbox.y1 += shift;
                notes.push(format!(
                    "ink-snap: text {lower} shifted down {shift:.3} clear of text {upper}"));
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

/// Body-size normalization by line height: printed body
/// text is one size, but per-block estimates left form
/// labels huge, the assistance line microscopic and the
/// office line tiny on one page (54d57e75). Body-like
/// blocks (>=12 chars) outside [0.65, 1.5]x the dominant
/// size are pulled into range; a grown block's bbox widens
/// (single line) / deepens so draw-time shrink-to-fit does
/// not undo it, without crossing a same-band neighbour.
/// Short headings/titles keep their size. Returns the
/// dominant size when one exists.
fn normalize_body_fonts(layout: &mut PageLayout, page_w_pt: f32,
                        page_h_pt: f32,
                        notes: &mut Vec<String>) -> Option<f32> {
    let mut fonts: Vec<f32> = layout.blocks.iter()
        .filter(|b| b.kind == BlockKind::Text && !b.obscured
            && b.text.trim().chars().count() >= 12)
        .filter_map(|b| b.font_size_pt)
        .filter(|f| *f > 0.0)
        .collect();
    if fonts.len() < 4 { return None; }
    fonts.sort_by(|a, b| a.total_cmp(b));
    let median = fonts[fonts.len() / 2];
    if median <= 0.0 { return None; }
    let others: Vec<BBox> = layout.blocks.iter()
        .filter(|b| b.kind == BlockKind::Text).map(|b| b.bbox).collect();
    let mut changed = 0usize;
    for block in layout.blocks.iter_mut() {
        if block.kind != BlockKind::Text || block.obscured {
            continue;
        }
        let Some(f) = block.font_size_pt else { continue };
        // Short blocks: only near-body lines ("refund.")
        // and tiny fragments normalize; a short heading at
        // display size keeps it. The protection is for
        // larger-than-body headings — a short label below
        // body size ("Date:", "Reference:" sharing a segment
        // with its neighbour and keeping the staged estimate)
        // pulls up toward body size like any other label.
        let chars = block.text.trim().chars().count();
        if chars < 12
            && f > median * 1.18 {
            continue;
        }
        let target = if f < median * 0.65
            || (chars < 24 && f < median * 0.80) {
            median * 0.92
        } else if f > median * 1.5 {
            median * 1.25
        } else if (f / median - 1.0).abs() <= 0.18
            && (f - median).abs() > 0.05 {
            median
        } else {
            continue;
        };
        block.font_size_pt = Some(target);
        changed += 1;
        if target > f {
            // Widen a single-line bbox to hold the text at
            // the restored size, stopping at a neighbour.
            let longest = block.text.lines()
                .map(|l| l.chars().count()).max().unwrap_or(0) as f32;
            if block.text.lines().count() <= 1 && longest > 0.0 {
                let need_w = longest * target * 0.48 / page_w_pt.max(1.0);
                if block.bbox.width() < need_w {
                    let mut cap = 0.98f32;
                    for o in &others {
                        let y_overlap = o.y0 < block.bbox.y1
                            && o.y1 > block.bbox.y0;
                        if y_overlap && o.x0 > block.bbox.x0 + 0.01 {
                            cap = cap.min(o.x0 - 0.005);
                        }
                    }
                    block.bbox.x1 = (block.bbox.x0 + need_w).min(cap)
                        .max(block.bbox.x1);
                }
            }
            let lines = block.text.lines().count().max(1) as f32;
            let need_h = lines * target * 1.25 / page_h_pt.max(1.0);
            if block.bbox.height() < need_h {
                block.bbox.y1 = (block.bbox.y0 + need_h).min(1.0);
            }
        }
    }
    if changed > 0 {
        notes.push(format!(
            "ink-snap: normalized {changed} text block(s) toward dominant body size {median:.1}pt (line-height sizing)"));
    }
    Some(median)
}

/// A gutter split is only a column split when both sides
/// carry real ink and real blocks. A centred receipt or a
/// form's label/field gap has an empty side or blocks on
/// one side only; splitting there cut lines in half and
/// snapped fragments onto partial segments (54d57e75).
fn gutter_split_ok(left_ink_frac: f32, right_ink_frac: f32,
                   left_blocks: usize, right_blocks: usize) -> bool {
    left_ink_frac >= 0.18 && right_ink_frac >= 0.18
        && left_blocks >= 2 && right_blocks >= 2
}

/// Crop area to mask out of text-segment finding, trimmed
/// above a caption/digits line at the crop's bottom. A
/// barcode crop that includes its digit line (or a diagram
/// including its caption) hid that line from segment
/// finding, so the native caption snapped elsewhere and
/// the scanned caption stayed in the crop — duplicated
/// (54d57e75 manual/receipt). Unmasking the bottom text
/// band lets the native block claim it; cleanup then masks
/// the scanned glyphs inside the crop.
fn crop_mask_box(img: &RgbImage, bbox: BBox) -> BBox {
    let bands = row_bands(img, bbox.x0, bbox.x1, is_dark, 0.02, 0.0015);
    let inside: Vec<&Band> = bands.iter()
        .filter(|b| b.y1 > bbox.y0 && b.y0 < bbox.y1).collect();
    if inside.len() < 2 { return bbox; }
    let last = inside[inside.len() - 1];
    let prev = inside[inside.len() - 2];
    let band_h = last.y1 - last.y0;
    let gap = last.y0 - prev.y1;
    if band_h <= 0.04 && gap >= 0.005
        && last.y0 > bbox.y0 + bbox.height() * 0.45 {
        return BBox { y1: (last.y0 - 0.002).max(bbox.y0 + 0.01), ..bbox };
    }
    bbox
}

/// Mostly letters, not digits: barcode digit captions are
/// dense ink at a larger size than body text, which the
/// density-based bold inference read as a bold heading and
/// drew heavy (2026-12-27 self-test thermal receipt).
fn mostly_alpha(text: &str) -> bool {
    let alpha = text.chars().filter(|c| c.is_alphabetic()).count();
    let digit = text.chars().filter(|c| c.is_ascii_digit()).count();
    alpha > digit
}

/// Snap layout boxes to source ink. `page_h_pt` is the real page
/// height (font/pitch maths must not assume Letter).
pub fn snap_layout_to_ink(layout: &mut PageLayout, img: &RgbImage,
                          page_w_pt: f32, page_h_pt: f32) -> Vec<String> {
    let mut notes = Vec::new();
    if img.width() < 50 || img.height() < 50 { return notes; }

    // Blank-page hallucination guard: a nearly blank scan
    // (only edge artefacts) made the model invent a whole
    // CONTENTS page. If the interior has almost no ink and
    // no text-line bands, the layout cannot be real —
    // output a blank page, never invented content.
    {
        let (iw, ih) = (img.width(), img.height());
        let (x_lo, x_hi) = ((iw as f32 * 0.02) as u32, (iw as f32 * 0.98) as u32);
        let (mut ink, mut total) = (0u64, 0u64);
        let mut text_bands = 0usize;
        let mut band_start: Option<u32> = None;
        let mut last_text_row = 0u32;
        let mut y = 0u32;
        while y < ih {
            let (mut row_ink, mut row_total) = (0u32, 0u32);
            let mut x = x_lo;
            while x < x_hi {
                row_total += 1;
                if is_ink_any(img.get_pixel(x, y).0) { row_ink += 1; }
                x += 2;
            }
            ink += row_ink as u64;
            total += row_total as u64;
            let frac = row_ink as f32 / row_total.max(1) as f32;
            if (0.008..0.65).contains(&frac) {
                if band_start.is_none() { band_start = Some(y); }
                last_text_row = y;
            } else if let Some(start) = band_start {
                if y - last_text_row > 4 {
                    if (last_text_row - start) as f32 / ih as f32 >= 0.006 {
                        text_bands += 1;
                    }
                    band_start = None;
                }
            }
            y += 2;
        }
        if let Some(start) = band_start {
            if (last_text_row - start) as f32 / ih as f32 >= 0.006 {
                text_bands += 1;
            }
        }
        let inner_ink = ink as f32 / total.max(1) as f32;
        let layout_chars: usize = layout.blocks.iter()
            .map(|b| b.text.chars().count()).sum();
        if layout_chars > 60 && inner_ink < 0.01 && text_bands < 2 {
            notes.push(format!(
                "ink-snap: blank page (interior ink {:.3}, {text_bands} text band(s)) but layout claimed {layout_chars} chars; invented layout dropped, page left blank",
                inner_ink));
            layout.blocks.clear();
            return notes;
        }
    }

    // Section bars: filled colour bands, assigned in order.
    // Side-by-side bars share rows, so each colour band is
    // split into x segments by column projection within it.
    let mut bar_bands: Vec<Band> = Vec::new();
    for band in row_bands(img, 0.0, 1.0, is_coloured, 0.18, 0.002) {
        if !(0.008..=0.14).contains(&(band.y1 - band.y0)) { continue; }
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
                c as f32 > (y_hi - y_lo) as f32 * 0.18
            };
            if !col_hit(x) { x += 2; continue; }
            let start = x;
            let mut gap = 0u32;
            while x < w {
                if col_hit(x) { gap = 0; } else {
                    gap += 2;
                    if gap > (w / 120).max(4) { break; }
                }
                x += 2;
            }
            let end = x.saturating_sub(gap);
            if (end - start) as f32 / w as f32 > 0.12 {
                bar_bands.push(Band {
                    y0: band.y0, y1: band.y1,
                    x0: start as f32 / w as f32,
                    x1: end as f32 / w as f32,
                });
            }
        }
    }
    // A wide continuous strip can carry several column titles
    // (three languages on one navy band). Split it at the
    // light-glyph clusters so each title gets its own segment;
    // unmatched clusters later become coverage crops.
    {
        let mut split_bands: Vec<Band> = Vec::new();
        for band in bar_bands.into_iter() {
            if band.x1 - band.x0 <= 0.5 {
                split_bands.push(band);
                continue;
            }
            let (iw, ih) = (img.width() as f32, img.height() as f32);
            let (y_lo, y_hi) = ((band.y0 * ih) as u32,
                                ((band.y1 * ih) as u32).min(img.height()));
            let mut clusters: Vec<(f32, f32)> = Vec::new();
            let mut start: Option<u32> = None;
            let mut last = 0u32;
            let mut gap = 0u32;
            for x in 0..img.width() {
                let (mut light, mut total) = (0u32, 0u32);
                let mut y = y_lo;
                while y < y_hi {
                    total += 1;
                    if lum(img.get_pixel(x, y).0) > 190 { light += 1; }
                    y += 2;
                }
                if total > 0 && light as f32 / total as f32 > 0.15 {
                    if start.is_none() { start = Some(x); }
                    gap = 0;
                    last = x;
                } else if start.is_some() {
                    gap += 1;
                    if gap as f32 > iw * 0.025 {
                        clusters.push((start.unwrap() as f32 / iw,
                                       last as f32 / iw));
                        start = None;
                    }
                }
            }
            if let Some(st) = start {
                clusters.push((st as f32 / iw, last as f32 / iw));
            }
            clusters.retain(|(a, b)| b - a > 0.03
                && !((*a < 0.01 || *b > 0.99) && b - a < 0.06));
            // Split only into real column titles: every
            // cluster wide, gaps wide. One centred title's
            // WORDS are clusters too ("CITY POWER AND
            // WATER") — splitting at word gaps matched the
            // bar to one word segment and left the rest of
            // the band to a coverage crop (7249c106).
            let column_titles = clusters.len() >= 2
                && clusters.iter().all(|(a, b)| b - a >= 0.10)
                && clusters.windows(2)
                    .all(|w| w[1].0 - w[0].1 >= 0.04);
            if !column_titles {
                split_bands.push(band);
                continue;
            }
            for (ci, (a, b)) in clusters.iter().enumerate() {
                let x0 = if ci == 0 { band.x0 }
                    else { (clusters[ci - 1].1 + a) / 2.0 };
                let x1 = if ci + 1 == clusters.len() { band.x1 }
                    else { (b + clusters[ci + 1].0) / 2.0 };
                split_bands.push(Band { y0: band.y0, y1: band.y1, x0, x1 });
            }
        }
        bar_bands = split_bands;
    }
    // Fill claims checked against the source ink before
    // anything draws them: an invented slab/fill over white
    // paper demotes/clears, a real filled band (black title
    // bar included) stays. See filled_fraction.
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        match block.kind {
            BlockKind::SectionBar if !fill_is_light(block.fill) => {
                let frac = filled_fraction(img, block.bbox);
                // A template bar whose oversized bbox mostly
                // misses the real band still matches that
                // band in alignment below; only slabs with
                // no real band anywhere near them demote here.
                let band_backed = bar_bands.iter().any(|b| {
                    let band = BBox { x0: b.x0, y0: b.y0, x1: b.x1, y1: b.y1 };
                    let near = BBox {
                        x0: block.bbox.x0, x1: block.bbox.x1,
                        y0: (block.bbox.y0 - 0.03).max(0.0),
                        y1: (block.bbox.y1 + 0.03).min(1.0),
                    };
                    band.intersection_area(&near)
                        > 0.15 * band.area().max(f32::EPSILON)
                });
                if frac < 0.45 && !band_backed {
                    block.kind = BlockKind::Text;
                    block.fill = None;
                    block.fill2 = None;
                    block.gradient_stops = Vec::new();
                    block.shape = None;
                    block.font_size_pt = None;
                    if is_near_white(block.color) { block.color = None; }
                    notes.push(format!(
                        "ink-snap: section_bar {bi} demoted to text (only {:.0}% of its box is filled in the source; invented slab)",
                        frac * 100.0));
                }
            }
            BlockKind::Box if block.fill.is_some()
                && !fill_is_light(block.fill) => {
                let frac = filled_fraction(img, block.bbox);
                if frac < 0.35 {
                    block.fill = None;
                    block.fill2 = None;
                    block.gradient_stops = Vec::new();
                    notes.push(format!(
                        "ink-snap: box {bi} fill cleared (only {:.0}% filled in the source; white interior)",
                        frac * 100.0));
                }
            }
            BlockKind::Table if block.fill.is_some()
                && !fill_is_light(block.fill) && !block.rows.is_empty() => {
                // Table fill paints the header row only.
                let header = BBox {
                    x0: block.bbox.x0, x1: block.bbox.x1,
                    y0: block.bbox.y0,
                    y1: block.bbox.y0
                        + block.bbox.height() / block.rows.len() as f32,
                };
                let frac = filled_fraction(img, header);
                if frac < 0.35 {
                    block.fill = None;
                    block.fill2 = None;
                    block.gradient_stops = Vec::new();
                    notes.push(format!(
                        "ink-snap: table {bi} header fill cleared (only {:.0}% filled in the source)",
                        frac * 100.0));
                }
            }
            BlockKind::Badge if !fill_is_light(block.fill) => {
                let frac = filled_fraction(img, block.bbox);
                if frac < 0.30 {
                    block.kind = BlockKind::Text;
                    block.fill = None;
                    block.shape = None;
                    if is_near_white(block.color) { block.color = None; }
                    notes.push(format!(
                        "ink-snap: badge {bi} demoted to text (only {:.0}% filled in the source)",
                        frac * 100.0));
                }
            }
            _ => {}
        }
    }

    let bar_idx: Vec<usize> = layout.blocks.iter().enumerate()
        .filter(|(_, b)| b.kind == BlockKind::SectionBar)
        .map(|(i, _)| i).collect();
    // A section_bar is only a bar if a real filled band backs
    // it. The model sometimes emits a stacked full-width
    // template of bars (logo header, three column titles,
    // body paragraphs) — with more bars than real bands the
    // old all-or-nothing snap did nothing and giant navy
    // slabs covered the page. Now: long-text bars demote to
    // text outright; remaining bars align to real band
    // segments in reading order (sequence alignment, skips
    // allowed); unmatched invented bars demote to text so
    // text ink-snap places them on real ink. A tight model
    // bbox with no coloured band (e.g. a black bar) is kept.
    let demote_bar = |layout: &mut PageLayout, notes: &mut Vec<String>,
                          bi: usize, why: &str| {
        let b = &mut layout.blocks[bi];
        b.kind = BlockKind::Text;
        b.fill = None;
        b.fill2 = None;
        b.gradient_stops = Vec::new();
        b.shape = None;
        b.font_size_pt = None;
        if is_near_white(b.color) { b.color = None; }
        notes.push(format!(
            "ink-snap: section_bar {bi} demoted to text ({why})"));
    };
    let mut bar_candidates: Vec<usize> = Vec::new();
    for &bi in &bar_idx {
        let chars = layout.blocks[bi].text.trim().chars().count();
        if chars > 60 {
            demote_bar(layout, &mut notes, bi,
                       "title too long for a filled band; body/heading text");
        } else {
            bar_candidates.push(bi);
        }
    }
    // Light-glyph width per band segment (title ink extent),
    // for title-length fit in the alignment cost.
    let seg_light_width: Vec<Option<f32>> = bar_bands.iter().map(|b| {
        let (iw, ih) = (img.width() as f32, img.height() as f32);
        let (x_lo, x_hi) = ((b.x0 * iw) as u32, ((b.x1 * iw) as u32).min(img.width()));
        let (y_lo, y_hi) = ((b.y0 * ih) as u32, ((b.y1 * ih) as u32).min(img.height()));
        let (mut mn, mut mx, mut light, mut total) = (u32::MAX, 0u32, 0u64, 0u64);
        let mut y = y_lo;
        while y < y_hi {
            let mut x = x_lo;
            while x < x_hi {
                total += 1;
                if lum(img.get_pixel(x, y).0) > 190 {
                    light += 1;
                    mn = mn.min(x); mx = mx.max(x);
                }
                x += 2;
            }
            y += 2;
        }
        if total == 0 || light as f32 / total as f32 > 0.55 || mx <= mn {
            None
        } else {
            Some((mx - mn) as f32 / iw)
        }
    }).collect();
    let match_cost = |bi: usize, si: usize| -> Option<f32> {
        let c = layout.blocks[bi].bbox;
        let b = &bar_bands[si];
        let dy = ((c.y0 + c.y1) / 2.0 - (b.y0 + b.y1) / 2.0).abs();
        if dy > 0.22 { return None; }
        let dx = ((c.x0 + c.x1) / 2.0 - (b.x0 + b.x1) / 2.0).abs();
        let mut cost = dy * 1.5 + dx * 0.3;
        if let Some(light_w) = seg_light_width[si] {
            let chars = layout.blocks[bi].text.trim().chars().count().max(1) as f32;
            let char_w = (b.y1 - b.y0) * page_h_pt * 0.62 * 0.52
                / page_w_pt.max(1.0);
            if char_w > 0.0 {
                let ratio = light_w / (chars * char_w);
                cost += (0.7 * ratio.max(0.05).ln().abs()).min(1.5);
            }
        }
        Some(cost)
    };
    let (nb, ns) = (bar_candidates.len(), bar_bands.len());
    let inf = f32::INFINITY;
    let mut dp = vec![vec![inf; ns + 1]; nb + 1];
    // choice: 0 skip segment, 1 skip bar, 2 match.
    let mut choice = vec![vec![0u8; ns + 1]; nb + 1];
    dp[0][0] = 0.0;
    for i in 0..=nb {
        for j in 0..=ns {
            if i == 0 && j == 0 { continue; }
            let mut best = inf;
            let mut best_choice = 0u8;
            if j > 0 && dp[i][j - 1] + 0.10 < best {
                best = dp[i][j - 1] + 0.10;
                best_choice = 0;
            }
            if i > 0 && dp[i - 1][j] + 0.55 < best {
                best = dp[i - 1][j] + 0.55;
                best_choice = 1;
            }
            if i > 0 && j > 0 {
                if let Some(mc) = match_cost(bar_candidates[i - 1], j - 1) {
                    if dp[i - 1][j - 1] + mc < best {
                        best = dp[i - 1][j - 1] + mc;
                        best_choice = 2;
                    }
                }
            }
            dp[i][j] = best;
            choice[i][j] = best_choice;
        }
    }
    let mut bar_pairs: Vec<(usize, usize)> = Vec::new();
    let (mut i, mut j) = (nb, ns);
    while i > 0 || j > 0 {
        match choice[i][j] {
            2 => { bar_pairs.push((bar_candidates[i - 1], j - 1)); i -= 1; j -= 1; }
            1 => { i -= 1; }
            _ => { j -= 1; }
        }
    }
    bar_pairs.reverse();
    let matched: std::collections::HashSet<usize> =
        bar_pairs.iter().map(|(bi, _)| *bi).collect();
    for &bi in &bar_candidates {
        if matched.contains(&bi) { continue; }
        // No coloured band matched — but a black/grey bar is
        // still a bar when the source actually fills its
        // box. The old width/bands heuristic demoted the
        // real full-width black owners-manual title bar
        // (7249c106). Fill fraction already demoted the
        // invented slabs above; anything left is backed.
        let c = layout.blocks[bi].bbox;
        if filled_fraction(img, c) < 0.45 && !fill_is_light(layout.blocks[bi].fill) {
            demote_bar(layout, &mut notes, bi,
                       "no filled band in source backs it");
        }
    }
    {
        for &(bi, si) in &bar_pairs {
            let b = &bar_bands[si];
            {
                let old = layout.blocks[bi].bbox;
                layout.blocks[bi].bbox = BBox { x0: b.x0, y0: b.y0, x1: b.x1, y1: b.y1 };
                if (old.x0 - b.x0).abs() > 0.02 || (old.y0 - b.y0).abs() > 0.02 {
                    notes.push(format!(
                        "ink-snap: section_bar {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}]",
                        old.x0, old.y0, old.x1, old.y1, b.x0, b.y0, b.x1, b.y1));
                }
                // Ribbon tails: columns at both ends are
                // coloured only in the middle of the band
                // (the folded tails), while the body columns
                // are coloured full-height. The model omitted
                // shape this run, so the banners drew as flat
                // bright rectangles with the title overflowing.
                {
                    let (iw, ih) = (img.width() as f32, img.height() as f32);
                    let col_frac = |fx: f32| -> f32 {
                        let x = ((fx * iw) as u32).min(img.width() - 1);
                        let (y0, y1) = ((b.y0 * ih) as u32,
                                        ((b.y1 * ih) as u32).min(img.height()));
                        let (mut c, mut total) = (0u32, 0u32);
                        let mut y = y0;
                        while y < y1 {
                            total += 1;
                            if is_coloured(img.get_pixel(x, y).0) { c += 1; }
                            y += 2;
                        }
                        if total == 0 { 0.0 } else { c as f32 / total as f32 }
                    };
                    let width = b.x1 - b.x0;
                    let mut body_x0 = b.x1;
                    let mut body_x1 = b.x0;
                    let mut fx = b.x0;
                    while fx < b.x1 {
                        if col_frac(fx) > 0.85 {
                            body_x0 = body_x0.min(fx);
                            body_x1 = body_x1.max(fx);
                        }
                        fx += 0.002;
                    }
                    let tail_l = body_x0 - b.x0;
                    let tail_r = b.x1 - body_x1;
                    if tail_l > width * 0.04 && tail_r > width * 0.04
                        && body_x1 > body_x0 {
                        if layout.blocks[bi].shape.as_deref() != Some("ribbon") {
                            layout.blocks[bi].shape = Some("ribbon".to_string());
                            notes.push(format!(
                                "ink-snap: section_bar {bi} ribbon tails detected (body [{body_x0:.3},{body_x1:.3}] inside [{:.3},{:.3}]); shape=ribbon",
                                b.x0, b.x1));
                        }
                    }
                    // Actual fill colour from the body ink.
                    let body = BBox {
                        x0: body_x0.max(b.x0), y0: b.y0,
                        x1: body_x1.min(b.x1), y1: b.y1,
                    };
                    if body.width() > 0.05 {
                        if let Some(fill) = sample_fill_colour(img, body) {
                            let differs = layout.blocks[bi].fill.map(|f| {
                                (f.0 - fill.0).abs() + (f.1 - fill.1).abs()
                                    + (f.2 - fill.2).abs() > 0.18
                            }).unwrap_or(true);
                            if differs {
                                notes.push(format!(
                                    "ink-snap: section_bar {bi} fill sampled from source ink (#{:02x}{:02x}{:02x})",
                                    (fill.0 * 255.0) as u8,
                                    (fill.1 * 255.0) as u8,
                                    (fill.2 * 255.0) as u8));
                            }
                            layout.blocks[bi].fill = Some(fill);
                            layout.blocks[bi].fill2 = None;
                            layout.blocks[bi].gradient_stops = Vec::new();
                        }
                    }
                }
            }
        }
    }

    // Boxes: enclosing rectangle from long border lines,
    // chosen by side ink coverage over the model extent —
    // nearest-line snapping grabbed text-row edges inside
    // the panel as its top border.
    // Short boxes (amount-due, office-use) have sides far
    // under the old 28%/18% run thresholds (54d57e75).
    let vlines = line_positions(img, true, 0.07);
    let hlines = line_positions(img, false, 0.08);
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        if block.kind != BlockKind::Box { continue; }
        let c = block.bbox;
        let (cx, cy) = ((c.x0 + c.x1) / 2.0, (c.y0 + c.y1) / 2.0);
        // (position, coverage, inside coverage, centre):
        // a border is a thin stroke with paper just inside.
        // Among strong candidates take the one nearest the
        // centre — the neighbouring panel's border is also
        // strong and often nearer the invented model edge.
        // (position, coverage, inside coverage, centre,
        // model edge): a strong border (coverage >0.65)
        // nearest the model edge wins; weaker candidates
        // fall back to nearest-centre. With the lower line
        // thresholds, nearest-centre alone grabbed inner
        // artwork edges and the panel never snapped.
        let pick = |candidates: Vec<(f32, f32, f32, f32, f32)>|
            -> Option<f32> {
            let strong: Vec<_> = candidates.iter()
                .filter(|(_, cov, inside, _, _)| {
                    *cov > 0.65 && *inside < 0.50
                }).collect();
            // Score by model edge AND centre: the neighbouring
            // panel's border can sit nearer the invented edge
            // than the real one, but never nearer the centre.
            if let Some(best) = strong.iter()
                .min_by(|a, b| {
                    let sa = (a.0 - a.4).abs() + 1.5 * (a.0 - a.3).abs();
                    let sb = (b.0 - b.4).abs() + 1.5 * (b.0 - b.3).abs();
                    sa.total_cmp(&sb)
                }) {
                return Some(best.0);
            }
            candidates.into_iter()
                .filter(|(_, cov, inside, _, _)| {
                    *cov > 0.45 && *inside < 0.50
                })
                .min_by(|a, b| (a.0 - a.3).abs()
                    .total_cmp(&(b.0 - b.3).abs()))
                .map(|(pos, _, _, _, _)| pos)
        };
        let left = pick(vlines.iter().filter(|&&x| x < cx)
            .map(|&x| (x, side_coverage(img, x, c.y0, x, c.y1),
                       side_coverage(img, x + 0.012, c.y0, x + 0.012, c.y1),
                       cx, c.x0)).collect());
        let right = pick(vlines.iter().filter(|&&x| x > cx)
            .map(|&x| (x, side_coverage(img, x, c.y0, x, c.y1),
                       side_coverage(img, x - 0.012, c.y0, x - 0.012, c.y1),
                       cx, c.x1)).collect());
        let top = pick(hlines.iter().filter(|&&y| y < cy)
            .map(|&y| (y, side_coverage(img, c.x0, y, c.x1, y),
                       side_coverage(img, c.x0, y + 0.012, c.x1, y + 0.012),
                       cy, c.y0)).collect());
        let bottom = pick(hlines.iter().filter(|&&y| y > cy)
            .map(|&y| (y, side_coverage(img, c.x0, y, c.x1, y),
                       side_coverage(img, c.x0, y - 0.012, c.x1, y - 0.012),
                       cy, c.y1)).collect());
        if std::env::var("PT_SNAP_DEBUG").is_ok() {
            eprintln!("snap-debug box {bi} c {c:?} vlines {vlines:?} hlines {hlines:?} picks {left:?} {right:?} {top:?} {bottom:?}");
        }
        if let (Some(x0), Some(x1), Some(y0), Some(y1)) = (left, right, top, bottom) {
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

    // Black/grey title bars have no coloured band to snap
    // to, so a narrow model bbox stayed narrow and the
    // title ran past the bar's right edge (manual,
    // 54d57e75). Snap an unmatched bar to the dark band
    // its bbox overlaps.
    {
        let dark_bands: Vec<Band> = row_bands(img, 0.0, 1.0, is_dark, 0.35, 0.002)
            .into_iter()
            .filter(|b| (0.015..=0.13).contains(&(b.y1 - b.y0))
                && b.x1 - b.x0 > 0.30)
            .collect();
        for (bi, block) in layout.blocks.iter_mut().enumerate() {
            if block.kind != BlockKind::SectionBar || block.obscured {
                continue;
            }
            let c = block.bbox;
            // Already snapped to a coloured band: leave it.
            if bar_bands.iter().any(|b| {
                (b.x0 - c.x0).abs() < 0.01 && (b.y0 - c.y0).abs() < 0.01
            }) { continue; }
            if let Some(band) = dark_bands.iter().find(|b| {
                let overlap = (c.y1.min(b.y1) - c.y0.max(b.y0)).max(0.0);
                overlap > 0.5 * c.height().max(f32::EPSILON)
            }) {
                if (c.x0 - band.x0).abs() > 0.015
                    || (c.x1 - band.x1).abs() > 0.015 {
                    notes.push(format!(
                        "ink-snap: section_bar {bi} [{:.3},{:.3},{:.3},{:.3}] -> dark band [{:.3},{:.3},{:.3},{:.3}]",
                        c.x0, c.y0, c.x1, c.y1,
                        band.x0, band.y0, band.x1, band.y1));
                }
                block.bbox = BBox {
                    x0: band.x0, y0: band.y0, x1: band.x1, y1: band.y1,
                };
                if block.fill.is_none() {
                    block.fill = Some((0.05, 0.05, 0.05));
                }
            }
        }
    }

    // Tables snap to their printed grid. An unsnapped table
    // bbox sat displaced from the grid (manual native table
    // below its scanned copy, utility borders partial), so
    // coverage cropped the real grid and the two doubled.
    // Outer lines near the model edges win; interior lines
    // set col_x/row_y when their count matches the cells.
    {
        let tv = line_positions(img, true, 0.06);
        let th = line_positions(img, false, 0.12);
        for (bi, block) in layout.blocks.iter_mut().enumerate() {
            if block.kind != BlockKind::Table || block.obscured
                || block.rows.is_empty() {
                continue;
            }
            let c = block.bbox;
            let cols = block.rows.iter().map(|r| r.len())
                .max().unwrap_or(0);
            let rows = block.rows.len();
            let pick_edge = |lines: &[f32], target: f32,
                             vertical: bool| -> Option<f32> {
                // Model table height is often compressed a
                // full row; the coverage check keeps the
                // wider search honest.
                lines.iter().copied()
                    .filter(|l| (l - target).abs() < 0.13)
                    .filter(|l| {
                        let cov = if vertical {
                            side_coverage(img, *l, c.y0, *l, c.y1)
                        } else {
                            side_coverage(img, c.x0, *l, c.x1, *l)
                        };
                        cov > 0.65
                    })
                    .min_by(|a, b| (a - target).abs()
                        .total_cmp(&(b - target).abs()))
            };
            let x0 = pick_edge(&tv, c.x0, true);
            let x1 = pick_edge(&tv, c.x1, true);
            let y0 = pick_edge(&th, c.y0, false);
            let y1 = pick_edge(&th, c.y1, false);
            if let (Some(x0), Some(x1), Some(y0), Some(y1)) =
                (x0, x1, y0, y1) {
                if x1 - x0 > 0.08 && y1 - y0 > 0.04 {
                    if (c.x0 - x0).abs() > 0.012
                        || (c.y0 - y0).abs() > 0.012
                        || (c.x1 - x1).abs() > 0.012
                        || (c.y1 - y1).abs() > 0.012 {
                        notes.push(format!(
                            "ink-snap: table {bi} [{:.3},{:.3},{:.3},{:.3}] -> grid [{x0:.3},{y0:.3},{x1:.3},{y1:.3}]",
                            c.x0, c.y0, c.x1, c.y1));
                    }
                    block.bbox = BBox { x0, y0, x1, y1 };
                    block.grid = true;
                    let interior = |lines: &[f32], lo: f32, hi: f32,
                                    vertical: bool| -> Vec<f32> {
                        let mut v: Vec<f32> = lines.iter().copied()
                            .filter(|l| *l > lo + 0.02 && *l < hi - 0.02)
                            .filter(|l| {
                                let cov = if vertical {
                                    side_coverage(img, *l, y0, *l, y1)
                                } else {
                                    side_coverage(img, x0, *l, x1, *l)
                                };
                                cov > 0.65
                            })
                            .collect();
                        v.sort_by(|a, b| a.total_cmp(b));
                        v.dedup_by(|a, b| (*a - *b).abs() < 0.015);
                        v
                    };
                    let vx = interior(&tv, x0, x1, true);
                    if cols >= 2 && vx.len() == cols - 1 {
                        block.col_x = std::iter::once(0.0)
                            .chain(vx.iter()
                                .map(|x| (x - x0) / (x1 - x0)))
                            .chain(std::iter::once(1.0)).collect();
                    }
                    let hy = interior(&th, y0, y1, false);
                    if rows >= 2 && hy.len() == rows - 1 {
                        block.row_y = std::iter::once(0.0)
                            .chain(hy.iter()
                                .map(|y| (y - y0) / (y1 - y0)))
                            .chain(std::iter::once(1.0)).collect();
                    }
                }
            }
            // Cell font from row height; bold only when the
            // cell ink is actually dense (utility cells drew
            // tiny bold over huge regular source type).
            let row_h_pt = block.bbox.height() * page_h_pt
                / rows.max(1) as f32;
            block.font_size_pt =
                Some((row_h_pt * 0.66).clamp(5.0, 36.0));
            if block.bold && ink_density(img, block.bbox) < 0.16 {
                block.bold = false;
                notes.push(format!(
                    "ink-snap: table {bi} bold cleared (cell ink is regular weight)"));
            }
        }
    }

    // Missing panels: synthesize from border lines (after
    // existing boxes snap to their borders, so duplicates are
    // recognised; synthesized boxes are already exact and
    // must not be re-snapped to a nearer inner line).
    synthesize_panels(layout, img, &mut notes);

    // Diagrams/images: artwork component GROUPS. A seal ring
    // broken by white scallops is several components; snapping
    // to the nearest single component landed on a narrow sliver
    // of the fridge seal and the crop then cut the seal in
    // half. Nearby components merge into one artwork group,
    // and scoring penalises size mismatch so a sliver inside
    // the model box cannot beat the full artwork.
    let bar_boxes_now: Vec<BBox> = layout.blocks.iter()
        .filter(|b| b.kind == BlockKind::SectionBar).map(|b| b.bbox).collect();
    let raw_comps: Vec<(BBox, usize, usize)> = ink_components(img).into_iter()
        .filter(|(b, _, _)| b.area() > 0.0015 && b.area() < 0.22
            && b.width() < 0.62 && b.height() < 0.62
            // Long thin components are panel borders / rules,
            // never artwork: snapping a diagram to the panel's
            // bottom border drew a green line as a "diagram".
            && !(b.width() > 0.25 && b.height() < 0.02)
            && !(b.height() > 0.25 && b.width() < 0.02)
            // Ribbon/bar fill is not artwork.
            && !bar_boxes_now.iter().any(|bar| {
                b.intersection_area(bar) > 0.5 * b.area().max(f32::EPSILON)
            }))
        .collect();
    let comps: Vec<(BBox, usize, usize)> = {
        let n = raw_comps.len();
        let mut parent: Vec<usize> = (0..n).collect();
        fn find(parent: &mut Vec<usize>, mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }
        for i in 0..n {
            for j in (i + 1)..n {
                let (a, b) = (raw_comps[i].0, raw_comps[j].0);
                let gap_x = (a.x0 - b.x1).max(b.x0 - a.x1);
                let gap_y = (a.y0 - b.y1).max(b.y0 - a.y1);
                if gap_x < 0.022 && gap_y < 0.022 {
                    let (ra, rb) = (find(&mut parent, i), find(&mut parent, j));
                    if ra != rb { parent[ra] = rb; }
                }
            }
        }
        let mut groups: std::collections::HashMap<usize, (BBox, usize, usize)> =
            std::collections::HashMap::new();
        for (i, (bbox, count, coloured)) in raw_comps.into_iter().enumerate() {
            let root = find(&mut parent, i);
            let e = groups.entry(root).or_insert((bbox, 0, 0));
            e.0 = BBox {
                x0: e.0.x0.min(bbox.x0), y0: e.0.y0.min(bbox.y0),
                x1: e.0.x1.max(bbox.x1), y1: e.0.y1.max(bbox.y1),
            };
            e.1 += count;
            e.2 += coloured;
        }
        let mut groups: Vec<(BBox, usize, usize)> =
            groups.into_values()
                .filter(|(b, _, _)| b.area() < 0.30
                    && b.width() < 0.70 && b.height() < 0.70)
                .collect();
        groups.sort_by_key(|c| std::cmp::Reverse(c.1));
        groups
    };
    let mut used_comp = vec![false; comps.len()];
    for (bi, block) in layout.blocks.iter_mut().enumerate() {
        if !matches!(block.kind, BlockKind::Diagram | BlockKind::Image) { continue; }
        let c = block.bbox;
        let (cx, cy) = ((c.x0 + c.x1) / 2.0, (c.y0 + c.y1) / 2.0);
        let best = comps.iter().enumerate()
            .filter(|(i, _)| !used_comp[*i])
            .filter(|(_, (b, _, _))| {
                let (bcx, bcy) = ((b.x0 + b.x1) / 2.0, (b.y0 + b.y1) / 2.0);
                c.intersection_area(b) > 0.0
                    || (bcx >= c.x0 - 0.12 && bcx <= c.x1 + 0.12
                        && bcy >= c.y0 - 0.12 && bcy <= c.y1 + 0.12)
                    || (cx >= b.x0 - 0.12 && cx <= b.x1 + 0.12
                        && cy >= b.y0 - 0.12 && cy <= b.y1 + 0.12)
            })
            .map(|(i, (b, _, _))| {
                let d = ((b.x0 + b.x1) / 2.0 - cx).powi(2)
                    + ((b.y0 + b.y1) / 2.0 - cy).powi(2);
                let overlap_frac = c.intersection_area(b)
                    / c.area().max(f32::EPSILON);
                let size_penalty = 0.05
                    * (b.area().max(f32::EPSILON)
                        / c.area().max(f32::EPSILON)).ln().abs();
                (i, d * 2.0 + size_penalty - overlap_frac)
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, score)) = best {
            if score < 0.25 {
                used_comp[i] = true;
                let b = comps[i].0;
                if (c.x0 - b.x0).abs() > 0.02 || (c.y0 - b.y0).abs() > 0.02
                    || (c.x1 - b.x1).abs() > 0.02 || (c.y1 - b.y1).abs() > 0.02 {
                    notes.push(format!(
                        "ink-snap: {} {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}] (artwork component group)",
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
                    // Not on a centred/all-caps title: the
                    // leading "A" of "APPLICATION FORM" reads
                    // as a dense blob plus gap to the bullet
                    // detector.
                    let title_like = (layout.blocks[bi].align_explicit
                            && layout.blocks[bi].align
                                == crate::layout::Align::Center)
                        || (layout.blocks[bi].text.chars()
                                .filter(|c| c.is_alphabetic()).count() > 8
                            && !layout.blocks[bi].text.chars()
                                .any(|c| c.is_lowercase()));
                    if !title_like
                        && !layout.blocks[bi].text.trim_start()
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

    // General text ink-snap. The old path only fixed clusters
    // whose pitch was far below the font size — but repair had
    // already clamped the font to the invented slot (12pt ->
    // 6.75pt), so pitch 15.9pt no longer looked impossible and
    // the whole right column stayed shifted right, overflowing
    // the page edge, at half size with huge line spacing.
    // Now every non-panel text block is placed on real ink
    // line segments in its region (panel interior when panels
    // exist, else a gutter column), assigned by DP alignment
    // in reading order: a block may consume several segments
    // (wrapped prose), segments may be skipped (missed lines /
    // artwork the coverage step then crops), and the cost is
    // dominated by ink width vs character count. Font size
    // comes from segment pitch/height and ink width, never
    // from the model's invented slot. Colour is sampled only
    // after snapping, inside the tight segment, so artwork /
    // border hues cannot paint captions and headings.
    {
        // Regions: sizeable boxes (panels), else gutter columns.
        // A narrow panel is one column of a multi-column page,
        // not the whole text region: assigning every block to
        // it (nearest-region fallback) snapped all columns into
        // the middle one. Only full-width panels are regions;
        // otherwise real columns win, then panels, then gutter.
        let panel_regions: Vec<BBox> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::Box && b.bbox.area() > 0.04)
            .map(|b| b.bbox).collect();
        let panels_tile = panel_regions.len() >= 2
            && panel_regions.iter().map(|r| r.width()).sum::<f32>() > 0.8;
        let mut regions: Vec<BBox> =
            if panels_tile
                || panel_regions.iter().any(|r| r.width() > 0.45) {
                panel_regions.clone()
            } else if let Some(cols) = column_regions(img, layout) {
                notes.push(format!(
                    "ink-snap: {} text column(s) detected", cols.len()));
                cols
            } else {
                panel_regions.clone()
            };
        regions.sort_by(|a, b| a.x0.total_cmp(&b.x0).then(a.y0.total_cmp(&b.y0)));
        regions.dedup_by(|a, b| {
            (a.x0 - b.x0).abs() < 0.01 && (a.y0 - b.y0).abs() < 0.01
                && (a.x1 - b.x1).abs() < 0.01 && (a.y1 - b.y1).abs() < 0.01
        });
        // A full-width panel (the form's office-use box) is a
        // region for the text inside it, not the whole page:
        // making it the only region left every label above it
        // unsnapped at the staged font estimate (tiny bold
        // labels, 2026-12-27 self-test) because the DP found
        // one segment for thirteen blocks and kept model
        // positions. Text centred outside every panel gets a
        // page region; assignment picks the smallest region
        // holding a block's centre, so panel text stays in
        // its panel.
        if !regions.is_empty()
            && regions.iter().all(|r| r.width() < 0.95) {
            // At least two blocks outside: a single block
            // whose model centre sits just above its panel
            // (compressed model y) still belongs to that
            // panel, and a page region stole it onto the
            // panel's first line a second time.
            let outside = layout.blocks.iter().filter(|b| {
                if b.kind != BlockKind::Text || b.obscured
                    || b.text.trim().is_empty() {
                    return false;
                }
                let (cx, cy) = ((b.bbox.x0 + b.bbox.x1) / 2.0,
                                (b.bbox.y0 + b.bbox.y1) / 2.0);
                !regions.iter().any(|r| {
                    cx >= r.x0 - 0.02 && cx <= r.x1 + 0.02
                        && cy >= r.y0 - 0.02 && cy <= r.y1 + 0.02
                })
            }).count();
            if outside >= 2 {
                regions.push(BBox {
                    x0: 0.0, y0: 0.0, x1: 1.0, y1: 1.0,
                });
            }
        }
        if regions.is_empty() {
            // Widest near-empty vertical gutter in mid-page.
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
            // Both sides must carry ink and blocks, else
            // this is a centred receipt / form field gap,
            // not columns (see gutter_split_ok).
            let (mut ink_l, mut ink_r) = (0u64, 0u64);
            let mut yy = 0u32;
            while yy < h {
                let mut xx = 0u32;
                while xx < w {
                    if is_ink_any(img.get_pixel(xx, yy).0) {
                        if (xx as f32 / w as f32) < best_mid {
                            ink_l += 1;
                        } else { ink_r += 1; }
                    }
                    xx += 3;
                }
                yy += 3;
            }
            let total_ink = (ink_l + ink_r).max(1) as f32;
            let (mut blocks_l, mut blocks_r) = (0usize, 0usize);
            for b in layout.blocks.iter()
                .filter(|b| b.kind == BlockKind::Text
                    && !b.text.trim().is_empty()) {
                if (b.bbox.x0 + b.bbox.x1) / 2.0 < best_mid {
                    blocks_l += 1;
                } else { blocks_r += 1; }
            }
            regions = if best_w > 0.015 && gutter_split_ok(
                ink_l as f32 / total_ink, ink_r as f32 / total_ink,
                blocks_l, blocks_r) {
                vec![
                    BBox { x0: 0.0, y0: 0.0, x1: best_mid, y1: 1.0 },
                    BBox { x0: best_mid, y0: 0.0, x1: 1.0, y1: 1.0 },
                ]
            } else {
                vec![BBox { x0: 0.0, y0: 0.0, x1: 1.0, y1: 1.0 }]
            };
        }
        // Masked out of segment finding: artwork (trimmed
        // above its caption/digits line), bars, and table
        // interiors + form rules — prose assigned to table
        // cell lines landed inside the utility table, and
        // underscore rules became fake text segments that
        // shrank form labels (54d57e75).
        let crop_boxes: Vec<BBox> = layout.blocks.iter()
            .filter(|b| b.kind.is_crop())
            .map(|b| crop_mask_box(img, b.bbox))
            .chain(layout.blocks.iter()
                .filter(|b| matches!(b.kind,
                    BlockKind::Table | BlockKind::Rule))
                .map(|b| b.bbox))
            .collect();
        let bar_boxes: Vec<BBox> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::SectionBar)
            .map(|b| b.bbox).collect();
        let box_boxes: Vec<BBox> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::Box)
            .map(|b| b.bbox).collect();
        // Assign each text block to the smallest region holding
        // its centre (nearest region when the model shifted it
        // outside every panel).
        let text_idx: Vec<usize> = layout.blocks.iter().enumerate()
            .filter(|(_, b)| b.kind == BlockKind::Text && !b.obscured
                && !b.from_panel_table && !b.text.trim().is_empty()
                && b.rotation_deg.abs() < 5.0)
            // A block spanning several columns (the warranty
            // footer slogan) belongs to no single column
            // region: snapping it inside the middle column
            // clipped its box to that column and shrink-to-fit
            // miniaturised it. Its measured bbox stands.
            .filter(|(_, b)| {
                if regions.len() <= 1 { return true; }
                let cx = (b.bbox.x0 + b.bbox.x1) / 2.0;
                match regions.iter()
                    .filter(|r| r.height() >= 0.95 && r.width() < 0.95
                        && cx >= r.x0 && cx <= r.x1)
                    .min_by(|a, c| a.width().total_cmp(&c.width()))
                {
                    Some(r) => b.bbox.width() <= r.width() * 1.35,
                    None => true,
                }
            })
            .map(|(i, _)| i).collect();
        let mut by_region: Vec<Vec<usize>> = vec![Vec::new(); regions.len()];
        // Full-width template blocks: assign by column-major
        // group order when the group count matches the columns.
        let groups = text_column_groups(layout, &text_idx);
        let group_assign: std::collections::HashMap<usize, usize> =
            if regions.len() > 1 && groups.len() == regions.len()
                && groups.iter().all(|g| g.len() >= 2) {
                groups.iter().enumerate()
                    .flat_map(|(ri, g)| g.iter().map(move |&bi| (bi, ri)))
                    .collect()
            } else { Default::default() };
        // Column rank assignment: one long paragraph per
        // column at the same height belongs to the columns
        // in left-to-right order even when the model's
        // centres are shifted a column right (Spanish and
        // French warranty columns overlapped, 54d57e75).
        let rank_assign: std::collections::HashMap<usize, usize> = {
            let mut long: Vec<usize> = text_idx.iter().copied()
                .filter(|&bi| layout.blocks[bi].text.trim()
                    .chars().count() >= 80)
                .collect();
            let same_band = long.len() >= 2 && {
                let ys: Vec<f32> = long.iter()
                    .map(|&bi| layout.blocks[bi].bbox.y0).collect();
                ys.iter().fold(f32::MIN, |a, &b| a.max(b))
                    - ys.iter().fold(f32::MAX, |a, &b| a.min(b)) < 0.10
            };
            if regions.len() > 1 && long.len() == regions.len()
                && same_band {
                long.sort_by(|&a, &b| {
                    let ca = (layout.blocks[a].bbox.x0
                        + layout.blocks[a].bbox.x1) / 2.0;
                    let cb = (layout.blocks[b].bbox.x0
                        + layout.blocks[b].bbox.x1) / 2.0;
                    ca.total_cmp(&cb)
                });
                long.iter().enumerate()
                    .map(|(ri, &bi)| (bi, ri)).collect()
            } else { Default::default() }
        };
        for &bi in &text_idx {
            if let Some(&ri) = rank_assign.get(&bi) {
                by_region[ri].push(bi);
                continue;
            }
            if layout.blocks[bi].bbox.width() > 0.75 {
                if let Some(&ri) = group_assign.get(&bi) {
                    by_region[ri].push(bi);
                    continue;
                }
            }
            let b = &layout.blocks[bi].bbox;
            let (cx, cy) = ((b.x0 + b.x1) / 2.0, (b.y0 + b.y1) / 2.0);
            let containing = regions.iter().enumerate()
                .filter(|(_, r)| cx >= r.x0 - 0.02 && cx <= r.x1 + 0.02
                    && cy >= r.y0 - 0.02 && cy <= r.y1 + 0.02)
                .min_by(|(_, a), (_, b2)| a.area().total_cmp(&b2.area()))
                .map(|(i, _)| i)
                // A block just outside a panel (compressed
                // model y) belongs to that panel, not to the
                // page region added for genuinely outside
                // text.
                .and_then(|ri| {
                    let r = &regions[ri];
                    if r.width() >= 0.95 && r.height() >= 0.95 {
                        regions.iter().enumerate()
                            .filter(|(_, p)| p.width() < 0.95
                                && cx >= p.x0 - 0.06
                                && cx <= p.x1 + 0.06
                                && cy >= p.y0 - 0.06
                                && cy <= p.y1 + 0.06)
                            .min_by(|(_, a), (_, b2)| {
                                a.area().total_cmp(&b2.area())
                            })
                            .map(|(i, _)| i)
                            .or(Some(ri))
                    } else {
                        Some(ri)
                    }
                });
            let ri = containing.unwrap_or_else(|| {
                regions.iter().enumerate()
                    .min_by_key(|(_, r)| {
                        let dx = (cx - (r.x0 + r.x1) / 2.0).abs();
                        let dy = (cy - (r.y0 + r.y1) / 2.0).abs();
                        ((dx + dy) * 1e6) as i64
                    })
                    .map(|(i, _)| i).unwrap_or(0)
            });
            by_region[ri].push(bi);
        }
        if std::env::var("PT_SNAP_DEBUG").is_ok() {
            eprintln!("snap-debug regions {regions:?} by_region {by_region:?}");
            for (i, b) in layout.blocks.iter().enumerate() {
                eprintln!("snap-debug block {i} {} [{:.3},{:.3},{:.3},{:.3}] {}",
                    b.kind.as_str(), b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1,
                    b.text.chars().take(30).collect::<String>());
            }
        }
        let mut snapped: std::collections::HashSet<usize> =
            std::collections::HashSet::new();
        for (ri, region) in regions.iter().enumerate() {
            let mut blocks_here = by_region[ri].clone();
            if blocks_here.is_empty() { continue; }
            blocks_here.sort_by(|&a, &b| {
                layout.blocks[a].bbox.y0.total_cmp(&layout.blocks[b].bbox.y0)
                    .then(layout.blocks[a].bbox.x0
                        .total_cmp(&layout.blocks[b].bbox.x0))
            });
            let segments = text_segments_masked(
                img, *region, &crop_boxes, &bar_boxes, &box_boxes, page_h_pt);
            if std::env::var("PT_SNAP_DEBUG").is_ok() {
                eprintln!("snap-debug region [{:.3},{:.3},{:.3},{:.3}] blocks {blocks_here:?} segments {} {:?}",
                    region.x0, region.y0, region.x1, region.y1,
                    segments.len(),
                    segments.iter().map(|sg| (format!("{:.3}", sg.x0),
                        format!("{:.3}", sg.y0), format!("{:.3}", sg.x1),
                        format!("{:.3}", sg.y1))).collect::<Vec<_>>());
            }
            if segments.is_empty() {
                notes.push(format!(
                    "warning: text ink-snap found no ink segments for {} text block(s) in region [{:.3},{:.3},{:.3},{:.3}]; model positions kept",
                    blocks_here.len(),
                    region.x0, region.y0, region.x1, region.y1));
                continue;
            }
            // Fewer segments than blocks is normal on forms:
            // a checkbox symbol and its label share one ink
            // segment, as do "Signature:" and "Date:" with
            // their rules. The DP may skip a block (keeping
            // its measured position) instead of abandoning
            // the whole region unsnapped, which left form
            // labels at the staged font estimate
            // (2026-12-27 self-test).
            // Region typography from the segments themselves.
            let mut band_hs: Vec<f32> = segments.iter()
                .map(|s| (s.y1 - s.y0) * page_h_pt).collect();
            band_hs.sort_by(|a, b| a.total_cmp(b));
            let median_band_h = band_hs[band_hs.len() / 2].max(4.0);
            let mut pitches: Vec<f32> = segments.windows(2)
                .map(|w| (w[1].y0 - w[0].y0) * page_h_pt)
                .filter(|p| *p > median_band_h * 0.8 && *p < median_band_h * 2.1)
                .collect();
            pitches.sort_by(|a, b| a.total_cmp(b));
            let median_pitch_pt = if pitches.is_empty() {
                median_band_h * 1.3
            } else {
                pitches[pitches.len() / 2]
            };
            let char_w_pt = median_band_h * 0.52;
            let inner_w_pt = (region.width() - 0.03).max(0.05) * page_w_pt;
            let chars_per_line = (inner_w_pt / char_w_pt).max(8.0);
            let nb = blocks_here.len();
            let ns = segments.len();
            let est_lines: Vec<usize> = blocks_here.iter().map(|&bi| {
                let b = &layout.blocks[bi];
                let explicit = b.text.lines().count().max(1);
                // Wrap width is the block's own column when it
                // is narrower than the region (full-width
                // template blocks keep the region width).
                let block_cpl = chars_per_line
                    * (b.bbox.width() / region.width().max(f32::EPSILON))
                        .clamp(0.4, 1.0);
                let wrapped = ((b.text.chars().count() as f32
                    / block_cpl.max(8.0)).ceil() as usize).max(1);
                // A long paragraph arrives as one explicit
                // line but wraps to many printed lines; the
                // old explicit+2 cap (and k<=3 below) snapped
                // it onto 3 segments, native text overflowed
                // its bbox, and coverage cropped the remaining
                // printed lines underneath it (bundle 0_hcnk).
                explicit.max(wrapped)
            }).collect();
            // DP alignment: dp[b][s], blocks x segments, with
            // segment skips allowed.
            let consume_cost = |b: usize, s0: usize, k: usize| -> f32 {
                let bi = blocks_here[b];
                let block = &layout.blocks[bi];
                let chars = block.text.chars()
                    .filter(|c| !c.is_whitespace()).count().max(1) as f32
                    + block.text.split_whitespace().count() as f32;
                let ink_w_pt: f32 = segments[s0..s0 + k].iter()
                    .map(|s| (s.x1 - s.x0) * page_w_pt).sum();
                let expected = chars * char_w_pt;
                let ratio = (ink_w_pt / expected).max(0.05);
                // Over-wide segments are weak evidence against
                // an assignment (a form label's segment carries
                // its underscore rule; justified lines stretch):
                // penalise them gently. Under-wide is strong
                // evidence the text cannot fit the segment.
                let ln = ratio.ln();
                let mut cost = if ln > 0.0 {
                    // Gentle to ~4x over-wide (trailing rule),
                    // steep beyond: a one-character checkbox
                    // symbol consuming its whole label segment
                    // cascaded every following form block onto
                    // the next line's segment.
                    let gentle = 2.0 * (ln * 0.35).powi(2);
                    if ln > 1.4 {
                        gentle + 2.0 * (ln - 1.4).powi(2)
                    } else {
                        gentle
                    }
                } else {
                    2.0 * ln.powi(2)
                };
                // Segments on one printed line split by wide
                // word gaps (barcode digit groups "8 901234
                // 567890", a receipt label and its amount) are
                // one line, not several: penalising each extra
                // segment made the DP skip the first digit
                // group, coverage then cropped that digit as
                // image, and extraction duplicated it beside
                // the native digits (2026-12-27 self-test).
                // Same-band segments only count as separate
                // lines when their combined extent spans the
                // page — side-by-side column segments, which
                // a wrapped paragraph must not swallow.
                let segs = &segments[s0..s0 + k];
                let extent = segs.iter().map(|s| s.x1)
                    .fold(0.0f32, f32::max)
                    - segs.iter().map(|s| s.x0)
                        .fold(f32::MAX, f32::min);
                let one_line_groups = extent <= 0.62;
                let mut bands = 1usize;
                for w in segs.windows(2) {
                    if (w[1].y0 - w[0].y0) * page_h_pt
                        >= median_band_h * 0.5 {
                        bands += 1;
                    } else if !one_line_groups {
                        bands += 1;
                    }
                }
                // Consuming more lines than the text can fill
                // steals a neighbour's line (sign-off swallowing
                // "support!"); skipping is cheaper and coverage
                // crops the missed line instead.
                if bands > est_lines[b] {
                    cost += 2.5 * (bands - est_lines[b]) as f32;
                }
                // Same-band segments spanning the page are
                // side-by-side captions/columns, not wrapped
                // lines of one block.
                if k > 1 {
                    for w in segs.windows(2) {
                        if (w[1].y0 - w[0].y0) * page_h_pt
                            < median_band_h * 0.5
                            && !one_line_groups {
                            cost += 3.0;
                        }
                        let gap_pt = (w[1].y0 - w[0].y0) * page_h_pt;
                        if gap_pt > median_pitch_pt * 2.4 {
                            cost += 1.5;
                        }
                    }
                }
                cost += (segments[s0].y0 - block.bbox.y0).abs() * 6.0;
                cost += (segments[s0].x0 - block.bbox.x0).abs() * 1.0;
                cost
            };
            let inf = f32::INFINITY;
            let mut dp = vec![vec![inf; ns + 1]; nb + 1];
            // choice[b][s]: 0 = skip segment s-1, k>0 = block
            // b-1 consumes k segments ending at s,
            // usize::MAX = skip block b-1 (shared segment;
            // measured position kept).
            let mut choice = vec![vec![0usize; ns + 1]; nb + 1];
            dp[0][0] = 0.0;
            for s in 1..=ns {
                dp[0][s] = dp[0][s - 1] + 1.2;
            }
            for b in 1..=nb {
                for s in 0..=ns {
                    // Skip block b-1.
                    let mut best = dp[b - 1][s] + 2.5;
                    let mut best_choice = usize::MAX;
                    if s > 0 {
                        // Skip segment s-1.
                        let skip_seg = dp[b][s - 1] + 1.2;
                        if skip_seg < best {
                            best = skip_seg;
                            best_choice = 0;
                        }
                        let max_k = (est_lines[b - 1] + 3).clamp(3, 64);
                        for k in 1..=max_k {
                            if s < k { break; }
                            let prev = dp[b - 1][s - k];
                            if !prev.is_finite() { continue; }
                            let cost = prev + consume_cost(b - 1, s - k, k);
                            if cost < best {
                                best = cost;
                                best_choice = k;
                            }
                        }
                    }
                    dp[b][s] = best;
                    choice[b][s] = best_choice;
                }
            }
            if !dp[nb][ns].is_finite() { continue; }
            // Backtrack assignments; k=0 marks a skipped block.
            let mut assignments: Vec<(usize, usize)> = vec![(0, 0); nb];
            let (mut b, mut s) = (nb, ns);
            while b > 0 {
                let k = choice[b][s];
                if k == usize::MAX {
                    b -= 1;
                } else if k == 0 {
                    if s == 0 { break; }
                    s -= 1;
                } else {
                    assignments[b - 1] = (s - k, k);
                    s -= k;
                    b -= 1;
                }
            }
            if b > 0 { continue; }
            let pitch = median_pitch_pt / page_h_pt;
            for (ti, &bi) in blocks_here.iter().enumerate() {
                let (s0, k) = assignments[ti];
                if k == 0 {
                    // Shared segment with a neighbour; the
                    // measured bbox/font stand.
                    continue;
                }
                let segs = &segments[s0..s0 + k];
                let first = segs[0];
                let last = segs[k - 1];
                let x0 = segs.iter().map(|sg| sg.x0).fold(f32::MAX, f32::min);
                let x1 = segs.iter().map(|sg| sg.x1).fold(0.0f32, f32::max);
                let old = layout.blocks[bi].bbox;
                // Clamp to the column gutter: a snapped block
                // never bleeds into the neighbouring column.
                let (rx0, rx1) = if region.width() < 0.95 {
                    (region.x0 + 0.002, region.x1 - 0.002)
                } else { (0.002, 0.998) };
                let mut new_bbox = BBox {
                    x0: x0.max(rx0),
                    x1: (x1 + 0.004).min(rx1).max(x0.max(rx0) + 0.01),
                    y0: (first.y0 - pitch * 0.15).max(0.0),
                    y1: (last.y1 + pitch * 0.25).min(1.0),
                };
                // Teleport guard: DP assignment can shift a
                // block onto a foreign segment far from where
                // the model put it when duplicate/extra blocks
                // cascade (receipt "Thank you" snapped onto
                // the barcode numbers, 7249c106). A move over
                // a fifth of the page is a misassignment, not
                // a correction — keep the model position.
                let move_y = ((new_bbox.y0 + new_bbox.y1) / 2.0
                    - (old.y0 + old.y1) / 2.0).abs();
                if move_y > 0.20 {
                    notes.push(format!(
                        "ink-snap: text {bi} snap rejected (would move {:.0}% of page height onto a foreign ink segment); model position kept",
                        move_y * 100.0));
                    continue;
                }
                // Font from pitch, scaled by this line's ink
                // height (headings), blended with ink width
                // per character.
                let band_h_pt = segs.iter()
                    .map(|sg| (sg.y1 - sg.y0) * page_h_pt)
                    .fold(0.0f32, f32::max);
                let font_pitch = median_pitch_pt / 1.22
                    // Band-height scaling is capped tightly:
                    // a form label segment carrying its rule
                    // is taller than the glyph band, and 1.35x
                    // scaling drew "Signature:" at title size.
                    * (band_h_pt / median_band_h).clamp(0.85, 1.22);
                let chars = layout.blocks[bi].text.chars().count().max(1) as f32;
                let ink_w_pt: f32 = segs.iter()
                    .map(|sg| (sg.x1 - sg.x0) * page_w_pt).sum();
                let font_width = ink_w_pt / (chars * 0.48);
                let font_base = median_pitch_pt / 1.22;
                let font = if k > 1 {
                    0.35 * font_pitch + 0.65 * font_width
                } else {
                    0.5 * font_pitch + 0.5 * font_width
                }
                    // Ink width is an upper bound, not an estimate:
                    // a short word on a long segment must not grow
                    // past its line pitch.
                    .clamp(font_base * 0.75, font_pitch * 1.08)
                    .clamp(5.0, 40.0);
                // A segment far wider than the text it holds
                // carries trailing ink the native text does
                // not redraw (a form field's underscore rule,
                // the next label on the line). Cap a
                // left-aligned box near the text extent so
                // coverage still crops that ink instead of
                // the box silently claiming and dropping it.
                if layout.blocks[bi].align == crate::layout::Align::Left
                    && !layout.blocks[bi].align_explicit {
                    let longest = layout.blocks[bi].text.lines()
                        .map(|l| l.chars().count()).max().unwrap_or(0)
                        as f32;
                    let text_w = longest * font * 0.72
                        / page_w_pt.max(1.0) + 0.012;
                    if new_bbox.width() > text_w * 1.6 {
                        new_bbox.x1 = (new_bbox.x0 + text_w)
                            .max(new_bbox.x0 + 0.01);
                    }
                }
                layout.blocks[bi].font_size_pt = Some(font);
                layout.blocks[bi].bbox = new_bbox;
                snapped.insert(bi);
                if k == 1 {
                    let seg_bbox = BBox {
                        x0: first.x0, y0: first.y0,
                        x1: first.x1, y1: first.y1,
                    };
                    // Not on a centred/all-caps title: the
                    // leading "A" of "APPLICATION FORM" reads
                    // as a dense blob plus gap to the bullet
                    // detector.
                    let title_like = (layout.blocks[bi].align_explicit
                            && layout.blocks[bi].align
                                == crate::layout::Align::Center)
                        || (layout.blocks[bi].text.chars()
                                .filter(|c| c.is_alphabetic()).count() > 8
                            && !layout.blocks[bi].text.chars()
                                .any(|c| c.is_lowercase()));
                    if !title_like
                        && !layout.blocks[bi].text.trim_start()
                            .starts_with(['\u{2022}', '\u{25cf}'])
                        && segment_starts_with_bullet(img, first) {
                        layout.blocks[bi].text = format!(
                            "\u{25cf}{}", layout.blocks[bi].text.trim_start());
                        notes.push(format!(
                            "ink-snap: text {bi} printed bullet restored from source ink"));
                    }
                    if !layout.blocks[bi].bold
                        && mostly_alpha(&layout.blocks[bi].text)
                        && ink_density(img, seg_bbox) > 0.42 {
                        layout.blocks[bi].bold = true;
                        notes.push(format!(
                            "ink-snap: text {bi} bold from ink density"));
                    }
                }
                notes.push(format!(
                    "ink-snap: text {bi} [{:.3},{:.3},{:.3},{:.3}] -> [{:.3},{:.3},{:.3},{:.3}] ({k} ink segment(s), font {font:.1}pt)",
                    old.x0, old.y0, old.x1, old.y1,
                    new_bbox.x0, new_bbox.y0, new_bbox.x1, new_bbox.y1));
            }
        }
        // Colour after snapping, from the tight segment only.
        // A snapped block whose ink is neutral dark loses any
        // model colour (green captions, red body line); a
        // dominant hue wins over the model claim (red
        // headings the model left colourless or green).
        for (bi, block) in layout.blocks.iter_mut().enumerate() {
            if block.kind != BlockKind::Text || block.obscured { continue; }
            if snapped.contains(&bi) {
                // Exclude a leading printed bullet from the
                // sample: its black disc dilutes the heading
                // colour below the dominance threshold.
                let mut sample_bbox = block.bbox;
                if block.text.trim_start()
                        .starts_with(['\u{2022}', '\u{25cf}']) {
                    sample_bbox.x0 = (sample_bbox.x0
                        + sample_bbox.height() * page_h_pt / page_w_pt * 1.15)
                        .min(sample_bbox.x1 - 0.01);
                }
                if std::env::var("PT_SNAP_DEBUG").is_ok() {
                    eprintln!("snap-debug colour {bi} sample [{:.3},{:.3},{:.3},{:.3}] -> {:?}",
                        sample_bbox.x0, sample_bbox.y0,
                        sample_bbox.x1, sample_bbox.y1,
                        sample_text_colour(img, sample_bbox));
                }
                if let Some((colour, share)) =
                    sample_text_colour(img, sample_bbox) {
                    let differs = block.color.map(|c| {
                        (c.0 - colour.0).abs() + (c.1 - colour.1).abs()
                            + (c.2 - colour.2).abs() > 0.25
                    }).unwrap_or(true);
                    if differs {
                        notes.push(format!(
                            "ink-snap: text {bi} colour sampled from snapped ink ({:.0}% coloured ink)",
                            share * 100.0));
                    }
                    block.color = Some(colour);
                } else if ink_is_neutral_dark(img, sample_bbox)
                    && block.color.is_some()
                    && !is_near_white(block.color) {
                    notes.push(format!(
                        "ink-snap: text {bi} model colour cleared (snapped ink is neutral dark)"));
                    block.color = None;
                } else if is_near_white(block.color) {
                    block.color = None;
                }
            } else if !block.from_panel_table {
                // Unsnapped: sample only a tight bbox that does
                // not overlap artwork/bars (border/artwork hues
                // must not paint the text).
                let overlaps_art = crop_boxes.iter().chain(bar_boxes.iter())
                    .any(|cb| block.bbox.intersection_area(cb)
                        > 0.10 * block.bbox.area().max(f32::EPSILON));
                if block.bbox.height() <= 0.06 && !overlaps_art
                    && block.text.chars().count() <= 80 {
                    if let Some((colour, share)) =
                        sample_text_colour(img, block.bbox) {
                        if block.color.is_none()
                            || is_near_white(block.color) {
                            block.color = Some(colour);
                            notes.push(format!(
                                "ink-snap: text {bi} colour sampled from source ink ({:.0}% coloured ink)",
                                share * 100.0));
                        }
                    } else if is_near_white(block.color) {
                        block.color = None;
                    }
                } else if is_near_white(block.color) {
                    block.color = None;
                }
            }
        }
        // Icons must not overlap captions: trim a crop edge
        // that extends into a snapped text block below/above
        // it (the caption area is white in the source).
        let text_boxes: Vec<BBox> = layout.blocks.iter()
            .filter(|b| b.kind == BlockKind::Text && !b.obscured)
            .map(|b| b.bbox).collect();
        for (bi, block) in layout.blocks.iter_mut().enumerate() {
            if !block.kind.is_crop() || block.kind == BlockKind::Qr {
                continue;
            }
            for t in &text_boxes {
                let overlap_x = block.bbox.x1.min(t.x1)
                    - block.bbox.x0.max(t.x0);
                if overlap_x <= 0.02 { continue; }
                let crop_cy = (block.bbox.y0 + block.bbox.y1) / 2.0;
                let text_cy = (t.y0 + t.y1) / 2.0;
                if text_cy > crop_cy && block.bbox.y1 > t.y0 + 0.004
                    && block.bbox.y1 < t.y1 + 0.02 {
                    let new_y1 = (t.y0 - 0.004).max(block.bbox.y0 + 0.02);
                    if new_y1 < block.bbox.y1
                        && new_y1 - block.bbox.y0
                            > block.bbox.height() * 0.5 {
                        notes.push(format!(
                            "ink-snap: crop {bi} bottom trimmed {:.3} -> {new_y1:.3} (was overlapping caption)",
                            block.bbox.y1));
                        block.bbox.y1 = new_y1;
                    }
                } else if text_cy < crop_cy
                    && block.bbox.y0 < t.y1 - 0.004
                    && block.bbox.y0 > t.y0 - 0.02 {
                    let new_y0 = (t.y1 + 0.004).min(block.bbox.y1 - 0.02);
                    if new_y0 > block.bbox.y0
                        && block.bbox.y1 - new_y0
                            > block.bbox.height() * 0.5 {
                        notes.push(format!(
                            "ink-snap: crop {bi} top trimmed {:.3} -> {new_y0:.3} (was overlapping caption)",
                            block.bbox.y0));
                        block.bbox.y0 = new_y0;
                    }
                }
            }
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

    // Uniform type sizes. Per-line font estimates from ink
    // bands vary line to line (a short last line like
    // "refund." measured small, the next line large), but
    // printed body text is one size. Snap every text block
    // near the dominant size to that size exactly; headings
    // well above it keep theirs, and a larger, dense line
    // is a bold heading even when density alone was under
    // the bold threshold. Paired section bars likewise
    // share one title size: the short title used to grow
    // to bar height while the long one shrank to fit width.
    {
        // Body sizes by line height (see normalize_body_fonts):
        // outliers pulled toward the dominant size, bbox
        // widened so shrink-to-fit cannot undo it.
        if let Some(median) = normalize_body_fonts(
            layout, page_w_pt, page_h_pt, &mut notes) {
            for (bi, block) in layout.blocks.iter_mut().enumerate() {
                if block.kind != BlockKind::Text || block.obscured { continue; }
                if let Some(f) = block.font_size_pt {
                    if f >= median * 1.12 && !block.bold
                        && block.text.chars().count() <= 64
                        && mostly_alpha(&block.text)
                        && ink_density(img, block.bbox) > 0.24 {
                        block.bold = true;
                        notes.push(format!(
                            "ink-snap: text {bi} bold heading (larger than body, dense ink)"));
                    }
                }
            }
        }
        // Section-bar title size from the light glyph ink
        // inside the bar, capped so the longest title fits
        // its body at a sane horizontal squeeze; bars on
        // the same row share the smallest candidate.
        let (iw, ih) = (img.width() as f32, img.height() as f32);
        let mut candidates: Vec<(usize, f32, f32)> = Vec::new();
        for (bi, block) in layout.blocks.iter().enumerate() {
            if block.kind != BlockKind::SectionBar
                || block.text.trim().is_empty() { continue; }
            let b = block.bbox;
            let x_lo = ((b.x0 + b.width() * 0.12) * iw) as u32;
            let x_hi = (((b.x1 - b.width() * 0.12) * iw) as u32)
                .min(img.width());
            let y_lo = (b.y0 * ih) as u32;
            let y_hi = ((b.y1 * ih) as u32).min(img.height());
            let (mut top, mut bottom) = (u32::MAX, 0u32);
            let mut y = y_lo;
            while y < y_hi {
                let mut light = 0u32;
                let mut x = x_lo;
                while x < x_hi {
                    if lum(img.get_pixel(x, y).0) > 190 { light += 1; }
                    x += 2;
                }
                if light >= 3 {
                    top = top.min(y);
                    bottom = bottom.max(y);
                }
                y += 1;
            }
            let measured = if bottom > top {
                (bottom - top) as f32 / ih * page_h_pt / 0.82
            } else {
                b.height() * page_h_pt * 0.62
            };
            let body_w = b.width() * page_w_pt
                * if block.shape.as_deref() == Some("ribbon") { 0.82 } else { 0.94 };
            let chars = block.text.trim().chars().count().max(1) as f32;
            let fit = body_w / (chars * 0.52 * 0.88); // mild squeeze only; 0.72 kept bar titles tall+condensed (7249c106)
            let cy = (b.y0 + b.y1) / 2.0;
            candidates.push((bi, cy, measured.min(fit).clamp(6.0, 72.0)));
        }
        for &(bi, cy, cand) in &candidates {
            let shared = candidates.iter()
                .filter(|(_, other_cy, _)| (other_cy - cy).abs() < 0.03)
                .map(|(_, _, c)| *c)
                .fold(cand, f32::min);
            layout.blocks[bi].font_size_pt = Some(shared);
            notes.push(format!(
                "ink-snap: section_bar {bi} title size {shared:.1}pt (measured, paired bars share)"));
        }
    }

    // Snapping can land duplicate header/footer copies on
    // top of each other (bundle 0_hcnk footer lines drawn
    // three times at the page bottom); resolve overlaps and
    // dedupe again on the snapped geometry before coverage
    // accounting.
    resolve_text_overlaps(layout, &mut notes);
    dedupe_blocks(layout, &mut notes);

    // Nothing silently drops: unclaimed ink becomes a crop.
    coverage_completion(layout, img, &mut notes);
    notes
}

/// Defect assessment of a vision layout against the source ink,
/// for selectable-text completeness (bundle 59c18572: Shawn —
/// "not everything on here is OCR'd"). The whole-page ask on a
/// 3-column card transcribed one column (p1), duplicated the
/// second into the third (p2), or emitted per-line blocks
/// stacked on one bbox (p3); coverage crops carried the rest
/// as scanned image while token recall still read 100%,
/// because recall only compares layout text to output text.
/// These three numbers are the ground truth recall misses:
/// how much of the page ended up image-only coverage crop,
/// how much native text is a duplicate of another block, and
/// how many text blocks collide.
#[derive(Debug, Clone, Default)]
pub struct PageDefects {
    /// Fraction of page area covered by coverage crops
    /// (image-only regions the model never transcribed).
    pub coverage_area: f32,
    /// Fraction of native text chars duplicated in another
    /// block (>=85% token containment, >40 chars).
    pub duplicate_char_frac: f32,
    /// Text-block pairs overlapping >30% of the smaller box.
    pub overlap_pairs: usize,
    /// Detected text columns, when the page has them.
    pub columns: Option<Vec<BBox>>,
    /// Coverage crop bboxes (recovery regions when the page
    /// has no detectable columns).
    pub coverage_regions: Vec<BBox>,
    pub native_chars: usize,
    /// Fraction of text ink (outside artwork/crop/bar areas)
    /// not covered by any native text/table bbox — printed
    /// words the model never transcribed, however small the
    /// coverage crop carrying them (book-page footnote +
    /// omitted lines, manual footer, form email line,
    /// seed 22269: coverage area stayed under the old 10%
    /// trigger and no recovery ran).
    pub unclaimed_ink_frac: f32,
    /// Row-band regions around unclaimed ink, for recovery
    /// re-asks when coverage crops don't name the area.
    pub unclaimed_regions: Vec<BBox>,
    /// Fraction of printed text lines (ink bands) with no
    /// native line to account for them. Omitted lines inside
    /// a large paragraph bbox are invisible to unclaimed-ink
    /// (the ink sits inside the bbox); band count vs the
    /// lines the native chars can fill catches them
    /// (book-page: ~13 bands, ~9 lines of text, seed 22269).
    pub missing_line_frac: f32,
    /// Largest native text bbox — recovery region fallback
    /// when missing lines trigger but no crop names the area.
    pub text_region: Option<BBox>,
}

impl PageDefects {
    /// Weighted defect score for before/after recovery
    /// comparison: recovery that makes the page worse
    /// (more image-only, duplicated, or colliding) must
    /// not replace the whole-page layout.
    pub fn score(&self) -> f32 {
        self.coverage_area * 60.0
            + self.duplicate_char_frac * 40.0
            + self.unclaimed_ink_frac * 40.0
            + self.missing_line_frac * 40.0
            + self.overlap_pairs as f32 * 2.0
    }

    /// Recovery trigger: enough image-only / duplicated /
    /// colliding text that a targeted re-ask is worth its
    /// GPU time. Good pages (EONJOE) sit far below all three.
    pub fn needs_recovery(&self) -> Option<String> {
        let mut why = Vec::new();
        if self.coverage_area > 0.10 {
            why.push(format!("{:.0}% of page image-only (coverage crops)",
                self.coverage_area * 100.0));
        }
        if self.duplicate_char_frac > 0.08 {
            why.push(format!("{:.0}% of native text duplicated",
                self.duplicate_char_frac * 100.0));
        }
        // Unclaimed ink alone is not actionable when no
        // region names it: it then measures misplacement
        // (displaced table/columns), and strip re-asks
        // transcribed the same text and were rejected,
        // burning the whole recovery budget on every page
        // (54d57e75: unclaimed 26-75%, no gain). Recovery
        // needs a coverage/unclaimed region to re-ask.
        let unclaimed_actionable = self.coverage_area > 0.02
            || self.unclaimed_regions.iter()
                .any(|r| r.area() > 0.0025);
        if self.unclaimed_ink_frac > 0.08 && unclaimed_actionable {
            why.push(format!("{:.0}% of text ink untranscribed",
                self.unclaimed_ink_frac * 100.0));
        }
        if self.missing_line_frac > 0.18 {
            why.push(format!("{:.0}% of printed lines missing",
                self.missing_line_frac * 100.0));
        }
        // One isolated untranscribed line (caption, footer,
        // slogan, amount-due box lines) is a small fraction
        // of page ink, so fraction triggers missed it and it
        // stayed image-only (seed 99081: manual caption +
        // footer, warranty slogan, utility amount box).
        let isolated_line = self.coverage_regions.iter()
            .chain(self.unclaimed_regions.iter())
            .any(|r| r.height() <= 0.07 && r.width() >= 0.15
                && r.area() >= 0.003);
        if isolated_line {
            why.push("isolated untranscribed line(s) image-only".into());
        }
        if self.overlap_pairs >= 8 {
            why.push(format!("{} colliding text blocks", self.overlap_pairs));
        }
        if why.is_empty() { None } else { Some(why.join(", ")) }
    }
}

fn token_multiset(s: &str) -> std::collections::HashMap<String, usize> {
    let mut m = std::collections::HashMap::new();
    for t in s.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        if t.len() > 1 { *m.entry(t.to_string()).or_default() += 1; }
    }
    m
}

/// Fraction of text chars that duplicate another block.
/// Legit repeats (same slogan per language column) are short
/// or differ in wording; a duplicated column repeats hundreds
/// of chars near-verbatim, which is what this catches.
pub fn duplicate_char_frac(layout: &PageLayout) -> f32 {
    let texts: Vec<&crate::layout::Block> = layout.blocks.iter()
        .filter(|b| matches!(b.kind, BlockKind::Text | BlockKind::SectionBar)
            && b.text.chars().count() > 40)
        .collect();
    let total: usize = layout.blocks.iter()
        .map(|b| b.text.chars().count()).sum();
    if total == 0 || texts.len() < 2 { return 0.0; }
    let sets: Vec<_> = texts.iter().map(|b| token_multiset(&b.text)).collect();
    let mut dup_chars = 0usize;
    for i in 0..texts.len() {
        let n_i: usize = sets[i].values().sum();
        if n_i == 0 { continue; }
        for j in 0..texts.len() {
            if i == j { continue; }
            // Only count the smaller (or equal, once) copy.
            let n_j: usize = sets[j].values().sum();
            if n_i > n_j || (n_i == n_j && i > j) { continue; }
            let shared: usize = sets[i].iter()
                .map(|(t, n)| (*n).min(sets[j].get(t).copied().unwrap_or(0)))
                .sum();
            if shared as f32 >= 0.85 * n_i as f32 {
                dup_chars += texts[i].text.chars().count();
                break;
            }
        }
    }
    dup_chars as f32 / total as f32
}

/// Assess a layout by snapping a clone to the ink (coverage
/// completion included) and measuring the defects above.
/// The caller's layout is untouched.
pub fn assess_page(layout: &PageLayout, img: &RgbImage,
                   page_w_pt: f32, page_h_pt: f32) -> PageDefects {
    let mut probe = layout.clone();
    repair_layout_page(&mut probe, page_h_pt);
    let columns = column_regions(img, &probe);
    snap_layout_to_ink(&mut probe, img, page_w_pt, page_h_pt);
    // Coverage crops that are really artwork (barcode bars,
    // photo/diagram ink: near-every row inked at high density)
    // are not untranscribed text — counting them triggered
    // pointless recovery re-asks on receipt/newsletter/manual
    // pages (55-110s single pages, seed 22269).
    let artwork_like = |r: &BBox| -> bool {
        if r.height() < 0.06 { return false; }
        let (iw, ih) = (img.width(), img.height());
        let (x0, y0) = ((r.x0 * iw as f32) as u32, (r.y0 * ih as f32) as u32);
        let (x1, y1) = (((r.x1 * iw as f32) as u32).min(iw),
                        ((r.y1 * ih as f32) as u32).min(ih));
        if x1 <= x0 || y1 <= y0 { return false; }
        let step = 3u32;
        let (mut rows_inked, mut rows, mut ink, mut total) = (0u32, 0u32, 0u32, 0u32);
        let mut y = y0;
        while y < y1 {
            let mut row_ink = 0u32;
            let mut x = x0;
            while x < x1 {
                total += 1;
                if is_ink_any(img.get_pixel(x, y).0) { ink += 1; row_ink += 1; }
                x += step;
            }
            rows += 1;
            if row_ink > 2 { rows_inked += 1; }
            y += step;
        }
        rows > 0 && total > 0
            && rows_inked as f32 / rows as f32 > 0.88
            && ink as f32 / total as f32 > 0.25
    };
    let coverage_regions: Vec<BBox> = probe.blocks.iter()
        .filter(|b| b.from_coverage && !artwork_like(&b.bbox))
        .map(|b| b.bbox).collect();
    let coverage_area: f32 = coverage_regions.iter()
        .map(|b| b.area()).sum::<f32>().min(1.0);
    // Unclaimed text ink: sampled ink outside artwork areas
    // (crops, bars/badges fill, boxes, rules, barcode coverage)
    // and outside every native text/table bbox.
    let (unclaimed_ink_frac, unclaimed_regions,
         missing_line_frac, text_region) = {
        let artwork: Vec<BBox> = probe.blocks.iter()
            .filter(|b| (matches!(b.kind, BlockKind::Diagram
                | BlockKind::Image | BlockKind::Qr
                | BlockKind::Rule | BlockKind::SectionBar
                | BlockKind::Badge) && !b.from_coverage)
                || (b.from_coverage && artwork_like(&b.bbox)))
            .map(|b| b.bbox).collect();
        // A box's border is artwork; its interior is not —
        // amount-due text inside a stroked box was excluded
        // from unclaimed ink and stayed image-only
        // (seed 99081 utility-bill).
        let box_rings: Vec<BBox> = probe.blocks.iter()
            .filter(|b| b.kind == BlockKind::Box)
            .map(|b| b.bbox).collect();
        let is_artwork = |x: f32, y: f32| -> bool {
            artwork.iter().any(|b| x >= b.x0 && x <= b.x1
                && y >= b.y0 && y <= b.y1)
            || box_rings.iter().any(|b| {
                x >= b.x0 && x <= b.x1 && y >= b.y0 && y <= b.y1
                && (x - b.x0 < 0.01 || b.x1 - x < 0.01
                    || y - b.y0 < 0.01 || b.y1 - y < 0.01)
            })
        };
        let native: Vec<BBox> = probe.blocks.iter()
            .filter(|b| matches!(b.kind, BlockKind::Text
                | BlockKind::Table) && !b.text.trim().is_empty()
                || b.kind == BlockKind::Table)
            .map(|b| BBox {
                x0: (b.bbox.x0 - 0.006).max(0.0),
                y0: (b.bbox.y0 - 0.004).max(0.0),
                x1: (b.bbox.x1 + 0.006).min(1.0),
                y1: (b.bbox.y1 + 0.004).min(1.0),
            }).collect();
        let inside = |boxes: &[BBox], x: f32, y: f32| {
            boxes.iter().any(|b| x >= b.x0 && x <= b.x1
                && y >= b.y0 && y <= b.y1)
        };
        let (iw, ih) = (img.width(), img.height());
        let step = (iw.max(ih) / 900).max(1);
        let (mut denom, mut unclaimed) = (0usize, 0usize);
        let mut pts: Vec<(f32, f32)> = Vec::new();
        let mut y = 0u32;
        while y < ih {
            let mut x = 0u32;
            while x < iw {
                if is_ink_any(img.get_pixel(x, y).0) {
                    let (fx, fy) = (x as f32 / iw as f32,
                                    y as f32 / ih as f32);
                    if !is_artwork(fx, fy) {
                        denom += 1;
                        if !inside(&native, fx, fy) {
                            unclaimed += 1;
                            pts.push((fx, fy));
                        }
                    }
                }
                x += step;
            }
            y += step;
        }
        let frac = if denom > 0 {
            unclaimed as f32 / denom as f32
        } else { 0.0 };
        // Cluster unclaimed points into row-band regions.
        pts.sort_by(|a, b| a.1.total_cmp(&b.1));
        let mut regions: Vec<BBox> = Vec::new();
        let mut i = 0;
        while i < pts.len() {
            let mut j = i;
            while j + 1 < pts.len() && pts[j + 1].1 - pts[j].1 <= 0.025 {
                j += 1;
            }
            if j + 1 - i >= 15 {
                let band = &pts[i..=j];
                let x0 = band.iter().map(|p| p.0).fold(1.0f32, f32::min);
                let x1 = band.iter().map(|p| p.0).fold(0.0f32, f32::max);
                regions.push(BBox {
                    x0: (x0 - 0.01).max(0.0),
                    y0: (band[0].1 - 0.008).max(0.0),
                    x1: (x1 + 0.01).min(1.0),
                    y1: (band[band.len() - 1].1 + 0.008).min(1.0),
                });
            }
            i = j + 1;
        }
        // Missing lines: printed ink bands (outside artwork)
        // vs lines the native chars can fill at their font
        // size and snapped bbox width.
        let missing = {
            let h_bins = (ih / step).max(1) as usize;
            let mut rows = vec![0u32; h_bins];
            let mut row_x0 = vec![1.0f32; h_bins];
            let mut row_x1 = vec![0.0f32; h_bins];
            let mut y = 0u32;
            while y < ih {
                let mut x = 0u32;
                while x < iw {
                    if is_ink_any(img.get_pixel(x, y).0) {
                        let (fx, fy) = (x as f32 / iw as f32,
                                        y as f32 / ih as f32);
                        if !is_artwork(fx, fy) {
                            let bin = ((y / step) as usize).min(h_bins - 1);
                            rows[bin] += 1;
                            row_x0[bin] = row_x0[bin].min(fx);
                            row_x1[bin] = row_x1[bin].max(fx);
                        }
                    }
                    x += step;
                }
                y += step;
            }
            let mut bands = 0usize;
            let mut i = 0;
            while i < h_bins {
                if rows[i] == 0 { i += 1; continue; }
                let start = i;
                let mut last = i;
                let mut gap = 0;
                while i < h_bins {
                    if rows[i] > 0 { last = i; gap = 0; }
                    else { gap += 1; if gap > 1 { break; } }
                    i += 1;
                }
                let ink: u32 = rows[start..=last].iter().sum();
                let x0 = row_x0[start..=last].iter()
                    .fold(1.0f32, |a, &b| a.min(b));
                let x1 = row_x1[start..=last].iter()
                    .fold(0.0f32, |a, &b| a.max(b));
                if (2..=40).contains(&(last + 1 - start))
                    && ink >= 15 && x1 - x0 > 0.12 {
                    bands += 1;
                }
            }
            let mut lines_est = 0.0f32;
            for b in probe.blocks.iter().filter(|b| {
                matches!(b.kind, BlockKind::Text | BlockKind::SectionBar)
                    && !b.text.trim().is_empty()
            }) {
                let explicit = b.text.lines().count().max(1) as f32;
                let fs = b.font_size_pt.filter(|f| *f > 0.0)
                    .unwrap_or_else(|| {
                        (b.bbox.height() * page_h_pt / explicit * 0.8)
                            .clamp(6.0, 36.0)
                    });
                let cpl = (b.bbox.width() * page_w_pt
                    / (0.48 * fs)).max(10.0);
                lines_est += explicit.max(
                    b.text.chars().count() as f32 / cpl);
            }
            for b in probe.blocks.iter()
                .filter(|b| b.kind == BlockKind::Table) {
                lines_est += b.rows.len() as f32;
            }
            if bands >= 6 && lines_est > 0.0 {
                (1.0 - lines_est / bands as f32).clamp(0.0, 1.0)
            } else { 0.0 }
        };
        let text_region = probe.blocks.iter()
            .filter(|b| b.kind == BlockKind::Text
                && !b.text.trim().is_empty())
            .max_by(|a, b| a.bbox.area().total_cmp(&b.bbox.area()))
            .map(|b| b.bbox);
        (frac, regions, missing, text_region)
    };
    let texts: Vec<&crate::layout::Block> = probe.blocks.iter()
        .filter(|b| b.kind == BlockKind::Text && !b.text.trim().is_empty())
        .collect();
    let mut overlap_pairs = 0usize;
    for i in 0..texts.len() {
        for j in (i + 1)..texts.len() {
            let inter = texts[i].bbox.intersection_area(&texts[j].bbox);
            let smaller = texts[i].bbox.area().min(texts[j].bbox.area());
            if smaller > 0.0 && inter > 0.30 * smaller {
                overlap_pairs += 1;
            }
        }
    }
    PageDefects {
        coverage_area,
        duplicate_char_frac: duplicate_char_frac(&probe),
        overlap_pairs,
        columns,
        coverage_regions,
        native_chars: probe.blocks.iter()
            .map(|b| b.text.chars().count()).sum(),
        unclaimed_ink_frac,
        unclaimed_regions,
        missing_line_frac,
        text_region,
    }
}

/// Merge per-column strip transcriptions back into a layout:
/// strip text replaces the whole-page text (which omitted or
/// duplicated columns), while model diagram/box/rule crops
/// are kept for artwork and borders. A strip that came back
/// nearly empty keeps the original text centred in that
/// column instead of deleting it. Recovered blocks already
/// carry page-normalized bboxes.
pub fn merge_column_strips(original: &PageLayout,
                           columns: &[BBox],
                           strips: Vec<Vec<crate::layout::Block>>)
    -> PageLayout {
    let mut out = PageLayout {
        blocks: Vec::new(),
        warnings: original.warnings.clone(),
    };
    // Artwork/borders from the whole-page ask survive.
    for b in &original.blocks {
        if matches!(b.kind, BlockKind::Diagram | BlockKind::Image
            | BlockKind::Qr | BlockKind::Box | BlockKind::Rule) {
            out.blocks.push(b.clone());
        }
    }
    for (ci, col) in columns.iter().enumerate() {
        let strip = strips.get(ci).cloned().unwrap_or_default();
        let strip_chars: usize = strip.iter()
            .map(|b| b.text.chars().count()).sum();
        if strip_chars >= 200 {
            out.blocks.extend(strip);
        } else {
            // Strip failed: keep whatever whole-page text was
            // centred in this column rather than losing it.
            for b in &original.blocks {
                if matches!(b.kind, BlockKind::Text | BlockKind::SectionBar
                    | BlockKind::Table | BlockKind::Badge) {
                    let cx = (b.bbox.x0 + b.bbox.x1) / 2.0;
                    if cx >= col.x0 && cx < col.x1 {
                        out.blocks.push(b.clone());
                    }
                }
            }
            // Only add the strip when nothing original was
            // kept in this column; adding both duplicated
            // every line (self-test seed 6477).
            let kept_any = out.blocks.iter().any(|b| {
                matches!(b.kind, BlockKind::Text | BlockKind::SectionBar
                    | BlockKind::Table | BlockKind::Badge)
                    && { let cx = (b.bbox.x0 + b.bbox.x1) / 2.0;
                         cx >= col.x0 && cx < col.x1 }
            });
            if !kept_any { out.blocks.extend(strip); }
        }
    }
    // Full-width original text (footer slogan spanning the
    // columns) belongs to no single strip; replacing text
    // per column dropped it (seed 99081 warranty slogan).
    let strip_tokens: Vec<String> = out.blocks.iter()
        .flat_map(|b| word_tokens(&b.text)).collect();
    for b in &original.blocks {
        if matches!(b.kind, BlockKind::Text | BlockKind::SectionBar)
            && b.bbox.width() > 0.55 && !b.text.trim().is_empty()
            && token_containment(&word_tokens(&b.text),
                                 &strip_tokens) < 0.85 {
            out.blocks.push(b.clone());
        }
    }
    out
}

/// Merge coverage-region transcriptions: recovered text is
/// appended and original text centred inside a recovered
/// region is dropped (it was the misplaced/stacked copy).
pub fn merge_region_recovery(original: &PageLayout,
                             regions: &[BBox],
                             recovered: Vec<crate::layout::Block>)
    -> PageLayout {
    let mut out = PageLayout {
        blocks: Vec::new(),
        warnings: original.warnings.clone(),
    };
    let recovered_tokens: Vec<String> = recovered.iter()
        .flat_map(|b| word_tokens(&b.text)).collect();
    for b in &original.blocks {
        if matches!(b.kind, BlockKind::Text | BlockKind::SectionBar
            | BlockKind::Table | BlockKind::Badge) {
            let (cx, cy) = ((b.bbox.x0 + b.bbox.x1) / 2.0,
                            (b.bbox.y0 + b.bbox.y1) / 2.0);
            if regions.iter().any(|r| cx >= r.x0 && cx <= r.x1
                && cy >= r.y0 && cy <= r.y1) {
                continue;
            }
            // Original text the recovered strips already carry
            // (wherever it was centred) is a duplicate copy.
            // Spacing-collapsed strip text ("EXAMPLESERVICESLLC")
            // defeats token containment, so alphanumeric-only
            // containment counts too (2026-12-28 invoice).
            let toks = word_tokens(&b.text);
            let squash = |t: &str| -> String {
                t.to_lowercase().chars()
                    .filter(|c| c.is_alphanumeric()).collect()
            };
            let recovered_squash: String = recovered.iter()
                .map(|r| squash(&r.text)).collect::<Vec<_>>().join(" ");
            let own_squash = squash(&b.text);
            if toks.len() >= 3
                && (token_containment(&toks, &recovered_tokens) >= 0.85
                    || (own_squash.len() >= 8
                        && recovered_squash.contains(&own_squash))) {
                continue;
            }
        }
        out.blocks.push(b.clone());
    }
    // Recovered fragments that duplicate kept original text
    // they overlap (letter page: strip fragments at wild scale
    // over the paragraph, 44% excess words, seed 22269) are
    // dropped. Position-guarded: a legitimately repeated
    // passage recovered elsewhere on the page survives.
    let kept: Vec<crate::layout::Block> = out.blocks.clone();
    for rec in recovered {
        let rec_toks = word_tokens(&rec.text);
        // A one/two-token fragment whose exact tokens already
        // sit in kept text is strip-edge spill, wherever it
        // landed: the warranty recovery kept stray "of" and
        // "as" blocks below the columns because the collapsed
        // column boxes defeated the position guards below
        // (2026-12-27 self-test). Exact tokens only, so a
        // legit short line that merely resembles kept text
        // survives.
        let short_exact = rec_toks.len() <= 2
            && rec.text.trim().chars().count() <= 6
            && kept.iter().any(|k| {
                matches!(k.kind, BlockKind::Text
                    | BlockKind::SectionBar | BlockKind::Table)
                    && rec_toks.iter().all(|t| {
                        word_tokens(&k.text).contains(t)
                    })
            });
        let fragment = short_exact
            || (!rec_toks.is_empty() && kept.iter().any(|k| {
            if !matches!(k.kind, BlockKind::Text | BlockKind::SectionBar
                | BlockKind::Table) {
                return false;
            }
            // Table cells are the kept text for a table.
            let k_text = if k.kind == BlockKind::Table {
                k.rows.iter().flatten().cloned()
                    .collect::<Vec<_>>().join(" ")
            } else { k.text.clone() };
            if token_containment(&rec_toks, &word_tokens(&k_text)) < 0.85 {
                return false;
            }
            let overlap = rec.bbox.intersection_area(&k.bbox)
                > 0.10 * rec.bbox.area().min(k.bbox.area())
                    .max(f32::EPSILON);
            // Same column, a few lines away: column-tail
            // fragments repeating the column's last lines
            // below it, and strip-edge word fragments
            // ("ket.", "tup.") beside the full step
            // (bundle 7249c106 owners-manual/warranty).
            let x_overlap = (rec.bbox.x1.min(k.bbox.x1)
                - rec.bbox.x0.max(k.bbox.x0)).max(0.0);
            let y_diff = ((rec.bbox.y0 + rec.bbox.y1) / 2.0
                - (k.bbox.y0 + k.bbox.y1) / 2.0).abs();
            let y_gap = (rec.bbox.y0 - k.bbox.y1)
                .max(k.bbox.y0 - rec.bbox.y1);
            let x_gap = (rec.bbox.x0 - k.bbox.x1)
                .max(k.bbox.x0 - rec.bbox.x1);
            let y_overlap = (rec.bbox.y1.min(k.bbox.y1)
                - rec.bbox.y0.max(k.bbox.y0)).max(0.0);
            let same_column = x_overlap > 0.4
                * rec.bbox.width().min(k.bbox.width())
                && y_gap < 0.08;
            // Strip-edge word fragment beside its full line.
            let adjacent = x_gap < 0.04
                && y_overlap > 0.3 * rec.bbox.height();
            let same_band = y_diff < 0.035
                && ((rec.bbox.x0 + rec.bbox.x1) / 2.0
                    - (k.bbox.x0 + k.bbox.x1) / 2.0).abs() < 0.35;
            overlap || same_column || same_band || adjacent
        }));
        if !fragment { out.blocks.push(rec); }
    }
    out
}

#[cfg(test)]
mod snap_tests {
    use super::*;
    use crate::layout::parse_layout;
    use image::{Rgb, RgbImage};

    fn rect(img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32,
            c: Rgb<u8>) {
        for y in y0..y1.min(img.height()) {
            for x in x0..x1.min(img.width()) {
                img.put_pixel(x, y, c);
            }
        }
    }

    /// One printed text line as word dashes.
    fn dash_line(img: &mut RgbImage, x0: u32, x1: u32, y: u32, h: u32) {
        let black = Rgb([0, 0, 0]);
        let mut x = x0;
        while x < x1 {
            rect(img, x, y, (x + 42).min(x1), y + h, black);
            x += 58;
        }
    }

    #[test]
    fn warranty_columns_snap_inside_their_columns() {
        // 2026-12-27 self-test: bars dropped by dedupe, no
        // column regions, each paragraph snapped to row-major
        // segments spanning all three columns and rebuilt at
        // miniature size in the first column.
        let mut img = RgbImage::from_pixel(1200, 1500, Rgb([255, 255, 255]));
        let navy = Rgb([2, 56, 102]);
        for (x0, x1) in [(24u32, 396u32), (414, 786), (804, 1176)] {
            rect(&mut img, x0, 90, x1, 165, navy);
            for i in 0..10u32 {
                dash_line(&mut img, x0 + 12, x1 - 12, 210 + i * 27, 16);
            }
        }
        dash_line(&mut img, 300, 900, 1100, 18);
        let para = "This limited warranty covers any manufacturing \
            defect present prior to the time of use. The manufacturer \
            reserves the right to repair or replace the defective \
            product with a similar item of equal or greater value.";
        let mut l = parse_layout(&format!(r##"{{"blocks":[
          {{"kind":"section_bar","bbox":[20,60,330,110],"text":"LIMITED WARRANTY","fill":"#023866","color":"#ffffff"}},
          {{"kind":"text","bbox":[30,140,320,320],"text":"{para}","font_size_pt":9}},
          {{"kind":"section_bar","bbox":[345,60,655,110],"text":"GARANTIA LIMITADA","fill":"#023866","color":"#ffffff"}},
          {{"kind":"text","bbox":[355,140,645,320],"text":"{para}","font_size_pt":9}},
          {{"kind":"section_bar","bbox":[670,60,980,110],"text":"GARANTIE LIMITEE","fill":"#023866","color":"#ffffff"}},
          {{"kind":"text","bbox":[680,140,970,320],"text":"{para}","font_size_pt":9}},
          {{"kind":"text","bbox":[200,720,800,750],"text":"WE HAVE SOLUTIONS TO HELP YOU SLEEP BETTER","font_size_pt":10,"bold":true,"align":"center"}}
        ]}}"##)).unwrap();
        let mut notes = repair_layout_page(&mut l, 792.0);
        notes.extend(snap_layout_to_ink(&mut l, &img, 612.0, 792.0));
        assert_eq!(l.count(BlockKind::SectionBar), 3,
            "bars stay native: {notes:?}");
        let cols: Vec<_> = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Text
                && b.text.starts_with("This limited"))
            .collect();
        assert_eq!(cols.len(), 3, "{notes:?}");
        for (i, b) in cols.iter().enumerate() {
            let lo = [0.0, 0.34, 0.67][i];
            let hi = [0.34, 0.67, 1.0][i];
            assert!(b.bbox.x0 >= lo && b.bbox.x1 <= hi + 0.02,
                "column {i} inside its column: {:?} {notes:?}", b.bbox);
            assert!(b.font_size_pt.unwrap() > 8.0,
                "column {i} at body size: {:?}", b.font_size_pt);
        }
        let footer = l.blocks.iter()
            .find(|b| b.text.starts_with("WE HAVE")).unwrap();
        assert!(footer.bbox.width() > 0.5,
            "footer keeps its wide box: {:?}", footer.bbox);
    }

    #[test]
    fn column_regions_from_long_paragraphs_without_bars() {
        // Bars came back as pictures: one long paragraph per
        // column still marks the columns.
        let img = RgbImage::from_pixel(800, 1000, Rgb([255, 255, 255]));
        let para = "word ".repeat(30);
        let l = parse_layout(&format!(r#"{{"blocks":[
          {{"kind":"diagram","bbox":[20,60,980,110]}},
          {{"kind":"text","bbox":[30,140,320,320],"text":"{para}"}},
          {{"kind":"text","bbox":[355,140,645,320],"text":"{para}"}},
          {{"kind":"text","bbox":[680,140,970,320],"text":"{para}"}}
        ]}}"#)).unwrap();
        let cols = column_regions(&img, &l).expect("three columns");
        assert_eq!(cols.len(), 3);
    }

    #[test]
    fn form_labels_snap_despite_office_panel() {
        // 2026-12-27 self-test: the full-width office box was
        // the only snap region, so every label above it kept
        // the staged font estimate (tiny bold) and "Date:"
        // dropped in dedupe.
        let mut img = RgbImage::from_pixel(1200, 1500, Rgb([255, 255, 255]));
        let black = Rgb([0, 0, 0]);
        dash_line(&mut img, 400, 800, 90, 26);          // title
        for (y, label_end) in [(225u32, 200u32), (300, 230), (375, 250)] {
            dash_line(&mut img, 72, label_end, y, 20);
            rect(&mut img, label_end + 30, y + 18, 660, y + 20, black);
        }
        for y in [450u32, 500, 550] {
            rect(&mut img, 66, y, 90, y + 22, black);   // checkbox
            dash_line(&mut img, 110, 520, y, 20);
        }
        dash_line(&mut img, 72, 200, 625, 20);          // Signature:
        rect(&mut img, 230, 643, 660, 645, black);
        dash_line(&mut img, 710, 790, 625, 20);         // Date:
        rect(&mut img, 820, 643, 1080, 645, black);
        // Office box border + line inside.
        rect(&mut img, 72, 840, 1128, 844, black);
        rect(&mut img, 72, 1046, 1128, 1050, black);
        rect(&mut img, 72, 840, 76, 1050, black);
        rect(&mut img, 1124, 840, 1128, 1050, black);
        dash_line(&mut img, 96, 500, 870, 20);
        rect(&mut img, 530, 888, 700, 890, black);
        dash_line(&mut img, 730, 870, 870, 20);
        rect(&mut img, 900, 888, 1080, 890, black);
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[330,55,670,85],"text":"APPLICATION FORM","font_size_pt":16,"bold":true,"align":"center"},
          {"kind":"text","bbox":[60,145,170,165],"text":"Full name:","font_size_pt":7,"bold":true},
          {"kind":"text","bbox":[60,195,220,215],"text":"Date of birth:","font_size_pt":7,"bold":true},
          {"kind":"text","bbox":[60,245,230,265],"text":"Email address:","font_size_pt":7,"bold":true},
          {"kind":"text","bbox":[55,298,75,318],"text":"☐","font_size_pt":13},
          {"kind":"text","bbox":[90,298,440,318],"text":"I agree to the terms and conditions","font_size_pt":10},
          {"kind":"text","bbox":[55,331,75,351],"text":"☐","font_size_pt":13},
          {"kind":"text","bbox":[90,331,380,351],"text":"Send me updates by email","font_size_pt":10},
          {"kind":"text","bbox":[55,364,75,384],"text":"☐","font_size_pt":13},
          {"kind":"text","bbox":[90,364,470,384],"text":"I need assistance completing this form","font_size_pt":10},
          {"kind":"text","bbox":[60,413,170,433],"text":"Signature:","font_size_pt":7,"bold":true},
          {"kind":"text","bbox":[590,413,660,433],"text":"Date:","font_size_pt":7,"bold":true},
          {"kind":"box","bbox":[60,560,940,700],"stroke":"#444444"},
          {"kind":"text","bbox":[80,576,420,596],"text":"Office use only. Received by:","font_size_pt":7,"bold":true},
          {"kind":"text","bbox":[600,576,730,596],"text":"Reference:","font_size_pt":7,"bold":true}
        ]}"##).unwrap();
        let mut notes = repair_layout_page(&mut l, 792.0);
        notes.extend(snap_layout_to_ink(&mut l, &img, 612.0, 792.0));
        let title = l.blocks.iter()
            .find(|b| b.text.contains("APPLICATION")).unwrap();
        assert_eq!(title.text, "APPLICATION FORM",
            "no phantom bullet: {notes:?}");
        for label in ["Full name:", "Date of birth:", "Email address:",
                      "Signature:", "Date:", "Reference:"] {
            let b = l.blocks.iter().find(|b| b.text == label)
                .unwrap_or_else(|| panic!("{label} kept: {notes:?}"));
            assert!(b.font_size_pt.unwrap() >= 9.5,
                "{label} at body size, not staged estimate: {:?} {notes:?}",
                b.font_size_pt);
        }
    }

    #[test]
    fn barcode_caption_claims_first_digit_group() {
        // 2026-12-27 self-test: the DP skipped the first
        // digit group segment, coverage cropped that digit
        // as image, and extraction duplicated it beside the
        // native digits.
        let mut img = RgbImage::from_pixel(600, 1300, Rgb([255, 255, 255]));
        let black = Rgb([0, 0, 0]);
        for i in 0..6u32 {
            dash_line(&mut img, 190, 410, 120 + i * 42, 18);
        }
        // Barcode bars.
        let mut x = 190u32;
        while x < 410 {
            rect(&mut img, x, 820, x + 6, 970, black);
            x += 14;
        }
        // Digit groups: "8" alone, then two wide groups.
        dash_line(&mut img, 190, 218, 1000, 24);
        dash_line(&mut img, 245, 365, 1000, 24);
        dash_line(&mut img, 392, 512, 1000, 24);
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[280,80,720,300],"text":"SAMPLE MART\nMilk 1 gallon 4.29\nEggs dozen 3.99\nCoffee beans 11.50\nPaper towels 6.75\nTOTAL 28.12","font_size_pt":9,"align":"center"},
          {"kind":"diagram","bbox":[300,630,700,750]},
          {"kind":"text","bbox":[300,765,700,800],"text":"8901234 567890","font_size_pt":10,"align":"center"}
        ]}"#).unwrap();
        let mut notes = repair_layout_page(&mut l, 640.0);
        notes.extend(snap_layout_to_ink(&mut l, &img, 288.0, 640.0));
        let caption = l.blocks.iter()
            .find(|b| b.text.contains("567890")).unwrap();
        assert!(caption.bbox.x0 < 0.34,
            "caption box covers first digit group: {:?} {notes:?}",
            caption.bbox);
        assert!(!caption.bold, "digits are not a bold heading");
        assert!(!l.blocks.iter().any(|b| b.from_coverage
            && b.bbox.y0 > 0.74 && b.bbox.x0 < 0.36),
            "no coverage crop duplicating the first digit: {notes:?}");
    }

    #[test]
    fn ink_snap_fixes_invented_grid() {
        // EONJOE-shaped page: 1200x800 (596x397pt), two cards,
        // green bars, bordered boxes, seal, right-column text
        // lines at real pitch; model layout on an invented grid.
        let mut img = RgbImage::from_pixel(1200, 800, image::Rgb([255, 255, 255]));
        let green = Rgb([140, 200, 60]);
        let black = image::Rgb([0, 0, 0]);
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
    fn bundle75_synthetic_no_panels_ribbon_grid_coverage() {
        // Bundle 75e8298f shape: ribbon banners the model
        // called flat bars, no panel box/table at all, fridge
        // seal snapped to a sliver, invented text grid with
        // wrong colours, heart off-page, one line omitted.
        let mut img = RgbImage::from_pixel(1200, 800, image::Rgb([255, 255, 255]));
        let green = Rgb([140, 190, 60]);
        let black = image::Rgb([0, 0, 0]);
        let red = Rgb([220, 60, 50]);
        let pink = Rgb([240, 150, 190]);
        let rect = |img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, c: Rgb<u8>| {
            for y in y0..y1 { for x in x0..x1 { img.put_pixel(x, y, c); } }
        };
        // Ribbon banners: body + shorter tails both sides.
        for (body0, body1) in [(100u32, 500u32), (700, 1100)] {
            rect(&mut img, body0, 30, body1, 95, green);
            rect(&mut img, body0 - 45, 48, body0, 77, green);
            rect(&mut img, body1, 48, body1 + 45, 77, green);
        }
        // Panel borders (rounded-ish square corners here).
        for (x0, x1) in [(40u32, 580u32), (630, 1160)] {
            rect(&mut img, x0, 130, x1, 134, green);
            rect(&mut img, x0, 766, x1, 770, green);
            rect(&mut img, x0, 130, x0 + 4, 770, green);
            rect(&mut img, x1 - 4, 130, x1, 770, green);
        }
        // Seals as broken rings (several components each).
        for (x0, x1) in [(90u32, 230u32), (360, 500)] {
            rect(&mut img, x0 + 15, 160, x1 - 15, 178, green);
            rect(&mut img, x0 + 15, 282, x1 - 15, 300, green);
            rect(&mut img, x0, 185, x0 + 18, 275, green);
            rect(&mut img, x1 - 18, 185, x1, 275, green);
            rect(&mut img, x0 + 55, 210, x1 - 55, 250, green);
        }
        let text_line = |img: &mut RgbImage, x0: u32, x1: u32,
                         y: u32, c: Rgb<u8>| {
            let mut x = x0;
            while x < x1 {
                rect(img, x, y, (x + 40).min(x1), y + 15, c);
                x += 55;
            }
        };
        text_line(&mut img, 90, 230, 330, black);      // caption
        text_line(&mut img, 370, 490, 330, black);     // caption
        text_line(&mut img, 60, 550, 600, black);      // prose
        text_line(&mut img, 60, 550, 630, black);
        text_line(&mut img, 700, 1050, 160, black);    // thank-you
        rect(&mut img, 660, 199, 677, 216, black);     // bullet (square disc)
        text_line(&mut img, 685, 880, 200, red);       // red heading
        text_line(&mut img, 660, 1120, 240, black);    // prose
        text_line(&mut img, 660, 1120, 270, black);
        text_line(&mut img, 660, 760, 620, black);     // support! (omitted)
        text_line(&mut img, 660, 1000, 660, black);    // sign-off
        rect(&mut img, 1050, 650, 1130, 720, pink);    // heart
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[0,35,596,130],"text":"Instructions for Use","fill":"#66cc66","color":"#ffffff"},
          {"kind":"section_bar","bbox":[601,35,1000,130],"text":"EONJOE Product Warranty Card","fill":"#66cc66","color":"#ffffff"},
          {"kind":"diagram","bbox":[100,195,240,335]},
          {"kind":"diagram","bbox":[400,195,540,335]},
          {"kind":"text","bbox":[100,435,540,455],"text":"Dishwasher safe","font_size_pt":12},
          {"kind":"text","bbox":[400,435,540,455],"text":"Fridge safe","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"text","bbox":[100,735,540,755],"text":"To extend the lifespan of the glass jar, please avoid using it in sudden temperature changes.","font_size_pt":12},
          {"kind":"text","bbox":[601,235,1000,255],"text":"Thank you for choosing EONJOE!","font_size_pt":12,"bold":true},
          {"kind":"text","bbox":[601,275,1000,295],"text":"Important Notice:","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"text","bbox":[601,315,1000,335],"text":"Glass products are fragile, please handle with care.","font_size_pt":12},
          {"kind":"text","bbox":[601,355,1000,375],"text":"If you receive damaged items, please contact us.","font_size_pt":12},
          {"kind":"text","bbox":[601,835,1000,855],"text":"EONJOE Team/Sincere Greetings","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"image","bbox":[1000,835,1050,885]}
        ]}"##).unwrap();
        let mut notes = repair_layout_page(&mut l, 397.0);
        notes.extend(snap_layout_to_ink(&mut l, &img, 596.0, 397.0));
        notes.extend(repair_layout_page(&mut l, 397.0));
        assert_eq!(l.count(BlockKind::Box), 2,
            "panels synthesized from border lines: {notes:?}");
        for b in l.blocks.iter().filter(|b| b.kind == BlockKind::SectionBar) {
            assert_eq!(b.shape.as_deref(), Some("ribbon"), "ribbon tails: {notes:?}");
            let f = b.fill.expect("fill sampled");
            assert!(f.1 > 0.65 && f.0 < 0.65, "real fill, not bright guess: {f:?}");
        }
        let fridge = &l.blocks[3];
        assert!(fridge.bbox.x0 < 0.33 && fridge.bbox.x1 > 0.40,
            "fridge seal whole group, not sliver: {:?}", fridge.bbox);
        let heading = l.blocks.iter()
            .find(|b| b.text.contains("Important Notice")).unwrap();
        assert!(heading.text.starts_with('\u{25cf}'), "bullet: {:?}", heading.text);
        let hc = heading.color.expect("heading colour sampled");
        assert!(hc.0 > 0.6 && hc.1 < 0.45, "red heading: {hc:?}");
        assert!(heading.bbox.x0 > 0.52 && heading.bbox.x1 < 0.97,
            "heading on ink: {:?}", heading.bbox);
        let caption = l.blocks.iter().find(|b| b.text == "Fridge safe").unwrap();
        assert!(caption.color.is_none(),
            "caption neutral, model green cleared: {:?}", caption.color);
        let thank = l.blocks.iter()
            .find(|b| b.text.starts_with("Thank you")).unwrap();
        assert!(thank.bbox.x1 < 0.97 && thank.font_size_pt.unwrap() > 9.0,
            "right column inside panel at real size: {:?} {:?}",
            thank.bbox, thank.font_size_pt);
        assert!(l.blocks.iter().filter(|b| b.kind == BlockKind::Text)
            .all(|b| b.bbox.x1 < 0.985), "no text to page edge: {notes:?}");
        let heart = l.blocks.iter().filter(|b| b.kind.is_crop())
            .find(|b| b.bbox.x0 > 0.82 && b.bbox.y0 > 0.75)
            .expect("off-page heart rescued");
        assert!(heart.bbox.x1 > 0.92, "heart: {:?}", heart.bbox);
        let support = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Diagram)
            .find(|b| b.bbox.x0 > 0.52 && b.bbox.x0 < 0.62
                && b.bbox.y0 > 0.72 && b.bbox.y0 < 0.84)
            .expect("omitted line coverage crop");
        assert!(support.bbox.width() < 0.16, "support crop: {:?}", support.bbox);
    }

    #[test]
    fn panel_snap_bullet_heading_heart_and_phantom_rule() {
        // Synthetic bundle-shaped page: green panels, caption
        // under a seal, bullet + red heading, prose lines,
        // pink heart artwork, huge wrong diagram, phantom rule.
        let mut img = RgbImage::from_pixel(1200, 800, image::Rgb([255, 255, 255]));
        let green = Rgb([140, 200, 60]);
        let black = image::Rgb([0, 0, 0]);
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
        rect(&mut img, 638, 169, 655, 186, black);     // bullet (square disc)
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
    #[test]
    fn table_snaps_to_grid_and_small_box_synthesizes() {
        // Utility/manual shape: ruled table displaced in the
        // model layout, plus a short amount-due box the
        // model never emitted (54d57e75).
        let mut img = RgbImage::from_pixel(1000, 1300, Rgb([255, 255, 255]));
        let black = Rgb([0, 0, 0]);
        let rect = |img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32| {
            for y in y0..y1 { for x in x0..x1 { img.put_pixel(x, y, black); } }
        };
        // Amount box: x600-940, y100-240 (11% of height).
        rect(&mut img, 600, 100, 940, 103);
        rect(&mut img, 600, 237, 940, 240);
        rect(&mut img, 600, 100, 603, 240);
        rect(&mut img, 937, 100, 940, 240);
        // Table grid: x80-920, rows y400/520/640/760,
        // cols x80/360/640/920, sparse cell text dashes.
        for y in [400u32, 520, 640, 760] { rect(&mut img, 80, y, 920, y + 3); }
        for x in [80u32, 360, 640, 920] { rect(&mut img, x, 400, x + 3, 763); }
        for ry in [430u32, 550, 670] {
            for cx in [100u32, 380, 660] {
                let mut x = cx;
                while x < cx + 150 {
                    rect(&mut img, x, ry, x + 34, ry + 22);
                    x += 46;
                }
            }
        }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[620,90,920,180],"text":"AMOUNT DUE $87.40 Due date January 15","font_size_pt":12},
          {"kind":"table","bbox":[60,330,950,700],"font_size_pt":10,"bold":true,
           "rows":[["Service","Usage","Charge"],["Electric","412 kWh","$61.20"],["Water","9 units","$38.55"]]}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 612.0, 792.0);
        let table = l.blocks.iter()
            .find(|b| b.kind == BlockKind::Table).unwrap();
        assert!((table.bbox.x0 - 0.08).abs() < 0.02
            && (table.bbox.y0 - 400.0 / 1300.0).abs() < 0.02
            && (table.bbox.x1 - 0.92).abs() < 0.02
            && (table.bbox.y1 - 763.0 / 1300.0).abs() < 0.02,
            "table on grid: {:?} {notes:?}", table.bbox);
        assert_eq!(table.col_x.len(), 4, "col boundaries: {:?}", table.col_x);
        assert_eq!(table.row_y.len(), 4, "row boundaries: {:?}", table.row_y);
        assert!(table.font_size_pt.unwrap() > 18.0,
            "cell font from row height: {:?}", table.font_size_pt);
        assert!(!table.bold, "regular cell ink clears model bold");
        let amount_box = l.blocks.iter()
            .find(|b| b.kind == BlockKind::Box
                && b.bbox.x0 > 0.5 && b.bbox.y0 < 0.2);
        assert!(amount_box.is_some(),
            "amount-due box synthesized: {notes:?}");
    }

    #[test]
    fn black_title_bar_snaps_to_dark_band() {
        // Manual title bar: black band, narrow model bbox,
        // title ran past the bar edge (54d57e75).
        let mut img = RgbImage::from_pixel(1000, 1300, Rgb([255, 255, 255]));
        for y in 60..150 { for x in 40..960 {
            img.put_pixel(x, y, Rgb([20, 20, 20]));
        } }
        // Light title glyphs inside the bar.
        for y in 85..125 {
            let mut x = 200;
            while x < 800 {
                for xx in x..x + 30 { img.put_pixel(xx, y, Rgb([255, 255, 255])); }
                x += 48;
            }
        }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[30,40,820,130],"text":"WIDGET X200 - SETUP GUIDE","fill":"#111111","color":"#ffffff"}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 612.0, 792.0);
        let bar = &l.blocks[0];
        assert_eq!(bar.kind, BlockKind::SectionBar, "{notes:?}");
        assert!(bar.bbox.x1 > 0.93, "bar to band edge: {:?} {notes:?}", bar.bbox);
        assert!(bar.bbox.x0 < 0.06, "bar left: {:?}", bar.bbox);
    }

    #[test]
    fn crop_mask_unmasks_caption_digits_band() {
        // Barcode + digit line inside one crop bbox: the
        // digit band must be visible to segment finding.
        let mut img = RgbImage::from_pixel(600, 800, Rgb([255, 255, 255]));
        for y in 100..400 {
            let mut x = 100;
            while x < 500 {
                for xx in x..x + 8 { img.put_pixel(xx, y, Rgb([0, 0, 0])); }
                x += 24;
            }
        }
        // Digit line below a gap.
        let mut x = 140;
        while x < 460 {
            for yy in 440..466 {
                for xx in x..x + 20 { img.put_pixel(xx, yy, Rgb([0, 0, 0])); }
            }
            x += 34;
        }
        let bbox = BBox { x0: 0.13, y0: 0.10, x1: 0.87, y1: 0.62 };
        let masked = crop_mask_box(&img, bbox);
        assert!(masked.y1 < 440.0 / 800.0,
            "mask trimmed above digits: {masked:?}");
        assert!(masked.y1 > 0.45, "artwork still masked: {masked:?}");
    }



    #[test]
    fn invoice_table_borders_are_not_columns() {
        // 2026-12-28 self-test invoice: the table's vertical
        // borders read as four text columns and recovery
        // re-asked the page as column strips, duplicating
        // the header and table amounts.
        let mut img = RgbImage::from_pixel(1200, 1500, Rgb([255, 255, 255]));
        let black = Rgb([0, 0, 0]);
        dash_line(&mut img, 72, 360, 90, 18);
        // Table x 72..1128, y 300..720 (28% of height).
        for x in [72u32, 336, 600, 864, 1124] {
            rect(&mut img, x, 300, x + 4, 720, black);
        }
        for y in [300u32, 405, 510, 615, 716] {
            rect(&mut img, 72, y, 1128, y + 4, black);
        }
        dash_line(&mut img, 72, 700, 1080, 16);
        let l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[60,50,300,90],"text":"EXAMPLE SERVICES LLC","font_size_pt":13},
          {"kind":"table","bbox":[60,200,940,480],"grid":true,"rows":[["Item","Hours","Rate","Amount"],["Consulting","6","$95","$570"]]},
          {"kind":"text","bbox":[60,700,600,730],"text":"Payment due within thirty days.","font_size_pt":11}
        ]}"##).unwrap();
        assert!(column_regions(&img, &l).is_none(),
            "table borders must not become columns: {:?}",
            column_regions(&img, &l));
    }

    #[test]
    fn newsletter_caption_survives_dedupe() {
        // 2026-12-28 self-test newsletter: the caption's
        // words mostly occur in the article above it, and
        // area-ratio scale dedupe dropped it (coverage 87%).
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[40,40,960,110],"text":"THE SAMPLE GAZETTE","fill":"#7a1f24","color":"#ffffff","font_size_pt":28},
          {"kind":"text","bbox":[40,140,600,250],"text":"Local library opens new reading room this spring, with evening hours on Thursdays and a community archive of photographs dating back to 1912. Residents are invited to bring documents for scanning during the opening week.","font_size_pt":12},
          {"kind":"diagram","bbox":[620,140,950,430]},
          {"kind":"text","bbox":[620,440,950,465],"text":"The new reading room on opening day.","font_size_pt":10,"italic":true}
        ]}"##).unwrap();
        repair_layout_page(&mut l, 792.0);
        assert!(l.blocks.iter()
            .any(|b| b.text.contains("opening day")),
            "caption kept: {:?}",
            l.blocks.iter().map(|b| &b.text).collect::<Vec<_>>());
    }

    #[test]
    fn spacing_collapsed_header_duplicate_drops() {
        // 2026-12-28 invoice: recovery header lost its
        // spaces, token containment stopped at 4/5, and both
        // headers stayed. The miniature staged copy drops.
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[120,20,200,40],"text":"EXAMPLE SERVICES LLC\nInvoice 1042","font_size_pt":7},
          {"kind":"text","bbox":[40,45,320,110],"text":"EXAMPLESERVICESLLC\nInvoice1042\nIssued January 3","font_size_pt":20}
        ]}"##).unwrap();
        repair_layout_page(&mut l, 792.0);
        let headers: Vec<_> = l.blocks.iter()
            .filter(|b| b.text.contains("EXAMPLE")).collect();
        assert_eq!(headers.len(), 1, "{:?}",
            l.blocks.iter().map(|b| &b.text).collect::<Vec<_>>());
    }

    #[test]
    fn bold_capital_is_not_a_bullet() {
        // 2026-12-28 shipping label: the bold S of "SHIP TO:"
        // read as a printed bullet and a disc was prepended.
        let mut img = RgbImage::from_pixel(800, 200, Rgb([255, 255, 255]));
        let black = Rgb([0, 0, 0]);
        // Full-height dense capital blob + gap + text dashes.
        rect(&mut img, 80, 60, 118, 110, black);
        dash_line(&mut img, 150, 500, 60, 50);
        let seg = Band { x0: 0.09, x1: 0.65, y0: 0.28, y1: 0.57 };
        assert!(!segment_starts_with_bullet(&img, seg),
            "full-height capital is not a bullet");
        // A real bullet: short disc centred in the band.
        let mut img = RgbImage::from_pixel(800, 200, Rgb([255, 255, 255]));
        rect(&mut img, 84, 70, 112, 100, black);
        dash_line(&mut img, 150, 500, 60, 50);
        assert!(segment_starts_with_bullet(&img, seg),
            "centred disc is a bullet");
    }

    #[test]
    fn ean_digits_and_lb_unit_repaired() {
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"diagram","bbox":[200,600,800,820]},
          {"kind":"text","bbox":[300,830,700,860],"text":"8901234567890","font_size_pt":13},
          {"kind":"text","bbox":[60,100,500,140],"text":"Priority Mail - 2 Ib","font_size_pt":16},
          {"kind":"text","bbox":[60,200,700,240],"text":"Reference 8901234567890 for the order","font_size_pt":11}
        ]}"##).unwrap();
        repair_layout_page(&mut l, 792.0);
        assert!(l.blocks.iter()
            .any(|b| b.text == "8 901234 567890"),
            "{:?}", l.blocks.iter().map(|b| &b.text).collect::<Vec<_>>());
        assert!(l.blocks.iter()
            .any(|b| b.text == "Priority Mail - 2 lb"));
        assert!(l.blocks.iter()
            .any(|b| b.text.contains("Reference 8901234567890")),
            "prose digits untouched");
    }

    #[test]
    fn faded_lines_snap_as_segments() {
        // 2026-12-28 noisy-low-contrast: faded gray lines
        // (lum ~150) fragmented under the is_dark candidate
        // and the paragraph snapped to a short box.
        let mut img = RgbImage::from_pixel(1200, 1500, Rgb([255, 255, 255]));
        let gray = Rgb([150, 150, 150]);
        for i in 0..5u32 {
            let y = 300 + i * 52;
            let mut x = 72;
            while x < 1080 {
                rect(&mut img, x, y, x + 42, y + 30, gray);
                x += 58;
            }
        }
        let segs = text_segments_masked(&img,
            BBox { x0: 0.0, y0: 0.0, x1: 1.0, y1: 1.0 },
            &[], &[], &[], 792.0);
        assert_eq!(segs.len(), 5,
            "all five faded lines are segments");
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
    /// Bundle 75e8298f replica (no panel box/table, flat bars,
    /// invented text grid x601-1000 pitch 40, wrong colours,
    /// off-page heart, missing "support!") against the real
    /// source raster:
    /// PT_SNAP_IMG=/tmp/bundle75/source-1.png cargo test snap_bundle75 -- --ignored --nocapture
    #[test]
    #[ignore]
    fn snap_bundle75_no_panels_invented_grid() {
        let path = std::env::var("PT_SNAP_IMG").unwrap();
        let img = image::open(&path).unwrap().to_rgb8();
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[0,35,596,130],"text":"Instructions for Use","fill":"#66cc66","color":"#ffffff"},
          {"kind":"section_bar","bbox":[601,35,1000,130],"text":"EONJOE Product Warranty Card","fill":"#66cc66","color":"#ffffff"},
          {"kind":"diagram","bbox":[100,195,240,335]},
          {"kind":"diagram","bbox":[400,195,540,335]},
          {"kind":"text","bbox":[100,435,540,455],"text":"Dishwasher safe","font_size_pt":12},
          {"kind":"text","bbox":[400,435,540,455],"text":"Fridge safe","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"image","bbox":[100,495,240,635]},
          {"kind":"image","bbox":[400,495,540,635]},
          {"kind":"text","bbox":[100,675,540,695],"text":"Prohibit microwave heating","font_size_pt":12,"color":"#c62828"},
          {"kind":"text","bbox":[400,675,540,695],"text":"Prohibition freezing","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"text","bbox":[100,735,540,755],"text":"To extend the lifespan of the glass jar, please avoid using it in sudden temperature changes.","font_size_pt":12},
          {"kind":"text","bbox":[100,775,540,795],"text":"The optimal temperature range is 5°C to 80°C;","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"text","bbox":[100,815,540,835],"text":"otherwise, it may cause the jar to break.","font_size_pt":12},
          {"kind":"text","bbox":[601,235,1000,255],"text":"Thank you for choosing EONJOE!","font_size_pt":12,"bold":true},
          {"kind":"text","bbox":[601,275,1000,295],"text":"Important Notice:","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"text","bbox":[601,315,1000,335],"text":"Glass products are fragile, please handle with","font_size_pt":12},
          {"kind":"text","bbox":[601,355,1000,375],"text":"care. If you receive damaged items or any","font_size_pt":12},
          {"kind":"text","bbox":[601,395,1000,415],"text":"product defects caused by any reason, please","font_size_pt":12},
          {"kind":"text","bbox":[601,435,1000,455],"text":"contact us through Amazon immediately.","font_size_pt":12},
          {"kind":"text","bbox":[601,475,1000,495],"text":"We guarantee 100% satisfaction and will","font_size_pt":12},
          {"kind":"text","bbox":[601,535,1000,555],"text":"provide you with a satisfactory solution.","font_size_pt":12},
          {"kind":"text","bbox":[601,575,1000,595],"text":"Product replacement/refund policy:","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"text","bbox":[601,615,1000,635],"text":"If your product is intact but damaged within","font_size_pt":12,"color":"#e53935"},
          {"kind":"text","bbox":[601,655,1000,675],"text":"six months of purchase,","font_size_pt":12},
          {"kind":"text","bbox":[601,695,1000,715],"text":"You can still contact us for replacement or","font_size_pt":12},
          {"kind":"text","bbox":[601,735,1000,755],"text":"refund.","font_size_pt":12},
          {"kind":"text","bbox":[601,795,1000,815],"text":"Thank you for your understanding and","font_size_pt":12},
          {"kind":"text","bbox":[601,835,1000,855],"text":"EONJOE Team/Sincere Greetings","font_size_pt":12,"color":"#8bc34a"},
          {"kind":"image","bbox":[1000,835,1050,885]}
        ]}"##).unwrap();
        let mut notes = repair_layout_page(&mut l, 397.0);
        notes.extend(snap_layout_to_ink(&mut l, &img, 596.0, 397.0));
        notes.extend(repair_layout_page(&mut l, 397.0));
        for n in &notes { println!("{n}"); }
        for (i, b) in l.blocks.iter().enumerate() {
            println!("{i} {} [{:.3},{:.3},{:.3},{:.3}] font {:?} color {:?} fill {:?} stroke {:?} shape {:?} bold {} {}",
                b.kind.as_str(), b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1,
                b.font_size_pt, b.color, b.fill, b.stroke, b.shape, b.bold,
                b.text.chars().take(50).collect::<String>());
        }
        // Panels synthesized, ribbons detected with real fill.
        assert_eq!(l.count(BlockKind::Box), 2, "panels synthesized: {notes:?}");
        for b in l.blocks.iter().filter(|b| b.kind == BlockKind::SectionBar) {
            assert_eq!(b.shape.as_deref(), Some("ribbon"), "ribbon: {:?}", b.bbox);
            let f = b.fill.expect("fill sampled");
            assert!(f.1 > f.0 && f.0 > 0.35, "real ribbon green, not bright guess: {f:?}");
            assert!(b.bbox.x0 < 0.60 && b.bbox.x1 > b.bbox.x0 + 0.35);
        }
        // Fridge seal whole, not the narrow sliver.
        let fridge = &l.blocks[3];
        assert!(fridge.bbox.x0 < 0.33 && fridge.bbox.x1 > 0.40
            && fridge.bbox.y1 > 0.36, "fridge seal group: {:?}", fridge.bbox);
        // Right column on real ink, inside the panel, real font.
        let thank = l.blocks.iter()
            .find(|b| b.text.starts_with("Thank you for choosing")).unwrap();
        assert!(thank.bbox.x0 > 0.55 && thank.bbox.x0 < 0.65
            && thank.bbox.x1 < 0.97 && thank.bbox.y0 > 0.18
            && thank.bbox.y0 < 0.25, "thank-you snapped: {:?}", thank.bbox);
        assert!(thank.font_size_pt.unwrap() > 9.0, "font {:?}", thank.font_size_pt);
        // Red headings red, captions/body neutral.
        for name in ["Important Notice", "Product replacement"] {
            let h = l.blocks.iter().find(|b| b.text.contains(name)).unwrap();
            let c = h.color.expect("heading colour");
            assert!(c.0 > 0.6 && c.1 < 0.45, "{name} red: {c:?}");
            assert!(h.text.starts_with('\u{25cf}'), "{name} bullet: {:?}", h.text);
        }
        for name in ["Fridge safe", "Prohibit microwave", "Prohibition freezing",
                     "The optimal temperature", "If your product is intact",
                     "EONJOE Team"] {
            let t = l.blocks.iter().find(|b| b.text.contains(name)).unwrap();
            assert!(t.color.is_none(), "{name} neutral, got {:?}", t.color);
        }
        // Heart rescued from off-page; support! covered by crop.
        let heart = l.blocks.iter()
            .filter(|b| b.kind.is_crop())
            .find(|b| b.bbox.x0 > 0.82 && b.bbox.y0 > 0.78)
            .expect("heart artwork present");
        assert!(heart.bbox.x1 > 0.93, "heart: {:?}", heart.bbox);
        let support = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Diagram)
            .find(|b| b.bbox.x0 > 0.52 && b.bbox.x0 < 0.62
                && b.bbox.y0 > 0.72 && b.bbox.y0 < 0.82)
            .expect("support! coverage crop");
        assert!(support.bbox.width() < 0.16, "support crop: {:?}", support.bbox);
        // No text runs to the page edge; captions clear of icons.
        for b in l.blocks.iter().filter(|b| b.kind == BlockKind::Text) {
            assert!(b.bbox.x1 < 0.985, "text inside page: {:?}", b.bbox);
        }
        if let Ok(out) = std::env::var("PT_FIXED_OUT") {
            let crops = crate::cleanup::prepare_crops_with(&img, &mut l, 0.04);
            for (i, b) in l.blocks.iter().enumerate() {
                println!("crop-check {i} {} [{:.3},{:.3},{:.3},{:.3}]",
                    b.kind.as_str(), b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1);
            }
            let page = crate::cleanup::PreparedPage {
                index: 0, width_pt: 596.0, height_pt: 397.0,
                layout: l, crops,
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
            println!("wrote {out}");
        }
    }

    #[test]
    fn uniform_body_and_paired_bar_title_sizes() {
        // Bundle 49f69f6c: per-line font estimates varied
        // (9.8..12.3pt body), paired ribbon titles differed.
        let mut img = RgbImage::from_pixel(1200, 800, image::Rgb([255, 255, 255]));
        // The claimed ribbon bars, actually printed.
        for (x0, x1) in [(58u32, 553u32), (654, 1148)] {
            for y in 25..100 { for x in x0..x1 {
                img.put_pixel(x, y, image::Rgb([140, 183, 39]));
            } }
            for y in 45..80 { for x in (x0 + 60)..(x1 - 60) {
                if x % 24 < 13 { img.put_pixel(x, y, image::Rgb([255, 255, 255])); }
            } }
        }
        for i in 0..12u32 {
            for y in (200 + i * 40)..(220 + i * 40) {
                for x in 100..1100 { img.put_pixel(x, y, image::Rgb([0, 0, 0])); }
            }
        }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[48,31,461,125],"text":"Instructions for Use","shape":"ribbon","fill":"#8cb727"},
          {"kind":"section_bar","bbox":[545,31,957,125],"text":"EONJOE Product Warranty Card","shape":"ribbon","fill":"#89b627"},
          {"kind":"text","bbox":[558,321,948,357],"text":"Glass products are fragile please","font_size_pt":10.4},
          {"kind":"text","bbox":[558,361,950,423],"text":"defects caused by any reason please","font_size_pt":11.8},
          {"kind":"text","bbox":[560,693,621,722],"text":"refund.","font_size_pt":9.8},
          {"kind":"text","bbox":[558,720,948,755],"text":"Thank you for your understanding","font_size_pt":12.3},
          {"kind":"text","bbox":[558,587,948,622],"text":"You can still contact us for","font_size_pt":10.9}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 596.0, 397.0);
        let body: Vec<f32> = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Text)
            .map(|b| b.font_size_pt.unwrap()).collect();
        assert!(body.iter().all(|f| (f - body[0]).abs() < 0.01),
            "body sizes uniform: {body:?}");
        let bars: Vec<f32> = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::SectionBar)
            .map(|b| b.font_size_pt.unwrap()).collect();
        assert_eq!(bars.len(), 2);
        assert!((bars[0] - bars[1]).abs() < 0.01,
            "paired titles share size: {bars:?}");
        assert!(notes.iter().any(|n| n.contains("normalized")),
            "normalization logged: {notes:?}");
    }

    #[test]
    fn template_bars_align_to_real_bands_and_demote_rest() {
        // Soft-Tex bundle e3fd6467: model emitted stacked
        // full-width bars (logo, 3 column titles, body) over
        // three thin navy column strips. Titles must snap to
        // their strips; logo/body demote to text.
        let mut img = RgbImage::from_pixel(1200, 1600, image::Rgb([255, 255, 255]));
        let navy = image::Rgb([5, 47, 101]);
        let black = image::Rgb([0, 0, 0]);
        let white = image::Rgb([255, 255, 255]);
        let rect = |img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, c: image::Rgb<u8>| {
            for y in y0..y1 { for x in x0..x1 { img.put_pixel(x, y, c); } }
        };
        // Logo ink top-left, address lines top-right.
        rect(&mut img, 20, 20, 300, 70, black);
        for i in 0..3u32 { rect(&mut img, 700, 25 + i * 18, 1150, 35 + i * 18, black); }
        // Three navy strips with light title glyphs.
        for (x0, x1, glyph_w) in [(10u32, 390u32, 330u32), (410, 790, 340), (810, 1190, 300)] {
            rect(&mut img, x0, 140, x1, 168, navy);
            // Title glyph strokes (not a solid white block).
            let mut gx = x0 + 20;
            while gx < x0 + 20 + glyph_w {
                rect(&mut img, gx, 148, gx + 6, 160, white);
                gx += 13;
            }
        }
        // Body text lines in three columns.
        for col in 0..3u32 {
            for i in 0..10u32 {
                rect(&mut img, 20 + col * 400, 220 + i * 26,
                     380 + col * 400, 234 + i * 26, black);
            }
        }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[0,0,1000,100],"text":"SOFT-TEX","fill":"#052f65","color":"#ffffff"},
          {"kind":"section_bar","bbox":[0,100,1000,150],"text":"MANUFACTURER WARRANTY CARD","fill":"#052f65","color":"#ffffff"},
          {"kind":"section_bar","bbox":[0,150,1000,200],"text":"TARJETA DE GARANTIA DEL FABRICANTE","fill":"#052f65","color":"#ffffff"},
          {"kind":"section_bar","bbox":[0,200,1000,250],"text":"CARTE DE GARANTIE DU FABRICANT","fill":"#052f65","color":"#ffffff"},
          {"kind":"section_bar","bbox":[0,250,1000,450],"text":"LIMITED WARRANTY COVERAGE: this limited warranty covers any manufacturing defect that is present prior to the time of use and any abnormal deterioration","fill":"#052f65","color":"#ffffff"}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 598.0, 790.0);
        assert_eq!(l.blocks[0].kind, BlockKind::Text, "logo demoted: {notes:?}");
        assert_eq!(l.blocks[4].kind, BlockKind::Text, "body demoted");
        for (i, expect_x) in [(1usize, 0.0f32), (2, 0.34), (3, 0.67)] {
            assert_eq!(l.blocks[i].kind, BlockKind::SectionBar, "title {i} stays bar: {notes:?}");
            assert!((l.blocks[i].bbox.x0 - expect_x).abs() < 0.04,
                "title {i} snapped to its strip: {:?} {notes:?}", l.blocks[i].bbox);
            assert!(l.blocks[i].bbox.height() < 0.03,
                "title {i} thin strip: {:?}", l.blocks[i].bbox);
        }
    }

    #[test]
    fn blank_page_hallucination_dropped() {
        // Soft-Tex page 4: blank scan, model invented CONTENTS.
        let mut img = RgbImage::from_pixel(1200, 1600, image::Rgb([255, 255, 255]));
        let black = image::Rgb([0, 0, 0]);
        for x in 0..1200 { img.put_pixel(x, 0, black); img.put_pixel(x, 1, black); }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[0,0,1000,100],"text":"CONTENTS","fill":"#0000ff","color":"#ffffff"},
          {"kind":"text","bbox":[0,100,1000,150],"text":"1. INTRODUCTION"},
          {"kind":"text","bbox":[0,150,1000,200],"text":"2. OVERVIEW AND INSTALLATION"},
          {"kind":"text","bbox":[0,200,1000,250],"text":"3. SYSTEM REQUIREMENTS GUIDE"}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 598.0, 790.0);
        assert!(l.blocks.is_empty(), "invented layout dropped: {notes:?}");
        assert!(notes.iter().any(|n| n.contains("blank page")));
    }

    #[test]
    fn tight_black_bar_without_coloured_band_kept() {
        let mut img = RgbImage::from_pixel(1200, 1600, image::Rgb([255, 255, 255]));
        let black = image::Rgb([0, 0, 0]);
        for y in 140..168 { for x in 10..600 { img.put_pixel(x, y, black); } }
        for i in 0..6u32 {
            for y in (220 + i * 26)..(234 + i * 26) {
                for x in 20..700 { img.put_pixel(x, y, black); }
            }
        }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[8,87,500,105],"text":"PARTS LIST","fill":"#000000","color":"#ffffff"}
        ]}"##).unwrap();
        snap_layout_to_ink(&mut l, &img, 598.0, 790.0);
        assert_eq!(l.blocks[0].kind, BlockKind::SectionBar);
    }

    #[test]
    fn three_columns_from_divider_lines() {
        // Soft-Tex bundle e1c99082: trilingual columns split by
        // printed dividers, model blocks full-width template.
        let mut img = RgbImage::from_pixel(1200, 1600, image::Rgb([255, 255, 255]));
        let black = image::Rgb([0, 0, 0]);
        for x in [355, 780] {
            for y in 100..1500 { img.put_pixel(x, y, black); img.put_pixel(x + 1, y, black); }
        }
        let l = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[0,100,1000,200],"text":"left one"},
          {"kind":"text","bbox":[0,200,1000,300],"text":"left two"},
          {"kind":"text","bbox":[0,100,1000,200],"text":"mid one"},
          {"kind":"text","bbox":[0,200,1000,300],"text":"mid two"},
          {"kind":"text","bbox":[0,100,1000,200],"text":"right one"},
          {"kind":"text","bbox":[0,200,1000,300],"text":"right two"}
        ]}"#).unwrap();
        let cols = column_regions(&img, &l).expect("three columns");
        assert_eq!(cols.len(), 3, "{cols:?}");
        assert!((cols[0].x1 - 0.296).abs() < 0.02);
        assert!((cols[1].x1 - 0.65).abs() < 0.02);
        let idx: Vec<usize> = (0..6).collect();
        let groups = text_column_groups(&l, &idx);
        assert_eq!(groups, vec![vec![0, 1], vec![2, 3], vec![4, 5]]);
        assert!(regions_from_boundaries(&[0.05]).is_none());
    }

    #[test]
    fn missing_columns_become_coverage_crops() {
        // Bundle d0875a72 p3: vision truncated after the first
        // column; the other columns' ink merged into one group
        // over the 30% area cap and was skipped, leaving them
        // blank. They must return as coverage crops.
        let mut img = RgbImage::from_pixel(1200, 1600, image::Rgb([255, 255, 255]));
        let black = image::Rgb([0, 0, 0]);
        for x in [395u32, 795] {
            for y in 80..1520 { img.put_pixel(x, y, black); img.put_pixel(x + 1, y, black); }
        }
        for col in 0..3u32 {
            for i in 0..40u32 {
                for y in (100 + i * 34)..(114 + i * 34) {
                    for x in (20 + col * 400)..(380 + col * 400) {
                        img.put_pixel(x, y, black);
                    }
                }
            }
        }
        // Only the middle column transcribed.
        let mut l = parse_layout(r#"{"blocks":[
          {"kind":"text","bbox":[340,60,660,940],"text":"middle column text"}
        ]}"#).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 598.0, 790.0);
        let crops: Vec<_> = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::Diagram).collect();
        assert!(crops.iter().any(|b| b.bbox.x0 < 0.1 && b.bbox.x1 < 0.4),
            "left column crop: {crops:?} {notes:?}");
        assert!(crops.iter().any(|b| b.bbox.x0 > 0.6),
            "right column crop: {crops:?} {notes:?}");
    }
    #[test]
    fn long_paragraph_snaps_to_all_its_lines() {
        // Bundle 0_hcnk: a 10-line paragraph snapped onto only
        // 3 segments (DP k cap), native text overflowed, and
        // coverage cropped the rest underneath it.
        let mut img = image::RgbImage::from_pixel(1000, 1400, image::Rgb([255, 255, 255]));
        for i in 0..10u32 {
            let y = 100 + i * 30;
            let mut x = 50u32;
            while x < 430 {
                for yy in y..y + 16 { for xx in x..(x + 34).min(450) {
                    img.put_pixel(xx, yy, image::Rgb([0, 0, 0]));
                } }
                x += 46;
            }
        }
        let text = "word ".repeat(120);
        let json = format!(
            r##"{{"blocks":[{{"kind":"text","bbox":[50,70,450,120],"text":"{}","font_size_pt":9}}]}}"##,
            text.trim());
        let mut l = parse_layout(&json).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 612.0, 792.0);
        let b = l.blocks[0].bbox;
        assert!(b.height() > 0.17,
            "paragraph bbox spans its printed lines, not 3: {b:?} {notes:?}");
        assert!(!notes.iter().any(|n| n.contains("coverage crop added")),
            "no coverage crop duplicating the paragraph: {notes:?}");
    }

    #[test]
    fn duplicated_column_is_detected() {
        // Bundle 59c18572 p2: Spanish transcribed twice (middle
        // + right), French omitted; recall read 100%.
        let es = "Todas las garantias implicitas de comerciabilidad \
                  o idoneidad para fines especificos no deben exceder \
                  el plazo de duracion de la garantia limitada";
        let json = format!(r##"{{"blocks":[
          {{"kind":"text","bbox":[340,150,660,400],"text":"{es}"}},
          {{"kind":"text","bbox":[680,150,990,400],"text":"{es}"}},
          {{"kind":"text","bbox":[20,150,320,400],"text":"Any and all implied warranties on this product including any implied warranty of merchantability or fitness for a particular purpose shall not exceed"}}
        ]}}"##);
        let l = parse_layout(&json).unwrap();
        let frac = duplicate_char_frac(&l);
        assert!(frac > 0.25, "duplicated column frac {frac}");
    }

    #[test]
    fn merge_column_strips_replaces_text_keeps_artwork() {
        // Bundle 59c18572 p1: whole-page ask transcribed only
        // English; strip recovery replaces text per column,
        // keeps diagram crops, and a failed strip keeps the
        // original text centred in that column.
        let orig = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[340,150,660,400],"text":"english placed in middle column"},
          {"kind":"diagram","bbox":[20,20,300,70]},
          {"kind":"section_bar","bbox":[0,80,1000,110],"text":"BAR"}
        ]}"##).unwrap();
        let cols = vec![
            BBox { x0: 0.0, y0: 0.0, x1: 0.33, y1: 1.0 },
            BBox { x0: 0.33, y0: 0.0, x1: 0.66, y1: 1.0 },
            BBox { x0: 0.66, y0: 0.0, x1: 1.0, y1: 1.0 },
        ];
        let strip = |txt: &str| parse_layout(&format!(
            r##"{{"blocks":[{{"kind":"text","bbox":[10,100,320,900],"text":"{}"}}]}}"##,
            txt.repeat(10))).unwrap().blocks;
        let merged = merge_column_strips(&orig, &cols, vec![
            strip("english column words here "),
            strip("columna espanola palabras aqui "),
            Vec::new(), // failed strip: nothing centred right
        ]);
        let texts: Vec<&str> = merged.blocks.iter()
            .map(|b| b.text.as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("english column")));
        assert!(texts.iter().any(|t| t.contains("espanola")));
        assert!(!texts.iter().any(|t| t.contains("placed in middle")),
            "misplaced whole-page text replaced: {texts:?}");
        assert!(merged.blocks.iter()
            .any(|b| b.kind == BlockKind::Diagram), "artwork kept");
    }

    #[test]
    fn assess_flags_image_only_columns() {
        // Bundle 59c18572 p1 shape: text lines in three
        // columns, layout transcribes only the middle one.
        let mut img = image::RgbImage::from_pixel(1500, 2000, image::Rgb([255, 255, 255]));
        for col in 0..3u32 {
            for i in 0..42u32 {
                let y = 150 + i * 40;
                let mut x = 60 + col * 500;
                while x < 420 + col * 500 {
                    for yy in y..y + 18 { for xx in x..(x + 36).min(440 + col * 500) {
                        img.put_pixel(xx, yy, image::Rgb([0, 0, 0]));
                    } }
                    x += 48;
                }
            }
            // Divider lines between columns.
            if col < 2 {
                let x = 470 + col * 500;
                for yy in 100..1900 { img.put_pixel(x, yy, image::Rgb([0, 0, 0])); }
            }
        }
        let l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[360,80,640,900],"text":"middle column only transcribed here with enough words to claim its ink lines fully and completely"}
        ]}"##).unwrap();
        let d = assess_page(&l, &img, 598.0, 790.0);
        assert!(d.coverage_area > 0.10,
            "untranscribed columns are image-only: {d:?}");
        assert!(d.needs_recovery().is_some());
        assert_eq!(d.columns.as_ref().map(|c| c.len()), Some(3),
            "three columns detected: {d:?}");
    }

    #[test]
    fn near_duplicate_copies_dropped() {
        // Self-test seed 6477 shapes: truncated fragment over
        // full step, table cells as loose text, miniature
        // footer above the real one.
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[60,130,560,200],"text":"1. Unpack the widget and check all parts are present."},
          {"kind":"text","bbox":[60,130,200,160],"text":"1. Unpack the widget"},
          {"kind":"table","bbox":[60,520,940,720],"grid":true,"rows":[["Part","Qty","Description"],["A","1","Widget body"]]},
          {"kind":"text","bbox":[650,560,900,600],"text":"Widget body description"},
          {"kind":"text","bbox":[60,730,500,745],"text":"WE HAVE SOLUTIONS TO HELP YOU SLEEP BETTER","font_size_pt":5},
          {"kind":"text","bbox":[60,850,940,900],"text":"WE HAVE SOLUTIONS TO HELP YOU SLEEP BETTER","font_size_pt":14}
        ]}"##).unwrap();
        let notes = repair_layout_page(&mut l, 792.0);
        let texts: Vec<&str> = l.blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(texts.iter().filter(|t| t.contains("Unpack")).count(), 1,
            "fragment dropped: {texts:?} {notes:?}");
        assert_eq!(texts.iter().filter(|t| t.contains("SLEEP BETTER")).count(), 1,
            "miniature footer dropped: {texts:?}");
        assert!(l.blocks.iter().any(|b| b.kind == BlockKind::Table));
        assert!(!texts.iter().any(|t| *t == "Widget body description"),
            "table cell copy dropped: {texts:?}");
    }

    #[test]
    fn truncated_fragments_and_bar_slabs_dropped() {
        // Self-test seed 22269 shapes: strip-edge truncated
        // fragments over full steps, short black slabs, an
        // invoice header slab fragment; a real filled band
        // with its own title survives.
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[40,40,960,100],"text":"WIDGET X200 - SETUP GUIDE","fill":"#222222","color":"#ffffff"},
          {"kind":"text","bbox":[60,130,560,420],"text":"1. Unpack the widget and check all parts are present. 2. Connect the power cable to the rear socket. 3. Press and hold the power button for three seconds."},
          {"kind":"text","bbox":[60,130,300,160],"text":"1. Unpac the w"},
          {"kind":"text","bbox":[60,200,220,230],"text":"2. Conne"},
          {"kind":"section_bar","bbox":[60,165,180,195],"text":"present","fill":"#000000","color":"#ffffff"},
          {"kind":"text","bbox":[60,500,500,540],"text":"EXAMPLE SERVICES LLC"},
          {"kind":"section_bar","bbox":[300,495,560,545],"text":"VICES LLC","fill":"#000000","color":"#ffffff"}
        ]}"##).unwrap();
        let notes = repair_layout_page(&mut l, 792.0);
        let texts: Vec<&str> = l.blocks.iter().map(|b| b.text.as_str()).collect();
        assert!(!texts.iter().any(|t| t.contains("Unpac the")),
            "truncated fragment dropped: {texts:?} {notes:?}");
        assert!(!texts.iter().any(|t| *t == "2. Conne"),
            "short fragment dropped: {texts:?}");
        assert!(!texts.iter().any(|t| *t == "present" || *t == "VICES LLC"),
            "bar slabs dropped: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("SETUP GUIDE")),
            "real band kept: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("EXAMPLE SERVICES")),
            "header text kept: {texts:?}");
    }

    #[test]
    fn assess_unclaimed_ink_names_omitted_lines() {
        // Book-page shape: body transcribed, footnote + last
        // lines omitted. Coverage area alone stayed under the
        // old trigger; unclaimed ink must name it.
        let mut img = RgbImage::from_pixel(1000, 1300, image::Rgb([255, 255, 255]));
        let line = |img: &mut RgbImage, y: u32| {
            for yy in y..y + 14 {
                let mut x = 90u32;
                while x < 880 {
                    for xx in x..x + 34 { img.put_pixel(xx, yy, image::Rgb([0, 0, 0])); }
                    x += 46;
                }
            }
        };
        for i in 0..8 { line(&mut img, 100 + i * 34); }
        for i in 0..4 { line(&mut img, 500 + i * 34); }
        line(&mut img, 1100);
        let l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[80,60,920,650],"text":"transcribed body text covering the first eight printed lines of the page fully","font_size_pt":12}
        ]}"##).unwrap();
        let d = assess_page(&l, &img, 612.0, 792.0);
        assert!(d.missing_line_frac > 0.18,
            "omitted lines measured: {d:?}");
        assert!(d.needs_recovery().is_some());
        assert!(d.text_region.is_some(),
            "recovery region fallback named: {d:?}");
    }

    #[test]
    fn assess_isolated_footer_and_box_interior_trigger() {
        // Seed 99081 shapes: body transcribed, footer slogan
        // + amount-due text inside a stroked box omitted.
        // Fractions stayed under old triggers; box interior
        // was excluded as artwork entirely.
        let mut img = RgbImage::from_pixel(1000, 1300, image::Rgb([255, 255, 255]));
        let line = |img: &mut RgbImage, x0: u32, x1: u32, y: u32| {
            for yy in y..y + 14 {
                let mut x = x0;
                while x < x1 {
                    for xx in x..(x + 34).min(x1) {
                        img.put_pixel(xx, yy, image::Rgb([0, 0, 0]));
                    }
                    x += 46;
                }
            }
        };
        for i in 0..10 { line(&mut img, 90, 560, 100 + i * 34); }
        // Amount box border + interior lines.
        for x in 600..940 { for y in [100, 101, 238, 239] {
            img.put_pixel(x, y, image::Rgb([0, 0, 0])); } }
        for y in 100..240 { for x in [600, 601, 938, 939] {
            img.put_pixel(x, y, image::Rgb([0, 0, 0])); } }
        for i in 0..3 { line(&mut img, 630, 910, 125 + i * 34); }
        line(&mut img, 90, 910, 1180); // footer slogan
        let l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[80,60,580,400],"text":"transcribed body text covering the printed lines of this page fully and completely here","font_size_pt":12},
          {"kind":"box","bbox":[600,75,940,185],"stroke":"#123a6d"}
        ]}"##).unwrap();
        let d = assess_page(&l, &img, 612.0, 792.0);
        assert!(d.unclaimed_ink_frac > 0.05,
            "box interior + footer unclaimed: {d:?}");
        assert!(d.needs_recovery().is_some(),
            "isolated lines trigger recovery: {d:?}");
    }

    #[test]
    fn merge_column_strips_keeps_full_width_footer() {
        let orig = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[30,730,970,780],"text":"WE HAVE SOLUTIONS TO HELP YOU SLEEP BETTER"}
        ]}"##).unwrap();
        let cols = vec![
            BBox { x0: 0.0, y0: 0.0, x1: 0.33, y1: 1.0 },
            BBox { x0: 0.34, y0: 0.0, x1: 0.66, y1: 1.0 },
            BBox { x0: 0.67, y0: 0.0, x1: 1.0, y1: 1.0 },
        ];
        let strip = |t: &str| parse_layout(&format!(
            r##"{{"blocks":[{{"kind":"text","bbox":[40,150,300,600],"text":"{t}"}}]}}"##))
            .unwrap().blocks;
        let long = "column body text with enough words to pass the strip threshold and keep going with more words here today ".repeat(3);
        let merged = merge_column_strips(&orig, &cols,
            vec![strip(&long), strip(&long), strip(&long)]);
        assert!(merged.blocks.iter()
            .any(|b| b.text.contains("SLEEP BETTER")),
            "full-width footer survives column merge");
    }

    #[test]
    fn merge_region_recovery_drops_table_and_contained() {
        let orig = parse_layout(r##"{"blocks":[
          {"kind":"table","bbox":[60,520,940,720],"grid":true,"rows":[["Part","Qty"],["A","1"]]},
          {"kind":"text","bbox":[60,100,500,160],"text":"unpack the widget and check all parts"},
          {"kind":"diagram","bbox":[600,100,940,400]}
        ]}"##).unwrap();
        let regions = vec![BBox { x0: 0.05, y0: 0.5, x1: 0.95, y1: 0.75 }];
        let recovered = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[60,100,500,160],"text":"unpack the widget and check all parts are present now"}
        ]}"##).unwrap().blocks;
        let merged = merge_region_recovery(&orig, &regions, recovered);
        assert!(!merged.blocks.iter().any(|b| b.kind == BlockKind::Table),
            "table centred in recovered region dropped");
        assert_eq!(merged.blocks.iter()
            .filter(|b| b.text.contains("unpack")).count(), 1);
        assert!(merged.blocks.iter().any(|b| b.kind == BlockKind::Diagram));
    }

    #[test]
    fn merge_region_recovery_drops_stray_short_fragments() {
        // 2026-12-27 self-test warranty: recovery kept stray
        // "of" / "as" blocks below the columns.
        let orig = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[30,140,320,340],"text":"Keep this warranty card and your original receipt as proof of purchase."}
        ]}"##).unwrap();
        let regions = vec![BBox { x0: 0.02, y0: 0.27, x1: 0.96, y1: 0.36 }];
        let recovered = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[30,360,60,385],"text":"of"},
          {"kind":"text","bbox":[680,390,720,415],"text":"as"},
          {"kind":"text","bbox":[30,430,500,460],"text":"a genuinely recovered line of text"}
        ]}"##).unwrap().blocks;
        let merged = merge_region_recovery(&orig, &regions, recovered);
        assert!(!merged.blocks.iter()
            .any(|b| b.text == "of" || b.text == "as"),
            "stray fragments dropped: {:?}",
            merged.blocks.iter().map(|b| &b.text).collect::<Vec<_>>());
        assert!(merged.blocks.iter()
            .any(|b| b.text.contains("genuinely recovered")));
    }

    #[test]
    fn merge_column_strips_failed_strip_no_duplicate() {
        let orig = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[40,150,300,400],"text":"original column text stays here"}
        ]}"##).unwrap();
        let cols = vec![BBox { x0: 0.0, y0: 0.0, x1: 0.33, y1: 1.0 }];
        let strip = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[40,150,300,400],"text":"short strip"}
        ]}"##).unwrap().blocks;
        let merged = merge_column_strips(&orig, &cols, vec![strip]);
        assert_eq!(merged.blocks.len(), 1,
            "failed strip not added over kept original: {:?}",
            merged.blocks.iter().map(|b| &b.text).collect::<Vec<_>>());
    }

    // ---- bundle 7249c106 regressions (production-shaped:
    // ---- 0-1000 integer coords, as the model emits) ----

    #[test]
    fn genuine_data_table_not_flattened() {
        // Utility-bill 5x3 / owners-manual 4x3 short-cell
        // grids were flattened to panel boxes and scrambled.
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"table","bbox":[40,300,960,640],"grid":true,"rows":[
            ["Service","Usage","Charge"],
            ["Electric","412 kWh","$61.20"],
            ["Water","9 units","$38.55"],
            ["Sewer","9 units","$27.10"],
            ["Taxes and fees","","$15.33"]]},
          {"kind":"text","bbox":[40,660,960,760],
           "text":"This synthetic document was generated locally for self testing purposes here."}
        ]}"##).unwrap();
        let notes = repair_layout_page(&mut l, 529.0);
        assert_eq!(l.count(BlockKind::Table), 1, "{notes:?}");
        assert_eq!(l.count(BlockKind::Box), 0, "{notes:?}");
    }

    #[test]
    fn invented_slabs_demoted_real_black_bar_kept() {
        // Form title: black slab claimed over white paper.
        // Owners-manual: real full-width black title bar.
        // Amount-due box: navy fill claimed, white interior.
        let mut img = RgbImage::from_pixel(1000, 1000, image::Rgb([255, 255, 255]));
        // Real black bar across the top with white glyph holes.
        for y in 20..90 { for x in 30..970 {
            img.put_pixel(x, y, image::Rgb([20, 20, 20]));
        } }
        for y in 40..70 { for x in 200..800 {
            if x % 30 < 18 { img.put_pixel(x, y, image::Rgb([255, 255, 255])); }
        } }
        // Printed title glyphs on white (form title area).
        for y in 150..185 { for x in 300..700 {
            if x % 24 < 14 { img.put_pixel(x, y, image::Rgb([0, 0, 0])); }
        } }
        // White box interior with a border and text lines.
        for x in 600..950 {
            img.put_pixel(x, 300, image::Rgb([30, 60, 110]));
            img.put_pixel(x, 450, image::Rgb([30, 60, 110]));
        }
        for y in 300..450 {
            img.put_pixel(600, y, image::Rgb([30, 60, 110]));
            img.put_pixel(949, y, image::Rgb([30, 60, 110]));
        }
        for y in 330..345 { for x in 630..880 {
            if x % 20 < 12 { img.put_pixel(x, y, image::Rgb([0, 0, 0])); }
        } }
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"section_bar","bbox":[30,20,970,90],
           "text":"WIDGET X200 - SETUP GUIDE","fill":"#141414","color":"#ffffff"},
          {"kind":"section_bar","bbox":[250,135,750,200],
           "text":"APPLICATION FORM","fill":"#000000","color":"#ffffff"},
          {"kind":"box","bbox":[600,300,950,450],"fill":"#1e3c6e",
           "stroke":"#1e3c6e","text":"AMOUNT DUE $87.40"}
        ]}"##).unwrap();
        let notes = snap_layout_to_ink(&mut l, &img, 612.0, 792.0);
        let bars: Vec<_> = l.blocks.iter()
            .filter(|b| b.kind == BlockKind::SectionBar).collect();
        assert_eq!(bars.len(), 1, "only the real bar stays a bar: {notes:?}");
        assert!(bars[0].text.contains("WIDGET"));
        let form_title = l.blocks.iter()
            .find(|b| b.text == "APPLICATION FORM").unwrap();
        assert_eq!(form_title.kind, BlockKind::Text,
            "invented slab demoted to plain title text");
        let amount = l.blocks.iter()
            .find(|b| b.text.contains("AMOUNT")).unwrap();
        assert!(amount.fill.is_none(),
            "navy fill cleared over white interior: {notes:?}");
    }

    #[test]
    fn slogan_triple_and_column_tail_deduped() {
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[30,140,320,560],"font_size_pt":11,
           "text":"This limited warranty covers any manufacturing defect present prior to the time of use. Keep this warranty card and your original receipt as proof of purchase."},
          {"kind":"text","bbox":[30,580,320,650],"font_size_pt":11,
           "text":"original receipt as proof of purchase."},
          {"kind":"text","bbox":[30,880,700,920],"font_size_pt":12,
           "text":"WE HAVE SOLUTIONS TO HELP YOU SLEEP BETTER"},
          {"kind":"text","bbox":[330,885,620,915],"font_size_pt":6,
           "text":"WE HAVE SOLUTIONS TO HELP YOU SLEEP BETTER"},
          {"kind":"text","bbox":[640,880,970,920],"font_size_pt":12,
           "text":"WE HAVE SOLUTIONS TO HELP YOU SLEEP BETTER"}
        ]}"##).unwrap();
        let notes = repair_layout_page(&mut l, 577.0);
        assert_eq!(l.blocks.iter()
            .filter(|b| b.text.contains("SLEEP BETTER")).count(), 1,
            "slogan once: {notes:?}");
        assert_eq!(l.blocks.iter()
            .filter(|b| b.text == "original receipt as proof of purchase.")
            .count(), 0, "column tail dropped: {notes:?}");
    }

    #[test]
    fn typo_duplicate_title_deduped() {
        // Sideways: correct title text + red slab copy with
        // a one-letter typo.
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[120,60,880,120],"font_size_pt":18,
           "text":"SIDEWAYS REFERENCE CHART"},
          {"kind":"section_bar","bbox":[120,125,880,180],
           "text":"SIDWAYS REFERENCE CHART","fill":"#ff0000","color":"#ffffff"}
        ]}"##).unwrap();
        let notes = repair_layout_page(&mut l, 792.0);
        assert_eq!(l.blocks.len(), 1, "{notes:?}");
        assert_eq!(l.blocks[0].text, "SIDEWAYS REFERENCE CHART");
    }

    #[test]
    fn form_field_underscores_stripped_when_rule_draws_line() {
        let mut l = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[60,150,940,520],"font_size_pt":13,
           "text":"Full name: _\nDate of birth: ____ / ____ / ________\nSignature: _  Date: _"},
          {"kind":"rule","bbox":[200,168,620,170]},
          {"kind":"rule","bbox":[200,300,620,302]}
        ]}"##).unwrap();
        repair_layout_page(&mut l, 533.0);
        let t = &l.blocks[0].text;
        assert!(t.contains("Full name:\n"), "{t:?}");
        assert!(t.contains("____ / ____ / ________"),
            "date field segments kept: {t:?}");
        assert!(t.contains("Signature:  Date:"), "{t:?}");
    }

    #[test]
    fn merge_recovery_drops_tail_and_word_fragments() {
        let orig = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[60,130,560,420],
           "text":"1. Unpack the widget and check all parts are present. 2. Connect the power cable to the rear socket."},
          {"kind":"text","bbox":[30,140,320,560],
           "text":"Keep this warranty card and your original receipt as proof of purchase."}
        ]}"##).unwrap();
        let regions = vec![BBox { x0: 0.02, y0: 0.55, x1: 0.98, y1: 0.75 }];
        let recovered = parse_layout(r##"{"blocks":[
          {"kind":"text","bbox":[560,180,640,210],"text":"ket."},
          {"kind":"text","bbox":[30,580,320,640],
           "text":"original receipt as proof of purchase."},
          {"kind":"text","bbox":[60,600,700,640],
           "text":"Model X200 - Page 1 of 12 - Printed on recycled paper"}
        ]}"##).unwrap().blocks;
        let merged = merge_region_recovery(&orig, &regions, recovered);
        let texts: Vec<&str> = merged.blocks.iter()
            .map(|b| b.text.as_str()).collect();
        assert!(!texts.iter().any(|t| *t == "ket."),
            "word fragment dropped: {texts:?}");
        assert_eq!(texts.iter()
            .filter(|t| t.contains("original receipt")).count(), 1,
            "column tail not re-added: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("recycled paper")),
            "genuinely missing footer kept: {texts:?}");
    }
}

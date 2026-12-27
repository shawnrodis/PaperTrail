//! Vision layout schema: the contract between the Ollama vision
//! model (qwen2.5vl by default) and the facsimile rebuilder.
//!
//! The model returns one JSON object per page:
//!
//! ```json
//! {"blocks":[
//!   {"kind":"text","bbox":[x0,y0,x1,y1],"text":"...","font_size_pt":10,
//!    "bold":false,"italic":false,"align":"left","color":"#000000"},
//!   {"kind":"diagram","bbox":[...]},
//!   {"kind":"qr","bbox":[...]},
//!   {"kind":"rule","bbox":[...]},
//!   {"kind":"box","bbox":[...],"fill":"#ffffff","stroke":"#000000"},
//!   {"kind":"section_bar","bbox":[...],"text":"...","fill":"#000000",
//!    "color":"#ffffff"},
//!   {"kind":"badge","bbox":[...],"text":"A","fill":"#000000",
//!    "color":"#ffffff"},
//!   {"kind":"table","bbox":[...],"rows":[["A","B"],["1","2"]],
//!    "col_x":[0,500,1000],"row_y":[0,500,1000]}
//! ]}
//! ```
//!
//! `bbox` is `[x0, y0, x1, y1]`, origin top-left, integers in
//! 0..=1000 relative to the page (the grounding convention
//! qwen2.5-vl is trained on). The parser also accepts 0..=1 floats
//! and `{x0,y0,x1,y1}` objects, because local models drift; anything
//! else is a hard error, never a guessed layout.
//!
//! Obscured content: a block the model cannot actually read carries
//! `"obscured": true` and empty text. Validation *strips* any text
//! attached to an obscured block, so a hallucinated guess can never
//! reach the output — it is flagged in the report instead.

use crate::fonts::Typeface;
use serde::{Deserialize, Serialize};

/// Normalized bounding box, origin top-left, all fields in 0..=1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl BBox {
    pub fn width(&self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }
    pub fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }
    pub fn area(&self) -> f32 {
        self.width() * self.height()
    }
    /// Intersection area with another box (0 when disjoint).
    pub fn intersection_area(&self, other: &BBox) -> f32 {
        let w = (self.x1.min(other.x1) - self.x0.max(other.x0)).max(0.0);
        let h = (self.y1.min(other.y1) - self.y0.max(other.y0)).max(0.0);
        w * h
    }
    /// Pixel rect `[x, y, w, h]` inside an image of `iw` x `ih`,
    /// clamped to the image, at least 1x1.
    pub fn to_pixels(&self, iw: u32, ih: u32) -> (u32, u32, u32, u32) {
        let x = (self.x0 * iw as f32).floor().clamp(0.0, iw.saturating_sub(1) as f32) as u32;
        let y = (self.y0 * ih as f32).floor().clamp(0.0, ih.saturating_sub(1) as f32) as u32;
        let x1 = (self.x1 * iw as f32).ceil().clamp(x as f32 + 1.0, iw as f32) as u32;
        let y1 = (self.y1 * ih as f32).ceil().clamp(y as f32 + 1.0, ih as f32) as u32;
        (x, y, x1 - x, y1 - y)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockKind {
    Text,
    Diagram,
    Image,
    Rule,
    Box,
    Table,
    Badge,
    Qr,
    SectionBar,
}

impl BlockKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            BlockKind::Text => "text",
            BlockKind::Diagram => "diagram",
            BlockKind::Image => "image",
            BlockKind::Rule => "rule",
            BlockKind::Box => "box",
            BlockKind::Table => "table",
            BlockKind::Badge => "badge",
            BlockKind::Qr => "qr",
            BlockKind::SectionBar => "section_bar",
        }
    }
    /// Raster crop carried over from the source render.
    pub fn is_crop(&self) -> bool {
        matches!(self, BlockKind::Diagram | BlockKind::Image | BlockKind::Qr)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

/// One colour stop of a gradient (offset 0..=1 along the axis,
/// or 0 at the centre to 1 at the rim for radial).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GradientStop {
    pub offset: f32,
    pub color: (f32, f32, f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum GradientKind {
    #[default]
    Axial,
    Radial,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Block {
    pub kind: BlockKind,
    pub bbox: BBox,
    /// Exact visible text (text/badge/section_bar/box). Always empty
    /// when `obscured` — enforced by validation.
    pub text: String,
    pub font_size_pt: Option<f32>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub align: Align,
    /// Text color, RGB 0..=1.
    pub color: Option<(f32, f32, f32)>,
    /// Fill color for box/badge/section_bar/table header, RGB 0..=1.
    pub fill: Option<(f32, f32, f32)>,
    /// Stroke color for box/rule/table grid, RGB 0..=1.
    pub stroke: Option<(f32, f32, f32)>,
    /// Stroke thickness in points (rule/box/table), if reported.
    pub line_width_pt: Option<f32>,
    /// Table cell text, row-major.
    pub rows: Vec<Vec<String>>,
    /// Draw table grid lines. False for unruled label/value lists
    /// and contents pages (benchmark: inventing rules the source
    /// does not have is a facsimile defect, not a cleanup).
    pub grid: bool,
    /// Table column boundaries, normalized 0..=1 *within the table
    /// bbox* (first 0, last 1). Empty = divide evenly.
    pub col_x: Vec<f32>,
    /// Table row boundaries, same convention as `col_x`.
    pub row_y: Vec<f32>,
    /// The model could not read this block. Flagged, never guessed.
    pub obscured: bool,
    pub confidence: Option<f32>,
    /// Explicit link target (vision "link"/"url"/"href"); URL/e-mail
    /// text is also auto-detected at rebuild time.
    pub link_url: Option<String>,
    /// Second gradient stop for section bars / boxes ("fill2" /
    /// "gradient_end"); None = flat fill.
    pub fill2: Option<(f32, f32, f32)>,
    /// Gradient direction in degrees (0 = left-to-right, 90 = top-to-bottom).
    pub gradient_angle_deg: f32,
    /// Panel corner radius in points when the model reports it.
    pub corner_radius_pt: Option<f32>,
    /// Badge shape: circle|ellipse|rect|rounded|pill|diamond|triangle|hexagon.
    pub shape: Option<String>,
    /// Vision typeface classification: serif/sans/mono/condensed.
    pub typeface: Typeface,
    /// Multi-stop gradient stops when reported ("gradient_stops");
    /// empty = use fill/fill2 as a two-stop gradient.
    pub gradient_stops: Vec<GradientStop>,
    pub gradient_kind: GradientKind,
    /// Radial gradient centre within the bbox (0..=1, 0..=1),
    /// origin top-left; None = bbox centre.
    pub gradient_center: Option<(f32, f32)>,
    /// Text rotation in degrees clockwise (spine labels, vertical
    /// table headers); 0 = horizontal.
    pub rotation_deg: f32,
    /// Extra letter tracking in points when reported.
    pub letter_spacing_pt: Option<f32>,
    pub strikethrough: bool,
    /// True when the model reported an alignment; RTL text with
    /// no reported alignment defaults to right at rebuild.
    pub align_explicit: bool,
    /// Set by repair when this block came from flattening a
    /// panel-sized table: the box is the panel border and the
    /// text blocks are its former cells. Ink-snap then places
    /// the cell text on real ink line segments inside the panel
    /// instead of trusting the invented cell grid. Never set by
    /// the vision model.
    #[serde(default)]
    pub from_panel_table: bool,
    /// Set by repair when this crop came from coverage
    /// completion (unclaimed ink), not the vision model.
    /// Such crops must not miscrop-expand into native text,
    /// and native text/bar areas inside them are masked
    /// white so scanned text never doubles under native
    /// text (bundle 0_hcnk: whole columns doubled).
    #[serde(default)]
    pub from_coverage: bool,
}

impl Block {
    /// Effective gradient stops, sorted by offset: the reported
    /// multi-stop list, or fill -> fill2 as two stops. Empty
    /// when the block has no gradient.
    pub fn effective_gradient_stops(&self) -> Vec<GradientStop> {
        if self.gradient_stops.len() >= 2 {
            let mut stops = self.gradient_stops.clone();
            stops.sort_by(|a, b| a.offset.partial_cmp(&b.offset).unwrap_or(std::cmp::Ordering::Equal));
            return stops;
        }
        match (self.fill, self.fill2) {
            (Some(from), Some(to)) => vec![
                GradientStop { offset: 0.0, color: from },
                GradientStop { offset: 1.0, color: to },
            ],
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PageLayout {
    pub blocks: Vec<Block>,
    /// Non-fatal repairs/flags found during validation.
    pub warnings: Vec<String>,
}

impl PageLayout {
    pub fn count(&self, kind: BlockKind) -> usize {
        self.blocks.iter().filter(|b| b.kind == kind).count()
    }
    pub fn obscured_count(&self) -> usize {
        self.blocks.iter().filter(|b| b.obscured).count()
    }
    /// All native text this layout should put in the output
    /// (obscured blocks contribute nothing).
    pub fn expected_text(&self) -> String {
        let mut s = String::new();
        for b in &self.blocks {
            if b.obscured {
                continue;
            }
            if !b.text.is_empty() {
                s.push_str(&b.text);
                s.push('\n');
            }
            for row in &b.rows {
                for cell in row {
                    s.push_str(cell);
                    s.push('\n');
                }
            }
        }
        s
    }
}

// ------------------------------------------------------------ raw JSON

#[derive(Debug, Deserialize)]
struct RawLayout {
    blocks: Vec<RawBlock>,
}

#[derive(Debug, Deserialize)]
struct RawBlock {
    kind: String,
    bbox: serde_json::Value,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    font_size_pt: Option<f32>,
    #[serde(default)]
    bold: Option<bool>,
    #[serde(default)]
    italic: Option<bool>,
    #[serde(default)]
    underline: Option<bool>,
    #[serde(default)]
    align: Option<String>,
    #[serde(default)]
    color: Option<serde_json::Value>,
    #[serde(default)]
    fill: Option<serde_json::Value>,
    #[serde(default)]
    stroke: Option<serde_json::Value>,
    #[serde(default)]
    line_width_pt: Option<f32>,
    #[serde(default)]
    rows: Option<Vec<Vec<serde_json::Value>>>,
    #[serde(default)]
    grid: Option<bool>,
    #[serde(default)]
    col_x: Option<Vec<f32>>,
    #[serde(default)]
    row_y: Option<Vec<f32>>,
    #[serde(default)]
    obscured: Option<bool>,
    #[serde(default)]
    confidence: Option<f32>,
    #[serde(default, alias = "url", alias = "href")]
    link: Option<String>,
    #[serde(default, alias = "gradient_end", alias = "fill_end")]
    fill2: Option<serde_json::Value>,
    #[serde(default)]
    gradient_angle_deg: Option<f32>,
    #[serde(default, alias = "corner_radius")]
    corner_radius_pt: Option<f32>,
    #[serde(default)]
    shape: Option<String>,
    #[serde(default, alias = "font_family", alias = "font_style", alias = "font")]
    typeface: Option<String>,
    #[serde(default)]
    gradient_stops: Option<Vec<serde_json::Value>>,
    #[serde(default, alias = "gradient")]
    gradient_type: Option<String>,
    #[serde(default)]
    gradient_center: Option<Vec<f32>>,
    #[serde(default, alias = "rotation")]
    rotation_deg: Option<f32>,
    #[serde(default, alias = "tracking_pt", alias = "letter_spacing")]
    letter_spacing_pt: Option<f32>,
    #[serde(default, alias = "strike")]
    strikethrough: Option<bool>,
}

fn parse_kind(s: &str) -> Result<BlockKind, String> {
    match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "text" | "paragraph" | "heading" | "caption" | "label" | "link" => Ok(BlockKind::Text),
        "diagram" | "drawing" | "figure" | "illustration" | "line_art" => Ok(BlockKind::Diagram),
        "image" | "photo" | "picture" | "logo" | "icon" => Ok(BlockKind::Image),
        "rule" | "line" | "divider" | "hr" => Ok(BlockKind::Rule),
        "box" | "border" | "frame" | "panel" | "rectangle" => Ok(BlockKind::Box),
        "table" | "grid" => Ok(BlockKind::Table),
        "badge" | "pill" | "chip" | "tag" => Ok(BlockKind::Badge),
        "qr" | "qr_code" | "qrcode" | "barcode" => Ok(BlockKind::Qr),
        "section_bar" | "bar" | "header_bar" | "banner" | "section_header" => {
            Ok(BlockKind::SectionBar)
        }
        other => Err(format!("unknown block kind '{other}'")),
    }
}

/// One coordinate list -> normalized 0..=1, repairing model drift:
/// scale detection (0..=1 floats even when a value overshoots past
/// 1, e.g. y=1.267; 0..=1000 grounding ints), inverted corners
/// swapped, coordinates clamped to the page, degenerate axes
/// expanded to a sliver. Err only when the box lies entirely
/// off-page or is non-finite — caller drops that one block and
/// salvages the page, never the whole document.
fn normalize_coords(v: [f32; 4]) -> Result<BBox, String> { normalize_coords_aspect(v, None) }
fn normalize_coords_aspect(v: [f32; 4], aspect: Option<f32>) -> Result<BBox, String> {
    if v.iter().any(|c| !c.is_finite()) {
        return Err("bbox contains a non-finite coordinate".to_string());
    }
    let max = v.iter().fold(f32::MIN, |a, c| a.max(*c));
    // Float scale: everything near 0..=1 (overshoot to ~2 allowed).
    // Grounding scale: any clearly-large value means 0..=1000; a
    // stray float-scale value mixed in is left as-is.
    let mut v = v;
    if max > 2.0 {
        for c in &mut v {
            if *c > 2.0 || *c < -2.0 {
                *c /= 1000.0;
            }
        }
    }
    // Aspect drift: model normalized y by page width (portrait
    // page: y runs to ~height/width, e.g. 1.337 on Letter).
    // Rescale the overshooting axis by the page aspect.
    if let Some(a) = aspect.filter(|a| *a > 1.05) {
        if v[1] > 1.02 || v[3] > 1.02 {
            v[1] /= a; v[3] /= a;
        }
    }
    if let Some(a) = aspect.filter(|a| *a < 0.95) {
        if v[0] > 1.02 || v[2] > 1.02 {
            v[0] *= a; v[2] *= a;
        }
    }
    let (mut x0, mut x1) = (v[0].min(v[2]), v[0].max(v[2]));
    let (mut y0, mut y1) = (v[1].min(v[3]), v[1].max(v[3]));
    if x1 <= 0.0 || y1 <= 0.0 || x0 >= 1.0 || y0 >= 1.0 {
        return Err(format!(
            "bbox entirely off-page: [{}, {}, {}, {}]",
            v[0], v[1], v[2], v[3]
        ));
    }
    x0 = x0.clamp(0.0, 1.0); x1 = x1.clamp(0.0, 1.0);
    y0 = y0.clamp(0.0, 1.0); y1 = y1.clamp(0.0, 1.0);
    // Degenerate axis (rule lines, rounding): expand to a sliver
    // inside the page instead of rejecting the block.
    const MIN: f32 = 0.002;
    if x1 - x0 < MIN {
        let mid = ((x0 + x1) / 2.0).clamp(MIN / 2.0, 1.0 - MIN / 2.0);
        x0 = mid - MIN / 2.0; x1 = mid + MIN / 2.0;
    }
    if y1 - y0 < MIN {
        let mid = ((y0 + y1) / 2.0).clamp(MIN / 2.0, 1.0 - MIN / 2.0);
        y0 = mid - MIN / 2.0; y1 = mid + MIN / 2.0;
    }
    Ok(BBox { x0, y0, x1, y1 })
}

fn parse_bbox(v: &serde_json::Value) -> Result<BBox, String> { parse_bbox_aspect(v, None) }
fn parse_bbox_aspect(v: &serde_json::Value, aspect: Option<f32>) -> Result<BBox, String> {
    if let Some(arr) = v.as_array() {
        if arr.len() != 4 {
            return Err(format!("bbox array must have 4 numbers, got {}", arr.len()));
        }
        let mut coords = [0f32; 4];
        for (i, item) in arr.iter().enumerate() {
            coords[i] = item
                .as_f64()
                .ok_or_else(|| "bbox entries must be numbers".to_string())? as f32;
        }
        return normalize_coords_aspect(coords, aspect);
    }
    if let Some(obj) = v.as_object() {
        let get = |keys: &[&str]| -> Result<f32, String> {
            for k in keys {
                if let Some(n) = obj.get(*k).and_then(|x| x.as_f64()) {
                    return Ok(n as f32);
                }
            }
            Err(format!("bbox object missing {}", keys[0]))
        };
        return normalize_coords_aspect([
            get(&["x0", "left", "x_min", "xmin"])?,
            get(&["y0", "top", "y_min", "ymin"])?,
            get(&["x1", "right", "x_max", "xmax"])?,
            get(&["y1", "bottom", "y_max", "ymax"])?,
        ], aspect);
    }
    Err("bbox must be [x0,y0,x1,y1] or an object".to_string())
}

/// "#rrggbb" / "#rgb" / [r,g,b] (0-255 or 0-1) -> RGB 0..=1.
fn parse_color(v: &Option<serde_json::Value>) -> Option<(f32, f32, f32)> {
    let v = v.as_ref()?;
    if let Some(s) = v.as_str() {
        let hex = s.trim().trim_start_matches('#');
        let parse = |h: &str| u8::from_str_radix(h, 16).ok().map(|n| n as f32 / 255.0);
        return match hex.len() {
            6 => Some((parse(&hex[0..2])?, parse(&hex[2..4])?, parse(&hex[4..6])?)),
            3 => Some((
                parse(&hex[0..1].repeat(2))?,
                parse(&hex[1..2].repeat(2))?,
                parse(&hex[2..3].repeat(2))?,
            )),
            _ => None,
        };
    }
    if let Some(arr) = v.as_array() {
        if arr.len() >= 3 {
            let mut c = [0f32; 3];
            for i in 0..3 {
                c[i] = arr[i].as_f64()? as f32;
            }
            if c.iter().any(|x| *x > 1.0) {
                for x in &mut c {
                    *x /= 255.0;
                }
            }
            return Some((
                c[0].clamp(0.0, 1.0),
                c[1].clamp(0.0, 1.0),
                c[2].clamp(0.0, 1.0),
            ));
        }
    }
    None
}

/// Table boundaries: accept 0..=1000 page coords, 0..=1 page coords,
/// or 0..=1 within-table coords; return within-table 0..=1 sorted,
/// or empty when unusable (caller divides evenly).
fn normalize_boundaries(raw: &Option<Vec<f32>>, bbox_lo: f32, bbox_hi: f32) -> Vec<f32> {
    let Some(vals) = raw else { return Vec::new() };
    if vals.len() < 2 || vals.iter().any(|v| !v.is_finite()) {
        return Vec::new();
    }
    let span = (bbox_hi - bbox_lo).max(f32::EPSILON);
    let mut out: Vec<f32> = vals
        .iter()
        .map(|v| {
            let page = if *v > 1.0 { v / 1000.0 } else { *v };
            // Page coords land inside [bbox_lo, bbox_hi]; within-table
            // coords land in [0, 1] but usually outside the bbox range
            // unless the table spans the full page. Prefer page coords
            // when the whole set fits the bbox, else within-table.
            page
        })
        .collect();
    let fits_bbox = out.iter().all(|v| *v >= bbox_lo - 0.02 && *v <= bbox_hi + 0.02);
    if fits_bbox && (bbox_lo > 0.02 || bbox_hi < 0.98) {
        for v in &mut out {
            *v = (*v - bbox_lo) / span;
        }
    }
    for v in &mut out {
        *v = v.clamp(0.0, 1.0);
    }
    out.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    out.dedup_by(|a, b| (*a - *b).abs() < 0.001);
    if out.len() < 2 {
        return Vec::new();
    }
    out[0] = 0.0;
    let last = out.len() - 1;
    out[last] = 1.0;
    out
}

/// Gradient stops: [{"offset":0,"color":"#102030"}, ...] or
/// [[0,"#102030"],[0.5,"#4080c0"],[1,"#ffffff"]]. Offsets may be
/// 0..=1 or 0..=100 (percent). Unusable entries are skipped; a
/// list that ends up with fewer than two stops is discarded.
fn parse_gradient_stops(raw: &Option<Vec<serde_json::Value>>) -> Vec<GradientStop> {
    let Some(items) = raw else { return Vec::new() };
    let mut stops = Vec::new();
    for item in items {
        let (offset, color) = if let Some(obj) = item.as_object() {
            let offset = obj
                .get("offset")
                .or_else(|| obj.get("position"))
                .or_else(|| obj.get("at"))
                .and_then(|v| v.as_f64());
            let color = obj
                .get("color")
                .or_else(|| obj.get("colour"))
                .cloned();
            (offset, color)
        } else if let Some(arr) = item.as_array() {
            (
                arr.first().and_then(|v| v.as_f64()),
                arr.get(1).cloned(),
            )
        } else {
            (None, None)
        };
        let (Some(offset), Some(color)) = (offset, color) else { continue };
        let Some(color) = parse_color(&Some(color)) else { continue };
        let offset = if offset > 1.0 { offset / 100.0 } else { offset };
        if offset.is_finite() {
            stops.push(GradientStop {
                offset: (offset as f32).clamp(0.0, 1.0),
                color,
            });
        }
    }
    if stops.len() < 2 {
        return Vec::new();
    }
    stops.sort_by(|a, b| a.offset.partial_cmp(&b.offset).unwrap_or(std::cmp::Ordering::Equal));
    stops
}

/// Rescue a crop block whose bbox lies just off-page (the
/// EONJOE heart at [1.0,0.835,1.05,0.885] was dropped at parse
/// time, before ink-snap could look for the artwork). The box
/// is re-anchored inside the nearest page edge at its reported
/// size; ink-snap then moves it onto the real unclaimed
/// artwork component, and coverage completion is the backstop.
/// Only crop kinds with a modest overshoot are rescued — an
/// off-page text block stays dropped.
fn salvage_offpage_crop(v: &serde_json::Value) -> Option<BBox> {
    let arr = v.as_array()?;
    if arr.len() != 4 { return None; }
    let mut c = [0f32; 4];
    for (i, item) in arr.iter().enumerate() {
        c[i] = item.as_f64()? as f32;
        if !c[i].is_finite() { return None; }
    }
    if c.iter().fold(f32::MIN, |a, x| a.max(*x)) > 2.0 {
        for x in &mut c {
            if *x > 2.0 || *x < -2.0 { *x /= 1000.0; }
        }
    }
    let (x0, x1) = (c[0].min(c[2]), c[0].max(c[2]));
    let (y0, y1) = (c[1].min(c[3]), c[1].max(c[3]));
    let (w, h) = (x1 - x0, y1 - y0);
    if !(0.005..=0.45).contains(&w) || !(0.005..=0.45).contains(&h) {
        return None;
    }
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    if !(-0.20..=1.20).contains(&cx) || !(-0.20..=1.20).contains(&cy) {
        return None;
    }
    let nx0 = cx.clamp(w / 2.0, 1.0 - w / 2.0) - w / 2.0;
    let ny0 = cy.clamp(h / 2.0, 1.0 - h / 2.0) - h / 2.0;
    Some(BBox { x0: nx0, y0: ny0, x1: nx0 + w, y1: ny0 + h })
}

fn bbox_coords(v: &serde_json::Value) -> Option<[f32; 4]> {
    if let Some(arr) = v.as_array() {
        if arr.len() != 4 { return None; }
        let mut c = [0f32; 4];
        for (i, item) in arr.iter().enumerate() {
            c[i] = item.as_f64()? as f32;
        }
        return Some(c);
    }
    let obj = v.as_object()?;
    let get = |keys: &[&str]| keys.iter()
        .find_map(|k| obj.get(*k).and_then(|x| x.as_f64()))
        .map(|n| n as f32);
    Some([
        get(&["x0", "left", "x_min", "xmin"])?,
        get(&["y0", "top", "y_min", "ymin"])?,
        get(&["x1", "right", "x_max", "xmax"])?,
        get(&["y1", "bottom", "y_max", "ymax"])?,
    ])
}

/// Raw bbox coords as page fractions: the model is asked for
/// 0-1000 integers and usually obliges, but sometimes replies
/// in 0-1 fractions. Mirror normalize_coords: values past 2
/// are thousandths.
fn frac_coords(c: [f32; 4]) -> [f32; 4] {
    c.map(|n| if n.abs() > 2.0 { n / 1000.0 } else { n })
}

fn scale_bbox_value(v: &serde_json::Value, xs: f32, ys: f32)
    -> serde_json::Value
{
    if xs == 1.0 && ys == 1.0 { return v.clone(); }
    match bbox_coords(v) {
        Some(c) => {
            let c = frac_coords(c);
            serde_json::json!([
                c[0] * xs, c[1] * ys, c[2] * xs, c[3] * ys])
        }
        _ => v.clone(),
    }
}

/// Parse + validate one page of vision layout JSON. `content` is the
/// raw model reply; markdown fences and leading prose are tolerated,
/// anything structurally wrong is an error naming the block.
pub fn parse_layout(content: &str) -> Result<PageLayout, String> { parse_layout_aspect(content, None) }
pub fn parse_layout_aspect(content: &str, aspect: Option<f32>) -> Result<PageLayout, String> {
    let raw: RawLayout = parse_raw_layout(content)?;

    // Narrow tall page (thermal receipt, aspect ~0.33): the
    // model returned coordinates in a padded-square space —
    // every x compressed into the left ~37% and line y
    // marching past 1.35, so the bottom lines were dropped
    // as off-page and ink-snap had to guess segment
    // assignment from scrambled priors (Marshalls receipt
    // bundle e25ddd84). When the whole layout shows that
    // signature, rescale both axes back to page fractions;
    // ink-snap then aligns by sequence from sane priors.
    let (mut x_scale, mut y_scale) = (1.0f32, 1.0f32);
    if aspect.is_some_and(|a| a < 0.6) && raw.blocks.len() >= 8 {
        // Coords arrive as 0-1000 integers in production; the
        // first version of this check filtered to fractions
        // only, so it never fired on a real reply (bundle
        // b2411507: bottom lines still dropped, no warning).
        let coords: Vec<[f32; 4]> = raw.blocks.iter()
            .filter_map(|rb| bbox_coords(&rb.bbox))
            .map(frac_coords)
            .filter(|c| c.iter().all(|v| v.is_finite()))
            .collect();
        if coords.len() >= 8 {
            let max_y1 = coords.iter().map(|c| c[1].max(c[3]))
                .fold(0.0f32, f32::max);
            let off_bottom = coords.iter()
                .filter(|c| c[1].min(c[3]) >= 1.0).count();
            if max_y1 > 1.15 && off_bottom >= 3 {
                y_scale = 1.0 / max_y1;
                // X compression: judge by the 90th percentile
                // right edge, not the max — one full-width
                // section bar at x1~1.0 hid the compression
                // of every text line (x1<=0.46) in b2411507.
                let mut x1s: Vec<f32> = coords.iter()
                    .map(|c| c[0].max(c[2])).collect();
                x1s.sort_by(|a, b| a.partial_cmp(b)
                    .unwrap_or(std::cmp::Ordering::Equal));
                let p90 = x1s[((x1s.len() as f32 * 0.9) as usize)
                    .min(x1s.len() - 1)];
                if (0.2..0.7).contains(&p90) {
                    x_scale = 0.95 / p90;
                }
            }
        }
    }

    let mut layout = PageLayout::default();
    if x_scale != 1.0 || y_scale != 1.0 {
        layout.warnings.push(format!(
            "narrow-page coordinate rescale: x x{x_scale:.2}, y x{y_scale:.2} \
             (model used padded-square coordinates)"));
    }
    for (i, rb) in raw.blocks.into_iter().enumerate() {
        let rb_bbox = scale_bbox_value(&rb.bbox, x_scale, y_scale);
        let kind = match parse_kind(&rb.kind) {
            Ok(k) => k,
            Err(e) => {
                layout.warnings.push(format!("block {i} dropped: {e}"));
                continue;
            }
        };
        let bbox = match parse_bbox_aspect(&rb_bbox, aspect) {
            Ok(b) => b,
            Err(e) => {
                // Off-page artwork is rescued, not dropped:
                // ink-snap searches unclaimed ink for it.
                match if kind.is_crop() {
                    salvage_offpage_crop(&rb_bbox)
                } else { None } {
                    Some(b) => {
                        layout.warnings.push(format!(
                            "block {i} ({}) bbox off-page; kept at page edge for ink rescue: {e}",
                            kind.as_str()));
                        b
                    }
                    None => {
                        layout.warnings.push(format!(
                            "block {i} ({}) dropped, page salvaged: {e}", kind.as_str()));
                        continue;
                    }
                }
            }
        };
        let obscured = rb.obscured.unwrap_or(false);
        let mut text = rb.text.unwrap_or_default();
        if obscured && !text.trim().is_empty() {
            // Never guessed: text the model claims it cannot read is
            // dropped, and the drop is on the record.
            layout.warnings.push(format!(
                "block {i} ({}) marked obscured but carried text; text dropped, not guessed",
                kind.as_str()
            ));
            text = String::new();
        }
        let rows: Vec<Vec<String>> = rb
            .rows
            .unwrap_or_default()
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|cell| match cell {
                        serde_json::Value::String(s) => s,
                        serde_json::Value::Null => String::new(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .collect();
        if obscured && rows.iter().flatten().any(|c| !c.trim().is_empty()) {
            layout.warnings.push(format!(
                "block {i} (table) marked obscured but carried cell text; cells dropped, not guessed"
            ));
        }
        let rows = if obscured {
            rows.into_iter()
                .map(|row| row.into_iter().map(|_| String::new()).collect())
                .collect()
        } else {
            rows
        };
        if kind == BlockKind::Text && text.trim().is_empty() && !obscured {
            layout
                .warnings
                .push(format!("block {i} (text) has empty text and is not marked obscured"));
        }
        if let Some(c) = rb.confidence {
            if c < 0.5 {
                layout.warnings.push(format!(
                    "block {i} ({}) has low vision confidence {c:.2}",
                    kind.as_str()
                ));
            }
        }
        if kind == BlockKind::Table && rows.is_empty() && !obscured {
            layout
                .warnings
                .push(format!("block {i} (table) has no rows"));
        }
        layout.blocks.push(Block {
            kind,
            bbox,
            text,
            font_size_pt: rb.font_size_pt.filter(|s| *s > 0.0 && *s < 200.0),
            bold: rb.bold.unwrap_or(false),
            italic: rb.italic.unwrap_or(false),
            underline: rb.underline.unwrap_or(false),
            align: match rb.align.as_deref().map(|a| a.trim().to_ascii_lowercase()) {
                Some(a) if a == "center" || a == "centre" => Align::Center,
                Some(a) if a == "right" => Align::Right,
                Some(a) if a == "justify" || a == "justified" => Align::Justify,
                _ => Align::Left,
            },
            color: parse_color(&rb.color),
            fill: parse_color(&rb.fill),
            stroke: parse_color(&rb.stroke),
            line_width_pt: rb.line_width_pt.filter(|w| *w > 0.0 && *w < 50.0),
            col_x: normalize_boundaries(&rb.col_x, bbox.x0, bbox.x1),
            row_y: normalize_boundaries(&rb.row_y, bbox.y0, bbox.y1),
            rows,
            grid: rb.grid.unwrap_or(true),
            obscured,
            confidence: rb.confidence.filter(|c| (0.0..=1.0).contains(c)),
            link_url: rb.link.map(|u| u.trim().to_string()).filter(|u| !u.is_empty()),
            fill2: parse_color(&rb.fill2),
            gradient_angle_deg: rb.gradient_angle_deg.filter(|a| a.is_finite()).unwrap_or(0.0),
            corner_radius_pt: rb.corner_radius_pt.filter(|r| *r >= 0.0 && *r < 200.0),
            shape: rb.shape.map(|x| x.trim().to_ascii_lowercase()).filter(|x| !x.is_empty()),
            typeface: rb
                .typeface
                .as_deref()
                .and_then(Typeface::parse)
                .unwrap_or_default(),
            gradient_stops: parse_gradient_stops(&rb.gradient_stops),
            gradient_kind: match rb
                .gradient_type
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("radial") | Some("circular") => GradientKind::Radial,
                _ => GradientKind::Axial,
            },
            gradient_center: rb.gradient_center.as_ref().and_then(|v| {
                if v.len() >= 2 && v.iter().all(|n| n.is_finite()) {
                    let norm = |n: f32| if n > 1.0 { n / 1000.0 } else { n };
                    Some((norm(v[0]).clamp(0.0, 1.0), norm(v[1]).clamp(0.0, 1.0)))
                } else {
                    None
                }
            }),
            rotation_deg: rb
                .rotation_deg
                .filter(|r| r.is_finite() && r.abs() <= 360.0)
                .unwrap_or(0.0),
            letter_spacing_pt: rb
                .letter_spacing_pt
                .filter(|s| s.is_finite() && s.abs() < 50.0),
            strikethrough: rb.strikethrough.unwrap_or(false),
            align_explicit: rb.align.is_some(),
            from_panel_table: false,
            from_coverage: false,
        });
    }
    if layout.blocks.is_empty() {
        return Err(format!(
            "no usable blocks ({} dropped: {})",
            layout.warnings.len(),
            layout.warnings.join("; ")
        ));
    }
    Ok(layout)
}


/// Parse the raw layout, repairing the ways vision replies
/// actually break (Soft-Tex p3: no JSON twice, conversion
/// stopped): prose/fences around the object, a bare blocks
/// array, trailing commas, smart quotes, and — most often —
/// a reply truncated at the token limit mid-object, where
/// every COMPLETE block object is salvaged instead of
/// discarding the page.
fn parse_raw_layout(content: &str) -> Result<RawLayout, String> {
    let cleaned = content
        .replace(['\u{201c}', '\u{201d}'], "\"")
        .replace('\u{2019}', "'");
    // 1. Every balanced {...} candidate, not just the first
    //    (prose may contain braces before the real object).
    let mut last_err = String::new();
    for cand in balanced_objects(&cleaned) {
        for attempt in [cand.clone(), strip_trailing_commas(&cand)] {
            match serde_json::from_str::<RawLayout>(&attempt) {
                Ok(raw) if !raw.blocks.is_empty() => return Ok(raw),
                Ok(_) => last_err = "layout has no blocks".into(),
                Err(e) => last_err = e.to_string(),
            }
        }
    }
    // 2. Bare array of blocks.
    if let Some(arr) = balanced_array(&cleaned) {
        if let Ok(blocks) = serde_json::from_str::<Vec<RawBlock>>(
            &strip_trailing_commas(&arr)) {
            if !blocks.is_empty() { return Ok(RawLayout { blocks }); }
        }
    }
    // 3. Truncated reply: salvage every complete block object
    //    inside the blocks array.
    let blocks = salvage_block_objects(&cleaned);
    if !blocks.is_empty() {
        return Ok(RawLayout { blocks });
    }
    Err(if cleaned.trim().is_empty() {
        "vision reply was empty (no JSON object)".to_string()
    } else if !cleaned.contains('{') {
        format!("vision reply contains no JSON object ({} chars of prose)",
                cleaned.chars().count())
    } else {
        format!("vision layout JSON does not match the schema: {last_err}")
    })
}

fn strip_trailing_commas(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes: Vec<char> = s.chars().collect();
    let mut in_str = false; let mut esc = false;
    for (i, c) in bytes.iter().enumerate() {
        if in_str {
            if esc { esc = false; } else if *c == '\\' { esc = true; }
            else if *c == '"' { in_str = false; }
            out.push(*c); continue;
        }
        if *c == '"' { in_str = true; out.push(*c); continue; }
        if *c == ',' {
            let next = bytes[i+1..].iter().find(|c| !c.is_whitespace());
            if matches!(next, Some('}') | Some(']')) { continue; }
        }
        out.push(*c);
    }
    out
}

/// Balanced {...} substrings starting at each '{' (string-aware),
/// largest first so the outer object wins over nested ones.
fn balanced_objects(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (start, _) in content.match_indices('{') {
        if let Some(obj) = balanced_from(content, start, '{', '}') {
            out.push(obj);
        }
        if out.len() > 64 { break; }
    }
    out.sort_by_key(|o| std::cmp::Reverse(o.len()));
    out.dedup();
    out
}

fn balanced_array(content: &str) -> Option<String> {
    let start = content.find('[')?;
    balanced_from(content, start, '[', ']')
}

fn balanced_from(content: &str, start: usize, open: char, close: char)
    -> Option<String> {
    let mut depth = 0i32; let mut in_str = false; let mut esc = false;
    for (i, c) in content[start..].char_indices() {
        if in_str {
            if esc { esc = false; } else if c == '\\' { esc = true; }
            else if c == '"' { in_str = false; }
            continue;
        }
        if c == '"' { in_str = true; }
        else if c == open { depth += 1; }
        else if c == close {
            depth -= 1;
            if depth == 0 { return Some(content[start..=start+i].to_string()); }
        }
    }
    None
}

/// Complete block objects from a truncated reply: locate the
/// blocks array, then take each balanced {...} that parses as
/// a block, in order, until the truncation point.
fn salvage_block_objects(content: &str) -> Vec<RawBlock> {
    let Some(blocks_at) = content.find("\"blocks\"") else {
        return Vec::new();
    };
    let Some(arr_at) = content[blocks_at..].find('[')
        .map(|i| blocks_at + i) else { return Vec::new(); };
    let mut blocks = Vec::new();
    let mut pos = arr_at + 1;
    while pos < content.len() {
        let Some(rel) = content[pos..].find('{') else { break; };
        let start = pos + rel;
        // A ']' before the next '{' ends the array cleanly.
        if content[pos..start].contains(']') { break; }
        let Some(obj) = balanced_from(content, start, '{', '}') else {
            break; // truncated mid-block: keep what we have
        };
        pos = start + obj.len();
        if let Ok(block) = serde_json::from_str::<RawBlock>(
            &strip_trailing_commas(&obj)) {
            blocks.push(block);
        }
    }
    blocks
}

/// First balanced `{...}` object in the reply, string-aware.
fn extract_json_object(content: &str) -> Option<String> {
    let bytes = content.as_bytes();
    let start = bytes.iter().position(|b| *b == b'{')?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for (i, b) in bytes.iter().enumerate().skip(start) {
        if in_str {
            if escaped {
                escaped = false;
            } else if *b == b'\\' {
                escaped = true;
            } else if *b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(content[start..=i].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// Document preset: prompt guidance + cleanup/geometry params.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Preset {
    #[default]
    Manual,
    Receipt,
    Form,
    Book,
}

impl Preset {
    pub fn parse(s: &str) -> Preset {
        match s.trim().to_ascii_lowercase().as_str() {
            "receipt" => Preset::Receipt,
            "form" => Preset::Form,
            "book" => Preset::Book,
            _ => Preset::Manual,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Preset::Manual => "manual",
            Preset::Receipt => "receipt",
            Preset::Form => "form",
            Preset::Book => "book",
        }
    }
    pub fn auto_crop(&self) -> bool {
        matches!(self, Preset::Manual | Preset::Receipt)
    }
    /// Mid-grey fraction above which a crop keeps its grey wash.
    pub fn grey_wash_min_fraction(&self) -> f64 {
        match self {
            Preset::Receipt => 0.10, // receipts: crisper bilevel
            Preset::Book => 0.02,    // books: preserve halftones
            _ => 0.04,
        }
    }
    pub fn prompt_guidance(&self) -> &'static str {
        match self {
            Preset::Manual => "This is a manual/guide page: section bars, numbered steps, warnings, diagrams and tables matter; keep step numbers and badge markers exact.",
            Preset::Receipt => "This is a receipt: keep EVERY line, amount, tax and total exactly as printed, including faint thermal-print lines (mark truly illegible ones obscured). Store logos are image blocks. Do not merge item rows.",
            Preset::Form => "This is a form: every field label, blank field box, checkbox (badge/box), and instruction line must be its own block at its exact position; blank fields stay blank boxes, never filled or dropped.",
            Preset::Book => "This is a book page: preserve chapter headings, body columns, footnotes, running heads and page numbers at their positions; do not merge columns; halftone illustrations are image blocks.",
        }
    }
}

/// The per-page vision prompt. Kept exhaustive and literal: the
/// rebuilder can only draw what is listed here, at the bbox given.
#[allow(dead_code)] // default-preset wrapper, used by tests
pub fn vision_prompt(page: u32, page_count: usize, width_pt: f32, height_pt: f32) -> String {
    vision_prompt_preset(page, page_count, width_pt, height_pt, Preset::Manual)
}

pub fn vision_prompt_preset(
    page: u32,
    page_count: usize,
    width_pt: f32,
    height_pt: f32,
    preset: Preset,
) -> String {
    let guidance = preset.prompt_guidance();
    let orientation = if width_pt > height_pt * 1.05 { "LANDSCAPE (wider than tall)" }
        else if height_pt > width_pt * 1.05 { "portrait (taller than wide)" }
        else { "nearly square" };
    let line_units = (1000.0 * 12.0 / height_pt.max(1.0)).round();
    format!(
        "You are analysing page {page} of {page_count} of a scanned document \
         (page size {width_pt:.0} x {height_pt:.0} pt, {orientation}) so it can be rebuilt as a \
         native PDF that looks like the original. {guidance} Return ONLY one JSON object, \
         no markdown fences, no commentary:\n\
         {{\"blocks\":[ ... ]}}\n\n\
         Each block is one visible element, in reading order, with fields:\n\
         - \"kind\": one of \"text\", \"diagram\", \"image\", \"rule\", \"box\", \
         \"table\", \"badge\", \"qr\", \"section_bar\"\n\
         - \"bbox\": [x0, y0, x1, y1] integers 0-1000 relative to the page, \
         origin top-left, tightly bounding the element. x runs 0 at the \
         left edge to 1000 at the right edge and y runs 0 at the top to \
         1000 at the bottom INDEPENDENTLY (the page is not square: do \
         not use one axis to measure the other). Thin magenta grid lines \
         are drawn every 100 units on both axes as a measuring aid only — \
         they are NOT part of the document, never emit blocks for them. \
         Sanity check: one line of 12pt text is about {line_units:.0} units \
         tall on this page, and consecutive text lines pitch by roughly \
         that much; a whole column of lines at a far smaller pitch is \
         wrong. Measure each bbox against the grid, do not invent a \
         regular grid of your own.\n\
         Kinds:\n\
         - text: a paragraph, heading, caption, label, or list. One block per \
         paragraph/section, NEVER one block per printed line — a dense page \
         is at most ~40 blocks total, and per-line blocks run out of reply \
         space before the last columns are transcribed. Keep line breaks as \
         \\n inside \"text\". Copy the text \
         EXACTLY as printed, every word, number, and punctuation mark; do not \
         correct, translate, or summarise. Add \"font_size_pt\" (estimated print \
         size in points), \"bold\", \"italic\", \"align\" (left/center/right), \
         \"typeface\" (\"serif\" for Times-like letterforms with serifs, \"sans\" \
         for Arial/Helvetica-like, \"mono\" for typewriter/Courier fixed pitch, \
         \"condensed\" for narrow letterforms), and \"color\" (\"#rrggbb\") when \
         not plain black left-aligned sans body text. Add \"rotation_deg\" \
         (clockwise) for rotated/vertical text, \"letter_spacing_pt\" for \
         tracked-out headings, and \"strikethrough\": true when struck.\n\
         - diagram: line art / drawing / figure. Bbox around the drawing only; \
         its caption is a separate text block. Text inside the drawing stays in \
         the drawing, do not transcribe it.\n\
         - image: photo, logo, or other raster picture.\n\
         - qr: QR code or barcode. Bbox must include the full quiet zone \
         (blank margin) around the code.\n\
         - rule: a horizontal or vertical line. Bbox is the line's extent; \
         add \"line_width_pt\" if thick.\n\
         - box: a bordered rectangle/panel. Contents inside it are their own \
         blocks. Add \"fill\" and \"stroke\" colours if not white/black.\n\
         - section_bar: ONLY a visibly filled (solid colour) header band; \
         \"text\" is the band's short title, \"fill\" the band colour, \
         \"color\" the title colour. A logo header, a heading on white, \
         and a body paragraph are NEVER section_bars. Side-by-side column \
         headings in separate bands are separate section_bars, each bbox \
         hugging its own column band only, never full page width.\n\
         - badge: ONLY a small filled pill/circle/square marker (a part \
         letter, step number; under ~5% of page width). \"text\" is its \
         short label, \"fill\" its colour. Seals, stamps, logos, icons and \
         circular emblems with words inside are \"diagram\"/\"image\" \
         artwork, NEVER badges — do not transcribe their text.\n\
         - table: \"rows\" is an array of rows, each an array of cell strings \
         copied exactly (empty string for an empty cell). \"col_x\" and \"row_y\" \
         are the column/row boundary positions as 0-1000 page coordinates, \
         including the outer edges. Do not also emit the cell text as text blocks. \
         Add \"font_size_pt\" for table/badge/section_bar text too. \
         Set \"grid\": false when the source has no ruled lines (label/value \
         specification lists, contents pages); never invent rules.\n\n\
         Rules:\n\
         - Cover EVERYTHING visible: headers, footers, page numbers, warnings, \
         small print. Nothing may be left out. A blank or nearly blank page \
         (only scan edges) returns an empty blocks list — never invent a contents \
         page or any other content for it. Multi-column pages: one block per \
         column element with that column's bbox; never stack full-width \
         blocks down the page as a template.\n\
         - Never merge separate columns or distant elements into one block. \
         On a multi-column or multi-language page, count the columns first, \
         then transcribe EVERY column in full, one column at a time, each \
         block's bbox inside its own column; never combine the columns' \
         text into one block and never skip a column.\n\
         - If any part is cut off, faded, covered, or illegible, still emit the \
         block with its bbox and \"obscured\": true and \"text\": \"\". NEVER guess \
         or invent text you cannot actually read.\n\
         - Bboxes must not include neighbouring elements.\n\
         - Preserve the source exactly: do not fix grammar, spacing, \
         capitalisation, units, or punctuation, and do not add bold/italic \
         the source does not have. Printed errors stay printed errors. \
         Wording is VERBATIM, typos included. Never add accents or \
         diacritics the source does not print: if a Spanish/French column \
         prints garantia / garantie limitee without accents, copy it \
         without accents; a semicolon stays a semicolon, never a comma. \
         Copy titles letter by letter.\n\
         - ZERO added content: never add footnotes, asterisks, tip boxes, \
         labels, badges, footers, callouts, page numbers, or explanations \
         that are not printed in the original. 100% retained, 0% invented. \
         Obscured/illegible content is ONLY flagged with \"obscured\": true \
         and empty text — never insert [?], [illegible], or any placeholder \
         into the document.\n\
         - Screenshots, forms, and labelled product photos are single \
         \"image\" blocks: do not transcribe or redraw the text inside them. \
         Small icons (social, mail, warning symbols) are \"image\" blocks too.\n\
         - Links/URLs: text block with its colour, \"underline\": true, and \
         \"link\": the full target URL (https://... or mailto:...). \
         Contents entries keep their dotted leaders and page numbers.\n\
         - Ignore binder/punch holes and scan edge artefacts: never emit \
         blocks for them. Text hidden under a hole or clipped by the page \
         edge is obscured (above), even if context makes it guessable.\n\
         - For a gradient section bar, box, or badge, report \
         \"gradient_stops\": [{{\"offset\":0,\"color\":\"#rrggbb\"}}, ...] with \
         every colour stop you can see (offset 0 at the start, 1 at the end), \
         plus \"gradient_angle_deg\" (0 = left-to-right, 90 = top-to-bottom) \
         for a linear gradient, or \"gradient_type\": \"radial\" with \
         \"gradient_center\": [x, y] (0-1000 within the bbox) for a radial \
         one. Also report the start colour as \"fill\". For a rounded panel add \
         \"corner_radius_pt\". Ribbon banners: section_bar shape ribbon, bbox incl tails. Panel borders are box, never table without rows. A bordered panel containing paragraphs, captions or artwork is a box plus separate text/diagram blocks, NEVER a table, even when the contents look row-like; table is only for genuine ruled data grids with short cells. Captions separate text under artwork, never also attached to the diagram. Keep bullet characters (•) and the exact colour of coloured headings (e.g. red heading text gets \"color\"). Badges: add \"shape\" (circle, ellipse, rect, \
         rounded, pill, diamond, triangle, or hexagon). Numbered \
         circle/pill markers are \"badge\" blocks."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_kinds_and_scales_bbox() {
        let l = parse_layout(
            r##"{"blocks":[
              {"kind":"text","bbox":[100,50,900,120],"text":"Hello\nworld","font_size_pt":11,"bold":true},
              {"kind":"diagram","bbox":[100,200,500,600]},
              {"kind":"qr","bbox":[800,800,950,950]},
              {"kind":"rule","bbox":[100,150,900,152]},
              {"kind":"box","bbox":[90,180,910,700],"stroke":"#000000"},
              {"kind":"section_bar","bbox":[0,0,1000,40],"text":"PARTS","fill":"#000","color":"#fff"},
              {"kind":"badge","bbox":[100,720,140,760],"text":"A","fill":"#000000","color":"#ffffff"},
              {"kind":"table","bbox":[100,780,900,980],"rows":[["A","B"],["1","2"]],
               "col_x":[100,500,900],"row_y":[780,880,980]}
            ]}"##,
        )
        .unwrap();
        assert_eq!(l.blocks.len(), 8);
        assert_eq!(l.blocks[0].bbox.x0, 0.1);
        assert_eq!(l.blocks[0].bbox.y1, 0.12);
        assert!(l.blocks[0].bold);
        assert_eq!(l.blocks[5].fill, Some((0.0, 0.0, 0.0)));
        assert_eq!(l.blocks[5].color, Some((1.0, 1.0, 1.0)));
        // Table boundaries converted to within-table coords.
        assert!((l.blocks[7].col_x[1] - 0.5).abs() < 0.001);
        assert!((l.blocks[7].row_y[1] - 0.5).abs() < 0.001);
        assert!(l.expected_text().contains("Hello"));
        assert!(l.expected_text().contains("PARTS"));
    }

    #[test]
    fn salvages_truncated_prose_and_array_replies() {
        // Soft-Tex p3: no JSON twice killed the document.
        // Truncated at token limit: complete blocks survive.
        let truncated = r##"{"blocks":[
          {"kind":"text","bbox":[80,80,920,140],"text":"First"},
          {"kind":"text","bbox":[80,160,920,220],"text":"Second"},
          {"kind":"text","bbox":[80,240,920,300],"text":"Third cut off mid"##;
        let l = parse_layout(truncated).unwrap();
        assert_eq!(l.blocks.len(), 2);
        assert!(l.expected_text().contains("Second"));
        // Prose with braces before the object, trailing commas.
        let prose = "Here is {the} layout:\n```json\n{\"blocks\":[{\"kind\":\"text\",\"bbox\":[0,0,500,100],\"text\":\"Hi\",},]}\n```";
        assert_eq!(parse_layout(prose).unwrap().blocks.len(), 1);
        // Bare array.
        let arr = r##"[{"kind":"text","bbox":[0,0,500,100],"text":"Hi"}]"##;
        assert_eq!(parse_layout(arr).unwrap().blocks.len(), 1);
        // Pure prose still errors (vision retries/salvages).
        assert!(parse_layout("I cannot read this page.").is_err());
    }

    #[test]
    fn obscured_text_is_stripped_not_guessed() {
        let l = parse_layout(
            r#"{"blocks":[{"kind":"text","bbox":[0,0,500,100],
               "text":"probably this","obscured":true}]}"#,
        )
        .unwrap();
        assert_eq!(l.blocks[0].text, "");
        assert_eq!(l.obscured_count(), 1);
        assert_eq!(l.warnings.len(), 1);
        assert!(!l.expected_text().contains("probably"));
    }

    #[test]
    fn tolerates_fences_and_float_bbox() {
        let l = parse_layout(
            "Here is the layout:\n```json\n{\"blocks\":[{\"kind\":\"text\",\
             \"bbox\":[0.1,0.1,0.9,0.2],\"text\":\"x\"}]}\n```",
        )
        .unwrap();
        assert_eq!(l.blocks[0].bbox.x1, 0.9);
    }

    #[test]
    fn rejects_unknown_kind_and_degenerate_bbox() {
        // Single unusable block -> no usable blocks -> error.
        assert!(parse_layout(r#"{"blocks":[{"kind":"sparkle","bbox":[0,0,1,1]}]}"#).is_err());
        assert!(parse_layout("no json here").is_err());
    }

    #[test]
    fn repairs_overshoot_inverted_and_degenerate_bboxes() {
        // Real failure: float-scale bbox with y past 1.
        let l = parse_layout(
            r#"{"blocks":[
              {"kind":"box","bbox":[0.037,1.267,0.977,1.337]},
              {"kind":"text","bbox":[0.01,0.9,0.15,0.85],"text":"inv"},
              {"kind":"rule","bbox":[100,500,900,500]},
              {"kind":"text","bbox":[37,900,977,990],"text":"grounding"},
              {"kind":"text","bbox":[0.1,1.5,0.9,1.6],"text":"offpage"},
              {"kind":"sparkle","bbox":[0,0,100,100]}
            ]}"#,
        ).unwrap();
        // Box clamped into page bottom, inverted swapped, rule
        // expanded, grounding scaled; off-page + unknown dropped.
        assert_eq!(l.blocks.len(), 3);
        assert!(l.blocks[0].bbox.y0 < l.blocks[0].bbox.y1); // inverted text
        assert!(l.blocks[1].bbox.height() > 0.0); // rule sliver
        assert!((l.blocks[2].bbox.x0 - 0.037).abs() < 0.001);
        assert_eq!(l.warnings.len(), 3);
        // With page aspect, the overshoot box is rescaled in-page.
        let l2 = parse_layout_aspect(
            r#"{"blocks":[{"kind":"box","bbox":[0.037,1.267,0.977,1.337]}]}"#,
            Some(11.0 / 8.5)).unwrap();
        assert!(l2.blocks[0].bbox.y1 <= 1.0 && l2.blocks[0].bbox.y0 > 0.9);
    }

    #[test]
    fn offpage_crop_kept_for_ink_rescue_text_dropped() {
        // EONJOE heart at [1.0,0.835,1.05,0.885]: dropped at
        // parse time before ink-snap could search for it.
        let l = parse_layout(
            r#"{"blocks":[
              {"kind":"image","bbox":[1000,835,1050,885]},
              {"kind":"text","bbox":[1000,100,1200,150],"text":"offpage"}
            ]}"#,
        ).unwrap();
        assert_eq!(l.blocks.len(), 1);
        assert_eq!(l.blocks[0].kind, BlockKind::Image);
        assert!(l.blocks[0].bbox.x1 <= 1.0 && l.blocks[0].bbox.x0 > 0.9);
        assert!(l.warnings.iter().any(|w| w.contains("ink rescue")));
    }

    #[test]
    fn narrow_receipt_padded_square_coords_rescaled() {
        // Marshalls receipt bundle e25ddd84: aspect 0.325,
        // model x compressed to <=0.37, bottom lines y>1.35
        // dropped as off-page (THANKS/refund lines lost).
        let mut blocks = String::new();
        for i in 0..10 {
            let y = 0.1 + i as f32 * 0.15;
            blocks.push_str(&format!(
                r#"{{"kind":"text","bbox":[0.016,{y:.3},0.37,{:.3}],"text":"line {i}"}},"#,
                y + 0.02));
        }
        let json = format!(r#"{{"blocks":[{}]}}"#,
            blocks.trim_end_matches(','));
        let l = parse_layout_aspect(&json, Some(0.325)).unwrap();
        assert_eq!(l.blocks.len(), 10, "bottom lines kept: {:?}",
            l.warnings);
        assert!(l.blocks.iter().all(|b| b.bbox.x1 > 0.9
            && b.bbox.y1 <= 1.0));
        assert!(l.warnings.iter()
            .any(|w| w.contains("narrow-page coordinate rescale")));
        // Letter aspect must not rescale: same shape there is
        // a genuinely left-column layout with off-page junk.
        let l2 = parse_layout_aspect(&json, Some(0.77)).unwrap();
        assert!(l2.blocks.len() < 10);

        // Production replies use 0-1000 integers, and one
        // full-width section bar must not hide the x
        // compression of the text lines (bundle b2411507:
        // rescale never fired, bottom lines dropped).
        let mut blocks = String::new();
        for i in 0..10 {
            let y = 100 + i * 150;
            blocks.push_str(&format!(
                r#"{{"kind":"text","bbox":[16,{y},462,{}],"text":"line {i}"}},"#,
                y + 20));
        }
        blocks.push_str(
            r#"{"kind":"section_bar","bbox":[0,1231,1008,1281],"text":"bar"},"#);
        let json = format!(r#"{{"blocks":[{}]}}"#,
            blocks.trim_end_matches(','));
        let l = parse_layout_aspect(&json, Some(0.325)).unwrap();
        assert_eq!(l.blocks.len(), 11,
            "bottom lines kept: {:?}", l.warnings);
        assert!(l.warnings.iter()
            .any(|w| w.contains("narrow-page coordinate rescale")),
            "{:?}", l.warnings);
        assert!(l.blocks.iter().all(|b| b.bbox.y1 <= 1.0));
    }

    #[test]
    fn presets_parse_and_guide() {
        assert_eq!(Preset::parse("receipt"), Preset::Receipt);
        assert_eq!(Preset::parse("nonsense"), Preset::Manual);
        assert!(!Preset::Book.auto_crop());
        assert!(Preset::Receipt.auto_crop());
        assert!(vision_prompt_preset(1, 1, 612.0, 792.0, Preset::Form)
            .contains("checkbox"));
    }

    #[test]
    fn parses_typeface_gradient_and_rotation() {
        let l = parse_layout(
            r##"{"blocks":[
              {"kind":"text","bbox":[100,50,900,120],"text":"Serif head",
               "typeface":"serif","rotation_deg":90,"letter_spacing_pt":1.5,
               "strikethrough":true},
              {"kind":"text","bbox":[100,150,900,220],"text":"code();",
               "font_family":"monospace"},
              {"kind":"section_bar","bbox":[0,300,1000,360],"text":"G",
               "fill":"#102030",
               "gradient_stops":[{"offset":0,"color":"#102030"},
                                 {"offset":50,"color":"#4080c0"},
                                 [1,"#ffffff"]],
               "gradient_type":"radial","gradient_center":[250,500]}
            ]}"##,
        )
        .unwrap();
        assert_eq!(l.blocks[0].typeface, Typeface::Serif);
        assert_eq!(l.blocks[0].rotation_deg, 90.0);
        assert_eq!(l.blocks[0].letter_spacing_pt, Some(1.5));
        assert!(l.blocks[0].strikethrough);
        assert_eq!(l.blocks[1].typeface, Typeface::Mono);
        let stops = l.blocks[2].effective_gradient_stops();
        assert_eq!(stops.len(), 3);
        assert!((stops[1].offset - 0.5).abs() < 0.001);
        assert_eq!(l.blocks[2].gradient_kind, GradientKind::Radial);
        assert_eq!(l.blocks[2].gradient_center, Some((0.25, 0.5)));
        // Prompt asks for the classification.
        let prompt = vision_prompt(1, 1, 612.0, 792.0);
        assert!(prompt.contains("typeface"));
        assert!(prompt.contains("gradient_stops"));
        assert!(prompt.contains("radial"));
    }

    #[test]
    fn bbox_pixels_clamp() {
        let b = BBox { x0: 0.5, y0: 0.5, x1: 1.0, y1: 1.0 };
        assert_eq!(b.to_pixels(100, 200), (50, 100, 50, 100));
    }
}

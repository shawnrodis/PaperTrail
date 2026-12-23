//! Carry-over of document structure the facsimile rebuild cannot
//! see in pixels: PDF metadata (Info dict + XMP), bookmarks
//! (outline tree, with destination coordinates and collapsed
//! state), AcroForm fields (text/button/choice/signature, with
//! values and appearance streams), source link annotations not
//! already recreated from vision text, all other annotations
//! (comments, highlights, stamps, ink...), embedded files, page
//! labels, and viewer preferences. Applied with lopdf to the
//! rebuilt PDF before verification; page count/order are
//! unchanged by the rebuild, so destinations map 1:1 (rects are
//! scaled when geometry correction changed a page size).
//!
//! Signature fields are recreated as real, signable /Sig fields.
//! A cryptographic signature itself cannot survive any rebuild —
//! its ByteRange covers the original file bytes — so a signed
//! field comes over unsigned and ready to sign again, counted in
//! `signatures_not_carried` and reported, never faked with a
//! copied signature appearance.

use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize)]
pub struct CarryOver {
    pub metadata_fields: usize,
    pub xmp_metadata: bool,
    pub bookmarks: usize,
    pub form_fields: usize,
    pub source_links: usize,
    /// Non-link, non-widget annotations carried (comments,
    /// highlights, stamps, ink, shapes...).
    pub annotations: usize,
    pub embedded_files: usize,
    /// Signature fields recreated as signable /Sig fields.
    pub signature_fields: usize,
    /// Of those, fields that were signed in the source; the
    /// cryptographic signature cannot survive a rebuild, so the
    /// field is recreated unsigned (see module docs).
    pub signatures_not_carried: usize,
}

fn deref<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Object> {
    match obj {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    }
}

fn dict_get<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    dict.get(key).ok().and_then(|o| deref(doc, o))
}

fn as_dict<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Dictionary> {
    deref(doc, obj)?.as_dict().ok()
}

fn text_of(obj: &Object) -> Option<String> {
    match obj {
        Object::String(bytes, _) => {
            if bytes.starts_with(&[0xFE, 0xFF]) {
                let units: Vec<u16> = bytes[2..]
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16(&units).ok()
            } else {
                Some(String::from_utf8_lossy(bytes).to_string())
            }
        }
        _ => None,
    }
}

fn pdf_text(s: &str) -> Object {
    // UTF-16BE with BOM: round-trips any title.
    let mut bytes = vec![0xFE, 0xFF];
    for u in s.encode_utf16() {
        bytes.extend_from_slice(&u.to_be_bytes());
    }
    Object::String(bytes, lopdf::StringFormat::Hexadecimal)
}

fn page_size(doc: &Document, page_id: ObjectId) -> (f32, f32) {
    let Ok(page) = doc.get_object(page_id) else {
        return (612.0, 792.0);
    };
    let Ok(dict) = page.as_dict() else {
        return (612.0, 792.0);
    };
    if let Some(Object::Array(items)) = dict_get(doc, dict, b"MediaBox") {
        let nums: Vec<f32> = items
            .iter()
            .filter_map(|o| match o {
                Object::Integer(i) => Some(*i as f32),
                Object::Real(r) => Some(*r),
                _ => None,
            })
            .collect();
        if nums.len() == 4 {
            return ((nums[2] - nums[0]).abs(), (nums[3] - nums[1]).abs());
        }
    }
    (612.0, 792.0)
}

// ------------------------------------------------------------ deep copy

/// Deep-copy objects from the source into the output, remapping
/// page references to the rebuilt pages and breaking cycles with
/// a cache. Used for annotation appearance streams, field
/// MK/BS/AA dictionaries, embedded-file name trees, and whole
/// non-link annotations — anything whose internal structure the
/// rebuild should preserve verbatim rather than re-derive.
struct DeepCopy<'a> {
    src: &'a Document,
    page_map: std::collections::HashMap<ObjectId, ObjectId>,
    cache: std::collections::HashMap<ObjectId, ObjectId>,
}

impl<'a> DeepCopy<'a> {
    fn new(src: &'a Document, src_pages: &[ObjectId], out_pages: &[ObjectId]) -> DeepCopy<'a> {
        DeepCopy {
            src,
            page_map: src_pages
                .iter()
                .cloned()
                .zip(out_pages.iter().cloned())
                .collect(),
            cache: std::collections::HashMap::new(),
        }
    }

    fn copy(&mut self, doc: &mut Document, obj: &Object) -> Object {
        match obj {
            Object::Reference(id) => {
                if let Some(mapped) = self.page_map.get(id) {
                    return Object::Reference(*mapped);
                }
                if let Some(cached) = self.cache.get(id) {
                    return Object::Reference(*cached);
                }
                let Ok(target) = self.src.get_object(*id) else {
                    return Object::Null;
                };
                // Never copy a page or the catalog/pages tree
                // itself; references to them mean "that page",
                // already remapped above, or are structural.
                if let Ok(dict) = target.as_dict() {
                    if let Ok(Object::Name(kind)) = dict.get(b"Type") {
                        if kind == b"Page" || kind == b"Pages" || kind == b"Catalog" {
                            return Object::Null;
                        }
                    }
                }
                let new_id = doc.new_object_id();
                self.cache.insert(*id, new_id);
                let copied = self.copy(doc, &target.clone());
                doc.objects.insert(new_id, copied);
                Object::Reference(new_id)
            }
            Object::Dictionary(dict) => Object::Dictionary(self.copy_dict(doc, dict)),
            Object::Stream(stream) => {
                let dict = self.copy_dict(doc, &stream.dict);
                let mut copied = Stream::new(dict, stream.content.clone());
                copied.allows_compression = stream.allows_compression;
                Object::Stream(copied)
            }
            Object::Array(items) => {
                Object::Array(items.iter().map(|item| self.copy(doc, item)).collect())
            }
            other => other.clone(),
        }
    }

    fn copy_dict(&mut self, doc: &mut Document, dict: &Dictionary) -> Dictionary {
        let mut out = Dictionary::new();
        for (key, value) in dict.iter() {
            // Structural back-references do not survive: parents
            // are rebuilt by the caller, structure-tree parents
            // point into a tree the rebuild does not carry.
            if key == b"Parent" || key == b"StructParent" || key == b"StructParents" {
                continue;
            }
            let copied = self.copy(doc, value);
            out.set(String::from_utf8_lossy(key).to_string(), copied);
        }
        out
    }
}

/// Scale a Rect/QuadPoints-style number array.
fn scaled_nums(obj: Option<&Object>, sx: f32, sy: f32) -> Option<Vec<Object>> {
    let Some(Object::Array(items)) = obj else {
        return None;
    };
    let nums: Vec<f32> = items
        .iter()
        .filter_map(|o| match o {
            Object::Integer(v) => Some(*v as f32),
            Object::Real(v) => Some(*v),
            _ => None,
        })
        .collect();
    if nums.len() != items.len() || nums.len() % 2 != 0 {
        return None;
    }
    Some(
        nums.iter()
            .enumerate()
            .map(|(i, v)| {
                if i % 2 == 0 {
                    Object::Real(v * sx)
                } else {
                    Object::Real(v * sy)
                }
            })
            .collect(),
    )
}

// ------------------------------------------------------------ bookmarks

struct Bookmark {
    title: String,
    page: usize,
    /// Destination tail after the page reference, verbatim
    /// (fit type + coordinates in source page points); scaled
    /// to the rebuilt page size on write.
    dest_tail: Vec<Object>,
    /// Outline flags /F and colour /C, when present.
    flags: Option<Object>,
    color: Option<Object>,
    /// Collapsed in the source (negative /Count).
    collapsed: bool,
    children: Vec<Bookmark>,
}

/// Resolve a destination to (page index, tail objects). The
/// tail is everything after the page reference: fit name and
/// coordinates, carried so a bookmark lands where it landed in
/// the source, not just at the top of the page.
fn dest_page_and_tail(
    src: &Document,
    catalog: &Dictionary,
    dest: &Object,
    page_index: &dyn Fn(ObjectId) -> Option<usize>,
) -> Option<(usize, Vec<Object>)> {
    let page = dest_page_index(src, catalog, dest, page_index)?;
    // Re-resolve the array to capture the tail.
    let resolved = deref(src, dest)?;
    let array = match resolved {
        Object::Array(items) => Some(items.clone()),
        Object::Dictionary(d) => match dict_get(src, d, b"D") {
            Some(Object::Array(items)) => Some(items.clone()),
            _ => None,
        },
        _ => None,
    };
    let tail = array
        .map(|items| items.into_iter().skip(1).collect())
        .unwrap_or_default();
    Some((page, tail))
}

fn dest_page_index(
    src: &Document,
    catalog: &Dictionary,
    dest: &Object,
    page_index: &dyn Fn(ObjectId) -> Option<usize>,
) -> Option<usize> {
    let dest = deref(src, dest)?;
    let array = match dest {
        Object::Array(items) => Some(items.clone()),
        Object::String(name, _) | Object::Name(name) => {
            // Named destination: catalog /Dests dict or /Names tree
            // (flat dict form; name trees with Kids are walked one
            // level, which covers common producers).
            let key = name.clone();
            let lookup = |dict: &Dictionary| -> Option<Object> {
                dict.get(&key).ok().and_then(|o| deref(src, o).cloned())
            };
            let mut found = dict_get(src, catalog, b"Dests")
                .and_then(|o| o.as_dict().ok())
                .and_then(lookup);
            if found.is_none() {
                if let Some(names) = dict_get(src, catalog, b"Names").and_then(|o| o.as_dict().ok())
                {
                    if let Some(dests) =
                        dict_get(src, names, b"Dests").and_then(|o| o.as_dict().ok())
                    {
                        found = lookup(dests);
                        if found.is_none() {
                            if let Some(Object::Array(kids)) = dict_get(src, dests, b"Kids") {
                                for kid in kids {
                                    if let Some(kd) = as_dict(src, kid) {
                                        if let Some(Object::Array(pairs)) =
                                            dict_get(src, kd, b"Names")
                                        {
                                            for pair in pairs.chunks_exact(2) {
                                                if let Object::String(n, _) = &pair[0] {
                                                    if *n == key {
                                                        found = deref(src, &pair[1]).cloned();
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            match found {
                Some(Object::Array(items)) => Some(items),
                Some(Object::Dictionary(d)) => match dict_get(src, &d, b"D") {
                    Some(Object::Array(items)) => Some(items.clone()),
                    _ => None,
                },
                _ => None,
            }
        }
        Object::Dictionary(d) => match dict_get(src, d, b"D") {
            Some(Object::Array(items)) => Some(items.clone()),
            _ => None,
        },
        _ => None,
    }?;
    match array.first() {
        Some(Object::Reference(id)) => page_index(*id),
        Some(Object::Integer(n)) => usize::try_from(*n).ok(),
        _ => None,
    }
}

fn read_bookmarks(
    src: &Document,
    first: Option<&Object>,
    catalog: &Dictionary,
    page_index: &dyn Fn(ObjectId) -> Option<usize>,
    depth: usize,
) -> Vec<Bookmark> {
    let mut out = Vec::new();
    if depth > 12 {
        return out;
    }
    let mut current = first.and_then(|o| match o {
        Object::Reference(id) => Some(*id),
        _ => None,
    });
    let mut seen = HashSet::new();
    while let Some(id) = current {
        if !seen.insert(id) {
            break;
        }
        let Ok(obj) = src.get_object(id) else { break };
        let Ok(dict) = obj.as_dict() else { break };
        let title = dict_get(src, dict, b"Title")
            .and_then(text_of)
            .unwrap_or_default();
        let dest = dict_get(src, dict, b"Dest").cloned().or_else(|| {
            dict_get(src, dict, b"A")
                .and_then(|a| a.as_dict().ok())
                .and_then(|ad| dict_get(src, ad, b"D").cloned())
        });
        let (page, dest_tail) = dest
            .as_ref()
            .and_then(|d| dest_page_and_tail(src, catalog, d, page_index))
            .unwrap_or((0, Vec::new()));
        let children = read_bookmarks(
            src,
            dict.get(b"First").ok(),
            catalog,
            page_index,
            depth + 1,
        );
        if !title.is_empty() {
            out.push(Bookmark {
                title,
                page,
                dest_tail,
                flags: dict_get(src, dict, b"F").cloned(),
                color: dict_get(src, dict, b"C").cloned(),
                collapsed: matches!(
                    dict_get(src, dict, b"Count"),
                    Some(Object::Integer(n)) if *n < 0
                ),
                children,
            });
        }
        current = match dict.get(b"Next") {
            Ok(Object::Reference(next)) => Some(*next),
            _ => None,
        };
    }
    out
}

fn count_bookmarks(items: &[Bookmark]) -> usize {
    items.iter().map(|b| 1 + count_bookmarks(&b.children)).sum()
}

fn write_bookmarks(
    doc: &mut Document,
    items: &[Bookmark],
    parent: ObjectId,
    page_ids: &[ObjectId],
    scales: &[(f32, f32)],
) -> (Option<ObjectId>, Option<ObjectId>) {
    let mut ids = Vec::new();
    for item in items {
        let page_idx = item.page.min(page_ids.len().saturating_sub(1));
        let page_id = page_ids.get(page_idx).cloned().unwrap_or((0, 0));
        let (sx, sy) = scales.get(page_idx).copied().unwrap_or((1.0, 1.0));
        let mut dict = Dictionary::new();
        dict.set("Title", pdf_text(&item.title));
        dict.set("Parent", Object::Reference(parent));
        // Destination tail verbatim, coordinates scaled to the
        // rebuilt page (x-like and y-like positions alternate
        // after the fit name; zoom, the last XYZ value, is not
        // a coordinate and is left alone when it is the 4th).
        let mut dest = vec![Object::Reference(page_id)];
        if item.dest_tail.is_empty() {
            dest.push(Object::Name(b"XYZ".to_vec()));
            dest.push(Object::Null);
            dest.push(Object::Null);
            dest.push(Object::Null);
        } else {
            let is_xyz = matches!(
                item.dest_tail.first(),
                Some(Object::Name(n)) if n == b"XYZ"
            );
            for (i, obj) in item.dest_tail.iter().enumerate() {
                // Coordinates alternate x/y after the fit name;
                // the XYZ zoom (tail index 3) is not a coordinate.
                let scaled = match obj {
                    Object::Integer(v) if i >= 1 && !(is_xyz && i == 3) => {
                        Object::Real(*v as f32 * if i % 2 == 1 { sx } else { sy })
                    }
                    Object::Real(v) if i >= 1 && i <= 4 && !(is_xyz && i == 3) => {
                        Object::Real(v * if i % 2 == 1 { sx } else { sy })
                    }
                    _ => obj.clone(),
                };
                dest.push(scaled);
            }
        }
        dict.set("Dest", Object::Array(dest));
        if let Some(flags) = &item.flags {
            dict.set("F", flags.clone());
        }
        if let Some(color) = &item.color {
            dict.set("C", color.clone());
        }
        ids.push(doc.add_object(Object::Dictionary(dict)));
    }
    for (i, item) in items.iter().enumerate() {
        let id = ids[i];
        let (first, last) = if item.children.is_empty() {
            (None, None)
        } else {
            write_bookmarks(doc, &item.children, id, page_ids, scales)
        };
        if let Ok(obj) = doc.get_object_mut(id) {
            if let Ok(dict) = obj.as_dict_mut() {
                if i > 0 {
                    dict.set("Prev", Object::Reference(ids[i - 1]));
                }
                if i + 1 < ids.len() {
                    dict.set("Next", Object::Reference(ids[i + 1]));
                }
                if let (Some(f), Some(l)) = (first, last) {
                    dict.set("First", Object::Reference(f));
                    dict.set("Last", Object::Reference(l));
                    let count = count_bookmarks(&item.children) as i64;
                    dict.set(
                        "Count",
                        Object::Integer(if item.collapsed { -count } else { count }),
                    );
                }
            }
        }
    }
    (ids.first().cloned(), ids.last().cloned())
}

// ------------------------------------------------------------ main entry

/// Destination array for a rebuilt page: page reference plus the
/// source tail (fit + coordinates, scaled; XYZ zoom untouched).
fn dest_array(target: ObjectId, tail: &[Object], sx: f32, sy: f32) -> Vec<Object> {
    let mut dest = vec![Object::Reference(target)];
    if tail.is_empty() {
        dest.push(Object::Name(b"XYZ".to_vec()));
        dest.push(Object::Null);
        dest.push(Object::Null);
        dest.push(Object::Null);
        return dest;
    }
    let is_xyz = matches!(tail.first(), Some(Object::Name(n)) if n == b"XYZ");
    for (i, obj) in tail.iter().enumerate() {
        let scaled = match obj {
            Object::Integer(v) if i >= 1 && !(is_xyz && i == 3) => {
                Object::Real(*v as f32 * if i % 2 == 1 { sx } else { sy })
            }
            Object::Real(v) if i >= 1 && i <= 4 && !(is_xyz && i == 3) => {
                Object::Real(v * if i % 2 == 1 { sx } else { sy })
            }
            _ => obj.clone(),
        };
        dest.push(scaled);
    }
    dest
}

/// Entries in a name tree (flat Names array or Kids subtrees).
fn count_name_tree(src: &Document, node: &Object) -> usize {
    let Some(dict) = as_dict(src, node) else {
        return 0;
    };
    let mut count = 0;
    if let Some(Object::Array(pairs)) = dict_get(src, dict, b"Names") {
        count += pairs.len() / 2;
    }
    if let Some(Object::Array(kids)) = dict_get(src, dict, b"Kids") {
        for kid in kids {
            count += count_name_tree(src, kid);
        }
    }
    count
}

/// Copy metadata/bookmarks/form fields/source links from `source`
/// into the rebuilt PDF at `output` (in place).
pub fn apply_carryover(source: &Path, output: &Path) -> Result<CarryOver, String> {
    let src = Document::load(source)
        .map_err(|e| format!("carry-over could not read source PDF: {e}"))?;
    let mut doc = Document::load(output)
        .map_err(|e| format!("carry-over could not re-open rebuilt PDF: {e}"))?;
    let mut report = CarryOver::default();

    let src_pages: Vec<ObjectId> = src.get_pages().values().cloned().collect();
    let out_pages: Vec<ObjectId> = doc.get_pages().values().cloned().collect();
    let page_index = |id: ObjectId| src_pages.iter().position(|p| *p == id);
    let src_catalog = src.catalog().cloned().unwrap_or_default();

    // ---- metadata: Info dict + XMP ----
    let mut info = Dictionary::new();
    if let Ok(existing) = doc.trailer.get(b"Info") {
        if let Some(d) = as_dict(&doc, existing) {
            info = d.clone();
        }
    }
    if let Ok(src_info_obj) = src.trailer.get(b"Info") {
        if let Some(src_info) = as_dict(&src, src_info_obj) {
            for key in [
                &b"Title"[..],
                b"Author",
                b"Subject",
                b"Keywords",
                b"Creator",
                b"CreationDate",
                b"ModDate",
                b"Trapped",
            ] {
                if let Some(value) = dict_get(&src, src_info, key) {
                    if matches!(value, Object::String(..) | Object::Name(_)) {
                        info.set(
                            String::from_utf8_lossy(key).to_string(),
                            value.clone(),
                        );
                        report.metadata_fields += 1;
                    }
                }
            }
        }
    }
    info.set("Producer", pdf_text("PaperTrail"));
    let info_id = doc.add_object(Object::Dictionary(info));
    doc.trailer.set("Info", Object::Reference(info_id));

    // XMP metadata stream + language.
    let mut catalog_updates: Vec<(String, Object)> = Vec::new();
    if let Some(meta) = dict_get(&src, &src_catalog, b"Metadata") {
        if let Object::Stream(stream) = meta {
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"Metadata".to_vec()));
            dict.set("Subtype", Object::Name(b"XML".to_vec()));
            let id = doc.add_object(Object::Stream(Stream::new(dict, stream.content.clone())));
            catalog_updates.push(("Metadata".to_string(), Object::Reference(id)));
            report.xmp_metadata = true;
        }
    }
    if let Some(lang) = dict_get(&src, &src_catalog, b"Lang") {
        catalog_updates.push(("Lang".to_string(), lang.clone()));
    }

    // ---- bookmarks ----
    let bookmarks = dict_get(&src, &src_catalog, b"Outlines")
        .and_then(|o| o.as_dict().ok())
        .map(|outlines| {
            read_bookmarks(
                &src,
                outlines.get(b"First").ok(),
                &src_catalog,
                &page_index,
                0,
            )
        })
        .unwrap_or_default();
    if !bookmarks.is_empty() && !out_pages.is_empty() {
        report.bookmarks = count_bookmarks(&bookmarks);
        let root_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let scales: Vec<(f32, f32)> = src_pages
            .iter()
            .zip(out_pages.iter())
            .map(|(s, o)| {
                let (sw, sh) = page_size(&src, *s);
                let (ow, oh) = page_size(&doc, *o);
                (ow / sw.max(1.0), oh / sh.max(1.0))
            })
            .collect();
        let (first, last) = write_bookmarks(&mut doc, &bookmarks, root_id, &out_pages, &scales);
        if let Ok(obj) = doc.get_object_mut(root_id) {
            if let Ok(dict) = obj.as_dict_mut() {
                dict.set("Type", Object::Name(b"Outlines".to_vec()));
                if let Some(f) = first {
                    dict.set("First", Object::Reference(f));
                }
                if let Some(l) = last {
                    dict.set("Last", Object::Reference(l));
                }
                dict.set("Count", Object::Integer(report.bookmarks as i64));
            }
        }
        catalog_updates.push(("Outlines".to_string(), Object::Reference(root_id)));
        catalog_updates.push((
            "PageMode".to_string(),
            Object::Name(b"UseOutlines".to_vec()),
        ));
    }

    // ---- form fields ----
    let mut field_ids: Vec<Object> = Vec::new();
    let mut deep = DeepCopy::new(&src, &src_pages, &out_pages);
    let mut all_have_appearance = true;
    let mut source_dr: Option<Dictionary> = None;
    if let Some(acro) = dict_get(&src, &src_catalog, b"AcroForm").and_then(|o| o.as_dict().ok()) {
        if let Some(dr) = dict_get(&src, acro, b"DR") {
            // Carry the source default resources (embedded form
            // fonts) so DA font names keep working.
            if let Object::Dictionary(d) = deep.copy(&mut doc, &dr.clone()) {
                source_dr = Some(d);
            }
        }
        if let Some(Object::Array(fields)) = dict_get(&src, acro, b"Fields") {
            let fields = fields.clone();
            for field in &fields {
                collect_field(
                    &src,
                    field,
                    None,
                    "",
                    &src_pages,
                    &out_pages,
                    &mut deep,
                    &mut doc,
                    &mut field_ids,
                    &mut report,
                    &mut all_have_appearance,
                    0,
                );
            }
        }
    }
    if !field_ids.is_empty() {
        let mut helv = Dictionary::new();
        helv.set("Type", Object::Name(b"Font".to_vec()));
        helv.set("Subtype", Object::Name(b"Type1".to_vec()));
        helv.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        helv.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
        let helv_id = doc.add_object(Object::Dictionary(helv));
        let mut zadb = Dictionary::new();
        zadb.set("Type", Object::Name(b"Font".to_vec()));
        zadb.set("Subtype", Object::Name(b"Type1".to_vec()));
        zadb.set("BaseFont", Object::Name(b"ZapfDingbats".to_vec()));
        let zadb_id = doc.add_object(Object::Dictionary(zadb));
        let mut dr = source_dr.unwrap_or_default();
        let mut fonts = match dr.get(b"Font") {
            Ok(Object::Dictionary(d)) => d.clone(),
            _ => Dictionary::new(),
        };
        if fonts.get(b"Helv").is_err() {
            fonts.set("Helv", Object::Reference(helv_id));
        }
        if fonts.get(b"ZaDb").is_err() {
            fonts.set("ZaDb", Object::Reference(zadb_id));
        }
        dr.set("Font", Object::Dictionary(fonts));
        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(field_ids));
        // Appearance streams are carried or generated for every
        // widget, so readers do not need to regenerate them
        // (which would lose the source look); only fall back to
        // NeedAppearances when a value could not be rendered
        // into an appearance (e.g. non-WinAnsi text in Helv).
        acro.set(
            "NeedAppearances",
            Object::Boolean(!all_have_appearance),
        );
        acro.set("DA", Object::string_literal("/Helv 0 Tf 0 g"));
        acro.set("DR", Object::Dictionary(dr));
        if report.signature_fields > 0 {
            // SigFlags: 1 = signatures exist / signable fields.
            acro.set("SigFlags", Object::Integer(1));
        }
        let acro_id = doc.add_object(Object::Dictionary(acro));
        catalog_updates.push(("AcroForm".to_string(), Object::Reference(acro_id)));
    }

    // ---- source link annotations (deduped against vision links) ----
    for (i, src_page_id) in src_pages.iter().enumerate() {
        let Some(&out_page_id) = out_pages.get(i) else { break };
        let Ok(src_page) = src.get_object(*src_page_id) else { continue };
        let Ok(src_dict) = src_page.as_dict() else { continue };
        let Some(Object::Array(annots)) = dict_get(&src, src_dict, b"Annots") else {
            continue;
        };
        let annots = annots.clone();
        // URIs already on the output page (vision-detected).
        let mut existing_uris: HashSet<String> = HashSet::new();
        if let Ok(out_page) = doc.get_object(out_page_id) {
            if let Ok(out_dict) = out_page.as_dict() {
                if let Some(Object::Array(existing)) = dict_get(&doc, out_dict, b"Annots") {
                    for a in existing {
                        if let Some(ad) = as_dict(&doc, a) {
                            if let Some(action) =
                                dict_get(&doc, ad, b"A").and_then(|o| o.as_dict().ok())
                            {
                                if let Some(uri) =
                                    dict_get(&doc, action, b"URI").and_then(text_of)
                                {
                                    existing_uris.insert(uri);
                                }
                            }
                        }
                    }
                }
            }
        }
        let (sw, sh) = page_size(&src, *src_page_id);
        let (ow, oh) = page_size(&doc, out_page_id);
        let (sx, sy) = (ow / sw.max(1.0), oh / sh.max(1.0));
        for annot in &annots {
            let Some(ad) = as_dict(&src, annot) else { continue };
            let is_link = matches!(
                dict_get(&src, ad, b"Subtype"),
                Some(Object::Name(n)) if n == b"Link"
            );
            if !is_link {
                continue;
            }
            let Some(Object::Array(rect)) = dict_get(&src, ad, b"Rect") else {
                continue;
            };
            let nums: Vec<f32> = rect
                .iter()
                .filter_map(|o| match o {
                    Object::Integer(v) => Some(*v as f32),
                    Object::Real(v) => Some(*v),
                    _ => None,
                })
                .collect();
            if nums.len() != 4 {
                continue;
            }
            let mut link = Dictionary::new();
            link.set("Type", Object::Name(b"Annot".to_vec()));
            link.set("Subtype", Object::Name(b"Link".to_vec()));
            link.set(
                "Rect",
                Object::Array(vec![
                    (nums[0] * sx).into(),
                    (nums[1] * sy).into(),
                    (nums[2] * sx).into(),
                    (nums[3] * sy).into(),
                ]),
            );
            link.set(
                "Border",
                Object::Array(vec![0.into(), 0.into(), 0.into()]),
            );
            if let Some(quad) = scaled_nums(dict_get(&src, ad, b"QuadPoints"), sx, sy) {
                link.set("QuadPoints", Object::Array(quad));
            }
            for key in [&b"BS"[..], b"C", b"F", b"H"] {
                if let Some(v) = dict_get(&src, ad, key) {
                    if !matches!(v, Object::Reference(_)) {
                        link.set(String::from_utf8_lossy(key).to_string(), v.clone());
                    }
                }
            }
            let mut placed = false;
            if let Some(action) = dict_get(&src, ad, b"A").and_then(|o| o.as_dict().ok()) {
                if let Some(uri) = dict_get(&src, action, b"URI").and_then(text_of) {
                    if existing_uris.contains(&uri) {
                        continue;
                    }
                    let mut a = Dictionary::new();
                    a.set("S", Object::Name(b"URI".to_vec()));
                    a.set("URI", Object::string_literal(uri.clone()));
                    link.set("A", Object::Dictionary(a));
                    existing_uris.insert(uri);
                    placed = true;
                } else if let Some(dest) = dict_get(&src, action, b"D") {
                    if let Some((page, tail)) =
                        dest_page_and_tail(&src, &src_catalog, dest, &page_index)
                    {
                        if let Some(&target) = out_pages.get(page) {
                            let mut a = Dictionary::new();
                            a.set("S", Object::Name(b"GoTo".to_vec()));
                            a.set("D", Object::Array(dest_array(target, &tail, sx, sy)));
                            link.set("A", Object::Dictionary(a));
                            placed = true;
                        }
                    }
                }
            }
            if !placed {
                if let Some(dest) = dict_get(&src, ad, b"Dest") {
                    if let Some((page, tail)) =
                        dest_page_and_tail(&src, &src_catalog, dest, &page_index)
                    {
                        if let Some(&target) = out_pages.get(page) {
                            link.set(
                                "Dest",
                                Object::Array(dest_array(target, &tail, sx, sy)),
                            );
                            placed = true;
                        }
                    }
                }
            }
            if placed {
                let id = doc.add_object(Object::Dictionary(link));
                append_annot(&mut doc, out_page_id, id);
                report.source_links += 1;
            }
        }
    }

    // ---- other annotations (comments, highlights, stamps...) ----
    // Deep-copied verbatim (appearance streams included), with
    // Rect/QuadPoints scaled to the rebuilt page. Widgets and
    // links were handled above; popups arrive via their parent
    // annotation's /Popup reference.
    for (i, src_page_id) in src_pages.iter().enumerate() {
        let Some(&out_page_id) = out_pages.get(i) else { break };
        let Ok(src_page) = src.get_object(*src_page_id) else { continue };
        let Ok(src_dict) = src_page.as_dict() else { continue };
        let Some(Object::Array(annots)) = dict_get(&src, src_dict, b"Annots") else {
            continue;
        };
        let annots = annots.clone();
        let (sw, sh) = page_size(&src, *src_page_id);
        let (ow, oh) = page_size(&doc, out_page_id);
        let (sx, sy) = (ow / sw.max(1.0), oh / sh.max(1.0));
        for annot in &annots {
            let Some(ad) = as_dict(&src, annot) else { continue };
            let subtype = match dict_get(&src, ad, b"Subtype") {
                Some(Object::Name(n)) => n.clone(),
                _ => continue,
            };
            if subtype == b"Widget" || subtype == b"Link" || subtype == b"Popup" {
                continue;
            }
            let copied = deep.copy(&mut doc, annot);
            let annot_id = match copied {
                Object::Reference(id) => id,
                Object::Dictionary(d) => doc.add_object(Object::Dictionary(d)),
                _ => continue,
            };
            if let Ok(obj) = doc.get_object_mut(annot_id) {
                if let Ok(dict) = obj.as_dict_mut() {
                    dict.set("P", Object::Reference(out_page_id));
                    if let Some(rect) = scaled_nums(dict_get(&src, ad, b"Rect"), sx, sy) {
                        dict.set("Rect", Object::Array(rect));
                    }
                    if let Some(quad) =
                        scaled_nums(dict_get(&src, ad, b"QuadPoints"), sx, sy)
                    {
                        dict.set("QuadPoints", Object::Array(quad));
                    }
                    // Ink vertices and line endpoints scale too.
                    if let Some(Object::Array(lists)) = dict_get(&src, ad, b"InkList") {
                        let scaled: Vec<Object> = lists
                            .iter()
                            .filter_map(|list| scaled_nums(Some(list), sx, sy))
                            .map(Object::Array)
                            .collect();
                        if !scaled.is_empty() {
                            dict.set("InkList", Object::Array(scaled));
                        }
                    }
                    if let Some(line) = scaled_nums(dict_get(&src, ad, b"L"), sx, sy) {
                        dict.set("L", Object::Array(line));
                    }
                    if let Some(vertices) =
                        scaled_nums(dict_get(&src, ad, b"Vertices"), sx, sy)
                    {
                        dict.set("Vertices", Object::Array(vertices));
                    }
                }
            }
            append_annot(&mut doc, out_page_id, annot_id);
            report.annotations += 1;
        }
    }

    // ---- embedded files, page labels, viewer preferences ----
    if let Some(names) = dict_get(&src, &src_catalog, b"Names").and_then(|o| o.as_dict().ok()) {
        if let Some(embedded) = dict_get(&src, names, b"EmbeddedFiles") {
            report.embedded_files = count_name_tree(&src, embedded);
            let copied = deep.copy(&mut doc, &embedded.clone());
            let mut names_dict = Dictionary::new();
            names_dict.set("EmbeddedFiles", copied);
            catalog_updates.push(("Names".to_string(), Object::Dictionary(names_dict)));
        }
    }
    if let Some(af) = dict_get(&src, &src_catalog, b"AF") {
        let copied = deep.copy(&mut doc, &af.clone());
        catalog_updates.push(("AF".to_string(), copied));
    }
    for key in [&b"PageLabels"[..], b"ViewerPreferences", b"PageLayout"] {
        if let Some(v) = dict_get(&src, &src_catalog, key) {
            let copied = deep.copy(&mut doc, &v.clone());
            catalog_updates.push((
                String::from_utf8_lossy(key).to_string(),
                copied,
            ));
        }
    }
    if report.bookmarks == 0 {
        if let Some(mode) = dict_get(&src, &src_catalog, b"PageMode") {
            catalog_updates.push(("PageMode".to_string(), mode.clone()));
        }
    }
    if let Some(open_action) = dict_get(&src, &src_catalog, b"OpenAction") {
        // Destination array or action dict; page references
        // inside are remapped by the deep copy.
        let copied = deep.copy(&mut doc, &open_action.clone());
        catalog_updates.push(("OpenAction".to_string(), copied));
    }

    // ---- catalog updates ----
    if !catalog_updates.is_empty() {
        if let Ok(catalog_id) = doc.trailer.get(b"Root").and_then(|o| match o {
            Object::Reference(id) => Ok(*id),
            _ => Err(lopdf::Error::ObjectNotFound),
        }) {
            if let Ok(obj) = doc.get_object_mut(catalog_id) {
                if let Ok(dict) = obj.as_dict_mut() {
                    for (key, value) in catalog_updates {
                        dict.set(key, value);
                    }
                }
            }
        }
    }

    doc.save(output)
        .map_err(|e| format!("carry-over save failed: {e}"))?;
    Ok(report)
}

fn append_annot(doc: &mut Document, page_id: ObjectId, annot_id: ObjectId) {
    let existing = {
        let Ok(page) = doc.get_object(page_id) else { return };
        let Ok(dict) = page.as_dict() else { return };
        match dict.get(b"Annots") {
            Ok(Object::Array(items)) => items.clone(),
            Ok(Object::Reference(id)) => match doc.get_object(*id) {
                Ok(Object::Array(items)) => items.clone(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    };
    let mut annots = existing;
    annots.push(Object::Reference(annot_id));
    if let Ok(page) = doc.get_object_mut(page_id) {
        if let Ok(dict) = page.as_dict_mut() {
            dict.set("Annots", Object::Array(annots));
        }
    }
}

/// Escape a string for a PDF literal in an appearance stream,
/// encoding to WinAnsi-ish bytes (Latin-1 plus common
/// punctuation). Returns (bytes, fully_encodable).
fn ap_text_bytes(s: &str) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut ok = true;
    for c in s.chars() {
        let b = match c {
            '(' | ')' | '\\' => {
                out.push(b'\\');
                c as u8
            }
            '\n' | '\r' => continue,
            c if (c as u32) < 0x100 => c as u8,
            '\u{2018}' | '\u{2019}' => 0x92,
            '\u{201C}' | '\u{201D}' => 0x94,
            '\u{2013}' => 0x96,
            '\u{2014}' => 0x97,
            '\u{2022}' => 0x95,
            '\u{20AC}' => 0x80,
            _ => {
                ok = false;
                b'?'
            }
        };
        out.push(b);
    }
    (out, ok)
}

/// Parse a DA string for font size and colour operators.
fn parse_da(da: &str) -> (f32, String) {
    let tokens: Vec<&str> = da.split_whitespace().collect();
    let mut size = 0.0f32;
    let mut color = "0 g".to_string();
    for (i, tok) in tokens.iter().enumerate() {
        if *tok == "Tf" && i >= 1 {
            size = tokens[i - 1].parse().unwrap_or(0.0);
        }
        if (*tok == "g" || *tok == "rg" || *tok == "k") && i >= 1 {
            let n = match *tok {
                "g" => 1,
                "rg" => 3,
                _ => 4,
            };
            if i >= n {
                color = tokens[i - n..=i].join(" ");
            }
        }
    }
    (size, color)
}

fn ap_stream(doc: &mut Document, w: f32, h: f32, content: Vec<u8>) -> ObjectId {
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"XObject".to_vec()));
    dict.set("Subtype", Object::Name(b"Form".to_vec()));
    dict.set(
        "BBox",
        Object::Array(vec![0.into(), 0.into(), w.into(), h.into()]),
    );
    let mut helv = Dictionary::new();
    helv.set("Type", Object::Name(b"Font".to_vec()));
    helv.set("Subtype", Object::Name(b"Type1".to_vec()));
    helv.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
    helv.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
    let helv_id = doc.add_object(Object::Dictionary(helv));
    let mut zadb = Dictionary::new();
    zadb.set("Type", Object::Name(b"Font".to_vec()));
    zadb.set("Subtype", Object::Name(b"Type1".to_vec()));
    zadb.set("BaseFont", Object::Name(b"ZapfDingbats".to_vec()));
    let zadb_id = doc.add_object(Object::Dictionary(zadb));
    let mut fonts = Dictionary::new();
    fonts.set("Helv", Object::Reference(helv_id));
    fonts.set("ZaDb", Object::Reference(zadb_id));
    let mut resources = Dictionary::new();
    resources.set("Font", Object::Dictionary(fonts));
    dict.set("Resources", Object::Dictionary(resources));
    doc.add_object(Object::Stream(Stream::new(dict, content)))
}

/// Border/background paint for an appearance, from MK/BS when the
/// source reported them (BG background, BC border colour).
fn ap_frame(merged: &Dictionary, src: &Document, w: f32, h: f32) -> String {
    let color_ops = |obj: Option<&Object>, stroke: bool| -> Option<String> {
        let Some(Object::Array(items)) = obj else {
            return None;
        };
        let nums: Vec<f32> = items
            .iter()
            .filter_map(|o| match o {
                Object::Integer(v) => Some(*v as f32),
                Object::Real(v) => Some(*v),
                _ => None,
            })
            .collect();
        let op = match (nums.len(), stroke) {
            (1, false) => format!("{} g", nums[0]),
            (1, true) => format!("{} G", nums[0]),
            (3, false) => format!("{} {} {} rg", nums[0], nums[1], nums[2]),
            (3, true) => format!("{} {} {} RG", nums[0], nums[1], nums[2]),
            (4, false) => format!("{} {} {} {} k", nums[0], nums[1], nums[2], nums[3]),
            (4, true) => format!("{} {} {} {} K", nums[0], nums[1], nums[2], nums[3]),
            _ => return None,
        };
        Some(op)
    };
    let mk = dict_get(src, merged, b"MK").and_then(|o| o.as_dict().ok());
    let mut s = String::new();
    if let Some(bg) = mk.and_then(|mk| color_ops(dict_get(src, mk, b"BG"), false)) {
        s.push_str(&format!("q {bg} 0 0 {w:.2} {h:.2} re f Q\n"));
    }
    if let Some(bc) = mk.and_then(|mk| color_ops(dict_get(src, mk, b"BC"), true)) {
        let width = dict_get(src, merged, b"BS")
            .and_then(|o| o.as_dict().ok())
            .and_then(|bs| dict_get(src, bs, b"W"))
            .and_then(|o| match o {
                Object::Integer(v) => Some(*v as f32),
                Object::Real(v) => Some(*v),
                _ => None,
            })
            .unwrap_or(1.0);
        let inset = width / 2.0;
        s.push_str(&format!(
            "q {bc} {width:.2} w {inset:.2} {inset:.2} {:.2} {:.2} re S Q\n",
            (w - width).max(0.0),
            (h - width).max(0.0)
        ));
    }
    s
}

/// Generate an appearance stream (AP value) for a widget whose
/// source appearance is absent. Returns (AP object, complete):
/// complete=false when the value could not be fully rendered
/// (non-WinAnsi text), so the caller sets NeedAppearances.
#[allow(clippy::too_many_arguments)]
fn generate_appearance(
    src: &Document,
    doc: &mut Document,
    ft: &[u8],
    merged: &Dictionary,
    w: f32,
    h: f32,
    on_state: &str,
    is_on: bool,
) -> (Object, bool) {
    let frame = ap_frame(merged, src, w, h);
    let ff = match dict_get(src, merged, b"Ff") {
        Some(Object::Integer(v)) => *v,
        _ => 0,
    };
    if ft == b"Btn" {
        let radio = ff & 32768 != 0;
        let pushbutton = ff & 65536 != 0;
        if pushbutton {
            let caption = dict_get(src, merged, b"MK")
                .and_then(|o| o.as_dict().ok())
                .and_then(|mk| dict_get(src, mk, b"CA"))
                .and_then(text_of)
                .unwrap_or_default();
            let (bytes, ok) = ap_text_bytes(&caption);
            let size = (h * 0.5).clamp(6.0, 14.0);
            let text_w = bytes.len() as f32 * size * 0.55;
            let mut content = frame.into_bytes();
            content.extend_from_slice(
                format!(
                    "q BT /Helv {size:.1} Tf 0 g {:.2} {:.2} Td (",
                    ((w - text_w) / 2.0).max(1.0),
                    (h - size) / 2.0 + size * 0.15
                )
                .as_bytes(),
            );
            content.extend_from_slice(&bytes);
            content.extend_from_slice(b") Tj ET Q\n");
            let id = ap_stream(doc, w, h, content);
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(id));
            return (Object::Dictionary(ap), ok);
        }
        // Checkbox / radio: Off and on-state appearances.
        let make = |doc: &mut Document, on: bool| -> ObjectId {
            let mut content = frame.clone().into_bytes();
            if radio {
                let (cx, cy) = (w / 2.0, h / 2.0);
                let r = (w.min(h) / 2.0 - 1.0).max(1.0);
                let k = r * 0.5523;
                content.extend_from_slice(
                    format!(
                        "q 0 G 1 w {:.2} {:.2} m {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                         {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                         {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                         {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c S Q\n",
                        cx + r, cy,
                        cx + r, cy + k, cx + k, cy + r, cx, cy + r,
                        cx - k, cy + r, cx - r, cy + k, cx - r, cy,
                        cx - r, cy - k, cx - k, cy - r, cx, cy - r,
                        cx + k, cy - r, cx + r, cy - k, cx + r, cy,
                    )
                    .as_bytes(),
                );
                if on {
                    let r2 = r * 0.45;
                    let k2 = r2 * 0.5523;
                    content.extend_from_slice(
                        format!(
                            "q 0 g {:.2} {:.2} m {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                             {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                             {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c \
                             {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c f Q\n",
                            cx + r2, cy,
                            cx + r2, cy + k2, cx + k2, cy + r2, cx, cy + r2,
                            cx - k2, cy + r2, cx - r2, cy + k2, cx - r2, cy,
                            cx - r2, cy - k2, cx - k2, cy - r2, cx, cy - r2,
                            cx + k2, cy - r2, cx + r2, cy - k2, cx + r2, cy,
                        )
                        .as_bytes(),
                    );
                }
            } else {
                // Checkbox box (when MK gave no border) + check.
                if frame.is_empty() {
                    content.extend_from_slice(
                        format!("q 0 G 1 w 0.5 0.5 {:.2} {:.2} re S Q\n", w - 1.0, h - 1.0)
                            .as_bytes(),
                    );
                }
                if on {
                    let size = h.min(w) * 0.8;
                    content.extend_from_slice(
                        format!(
                            "q BT /ZaDb {size:.1} Tf 0 g {:.2} {:.2} Td (3) Tj ET Q\n",
                            (w - size * 0.8) / 2.0,
                            (h - size) / 2.0 + size * 0.12
                        )
                        .as_bytes(),
                    );
                }
            }
            ap_stream(doc, w, h, content)
        };
        let off_id = make(doc, false);
        let on_id = make(doc, true);
        let mut normal = Dictionary::new();
        normal.set("Off", Object::Reference(off_id));
        normal.set(on_state.to_string(), Object::Reference(on_id));
        let mut ap = Dictionary::new();
        ap.set("N", Object::Dictionary(normal));
        let _ = is_on;
        return (Object::Dictionary(ap), true);
    }
    if ft == b"Sig" {
        // Empty, bordered, signable. Never a copied signature look.
        let mut content = frame.into_bytes();
        if content.is_empty() {
            content.extend_from_slice(
                format!("q 0.5 G 1 w 0.5 0.5 {:.2} {:.2} re S Q\n", w - 1.0, h - 1.0)
                    .as_bytes(),
            );
        }
        let id = ap_stream(doc, w, h, content);
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(id));
        return (Object::Dictionary(ap), true);
    }
    // Text / choice: render the value.
    let value = match dict_get(src, merged, b"V") {
        Some(Object::String(..)) => dict_get(src, merged, b"V")
            .and_then(text_of)
            .unwrap_or_default(),
        Some(Object::Array(items)) => items
            .first()
            .and_then(text_of)
            .unwrap_or_default(),
        _ => String::new(),
    };
    let value = if ff & 8192 != 0 {
        "*".repeat(value.chars().count())
    } else {
        value
    };
    let da = dict_get(src, merged, b"DA")
        .and_then(text_of)
        .unwrap_or_default();
    let (da_size, da_color) = parse_da(&da);
    let multiline = ff & 4096 != 0;
    let lines: Vec<&str> = if multiline {
        value.lines().collect()
    } else {
        vec![value.as_str()]
    };
    let size = if da_size > 0.0 {
        da_size
    } else if multiline {
        11.0
    } else {
        (h * 0.65).clamp(6.0, 24.0)
    };
    let q = match dict_get(src, merged, b"Q") {
        Some(Object::Integer(v)) => *v,
        _ => 0,
    };
    let mut content = frame.into_bytes();
    let mut complete = true;
    content.extend_from_slice(b"q BT ");
    content.extend_from_slice(format!("/Helv {size:.1} Tf {da_color} ").as_bytes());
    for (i, line) in lines.iter().enumerate() {
        let (bytes, ok) = ap_text_bytes(line);
        complete &= ok;
        let text_w = bytes.len() as f32 * size * 0.52;
        let x = match q {
            1 => ((w - text_w) / 2.0).max(2.0),
            2 => (w - text_w - 2.0).max(2.0),
            _ => 2.0,
        };
        let y = if multiline {
            h - size * 1.2 * (i as f32 + 1.0) + size * 0.25
        } else {
            (h - size) / 2.0 + size * 0.15
        };
        if y < 0.0 {
            break;
        }
        content.extend_from_slice(format!("1 0 0 1 {x:.2} {y:.2} Tm (").as_bytes());
        content.extend_from_slice(&bytes);
        content.extend_from_slice(b") Tj ");
    }
    content.extend_from_slice(b"ET Q\n");
    let id = ap_stream(doc, w, h, content);
    let mut ap = Dictionary::new();
    ap.set("N", Object::Reference(id));
    (Object::Dictionary(ap), complete)
}

/// On-state name for a button widget: the non-Off key of the
/// source AP/N dict, else the AS value, else "Yes".
fn button_on_state(src: &Document, merged: &Dictionary) -> String {
    if let Some(ap) = dict_get(src, merged, b"AP").and_then(|o| o.as_dict().ok()) {
        if let Some(normal) = dict_get(src, ap, b"N").and_then(|o| o.as_dict().ok()) {
            for (key, _) in normal.iter() {
                if key != b"Off" {
                    return String::from_utf8_lossy(key).to_string();
                }
            }
        }
    }
    if let Some(Object::Name(name)) = dict_get(src, merged, b"AS") {
        if name != b"Off" {
            return String::from_utf8_lossy(name).to_string();
        }
    }
    "Yes".to_string()
}

#[allow(clippy::too_many_arguments)]
fn collect_field(
    src: &Document,
    field: &Object,
    inherited: Option<&Dictionary>,
    name_prefix: &str,
    src_pages: &[ObjectId],
    out_pages: &[ObjectId],
    deep: &mut DeepCopy,
    doc: &mut Document,
    field_ids: &mut Vec<Object>,
    report: &mut CarryOver,
    all_have_appearance: &mut bool,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let Some(dict) = as_dict(src, field) else { return };
    // Merge inherited field attributes (FT/T/V/DA/Ff/Opt...).
    let mut merged = inherited.cloned().unwrap_or_default();
    for (k, v) in dict.iter() {
        merged.set(String::from_utf8_lossy(k).to_string(), v.clone());
    }
    let own_name = dict_get(src, dict, b"T")
        .and_then(text_of)
        .unwrap_or_default();
    let full_name = if name_prefix.is_empty() {
        own_name.clone()
    } else if own_name.is_empty() {
        name_prefix.to_string()
    } else {
        format!("{name_prefix}.{own_name}")
    };
    let kids: Vec<Object> = match dict_get(src, dict, b"Kids") {
        Some(Object::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let has_rect = dict_get(src, dict, b"Rect").is_some();
    let kids_are_widgets = !kids.is_empty()
        && kids.iter().all(|kid| {
            as_dict(src, kid)
                .map(|kd| {
                    matches!(
                        dict_get(src, kd, b"Subtype"),
                        Some(Object::Name(n)) if n == b"Widget"
                    ) || dict_get(src, kd, b"Rect").is_some()
                })
                .unwrap_or(false)
        });
    if !kids.is_empty() && !has_rect && !kids_are_widgets {
        // Subfield container: recurse with inherited attributes
        // and the dotted name prefix.
        for kid in &kids {
            collect_field(
                src,
                kid,
                Some(&merged),
                &full_name,
                src_pages,
                out_pages,
                deep,
                doc,
                field_ids,
                report,
                all_have_appearance,
                depth + 1,
            );
        }
        return;
    }
    let ft = match dict_get(src, &merged, b"FT") {
        Some(Object::Name(n)) => n.clone(),
        _ => b"Tx".to_vec(),
    };
    if kids_are_widgets && !has_rect {
        // One field, several widgets (radio group, multi-widget
        // text/choice): a parent field object holding the field
        // attributes, widget kids holding rect/appearance. This
        // keeps radio exclusivity and one value for the group.
        let parent_id = doc.new_object_id();
        let mut parent = Dictionary::new();
        parent.set("FT", Object::Name(ft.clone()));
        if !full_name.is_empty() {
            parent.set("T", pdf_text(&full_name));
        }
        copy_field_attrs(src, &merged, &mut parent, deep, doc, &ft, report);
        let mut kid_ids = Vec::new();
        for kid in &kids {
            if let Some(widget_id) = make_widget(
                src,
                kid,
                &merged,
                &ft,
                Some(parent_id),
                src_pages,
                out_pages,
                deep,
                doc,
                report,
                all_have_appearance,
            ) {
                kid_ids.push(Object::Reference(widget_id));
            }
        }
        parent.set("Kids", Object::Array(kid_ids));
        doc.objects.insert(parent_id, Object::Dictionary(parent));
        field_ids.push(Object::Reference(parent_id));
        report.form_fields += 1;
        return;
    }
    // Single widget field (the common case): field + widget in
    // one dictionary.
    if let Some(widget_id) = make_widget(
        src,
        field,
        &merged,
        &ft,
        None,
        src_pages,
        out_pages,
        deep,
        doc,
        report,
        all_have_appearance,
    ) {
        // Stamp the full dotted name on the merged widget.
        if !full_name.is_empty() {
            if let Ok(obj) = doc.get_object_mut(widget_id) {
                if let Ok(d) = obj.as_dict_mut() {
                    d.set("T", pdf_text(&full_name));
                }
            }
        }
        field_ids.push(Object::Reference(widget_id));
        report.form_fields += 1;
    }
    // Widget kids of a field-with-rect are rare; recurse anyway.
    for kid in &kids {
        collect_field(
            src,
            kid,
            Some(&merged),
            &full_name,
            src_pages,
            out_pages,
            deep,
            doc,
            field_ids,
            report,
            all_have_appearance,
            depth + 1,
        );
    }
}

/// Field-level attributes copied onto a field/widget dictionary:
/// value (except a cryptographic signature), default value,
/// flags, DA/Q/MaxLen/Opt/I/TI, TU, and deep-copied AA/MK/BS.
/// Counts signature fields and dropped signatures in the report.
fn copy_field_attrs(
    src: &Document,
    merged: &Dictionary,
    out: &mut Dictionary,
    deep: &mut DeepCopy,
    doc: &mut Document,
    ft: &[u8],
    report: &mut CarryOver,
) {
    for key in [
        &b"TU"[..],
        b"TM",
        b"DA",
        b"Ff",
        b"Opt",
        b"MaxLen",
        b"Q",
        b"DV",
        b"I",
        b"TI",
    ] {
        if let Some(v) = dict_get(src, merged, key) {
            if !matches!(v, Object::Reference(_)) {
                out.set(String::from_utf8_lossy(key).to_string(), v.clone());
            }
        }
    }
    for key in [&b"AA"[..], b"MK", b"BS"] {
        if let Some(v) = dict_get(src, merged, key) {
            let copied = deep.copy(doc, &v.clone());
            out.set(String::from_utf8_lossy(key).to_string(), copied);
        }
    }
    if ft == b"Sig" {
        report.signature_fields += 1;
        let signed = dict_get(src, merged, b"V")
            .and_then(|o| o.as_dict().ok())
            .map(|sig| dict_get(src, sig, b"Contents").is_some())
            .unwrap_or(false);
        if signed {
            // The signature's ByteRange covers the original file;
            // carrying it would produce an invalid signature.
            // The field is recreated unsigned and signable.
            report.signatures_not_carried += 1;
        }
        // Lock / SV (signature seed) carry over when present.
        for key in [&b"Lock"[..], b"SV"] {
            if let Some(v) = dict_get(src, merged, key) {
                let copied = deep.copy(doc, &v.clone());
                out.set(String::from_utf8_lossy(key).to_string(), copied);
            }
        }
        return;
    }
    if let Some(v) = dict_get(src, merged, b"V") {
        match v {
            Object::String(..) | Object::Name(_) | Object::Integer(_) | Object::Real(_)
            | Object::Boolean(_) => {
                out.set("V", v.clone());
            }
            Object::Array(items)
                if items.iter().all(|i| matches!(i, Object::String(..))) =>
            {
                out.set("V", v.clone());
            }
            _ => {}
        }
    }
}

/// Build one widget annotation (merged with field attributes
/// when `parent` is None) and append it to its page.
#[allow(clippy::too_many_arguments)]
fn make_widget(
    src: &Document,
    field: &Object,
    merged: &Dictionary,
    ft: &[u8],
    parent: Option<ObjectId>,
    src_pages: &[ObjectId],
    out_pages: &[ObjectId],
    deep: &mut DeepCopy,
    doc: &mut Document,
    report: &mut CarryOver,
    all_have_appearance: &mut bool,
) -> Option<ObjectId> {
    let dict = as_dict(src, field)?;
    // Widget-level merged view: field attrs + this widget's own.
    let mut view = merged.clone();
    for (k, v) in dict.iter() {
        view.set(String::from_utf8_lossy(k).to_string(), v.clone());
    }
    let mut out = Dictionary::new();
    out.set("Type", Object::Name(b"Annot".to_vec()));
    out.set("Subtype", Object::Name(b"Widget".to_vec()));
    if let Some(parent_id) = parent {
        out.set("Parent", Object::Reference(parent_id));
    } else {
        out.set("FT", Object::Name(ft.to_vec()));
        copy_field_attrs(src, &view, &mut out, deep, doc, ft, report);
    }
    // Widget-level flags/border.
    for key in [&b"F"[..], b"Border"] {
        if let Some(v) = dict_get(src, &view, key) {
            if !matches!(v, Object::Reference(_)) {
                out.set(String::from_utf8_lossy(key).to_string(), v.clone());
            }
        }
    }
    if parent.is_some() {
        // Appearance-related widget attrs still live on the kid.
        for key in [&b"MK"[..], b"BS", b"AA"] {
            if let Some(v) = dict_get(src, dict, key) {
                let copied = deep.copy(doc, &v.clone());
                out.set(String::from_utf8_lossy(key).to_string(), copied);
            }
        }
    }
    // Page: widget /P reference, else first page.
    let src_page_idx = match view.get(b"P") {
        Ok(Object::Reference(id)) => src_pages.iter().position(|p| p == id).unwrap_or(0),
        _ => 0,
    };
    let out_page = out_pages.get(src_page_idx).cloned().unwrap_or((0, 0));
    out.set("P", Object::Reference(out_page));
    let rect_nums: Vec<f32> = match dict_get(src, &view, b"Rect") {
        Some(Object::Array(items)) => items
            .iter()
            .filter_map(|o| match o {
                Object::Integer(v) => Some(*v as f32),
                Object::Real(v) => Some(*v),
                _ => None,
            })
            .collect(),
        _ => vec![0.0, 0.0, 0.0, 0.0],
    };
    let (sw, sh) = src_pages
        .get(src_page_idx)
        .map(|id| page_size(src, *id))
        .unwrap_or((612.0, 792.0));
    let (ow, oh) = page_size(doc, out_page);
    let (sx, sy) = (ow / sw.max(1.0), oh / sh.max(1.0));
    let rect = if rect_nums.len() == 4 {
        vec![
            rect_nums[0] * sx,
            rect_nums[1] * sy,
            rect_nums[2] * sx,
            rect_nums[3] * sy,
        ]
    } else {
        vec![0.0, 0.0, 0.0, 0.0]
    };
    out.set(
        "Rect",
        Object::Array(rect.iter().map(|v| Object::Real(*v)).collect()),
    );
    let (w, h) = ((rect[2] - rect[0]).abs(), (rect[3] - rect[1]).abs());
    // Appearance: carry the source AP verbatim (deep copy) when
    // present — except signature appearances, which would fake a
    // signature — else generate one from the value/state.
    let on_state = button_on_state(src, &view);
    let is_on = matches!(
        dict_get(src, &view, b"AS"),
        Some(Object::Name(n)) if n != b"Off"
    );
    if let Some(Object::Name(as_state)) = dict_get(src, &view, b"AS") {
        out.set("AS", Object::Name(as_state.clone()));
    } else if ft == b"Btn" {
        out.set(
            "AS",
            Object::Name(if is_on {
                on_state.clone().into_bytes()
            } else {
                b"Off".to_vec()
            }),
        );
    }
    let source_ap = if ft == b"Sig" {
        None
    } else {
        dict_get(src, dict, b"AP").cloned()
    };
    match source_ap {
        Some(ap) => {
            let copied = deep.copy(doc, &ap);
            out.set("AP", copied);
        }
        None => {
            let (ap, complete) =
                generate_appearance(src, doc, ft, &view, w.max(1.0), h.max(1.0), &on_state, is_on);
            if !complete {
                *all_have_appearance = false;
            }
            out.set("AP", ap);
        }
    }
    let id = doc.add_object(Object::Dictionary(out));
    append_annot(doc, out_page, id);
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pdf(path: &Path, with_structure: bool) {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let mut page_ids = Vec::new();
        for _ in 0..2 {
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(pages_id));
            page.set(
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            );
            page_ids.push(doc.add_object(Object::Dictionary(page)));
        }
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set(
            "Kids",
            Object::Array(page_ids.iter().map(|id| Object::Reference(*id)).collect()),
        );
        pages.set("Count", Object::Integer(2));
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        if with_structure {
            // Bookmark to page 2.
            let outlines_id = doc.new_object_id();
            let mut item = Dictionary::new();
            item.set("Title", pdf_text("Chapter 2"));
            item.set("Parent", Object::Reference(outlines_id));
            item.set(
                "Dest",
                Object::Array(vec![
                    Object::Reference(page_ids[1]),
                    Object::Name(b"XYZ".to_vec()),
                    Object::Null,
                    Object::Null,
                    Object::Null,
                ]),
            );
            let item_id = doc.add_object(Object::Dictionary(item));
            let mut outlines = Dictionary::new();
            outlines.set("Type", Object::Name(b"Outlines".to_vec()));
            outlines.set("First", Object::Reference(item_id));
            outlines.set("Last", Object::Reference(item_id));
            outlines.set("Count", Object::Integer(1));
            doc.objects.insert(outlines_id, Object::Dictionary(outlines));
            catalog.set("Outlines", Object::Reference(outlines_id));
            // Text form field on page 1 with a value.
            let mut field = Dictionary::new();
            field.set("Type", Object::Name(b"Annot".to_vec()));
            field.set("Subtype", Object::Name(b"Widget".to_vec()));
            field.set("FT", Object::Name(b"Tx".to_vec()));
            field.set("T", Object::string_literal("serial"));
            field.set("V", Object::string_literal("ABC-123"));
            field.set("P", Object::Reference(page_ids[0]));
            field.set(
                "Rect",
                Object::Array(vec![72.into(), 700.into(), 300.into(), 724.into()]),
            );
            let field_id = doc.add_object(Object::Dictionary(field));
            let mut acro = Dictionary::new();
            acro.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
            let acro_id = doc.add_object(Object::Dictionary(acro));
            catalog.set("AcroForm", Object::Reference(acro_id));
            // Link annotation on page 1.
            let mut action = Dictionary::new();
            action.set("S", Object::Name(b"URI".to_vec()));
            action.set("URI", Object::string_literal("https://example.com/src"));
            let mut link = Dictionary::new();
            link.set("Type", Object::Name(b"Annot".to_vec()));
            link.set("Subtype", Object::Name(b"Link".to_vec()));
            link.set(
                "Rect",
                Object::Array(vec![72.into(), 650.into(), 300.into(), 670.into()]),
            );
            link.set("A", Object::Dictionary(action));
            let link_id = doc.add_object(Object::Dictionary(link));
            if let Ok(page) = doc.get_object_mut(page_ids[0]) {
                if let Ok(d) = page.as_dict_mut() {
                    d.set(
                        "Annots",
                        Object::Array(vec![
                            Object::Reference(field_id),
                            Object::Reference(link_id),
                        ]),
                    );
                }
            }
            // Metadata.
            let mut info = Dictionary::new();
            info.set("Title", pdf_text("Widget Manual"));
            info.set("Author", pdf_text("Acme"));
            info.set("Keywords", pdf_text("widget, manual"));
            let info_id = doc.add_object(Object::Dictionary(info));
            doc.trailer.set("Info", Object::Reference(info_id));
        }
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        doc.save(path).unwrap();
    }

    #[test]
    fn carries_metadata_bookmarks_fields_and_links() {
        let dir = std::env::temp_dir().join("papertrail-carryover-test");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.pdf");
        let out = dir.join("out.pdf");
        make_pdf(&src, true);
        make_pdf(&out, false);
        let report = apply_carryover(&src, &out).unwrap();
        assert_eq!(report.bookmarks, 1);
        assert_eq!(report.form_fields, 1);
        assert_eq!(report.source_links, 1);
        assert!(report.metadata_fields >= 3);
        let bytes = String::from_utf8_lossy(&std::fs::read(&out).unwrap()).to_string();
        assert!(bytes.contains("AcroForm"));
        // Field name is UTF-16BE hex; value stays a literal.
        assert!(bytes.contains("ABC-123"));
        assert!(bytes.contains("https://example.com/src"));
        assert!(bytes.contains("Outlines"));
        // Still a loadable 2-page PDF.
        assert_eq!(Document::load(&out).unwrap().get_pages().len(), 2);
        // Appearance generated for the text field; no
        // NeedAppearances regeneration needed.
        assert!(bytes.contains("NeedAppearances false"), "AP present: {bytes:.200}");
    }

    #[test]
    fn carries_signature_checkbox_radio_annotation_and_embedded() {
        let dir = std::env::temp_dir().join("papertrail-carryover-rich-test");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.pdf");
        let out = dir.join("out.pdf");
        // Source with structure, built by hand.
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set(
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
        );
        let page_id = doc.add_object(Object::Dictionary(page));
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        pages.set("Count", Object::Integer(1));
        doc.objects.insert(pages_id, Object::Dictionary(pages));

        let widget = |doc: &mut Document,
                      ft: &[u8],
                      name: &str,
                      rect: [i64; 4],
                      extra: Vec<(&str, Object)>|
         -> ObjectId {
            let mut f = Dictionary::new();
            f.set("Type", Object::Name(b"Annot".to_vec()));
            f.set("Subtype", Object::Name(b"Widget".to_vec()));
            f.set("FT", Object::Name(ft.to_vec()));
            f.set("T", Object::string_literal(name));
            f.set("P", Object::Reference(page_id));
            f.set(
                "Rect",
                Object::Array(rect.iter().map(|v| Object::Integer(*v)).collect()),
            );
            for (k, v) in extra {
                f.set(k, v);
            }
            doc.add_object(Object::Dictionary(f))
        };
        // Signed signature field.
        let mut sig_dict = Dictionary::new();
        sig_dict.set("Type", Object::Name(b"Sig".to_vec()));
        sig_dict.set("Filter", Object::Name(b"Adobe.PPKLite".to_vec()));
        sig_dict.set(
            "ByteRange",
            Object::Array(vec![0.into(), 100.into(), 200.into(), 300.into()]),
        );
        sig_dict.set("Contents", Object::string_literal("deadbeef"));
        let sig_id = widget(
            &mut doc,
            b"Sig",
            "approval",
            [72, 100, 300, 150],
            vec![("V", Object::Dictionary(sig_dict))],
        );
        // Checked checkbox.
        let check_id = widget(
            &mut doc,
            b"Btn",
            "agree",
            [72, 200, 92, 220],
            vec![
                ("V", Object::Name(b"Yes".to_vec())),
                ("AS", Object::Name(b"Yes".to_vec())),
            ],
        );
        // Radio group: parent field with two widget kids.
        let radio_parent_id = doc.new_object_id();
        let mut kid_ids = Vec::new();
        for (i, rect) in [[72, 300, 92, 320], [72, 330, 92, 350]].iter().enumerate() {
            let mut kid = Dictionary::new();
            kid.set("Type", Object::Name(b"Annot".to_vec()));
            kid.set("Subtype", Object::Name(b"Widget".to_vec()));
            kid.set("Parent", Object::Reference(radio_parent_id));
            kid.set("P", Object::Reference(page_id));
            kid.set(
                "Rect",
                Object::Array(rect.iter().map(|v| Object::Integer(*v)).collect()),
            );
            kid.set(
                "AS",
                Object::Name(if i == 0 { b"ChoiceA".to_vec() } else { b"Off".to_vec() }),
            );
            kid_ids.push(doc.add_object(Object::Dictionary(kid)));
        }
        let mut radio = Dictionary::new();
        radio.set("FT", Object::Name(b"Btn".to_vec()));
        radio.set("T", Object::string_literal("size"));
        radio.set("Ff", Object::Integer(32768));
        radio.set("V", Object::Name(b"ChoiceA".to_vec()));
        radio.set(
            "Kids",
            Object::Array(kid_ids.iter().map(|id| Object::Reference(*id)).collect()),
        );
        doc.objects
            .insert(radio_parent_id, Object::Dictionary(radio));
        // Highlight annotation with quadpoints.
        let mut hl = Dictionary::new();
        hl.set("Type", Object::Name(b"Annot".to_vec()));
        hl.set("Subtype", Object::Name(b"Highlight".to_vec()));
        hl.set("P", Object::Reference(page_id));
        hl.set(
            "Rect",
            Object::Array(vec![72.into(), 400.into(), 300.into(), 420.into()]),
        );
        hl.set(
            "QuadPoints",
            Object::Array(vec![
                72.into(), 420.into(), 300.into(), 420.into(),
                72.into(), 400.into(), 300.into(), 400.into(),
            ]),
        );
        hl.set(
            "C",
            Object::Array(vec![1.into(), 1.into(), 0.into()]),
        );
        hl.set("Contents", Object::string_literal("important"));
        let hl_id = doc.add_object(Object::Dictionary(hl));
        // Page annots.
        if let Ok(obj) = doc.get_object_mut(page_id) {
            if let Ok(d) = obj.as_dict_mut() {
                d.set(
                    "Annots",
                    Object::Array(vec![
                        Object::Reference(sig_id),
                        Object::Reference(check_id),
                        Object::Reference(kid_ids[0]),
                        Object::Reference(kid_ids[1]),
                        Object::Reference(hl_id),
                    ]),
                );
            }
        }
        // Embedded file.
        let mut ef_stream_dict = Dictionary::new();
        ef_stream_dict.set("Type", Object::Name(b"EmbeddedFile".to_vec()));
        let ef_id = doc.add_object(Object::Stream(Stream::new(
            ef_stream_dict,
            b"hello attachment".to_vec(),
        )));
        let mut ef = Dictionary::new();
        ef.set("F", Object::Reference(ef_id));
        let mut filespec = Dictionary::new();
        filespec.set("Type", Object::Name(b"Filespec".to_vec()));
        filespec.set("F", Object::string_literal("notes.txt"));
        filespec.set("EF", Object::Dictionary(ef));
        let filespec_id = doc.add_object(Object::Dictionary(filespec));
        let mut embedded = Dictionary::new();
        embedded.set(
            "Names",
            Object::Array(vec![
                Object::string_literal("notes.txt"),
                Object::Reference(filespec_id),
            ]),
        );
        let mut names = Dictionary::new();
        names.set("EmbeddedFiles", Object::Dictionary(embedded));
        // Bookmark with a destination y.
        let outlines_id = doc.new_object_id();
        let mut item = Dictionary::new();
        item.set("Title", pdf_text("Middle"));
        item.set("Parent", Object::Reference(outlines_id));
        item.set(
            "Dest",
            Object::Array(vec![
                Object::Reference(page_id),
                Object::Name(b"XYZ".to_vec()),
                Object::Integer(72),
                Object::Integer(400),
                Object::Null,
            ]),
        );
        let item_id = doc.add_object(Object::Dictionary(item));
        let mut outlines = Dictionary::new();
        outlines.set("Type", Object::Name(b"Outlines".to_vec()));
        outlines.set("First", Object::Reference(item_id));
        outlines.set("Last", Object::Reference(item_id));
        outlines.set("Count", Object::Integer(1));
        doc.objects.insert(outlines_id, Object::Dictionary(outlines));

        let mut acro = Dictionary::new();
        acro.set(
            "Fields",
            Object::Array(vec![
                Object::Reference(sig_id),
                Object::Reference(check_id),
                Object::Reference(radio_parent_id),
            ]),
        );
        let acro_id = doc.add_object(Object::Dictionary(acro));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        catalog.set("AcroForm", Object::Reference(acro_id));
        catalog.set("Names", Object::Dictionary(names));
        catalog.set("Outlines", Object::Reference(outlines_id));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        doc.save(&src).unwrap();
        make_pdf(&out, false);
        // make_pdf makes 2 pages; source has 1 — carryover maps
        // page 1 and ignores the extra output page.
        let report = apply_carryover(&src, &out).unwrap();
        assert_eq!(report.signature_fields, 1);
        assert_eq!(report.signatures_not_carried, 1);
        assert_eq!(report.form_fields, 3, "sig + checkbox + radio group");
        assert_eq!(report.annotations, 1, "highlight");
        assert_eq!(report.embedded_files, 1);
        assert_eq!(report.bookmarks, 1);
        let bytes = String::from_utf8_lossy(&std::fs::read(&out).unwrap()).to_string();
        assert!(bytes.contains("/Sig"), "real signature field type");
        assert!(bytes.contains("SigFlags"), "sig flags");
        assert!(!bytes.contains("deadbeef"), "signature bytes not carried");
        assert!(!bytes.contains("ByteRange"), "no fake signature");
        assert!(bytes.contains("Highlight"), "annotation carried");
        assert!(bytes.contains("QuadPoints"), "quadpoints carried");
        assert!(bytes.contains("notes.txt"), "embedded file carried");
        assert!(bytes.contains("hello attachment"), "attachment bytes");
        assert!(bytes.contains("ChoiceA"), "radio value/on-state");
        // Bookmark destination y=400 preserved (scaled 1:1).
        assert!(bytes.contains("400"), "bookmark dest y");
        assert_eq!(Document::load(&out).unwrap().get_pages().len(), 2);
    }
}

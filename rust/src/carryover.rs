//! Carry-over of document structure the facsimile rebuild cannot
//! see in pixels: PDF metadata (Info dict + XMP), bookmarks
//! (outline tree), AcroForm fields (text/button/choice, with
//! values), and source link annotations not already recreated
//! from vision text. Applied with lopdf to the rebuilt PDF
//! before verification; page count/order are unchanged by the
//! rebuild, so destinations map 1:1 (rects are scaled when
//! geometry correction changed a page size).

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

// ------------------------------------------------------------ bookmarks

struct Bookmark {
    title: String,
    page: usize,
    children: Vec<Bookmark>,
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
        let page = dest
            .as_ref()
            .and_then(|d| dest_page_index(src, catalog, d, page_index))
            .unwrap_or(0);
        let children = read_bookmarks(
            src,
            dict.get(b"First").ok(),
            catalog,
            page_index,
            depth + 1,
        );
        if !title.is_empty() {
            out.push(Bookmark { title, page, children });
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
) -> (Option<ObjectId>, Option<ObjectId>) {
    let mut ids = Vec::new();
    for item in items {
        let page_id = page_ids
            .get(item.page.min(page_ids.len().saturating_sub(1)))
            .cloned()
            .unwrap_or((0, 0));
        let mut dict = Dictionary::new();
        dict.set("Title", pdf_text(&item.title));
        dict.set("Parent", Object::Reference(parent));
        dict.set(
            "Dest",
            Object::Array(vec![
                Object::Reference(page_id),
                Object::Name(b"XYZ".to_vec()),
                Object::Null,
                Object::Null,
                Object::Null,
            ]),
        );
        ids.push(doc.add_object(Object::Dictionary(dict)));
    }
    for (i, item) in items.iter().enumerate() {
        let id = ids[i];
        let (first, last) = if item.children.is_empty() {
            (None, None)
        } else {
            write_bookmarks(doc, &item.children, id, page_ids)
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
                    dict.set("Count", Object::Integer(count_bookmarks(&item.children) as i64));
                }
            }
        }
    }
    (ids.first().cloned(), ids.last().cloned())
}

// ------------------------------------------------------------ main entry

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
        let (first, last) = write_bookmarks(&mut doc, &bookmarks, root_id, &out_pages);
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
    if let Some(acro) = dict_get(&src, &src_catalog, b"AcroForm").and_then(|o| o.as_dict().ok()) {
        if let Some(Object::Array(fields)) = dict_get(&src, acro, b"Fields") {
            let fields = fields.clone();
            for field in &fields {
                collect_field(
                    &src,
                    field,
                    None,
                    &src_pages,
                    &out_pages,
                    &mut doc,
                    &mut field_ids,
                    &mut report,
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
        let mut fonts = Dictionary::new();
        fonts.set("Helv", Object::Reference(helv_id));
        let mut dr = Dictionary::new();
        dr.set("Font", Object::Dictionary(fonts));
        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(field_ids));
        acro.set("NeedAppearances", Object::Boolean(true));
        acro.set("DA", Object::string_literal("/Helv 0 Tf 0 g"));
        acro.set("DR", Object::Dictionary(dr));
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
                    if let Some(page) = dest_page_index(&src, &src_catalog, dest, &page_index) {
                        if let Some(&target) = out_pages.get(page) {
                            let mut a = Dictionary::new();
                            a.set("S", Object::Name(b"GoTo".to_vec()));
                            a.set(
                                "D",
                                Object::Array(vec![
                                    Object::Reference(target),
                                    Object::Name(b"XYZ".to_vec()),
                                    Object::Null,
                                    Object::Null,
                                    Object::Null,
                                ]),
                            );
                            link.set("A", Object::Dictionary(a));
                            placed = true;
                        }
                    }
                }
            }
            if !placed {
                if let Some(dest) = dict_get(&src, ad, b"Dest") {
                    if let Some(page) = dest_page_index(&src, &src_catalog, dest, &page_index) {
                        if let Some(&target) = out_pages.get(page) {
                            link.set(
                                "Dest",
                                Object::Array(vec![
                                    Object::Reference(target),
                                    Object::Name(b"XYZ".to_vec()),
                                    Object::Null,
                                    Object::Null,
                                    Object::Null,
                                ]),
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

#[allow(clippy::too_many_arguments)]
fn collect_field(
    src: &Document,
    field: &Object,
    inherited: Option<&Dictionary>,
    src_pages: &[ObjectId],
    out_pages: &[ObjectId],
    doc: &mut Document,
    field_ids: &mut Vec<Object>,
    report: &mut CarryOver,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let Some(dict) = as_dict(src, field) else { return };
    // Merge inherited field attributes (FT/T/V/DA/Ff/Opt).
    let mut merged = inherited.cloned().unwrap_or_default();
    for (k, v) in dict.iter() {
        merged.set(String::from_utf8_lossy(k).to_string(), v.clone());
    }
    let kids: Vec<Object> = match dict_get(src, dict, b"Kids") {
        Some(Object::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let has_rect = dict_get(src, dict, b"Rect").is_some();
    let is_widget = matches!(
        dict_get(src, dict, b"Subtype"),
        Some(Object::Name(n)) if n == b"Widget"
    );
    if !kids.is_empty() && !has_rect {
        for kid in &kids {
            collect_field(
                src,
                kid,
                Some(&merged),
                src_pages,
                out_pages,
                doc,
                field_ids,
                report,
                depth + 1,
            );
        }
        return;
    }
    if !has_rect && !is_widget {
        // Field without a widget: still carry it (value-only field)
        // on page 1 with a zero rect so data is not lost.
    }
    let ft = match dict_get(src, &merged, b"FT") {
        Some(Object::Name(n)) => n.clone(),
        _ => b"Tx".to_vec(),
    };
    let mut out = Dictionary::new();
    out.set("Type", Object::Name(b"Annot".to_vec()));
    out.set("Subtype", Object::Name(b"Widget".to_vec()));
    // Signature fields cannot be recreated unsigned; carry as a
    // button so the field name/position survive.
    out.set(
        "FT",
        Object::Name(if ft == b"Sig" { b"Btn".to_vec() } else { ft }),
    );
    for key in [&b"T"[..], b"TU", b"DA", b"Ff", b"Opt", b"MaxLen", b"Q"] {
        if let Some(v) = dict_get(src, &merged, key) {
            if !matches!(v, Object::Reference(_)) {
                out.set(String::from_utf8_lossy(key).to_string(), v.clone());
            }
        }
    }
    if let Some(v) = dict_get(src, &merged, b"V") {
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
    if let Some(as_state) = dict_get(src, &merged, b"AS") {
        if matches!(as_state, Object::Name(_)) {
            out.set("AS", as_state.clone());
        }
    }
    // Page: widget /P reference, else first page.
    let src_page_idx = match merged.get(b"P") {
        Ok(Object::Reference(id)) => src_pages.iter().position(|p| p == id).unwrap_or(0),
        _ => 0,
    };
    let out_page = out_pages.get(src_page_idx).cloned().unwrap_or((0, 0));
    out.set("P", Object::Reference(out_page));
    let rect_nums: Vec<f32> = match dict_get(src, &merged, b"Rect") {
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
            (rect_nums[0] * sx).into(),
            (rect_nums[1] * sy).into(),
            (rect_nums[2] * sx).into(),
            (rect_nums[3] * sy).into(),
        ]
    } else {
        vec![0.into(), 0.into(), 0.into(), 0.into()]
    };
    out.set("Rect", Object::Array(rect));
    let id = doc.add_object(Object::Dictionary(out));
    append_annot(doc, out_page, id);
    field_ids.push(Object::Reference(id));
    report.form_fields += 1;
    // Widget kids of a field-with-rect are rare; recurse anyway.
    for kid in &kids {
        collect_field(
            src,
            kid,
            Some(&merged),
            src_pages,
            out_pages,
            doc,
            field_ids,
            report,
            depth + 1,
        );
    }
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
        assert!(bytes.contains("serial"));
        assert!(bytes.contains("ABC-123"));
        assert!(bytes.contains("https://example.com/src"));
        assert!(bytes.contains("Outlines"));
        // Still a loadable 2-page PDF.
        assert_eq!(Document::load(&out).unwrap().get_pages().len(), 2);
    }
}

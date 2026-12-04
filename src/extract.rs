//! 从内容流里抽出可点选的元素: 文字, 图片, 表单, 以及会在多页重复的路径.
//!
//! 整页大的 Form 会拆开往下看. 小的 Form (常见的水印图章) 整块当成一个元素.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};

use lopdf::{
    content::{Content, Operation},
    Dictionary, Document, Object, ObjectId, Stream,
};

use crate::geom::{self, apply, concat, Rect, IDENTITY};
use crate::model::{Edit, EditMode, Elem, ElemKind, PageGeom, StreamKey};

struct Raw {
    kind: ElemKind,
    content: String,
    preview: String,
    bounds: Rect,
    edits: Vec<Edit>,
    baseline: f32,
    dir_x: f32,
    dir_y: f32,
    font_size: f32,
}

struct PathRec {
    page: u32,
    content: String,
    bounds: Rect,
    nx: f32,
    ny: f32,
    nw: f32,
    nh: f32,
    edit: Edit,
}

pub struct Extracted {
    pub pages: Vec<PageGeom>,
    pub elements: Vec<Elem>,
}

pub fn extract(doc: &Document) -> Result<Extracted, String> {
    extract_with(doc, true)
}

/// 点选的指纹里没有路径时, 不收集路径. 乐谱里的音符路径很多, 跳过能少做一大截.
pub fn extract_for(doc: &Document, marks: &[crate::model::Fingerprint]) -> Result<Extracted, String> {
    let record_paths = marks.iter().any(|mark| mark.kind == "path");
    extract_with(doc, record_paths)
}

pub(crate) fn extract_with(doc: &Document, record_paths: bool) -> Result<Extracted, String> {
    let pages = doc.get_pages();
    let mut page_geoms = Vec::with_capacity(pages.len());
    let mut elements = Vec::new();
    let mut paths = Vec::new();
    for (number, page_id) in pages {
        let page_index = number.saturating_sub(1);
        let frame = page_frame(doc, page_id);
        page_geoms.push(PageGeom {
            width: frame.display_w,
            height: frame.display_h,
        });
        let mut raw = Vec::new();
        let resources = page_resource_dicts(doc, page_id);
        let ids = doc.get_page_contents(page_id);
        if ids.len() == 1 {
            if let Some(ops) = decode_stream(doc, ids[0]) {
                interpret(
                    doc,
                    &ops,
                    &resources,
                    IDENTITY,
                    StreamKey::Stream(ids[0].0, ids[0].1),
                    &frame,
                    page_index,
                    0,
                    record_paths,
                    &mut HashSet::new(),
                    &mut raw,
                    &mut paths,
                );
            }
        } else if let Ok(bytes) = doc.get_page_content(page_id) {
            if let Ok(content) = Content::decode(&bytes) {
                interpret(
                    doc,
                    &content.operations,
                    &resources,
                    IDENTITY,
                    StreamKey::Page(page_id.0, page_id.1),
                    &frame,
                    page_index,
                    0,
                    record_paths,
                    &mut HashSet::new(),
                    &mut raw,
                    &mut paths,
                );
            }
        }
        for item in merge_text(raw) {
            push_elem(&mut elements, page_index, &frame, item);
        }
    }
    keep_repeated_paths(&mut elements, paths);
    for (i, elem) in elements.iter_mut().enumerate() {
        elem.id = (i as u64) + 1;
    }
    Ok(Extracted {
        pages: page_geoms,
        elements,
    })
}

fn push_elem(out: &mut Vec<Elem>, page: u32, frame: &Frame, raw: Raw) {
    let (nx, ny, nw, nh) = norm(frame, raw.bounds);
    out.push(Elem {
        id: 0,
        page,
        kind: raw.kind,
        content: raw.content,
        preview: raw.preview,
        x: raw.bounds.x,
        y: raw.bounds.y,
        w: raw.bounds.w,
        h: raw.bounds.h,
        nx,
        ny,
        nw,
        nh,
        edits: raw.edits,
    });
}

fn keep_repeated_paths(out: &mut Vec<Elem>, paths: Vec<PathRec>) {
    let mut seen: HashMap<(String, i32, i32), HashSet<u32>> = HashMap::new();
    for path in &paths {
        let bucket = ((path.nx / 0.008).round() as i32, (path.ny / 0.008).round() as i32);
        seen.entry((path.content.clone(), bucket.0, bucket.1))
            .or_default()
            .insert(path.page);
    }
    for path in paths {
        let bucket = ((path.nx / 0.008).round() as i32, (path.ny / 0.008).round() as i32);
        let pages_hit = seen
            .get(&(path.content.clone(), bucket.0, bucket.1))
            .map(|s| s.len())
            .unwrap_or(0);
        if pages_hit < 2 {
            continue;
        }
        out.push(Elem {
            id: 0,
            page: path.page,
            kind: ElemKind::Path,
            content: path.content,
            preview: "路径".to_string(),
            x: path.bounds.x,
            y: path.bounds.y,
            w: path.bounds.w,
            h: path.bounds.h,
            nx: path.nx,
            ny: path.ny,
            nw: path.nw,
            nh: path.nh,
            edits: vec![path.edit],
        });
    }
}

struct Frame {
    origin_x: f32,
    origin_y: f32,
    page_w: f32,
    page_h: f32,
    rotate: i32,
    display_w: f32,
    display_h: f32,
}

fn page_frame(doc: &Document, page_id: ObjectId) -> Frame {
    let media = inherited_rect(doc, page_id, b"MediaBox").unwrap_or([0.0, 0.0, 595.0, 842.0]);
    let crop = inherited_rect(doc, page_id, b"CropBox").unwrap_or(media);
    let rotate = inherited_int(doc, page_id, b"Rotate").unwrap_or(0).rem_euclid(360);
    let page_w = (crop[2] - crop[0]).abs().max(1.0);
    let page_h = (crop[3] - crop[1]).abs().max(1.0);
    let (display_w, display_h) = if rotate == 90 || rotate == 270 {
        (page_h, page_w)
    } else {
        (page_w, page_h)
    };
    Frame {
        origin_x: crop[0].min(crop[2]),
        origin_y: crop[1].min(crop[3]),
        page_w,
        page_h,
        rotate,
        display_w,
        display_h,
    }
}

impl Frame {
    fn map_point(&self, x: f32, y: f32) -> (f32, f32) {
        let x = x - self.origin_x;
        let y = y - self.origin_y;
        match self.rotate {
            90 => (y, self.page_w - x),
            180 => (self.page_w - x, self.page_h - y),
            270 => (self.page_h - y, x),
            _ => (x, y),
        }
    }

    fn map_rect(&self, rect: Rect) -> Option<Rect> {
        Rect::from_points([
            self.map_point(rect.x, rect.y),
            self.map_point(rect.x + rect.w, rect.y),
            self.map_point(rect.x, rect.y + rect.h),
            self.map_point(rect.x + rect.w, rect.y + rect.h),
        ])
    }
}

fn norm(frame: &Frame, rect: Rect) -> (f32, f32, f32, f32) {
    let (cx, cy) = rect.center();
    (
        cx / frame.display_w,
        cy / frame.display_h,
        rect.w / frame.display_w,
        rect.h / frame.display_h,
    )
}

struct GState {
    ctm: [f32; 6],
    fill: [f32; 3],
    stroke: [f32; 3],
}

struct TextState {
    tm: [f32; 6],
    tlm: [f32; 6],
    font: Vec<u8>,
    font_size: f32,
    leading: f32,
    char_space: f32,
    word_space: f32,
    hscale: f32,
    rise: f32,
}

struct PathBuild {
    pts: Vec<(f32, f32)>,
    start: Option<(f32, f32)>,
}

fn interpret(
    doc: &Document,
    ops: &[Operation],
    resources: &[Dictionary],
    ctm: [f32; 6],
    key: StreamKey,
    frame: &Frame,
    page: u32,
    depth: u32,
    record_paths: bool,
    visiting: &mut HashSet<ObjectId>,
    out: &mut Vec<Raw>,
    paths: &mut Vec<PathRec>,
) {
    let mut stack = Vec::new();
    let mut g = GState {
        ctm,
        fill: [0.0, 0.0, 0.0],
        stroke: [0.0, 0.0, 0.0],
    };
    let mut text: Option<TextState> = None;
    let mut path = PathBuild {
        pts: Vec::new(),
        start: None,
    };
    for (index, op) in ops.iter().enumerate() {
        let nums = numbers(&op.operands);
        match op.operator.as_str() {
            "q" => stack.push(GState {
                ctm: g.ctm,
                fill: g.fill,
                stroke: g.stroke,
            }),
            "Q" => {
                if let Some(prev) = stack.pop() {
                    g = prev;
                }
            }
            "cm" if nums.len() >= 6 => {
                g.ctm = concat([nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]], g.ctm);
            }
            "rg" | "sc" | "scn" if nums.len() >= 3 => g.fill = [nums[0], nums[1], nums[2]],
            "g" | "sc" | "scn" if nums.len() == 1 => g.fill = [nums[0], nums[0], nums[0]],
            "k" if nums.len() >= 4 => g.fill = cmyk(nums[0], nums[1], nums[2], nums[3]),
            "RG" | "SC" | "SCN" if nums.len() >= 3 => g.stroke = [nums[0], nums[1], nums[2]],
            "G" | "SC" | "SCN" if nums.len() == 1 => g.stroke = [nums[0], nums[0], nums[0]],
            "K" if nums.len() >= 4 => g.stroke = cmyk(nums[0], nums[1], nums[2], nums[3]),
            "BT" => {
                text = Some(TextState {
                    tm: geom::IDENTITY,
                    tlm: geom::IDENTITY,
                    font: Vec::new(),
                    font_size: 0.0,
                    leading: 0.0,
                    char_space: 0.0,
                    word_space: 0.0,
                    hscale: 100.0,
                    rise: 0.0,
                });
            }
            "ET" => text = None,
            "Tc" => {
                if let (Some(t), Some(v)) = (text.as_mut(), nums.first()) {
                    t.char_space = *v;
                }
            }
            "Tw" => {
                if let (Some(t), Some(v)) = (text.as_mut(), nums.first()) {
                    t.word_space = *v;
                }
            }
            "Tz" => {
                if let (Some(t), Some(v)) = (text.as_mut(), nums.first()) {
                    t.hscale = *v;
                }
            }
            "TL" => {
                if let (Some(t), Some(v)) = (text.as_mut(), nums.first()) {
                    t.leading = *v;
                }
            }
            "Ts" => {
                if let (Some(t), Some(v)) = (text.as_mut(), nums.first()) {
                    t.rise = *v;
                }
            }
            "Tf" => {
                if let Some(t) = text.as_mut() {
                    if let Some(Object::Name(name)) = op.operands.first() {
                        t.font = name.clone();
                    }
                    if let Some(size) = nums.last() {
                        t.font_size = *size;
                    }
                }
            }
            "Td" | "TD" if nums.len() >= 2 => {
                if let Some(t) = text.as_mut() {
                    if op.operator == "TD" {
                        t.leading = -nums[1];
                    }
                    t.tlm = concat(t.tlm, geom::translate(nums[0], nums[1]));
                    t.tm = t.tlm;
                }
            }
            "Tm" if nums.len() >= 6 => {
                if let Some(t) = text.as_mut() {
                    let m = [nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]];
                    t.tm = m;
                    t.tlm = m;
                }
            }
            "T*" => {
                if let Some(t) = text.as_mut() {
                    let lead = t.leading;
                    t.tlm = concat(t.tlm, geom::translate(0.0, -lead));
                    t.tm = t.tlm;
                }
            }
            "Tj" | "'" | "\"" | "TJ" => {
                if op.operator == "'" {
                    if let Some(t) = text.as_mut() {
                        let lead = t.leading;
                        t.tlm = concat(t.tlm, geom::translate(0.0, -lead));
                        t.tm = t.tlm;
                    }
                }
                if op.operator == "\"" && nums.len() >= 2 {
                    if let Some(t) = text.as_mut() {
                        t.word_space = nums[0];
                        t.char_space = nums[1];
                        let lead = t.leading;
                        t.tlm = concat(t.tlm, geom::translate(0.0, -lead));
                        t.tm = t.tlm;
                    }
                }
                if let Some(t) = text.as_mut() {
                    let (decoded, advance) = show_string(doc, resources, t, op);
                    let text_now = decoded.trim();
                    if !text_now.is_empty() && t.font_size > 0.1 && advance > 0.1 {
                        if let Some(raw) = text_raw(frame, key, index as u32, t, &g, text_now, advance)
                        {
                            out.push(raw);
                        }
                    }
                    t.tm = concat(t.tm, geom::translate(advance, 0.0));
                }
            }
            "Do" => {
                let name = op
                    .operands
                    .first()
                    .and_then(|o| o.as_name().ok())
                    .unwrap_or(b"");
                if let Some(id) = lookup_xobject(doc, resources, name) {
                    if let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) {
                        paint_xobject(
                            doc,
                            stream,
                            id,
                            key,
                            index as u32,
                            &g,
                            resources,
                            frame,
                            page,
                            depth,
                            record_paths,
                            visiting,
                            out,
                            paths,
                        );
                    }
                }
            }
            "m" | "l" | "c" | "v" | "y" | "h" | "re" | "n" | "S" | "s" | "f" | "F" | "f*" | "B"
            | "B*" | "b" | "b*"
                if !record_paths => {}
            "m" if nums.len() >= 2 => {
                let p = (nums[0], nums[1]);
                path.pts.push(p);
                path.start = Some(p);
            }
            "l" if nums.len() >= 2 => path.pts.push((nums[0], nums[1])),
            "c" if nums.len() >= 6 => path.pts.push((nums[4], nums[5])),
            "v" | "y" if nums.len() >= 4 => path.pts.push((nums[2], nums[3])),
            "h" => {
                if let Some(start) = path.start {
                    path.pts.push(start);
                }
            }
            "re" if nums.len() >= 4 => {
                let (x, y, w, h) = (nums[0], nums[1], nums[2], nums[3]);
                path.pts.extend([(x, y), (x + w, y), (x + w, y + h), (x, y + h)]);
                path.start = Some((x, y));
            }
            "n" => {
                path.pts.clear();
                path.start = None;
            }
            "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" => {
                if op.operator == "s" || op.operator == "b" || op.operator == "b*" {
                    if let Some(start) = path.start {
                        path.pts.push(start);
                    }
                }
                finish_path(
                    &mut path,
                    &g,
                    frame,
                    page,
                    key,
                    index as u32,
                    &op.operator,
                    paths,
                );
            }
            _ => {}
        }
    }
}

fn paint_xobject(
    doc: &Document,
    stream: &Stream,
    id: ObjectId,
    key: StreamKey,
    index: u32,
    g: &GState,
    resources: &[Dictionary],
    frame: &Frame,
    page: u32,
    depth: u32,
    record_paths: bool,
    visiting: &mut HashSet<ObjectId>,
    out: &mut Vec<Raw>,
    paths: &mut Vec<PathRec>,
) {
    let subtype = stream
        .dict
        .get(b"Subtype")
        .and_then(Object::as_name)
        .unwrap_or(b"");
    if subtype == b"Image" {
        let corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]
            .map(|(x, y)| apply(g.ctm, x, y));
        let Some(user) = Rect::from_points(corners) else {
            return;
        };
        let Some(bounds) = frame.map_rect(user) else {
            return;
        };
        if bounds.area() < 1.0 {
            return;
        }
        let hash = fnv_hex(&stream.content);
        out.push(Raw {
            kind: ElemKind::Image,
            content: format!("image:{hash}"),
            preview: format!("图片 {hash}"),
            bounds,
            edits: vec![Edit {
                key,
                op: index,
                mode: EditMode::Drop,
            }],
            baseline: bounds.y,
            dir_x: 1.0,
            dir_y: 0.0,
            font_size: 0.0,
        });
        return;
    }
    if subtype != b"Form" || depth >= 6 || !visiting.insert(id) {
        return;
    }
    let matrix = matrix_of(stream.dict.get(b"Matrix").ok());
    let bbox = rect_of(stream.dict.get(b"BBox").ok()).unwrap_or([0.0, 0.0, 1.0, 1.0]);
    let form_ctm = concat(matrix, g.ctm);
    let corners = [
        (bbox[0], bbox[1]),
        (bbox[2], bbox[1]),
        (bbox[0], bbox[3]),
        (bbox[2], bbox[3]),
    ]
    .map(|(x, y)| apply(form_ctm, x, y));
    let user = Rect::from_points(corners).unwrap_or(Rect {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
    });
    let bounds = frame.map_rect(user).unwrap_or(Rect {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
    });
    let page_area = frame.display_w * frame.display_h;
    let huge = bounds.w > frame.display_w * 0.82 && bounds.h > frame.display_h * 0.82
        || (page_area > 1.0 && bounds.area() / page_area > 0.72);
    if huge {
        let nested = with_form_resources(resources, &stream.dict, doc);
        if let Some(ops) = decode_owned(stream) {
            interpret(
                doc,
                &ops,
                &nested,
                form_ctm,
                StreamKey::Stream(id.0, id.1),
                frame,
                page,
                depth + 1,
                record_paths,
                visiting,
                out,
                paths,
            );
        }
    } else if bounds.area() >= 1.0 {
        let bytes = stream.get_plain_content().unwrap_or_else(|_| stream.content.clone());
        let hash = fnv_hex(&bytes);
        out.push(Raw {
            kind: ElemKind::Form,
            content: format!("form:{hash}"),
            preview: format!("表单 {hash}"),
            bounds,
            edits: vec![Edit {
                key,
                op: index,
                mode: EditMode::Drop,
            }],
            baseline: bounds.y,
            dir_x: 1.0,
            dir_y: 0.0,
            font_size: 0.0,
        });
    }
    visiting.remove(&id);
}

fn finish_path(
    path: &mut PathBuild,
    g: &GState,
    frame: &Frame,
    page: u32,
    key: StreamKey,
    index: u32,
    operator: &str,
    paths: &mut Vec<PathRec>,
) {
    let pts: Vec<(f32, f32)> = path.pts.drain(..).map(|(x, y)| apply(g.ctm, x, y)).collect();
    path.start = None;
    let Some(user) = Rect::from_points(pts.iter().copied()) else {
        return;
    };
    if user.area() < 1.5 && user.w < 1.2 && user.h < 1.2 {
        return;
    }
    let Some(bounds) = frame.map_rect(user) else {
        return;
    };
    if bounds.w < 0.4 && bounds.h < 0.4 {
        return;
    }
    let (nx, ny, nw, nh) = norm(frame, bounds);
    let filled = matches!(operator, "f" | "F" | "f*" | "B" | "B*" | "b" | "b*");
    let mut buf = Vec::new();
    buf.extend(operator.as_bytes());
    buf.push(if filled { 1 } else { 0 });
    push_color(&mut buf, g.fill);
    push_color(&mut buf, g.stroke);
    let origin = pts.first().copied().unwrap_or((bounds.x, bounds.y));
    for (x, y) in pts.iter().take(80) {
        let qx = ((x - origin.0) * 4.0).round() as i32;
        let qy = ((y - origin.1) * 4.0).round() as i32;
        buf.extend(qx.to_le_bytes());
        buf.extend(qy.to_le_bytes());
    }
    buf.extend((pts.len() as u32).to_le_bytes());
    paths.push(PathRec {
        page,
        content: format!("path:{}", fnv_hex(&buf)),
        bounds,
        nx,
        ny,
        nw,
        nh,
        edit: Edit {
            key,
            op: index,
            mode: EditMode::EndPath,
        },
    });
}

fn text_raw(
    frame: &Frame,
    key: StreamKey,
    index: u32,
    text: &TextState,
    g: &GState,
    shown: &str,
    advance: f32,
) -> Option<Raw> {
    let m = concat(text.tm, g.ctm);
    let y0 = -0.25 * text.font_size + text.rise;
    let y1 = 0.85 * text.font_size + text.rise;
    let corners = [(0.0, y0), (advance, y0), (0.0, y1), (advance, y1)].map(|(x, y)| apply(m, x, y));
    let user = Rect::from_points(corners)?;
    let bounds = frame.map_rect(user)?;
    if bounds.w < 0.4 && bounds.h < 0.4 {
        return None;
    }
    let (ox, oy) = apply(m, 0.0, text.rise);
    let (tx, ty) = apply(m, 1.0, text.rise);
    let origin = frame.map_point(ox, oy);
    let tip = frame.map_point(tx, ty);
    let (dx, dy) = (tip.0 - origin.0, tip.1 - origin.1);
    let len = (dx * dx + dy * dy).sqrt().max(1e-3);
    let normalized = norm_text(shown);
    if normalized.is_empty() {
        return None;
    }
    Some(Raw {
        kind: ElemKind::Text,
        content: format!("text:{normalized}"),
        preview: normalized,
        bounds,
        edits: vec![Edit {
            key,
            op: index,
            mode: EditMode::BlankText,
        }],
        baseline: origin.1,
        dir_x: dx / len,
        dir_y: dy / len,
        font_size: text.font_size.max(1.0),
    })
}

fn show_string(doc: &Document, resources: &[Dictionary], text: &TextState, op: &Operation) -> (String, f32) {
    let mut decoded = String::new();
    let mut em = 0.0;
    let scale = text.font_size * (text.hscale / 100.0);
    match op.operator.as_str() {
        "TJ" => {
            if let Some(Object::Array(items)) = op.operands.first() {
                for item in items {
                    match item {
                        Object::String(bytes, _) => {
                            let (piece, delta) = text_piece(doc, resources, &text.font, bytes, text);
                            decoded.push_str(&piece);
                            em += delta;
                        }
                        Object::Integer(n) => em -= (*n as f32) / 1000.0,
                        Object::Real(n) => em -= *n / 1000.0,
                        _ => {}
                    }
                }
            }
        }
        _ => {
            let bytes = op
                .operands
                .iter()
                .rev()
                .find_map(|o| match o {
                    Object::String(bytes, _) => Some(bytes.as_slice()),
                    _ => None,
                })
                .unwrap_or(b"");
            let (piece, delta) = text_piece(doc, resources, &text.font, bytes, text);
            decoded.push_str(&piece);
            em += delta;
        }
    }
    (decoded, (em * scale).max(0.0))
}

fn text_piece(doc: &Document, resources: &[Dictionary], font: &[u8], bytes: &[u8], text: &TextState) -> (String, f32) {
    let s = decode_text(doc, resources, font, bytes);
    let mut em = estimate_em(&s);
    let gaps = s.chars().count().max(1) as f32;
    em += text.char_space / text.font_size.max(1.0) * gaps;
    em += text.word_space / text.font_size.max(1.0) * s.chars().filter(|c| *c == ' ').count() as f32;
    (s, em)
}

fn estimate_em(text: &str) -> f32 {
    text.chars()
        .map(|ch| {
            if ch == ' ' {
                0.33
            } else if (ch as u32) < 128 {
                0.52
            } else {
                1.0
            }
        })
        .sum()
}

fn merge_text(items: Vec<Raw>) -> Vec<Raw> {
    let mut out: Vec<Raw> = Vec::new();
    for item in items {
        if item.kind == ElemKind::Text {
            if let Some(prev) = out.last_mut() {
                if prev.kind == ElemKind::Text && same_line(prev, &item) {
                    let gap = ((item.bounds.x - (prev.bounds.x + prev.bounds.w)).powi(2)
                        + (item.baseline - prev.baseline).powi(2))
                    .sqrt();
                    if gap > prev.font_size * 0.18 {
                        prev.preview.push(' ');
                    }
                    prev.preview.push_str(&item.preview);
                    prev.content = format!("text:{}", norm_text(&prev.preview));
                    prev.bounds = prev.bounds.union(item.bounds);
                    prev.edits.extend(item.edits);
                    continue;
                }
            }
        }
        out.push(item);
    }
    out
}

fn same_line(prev: &Raw, next: &Raw) -> bool {
    if (prev.font_size - next.font_size).abs() > 0.6 {
        return false;
    }
    if prev.preview.chars().count() + next.preview.chars().count() > 180 {
        return false;
    }
    let vx = next.bounds.center().0 - prev.bounds.center().0;
    let vy = next.baseline - prev.baseline;
    let along = vx * prev.dir_x + vy * prev.dir_y;
    let perp = (vx * -prev.dir_y + vy * prev.dir_x).abs();
    let fs = prev.font_size.max(1.0);
    perp < fs * 0.45 && along > -fs * 0.2 && along < prev.bounds.w.max(next.bounds.w) + fs * 1.6
}

fn norm_text(s: &str) -> String {
    let mut out = String::new();
    for part in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

fn decode_text(doc: &Document, dicts: &[Dictionary], font_name: &[u8], bytes: &[u8]) -> String {
    for dict in dicts {
        let Ok(fonts_obj) = dict.get(b"Font") else {
            continue;
        };
        let fonts = match fonts_obj {
            Object::Dictionary(d) => d,
            Object::Reference(id) => match doc.get_dictionary(*id) {
                Ok(d) => d,
                Err(_) => continue,
            },
            _ => continue,
        };
        let Ok(value) = fonts.get(font_name) else {
            continue;
        };
        let decoded = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok().and_then(|font| {
                font.get_font_encoding(doc)
                    .ok()
                    .and_then(|enc| enc.bytes_to_string(bytes).ok())
            }),
            Object::Dictionary(font) => font
                .get_font_encoding(doc)
                .ok()
                .and_then(|enc| enc.bytes_to_string(bytes).ok()),
            _ => None,
        };
        if let Some(text) = decoded {
            if !text.is_empty() {
                return text;
            }
        }
    }
    bytes.iter().map(|b| *b as char).collect()
}

fn page_resource_dicts(doc: &Document, page_id: ObjectId) -> Vec<Dictionary> {
    let mut out = Vec::new();
    let mut current = Some(page_id);
    let mut guard = 0;
    while let Some(id) = current {
        guard += 1;
        if guard > 16 {
            break;
        }
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        if let Ok(res) = dict.get(b"Resources") {
            if let Some(resolved) = resolve_dict(doc, res) {
                out.push(resolved);
            }
        }
        current = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }
    out
}

fn with_form_resources(parent: &[Dictionary], form: &Dictionary, doc: &Document) -> Vec<Dictionary> {
    let mut out = parent.to_vec();
    if let Ok(res) = form.get(b"Resources") {
        if let Some(resolved) = resolve_dict(doc, res) {
            out.insert(0, resolved);
        }
    }
    out
}

fn lookup_xobject(doc: &Document, dicts: &[Dictionary], name: &[u8]) -> Option<ObjectId> {
    for dict in dicts {
        let Ok(xobj) = dict.get(b"XObject") else {
            continue;
        };
        let Some(map) = resolve_dict(doc, xobj) else {
            continue;
        };
        if let Ok(value) = map.get(name) {
            if let Ok(id) = value.as_reference() {
                return Some(id);
            }
        }
    }
    None
}

fn resolve_dict(doc: &Document, obj: &Object) -> Option<Dictionary> {
    match obj {
        Object::Dictionary(dict) => Some(dict.clone()),
        Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
        _ => None,
    }
}

fn decode_stream(doc: &Document, id: ObjectId) -> Option<Vec<Operation>> {
    let stream = doc.get_object(id).ok()?.as_stream().ok()?;
    decode_owned(stream)
}

fn decode_owned(stream: &Stream) -> Option<Vec<Operation>> {
    let bytes = stream.get_plain_content().ok()?;
    Content::decode(&bytes).ok().map(|c| c.operations)
}

fn numbers(operands: &[Object]) -> Vec<f32> {
    operands.iter().filter_map(number).collect()
}

fn number(obj: &Object) -> Option<f32> {
    match obj {
        Object::Integer(v) => Some(*v as f32),
        Object::Real(v) => Some(*v),
        _ => None,
    }
}

fn rect_of(obj: Option<&Object>) -> Option<[f32; 4]> {
    let obj = obj?;
    let arr = match obj {
        Object::Array(arr) => arr,
        Object::Reference(_) => return None,
        _ => return None,
    };
    if arr.len() < 4 {
        return None;
    }
    Some([
        number(&arr[0])?,
        number(&arr[1])?,
        number(&arr[2])?,
        number(&arr[3])?,
    ])
}

fn matrix_of(obj: Option<&Object>) -> [f32; 6] {
    let Some(Object::Array(arr)) = obj else {
        return geom::IDENTITY;
    };
    if arr.len() < 6 {
        return geom::IDENTITY;
    }
    let mut m = geom::IDENTITY;
    for (i, slot) in m.iter_mut().enumerate() {
        if let Some(v) = number(&arr[i]) {
            *slot = v;
        }
    }
    m
}

fn inherited_rect(doc: &Document, page_id: ObjectId, key: &[u8]) -> Option<[f32; 4]> {
    let mut current = Some(page_id);
    let mut guard = 0;
    while let Some(id) = current {
        guard += 1;
        if guard > 16 {
            break;
        }
        let dict = doc.get_dictionary(id).ok()?;
        if let Ok(obj) = dict.get(key) {
            if let Some(rect) = rect_of(Some(obj)) {
                return Some(rect);
            }
            if let Ok(id) = obj.as_reference() {
                if let Ok(Object::Array(arr)) = doc.get_object(id) {
                    if let Some(rect) = rect_of(Some(&Object::Array(arr.clone()))) {
                        return Some(rect);
                    }
                }
            }
        }
        current = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }
    None
}

fn inherited_int(doc: &Document, page_id: ObjectId, key: &[u8]) -> Option<i32> {
    let mut current = Some(page_id);
    let mut guard = 0;
    while let Some(id) = current {
        guard += 1;
        if guard > 16 {
            break;
        }
        let dict = doc.get_dictionary(id).ok()?;
        if let Ok(obj) = dict.get(key) {
            if let Some(n) = number(obj) {
                return Some(n as i32);
            }
        }
        current = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }
    None
}

fn cmyk(c: f32, m: f32, y: f32, k: f32) -> [f32; 3] {
    [(1.0 - c) * (1.0 - k), (1.0 - m) * (1.0 - k), (1.0 - y) * (1.0 - k)]
}

fn push_color(buf: &mut Vec<u8>, rgb: [f32; 3]) {
    for c in rgb {
        buf.push((c.clamp(0.0, 1.0) * 32.0).round() as u8);
    }
}

/// 只在文件字节里找图片流, 不建立整份 PDF 的对象图.
pub fn image_keys_in_file(buf: &[u8]) -> Vec<String> {
    let mut keys = HashSet::new();
    let mut i = 0;
    while i + 8 < buf.len() {
        let Some(rel) = memchr::memmem::find(&buf[i..], b"/Subtype") else {
            break;
        };
        let at = i + rel;
        let mut j = at + b"/Subtype".len();
        j = skip_pdf_ws(buf, j);
        if buf.get(j..).is_some_and(|rest| rest.starts_with(b"/Image")) {
            let end = j + b"/Image".len();
            let boundary = buf.get(end).is_none_or(|byte| !is_pdf_name(*byte));
            if boundary {
                if let Some(hash) = hash_image_stream(buf, at) {
                    keys.insert(hash);
                }
            }
        }
        i = j.max(at + 8);
    }
    let mut keys: Vec<_> = keys.into_iter().collect();
    keys.sort();
    keys
}

/// 大文件按 `/Length` 跳过非图片流, 只把图片字节读进来.
pub fn image_keys_of_path(path: &std::path::Path) -> Result<Vec<String>, String> {
    let mut file = std::fs::File::open(path).map_err(|err| format!("读不了 PDF: {err}"))?;
    let file_len = file
        .metadata()
        .map_err(|err| format!("读不了 PDF: {err}"))?
        .len();
    if file_len <= 1024 * 1024 {
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|err| format!("读不了 PDF: {err}"))?;
        return Ok(image_keys_in_file(&buf));
    }
    match keys_skipping_streams(&mut file, file_len) {
        Ok(keys) => Ok(keys),
        Err(_) => {
            file.seek(SeekFrom::Start(0))
                .map_err(|err| format!("读不了 PDF: {err}"))?;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|err| format!("读不了 PDF: {err}"))?;
            Ok(image_keys_in_file(&buf))
        }
    }
}

fn keys_skipping_streams(file: &mut std::fs::File, file_len: u64) -> Result<Vec<String>, std::io::Error> {
    let mut keys = HashSet::new();
    let mut at = 0u64;
    let mut file_pos = 0u64;
    let mut window = Vec::new();
    loop {
        if at >= file_len {
            break;
        }
        fill_window(file, &mut file_pos, file_len, at, &mut window)?;
        if window.is_empty() {
            break;
        }
        let eof = at + window.len() as u64 >= file_len;
        let limit = if eof {
            window.len()
        } else {
            window.len().saturating_sub(8192)
        };
        if limit < 8 {
            break;
        }
        let Some(rel) = memchr::memmem::find(&window[..limit], b"/Length") else {
            let keep = 16384.min(window.len());
            let drop_n = window.len() - keep;
            if drop_n == 0 {
                break;
            }
            window.drain(..drop_n);
            at += drop_n as u64;
            continue;
        };
        match stream_at_length(&window, rel) {
            LengthHit::Ignore { advance } => {
                let step = advance.max(1);
                let next = rel + step;
                if next >= window.len() {
                    at += window.len() as u64;
                    window.clear();
                } else {
                    window.drain(..next);
                    at += next as u64;
                }
            }
            LengthHit::NeedMore => {
                let keep_from = rel.saturating_sub(8192);
                if keep_from == 0 && window.len() >= 1024 * 1024 {
                    window.drain(..rel + 7);
                    at += (rel as u64) + 7;
                } else if keep_from == 0 && eof {
                    window.drain(..rel + 7);
                    at += (rel as u64) + 7;
                } else {
                    window.drain(..keep_from);
                    at += keep_from as u64;
                    if keep_from == 0 {
                        break;
                    }
                }
            }
            LengthHit::Stream { data_at, length, is_image } => {
                let data_pos = at + data_at as u64;
                let end = match data_pos.checked_add(length as u64) {
                    Some(end) if end <= file_len => end,
                    _ => {
                        window.drain(..rel + 7);
                        at += (rel as u64) + 7;
                        continue;
                    }
                };
                if is_image {
                    let bytes = read_span(file, &mut file_pos, at, &window, data_pos, length)?;
                    keys.insert(fnv_hex(&bytes));
                }
                jump_to(file, &mut file_pos, &mut at, &mut window, end)?;
            }
        }
    }
    let mut keys: Vec<_> = keys.into_iter().collect();
    keys.sort();
    Ok(keys)
}

enum LengthHit {
    Ignore { advance: usize },
    NeedMore,
    Stream { data_at: usize, length: usize, is_image: bool },
}

fn stream_at_length(window: &[u8], length_at: usize) -> LengthHit {
    let rest = &window[length_at..];
    let mut j = b"/Length".len();
    if rest.get(j).is_some_and(|byte| is_pdf_name(*byte)) {
        return LengthHit::Ignore { advance: 7 };
    }
    if rest.len() < j + 1 {
        return LengthHit::NeedMore;
    }
    j = skip_pdf_ws(rest, j);
    let start = j;
    while rest.get(j).is_some_and(|byte| byte.is_ascii_digit()) {
        j += 1;
    }
    if j == start {
        return LengthHit::Ignore { advance: 7 };
    }
    if j >= rest.len() {
        return LengthHit::NeedMore;
    }
    let Some(value) = std::str::from_utf8(&rest[start..j])
        .ok()
        .and_then(|text| text.parse::<usize>().ok())
    else {
        return LengthHit::Ignore { advance: 7 };
    };
    let k = skip_pdf_ws(rest, j);
    if k >= rest.len() {
        return LengthHit::NeedMore;
    }
    if rest.get(k).is_some_and(|byte| byte.is_ascii_digit()) {
        return LengthHit::Ignore { advance: 7 };
    }
    let horizon = rest.len().min(j + 8192);
    let Some(stream_rel) = find_keyword(rest, b"stream", j, horizon - j) else {
        if rest.len() < j + 8192 {
            return LengthHit::NeedMore;
        }
        return LengthHit::Ignore { advance: 7 };
    };
    let stream_at = length_at + stream_rel;
    let mut data_at = stream_at + b"stream".len();
    if window.get(data_at) == Some(&b'\r') {
        data_at += 1;
        if window.get(data_at) == Some(&b'\n') {
            data_at += 1;
        }
    } else if window.get(data_at) == Some(&b'\n') {
        data_at += 1;
    } else if data_at >= window.len() {
        return LengthHit::NeedMore;
    }
    let dict_from = length_at.saturating_sub(8192);
    let dict_start = window[dict_from..length_at]
        .windows(2)
        .rposition(|pair| pair == b"<<")
        .map(|pos| dict_from + pos)
        .unwrap_or(dict_from);
    let is_image = dict_has_image(&window[dict_start..stream_at]);
    LengthHit::Stream {
        data_at,
        length: value,
        is_image,
    }
}

fn dict_has_image(dict: &[u8]) -> bool {
    let mut i = 0;
    while i + 8 < dict.len() {
        let Some(rel) = memchr::memmem::find(&dict[i..], b"/Subtype") else {
            break;
        };
        let at = i + rel;
        let mut j = at + b"/Subtype".len();
        j = skip_pdf_ws(dict, j);
        if dict.get(j..).is_some_and(|rest| rest.starts_with(b"/Image")) {
            let end = j + b"/Image".len();
            if dict.get(end).is_none_or(|byte| !is_pdf_name(*byte)) {
                return true;
            }
        }
        i = j.max(at + 8);
    }
    false
}

const BIG_GAP: u64 = 8 * 1024 * 1024;

fn fill_window(
    file: &mut std::fs::File,
    file_pos: &mut u64,
    file_len: u64,
    at: u64,
    window: &mut Vec<u8>,
) -> Result<(), std::io::Error> {
    let want: usize = 1024 * 1024;
    if window.len() >= 64 * 1024 || at + window.len() as u64 >= file_len {
        return Ok(());
    }
    let room = want.saturating_sub(window.len());
    let available = (file_len - at - window.len() as u64) as usize;
    let n = room.min(available);
    if n == 0 {
        return Ok(());
    }
    let read_at = at + window.len() as u64;
    position(file, file_pos, read_at)?;
    let start = window.len();
    window.resize(start + n, 0);
    file.read_exact(&mut window[start..])?;
    *file_pos += n as u64;
    Ok(())
}

fn read_span(
    file: &mut std::fs::File,
    file_pos: &mut u64,
    at: u64,
    window: &[u8],
    data_pos: u64,
    length: usize,
) -> Result<Vec<u8>, std::io::Error> {
    let mut out = vec![0u8; length];
    let window_end = at + window.len() as u64;
    let mut filled = 0usize;
    if data_pos < window_end {
        let start = (data_pos - at) as usize;
        let take = (window.len() - start).min(length);
        out[..take].copy_from_slice(&window[start..start + take]);
        filled = take;
    }
    if filled < length {
        let from = data_pos + filled as u64;
        position(file, file_pos, from)?;
        file.read_exact(&mut out[filled..])?;
        *file_pos += (length - filled) as u64;
    }
    Ok(out)
}

fn jump_to(
    file: &mut std::fs::File,
    file_pos: &mut u64,
    at: &mut u64,
    window: &mut Vec<u8>,
    target: u64,
) -> Result<(), std::io::Error> {
    let window_end = *at + window.len() as u64;
    if target <= window_end {
        let drop_n = (target - *at) as usize;
        window.drain(..drop_n);
        *at = target;
        return Ok(());
    }
    window.clear();
    position(file, file_pos, target)?;
    *at = target;
    Ok(())
}

fn position(file: &mut std::fs::File, file_pos: &mut u64, target: u64) -> Result<(), std::io::Error> {
    if *file_pos == target {
        return Ok(());
    }
    if target > *file_pos && target - *file_pos < BIG_GAP {
        let mut left = target - *file_pos;
        let mut junk = vec![0u8; 1024 * 1024];
        while left > 0 {
            let n = (left as usize).min(junk.len());
            file.read_exact(&mut junk[..n])?;
            *file_pos += n as u64;
            left -= n as u64;
        }
        return Ok(());
    }
    file.seek(SeekFrom::Start(target))?;
    *file_pos = target;
    Ok(())
}

fn hash_image_stream(buf: &[u8], subtype_at: usize) -> Option<String> {
    let dict_from = subtype_at.saturating_sub(8192);
    let dict_start = buf[dict_from..subtype_at]
        .windows(2)
        .rposition(|pair| pair == b"<<")
        .map(|pos| dict_from + pos)?;
    let after = subtype_at + b"/Subtype".len();
    let stream_at = find_keyword(buf, b"stream", after, 8192)?;
    let dict = &buf[dict_start..stream_at];
    let length = direct_length(dict)?;
    let mut data_at = stream_at + b"stream".len();
    if buf.get(data_at) == Some(&b'\r') {
        data_at += 1;
    }
    if buf.get(data_at) == Some(&b'\n') {
        data_at += 1;
    }
    let data = buf.get(data_at..data_at.checked_add(length)?)?;
    Some(fnv_hex(data))
}

fn direct_length(dict: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 7 < dict.len() {
        if dict[i..].starts_with(b"/Length") {
            let mut j = i + b"/Length".len();
            if dict.get(j).is_some_and(|byte| is_pdf_name(*byte)) {
                i += 7;
                continue;
            }
            j = skip_pdf_ws(dict, j);
            let start = j;
            while dict.get(j).is_some_and(|byte| byte.is_ascii_digit()) {
                j += 1;
            }
            if j == start {
                i += 7;
                continue;
            }
            let value = std::str::from_utf8(&dict[start..j]).ok()?.parse::<usize>().ok()?;
            let k = skip_pdf_ws(dict, j);
            let indirect = dict.get(k).is_some_and(|byte| byte.is_ascii_digit());
            if !indirect {
                return Some(value);
            }
            i = j;
            continue;
        }
        i += 1;
    }
    None
}

fn find_keyword(buf: &[u8], keyword: &[u8], from: usize, window: usize) -> Option<usize> {
    let end = buf.len().min(from.saturating_add(window));
    let mut i = from;
    while i + keyword.len() <= end {
        if buf[i..].starts_with(keyword) {
            let prev_ok = i == 0 || !is_pdf_name(buf[i - 1]);
            let next = i + keyword.len();
            let next_ok = buf.get(next).is_none_or(|byte| !is_pdf_name(*byte));
            if prev_ok && next_ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn skip_pdf_ws(buf: &[u8], mut i: usize) -> usize {
    while matches!(buf.get(i), Some(b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | 0)) {
        i += 1;
    }
    i
}

fn is_pdf_name(byte: u8) -> bool {
    !matches!(
        byte,
        b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | 0 | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

/// 资源里的图片, 按压缩后的字节归成同一把钥匙. 不解码整页内容流.
#[cfg(test)]
pub fn image_keys(doc: &Document) -> Vec<String> {
    let mut keys = HashSet::new();
    let mut seen = HashSet::new();
    for (_number, page_id) in doc.get_pages() {
        let resources = page_resource_dicts(doc, page_id);
        collect_resource_images(doc, &resources, 0, &mut seen, &mut keys);
    }
    let mut keys: Vec<_> = keys.into_iter().collect();
    keys.sort();
    keys
}

#[cfg(test)]
fn collect_resource_images(
    doc: &Document,
    resources: &[Dictionary],
    depth: u32,
    seen: &mut HashSet<ObjectId>,
    keys: &mut HashSet<String>,
) {
    for dict in resources {
        let Ok(xobj) = dict.get(b"XObject") else {
            continue;
        };
        let Some(map) = resolve_dict(doc, xobj) else {
            continue;
        };
        for (_name, value) in map.iter() {
            let Ok(id) = value.as_reference() else {
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else {
                continue;
            };
            let subtype = stream
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .unwrap_or(b"");
            if subtype == b"Image" {
                keys.insert(fnv_hex(&stream.content));
                continue;
            }
            if subtype == b"Form" && depth < 6 {
                let nested = with_form_resources(resources, &stream.dict, doc);
                collect_resource_images(doc, &nested, depth + 1, seen, keys);
            }
        }
    }
}

/// 按压缩后的图片字节去掉对应的 `Do`. 不解析音符路径.
pub fn strip_image_hashes(doc: &mut Document, hashes: &[String]) -> Result<usize, String> {
    let wanted: HashSet<&str> = hashes.iter().map(String::as_str).collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let mut targets = HashSet::new();
    for (id, obj) in &doc.objects {
        let Ok(stream) = obj.as_stream() else {
            continue;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .and_then(Object::as_name)
            .unwrap_or(b"");
        if subtype == b"Image" && wanted.contains(fnv_hex(&stream.content).as_str()) {
            targets.insert(*id);
        }
    }
    if targets.is_empty() {
        return Ok(0);
    }
    let mut jobs = Vec::new();
    for (_, page_id) in doc.get_pages() {
        let resources = page_resource_dicts(doc, page_id);
        let names = names_for_targets(doc, &resources, &targets);
        if names.is_empty() {
            continue;
        }
        for id in doc.get_page_contents(page_id) {
            jobs.push((id, names.clone()));
        }
    }
    let form_ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter_map(|(id, obj)| {
            let stream = obj.as_stream().ok()?;
            let subtype = stream
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .unwrap_or(b"");
            (subtype == b"Form").then_some(*id)
        })
        .collect();
    for id in form_ids {
        let Some(dict) = doc.get_object(id).ok().and_then(|obj| obj.as_stream().ok()).map(|stream| stream.dict.clone()) else {
            continue;
        };
        let resources = with_form_resources(&[], &dict, doc);
        let names = names_for_targets(doc, &resources, &targets);
        if !names.is_empty() {
            jobs.push((id, names));
        }
    }
    let mut removed = 0usize;
    for (id, names) in jobs {
        removed += strip_stream_names(doc, id, &names)?;
    }
    Ok(removed)
}

fn names_for_targets(doc: &Document, resources: &[Dictionary], targets: &HashSet<ObjectId>) -> HashSet<Vec<u8>> {
    let mut names = HashSet::new();
    for dict in resources {
        let Ok(xobj) = dict.get(b"XObject") else {
            continue;
        };
        let Some(map) = resolve_dict(doc, xobj) else {
            continue;
        };
        for (name, value) in map.iter() {
            if let Ok(id) = value.as_reference() {
                if targets.contains(&id) {
                    names.insert(name.clone());
                }
            }
        }
    }
    names
}

fn strip_stream_names(doc: &mut Document, id: ObjectId, names: &HashSet<Vec<u8>>) -> Result<usize, String> {
    let plain = {
        let obj = doc.get_object(id).map_err(|err| err.to_string())?;
        let stream = obj.as_stream().map_err(|err| err.to_string())?;
        stream.get_plain_content().map_err(|err| err.to_string())?
    };
    let (next, removed) = strip_named_do(&plain, names);
    if removed == 0 {
        return Ok(0);
    }
    let obj = doc.get_object_mut(id).map_err(|err| err.to_string())?;
    let stream = obj.as_stream_mut().map_err(|err| err.to_string())?;
    store_fast(stream, next);
    Ok(removed)
}

fn store_fast(stream: &mut lopdf::Stream, plain: Vec<u8>) {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
    let compressed = if encoder.write_all(&plain).is_ok() {
        encoder.finish().unwrap_or(plain.clone())
    } else {
        plain.clone()
    };
    if compressed.len() + 32 < plain.len() {
        stream.dict.remove(b"DecodeParms");
        stream.dict.set("Filter", "FlateDecode");
        stream.set_content(compressed);
    } else {
        stream.set_plain_content(plain);
    }
}

fn strip_named_do(content: &[u8], names: &HashSet<Vec<u8>>) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(content.len());
    let mut removed = 0usize;
    let mut i = 0;
    while i < content.len() {
        match content[i] {
            b'%' => {
                while i < content.len() && content[i] != b'\n' && content[i] != b'\r' {
                    out.push(content[i]);
                    i += 1;
                }
            }
            b'(' => {
                out.push(b'(');
                i += 1;
                let mut depth = 1;
                while i < content.len() && depth > 0 {
                    let byte = content[i];
                    out.push(byte);
                    i += 1;
                    if byte == b'\\' && i < content.len() {
                        out.push(content[i]);
                        i += 1;
                    } else if byte == b'(' {
                        depth += 1;
                    } else if byte == b')' {
                        depth -= 1;
                    }
                }
            }
            b'<' if content.get(i + 1) != Some(&b'<') => {
                out.push(b'<');
                i += 1;
                while i < content.len() && content[i] != b'>' {
                    out.push(content[i]);
                    i += 1;
                }
            }
            b'/' => {
                let start = i;
                i += 1;
                let name_at = i;
                while i < content.len() && is_pdf_name(content[i]) {
                    i += 1;
                }
                let name = &content[name_at..i];
                let after = i;
                let k = skip_pdf_ws(content, i);
                if names.contains(name) && content.get(k..).is_some_and(|rest| rest.starts_with(b"Do")) {
                    let after_do = k + 2;
                    let boundary = content.get(after_do).is_none_or(|byte| !is_pdf_name(*byte));
                    if boundary {
                        removed += 1;
                        i = after_do;
                        continue;
                    }
                }
                out.extend_from_slice(&content[start..after]);
                i = after;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    (out, removed)
}

pub(crate) fn fnv_hex(data: &[u8]) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in data {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit;
    use crate::model::same_mark;
    use lopdf::{dictionary, Document, Object, Stream};

    fn sample() -> Document {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let img_mark = doc.add_object(Object::Stream(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            vec![7, 7, 7, 7],
        )));
        let img_once = doc.add_object(Object::Stream(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            vec![9, 1, 9, 1],
        )));
        let mut page_ids = Vec::new();
        for (label, with_once) in [("OnlyPage1", true), ("OnlyPage2", false)] {
            let mut ops = vec![
                op("q", vec![]),
                op("cm", vec![80.into(), 0.into(), 0.into(), 30.into(), 40.into(), 100.into()]),
                op("Do", vec!["Im0".into()]),
                op("Q", vec![]),
                op("BT", vec![]),
                op("Tf", vec!["F1".into(), 24.into()]),
                op("Tm", vec![1.into(), 0.into(), 0.into(), 1.into(), 120.into(), 400.into()]),
                op("Tj", vec![Object::string_literal("WATERMARK")]),
                op("ET", vec![]),
                op("BT", vec![]),
                op("Tf", vec!["F1".into(), 12.into()]),
                op("Tm", vec![1.into(), 0.into(), 0.into(), 1.into(), 72.into(), 760.into()]),
                op("Tj", vec![Object::string_literal(label)]),
                op("ET", vec![]),
                op("rg", vec![1.into(), 0.into(), 0.into()]),
                op("re", vec![20.into(), 20.into(), 30.into(), 10.into()]),
                op("f", vec![]),
            ];
            if with_once {
                ops.splice(
                    4..4,
                    [
                        op("q", vec![]),
                        op("cm", vec![20.into(), 0.into(), 0.into(), 20.into(), 400.into(), 100.into()]),
                        op("Do", vec!["Im1".into()]),
                        op("Q", vec![]),
                        op("rg", vec![0.into(), 1.into(), 0.into()]),
                        op("re", vec![200.into(), 200.into(), 15.into(), 15.into()]),
                        op("f", vec![]),
                    ],
                );
            }
            let content = lopdf::content::Content { operations: ops };
            let content_id = doc.add_object(Object::Stream(Stream::new(
                dictionary! {},
                content.encode().unwrap(),
            )));
            let mut resources = dictionary! {
                "Font" => dictionary! {
                    "F1" => Object::Reference(font_id),
                },
                "XObject" => dictionary! {
                    "Im0" => Object::Reference(img_mark),
                },
            };
            if with_once {
                let xobj = resources.get_mut(b"XObject").unwrap().as_dict_mut().unwrap();
                xobj.set("Im1", Object::Reference(img_once));
            }
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
                "Resources" => resources,
            });
            page_ids.push(page_id);
        }
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Count" => page_ids.len() as u32,
                "Kids" => page_ids.into_iter().map(Object::Reference).collect::<Vec<_>>(),
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", Object::Reference(catalog_id));
        doc
    }

    fn op(name: &str, operands: Vec<Object>) -> lopdf::content::Operation {
        lopdf::content::Operation::new(name, operands)
    }

    #[test]
    fn repeated_marks_match_and_unique_text_stays() {
        let mut doc = sample();
        let extracted = extract(&doc).unwrap();
        let marks: Vec<_> = extracted
            .elements
            .iter()
            .filter(|e| e.content == "text:WATERMARK")
            .collect();
        assert_eq!(marks.len(), 2, "两页都应有水印文字");
        assert!(same_mark(&marks[0].fingerprint(), &marks[1].fingerprint()));
        assert!((marks[0].y + marks[0].h * 0.5 - 400.0).abs() < 30.0);

        let images: Vec<_> = extracted
            .elements
            .iter()
            .filter(|e| e.kind == ElemKind::Image && e.content.starts_with("image:"))
            .collect();
        let shared = images.iter().filter(|e| e.page == 0).find(|e| {
            images.iter().any(|other| other.page == 1 && same_mark(&e.fingerprint(), &other.fingerprint()))
        });
        assert!(shared.is_some(), "重复图片应能对上");
        assert_eq!(image_keys(&doc).len(), 2);
        let snippet = b"<< /Subtype /Image /Width 1 /Length 4 >>\nstream\nabcd\nendstream";
        let listed = image_keys_in_file(snippet);
        assert_eq!(listed, vec![fnv_hex(b"abcd")]);
        let mask = b"<< /Subtype /ImageMask /Length 4 >>\nstream\nabcd\nendstream";
        assert!(image_keys_in_file(mask).is_empty());
        let (stripped, n) = strip_named_do(b"q /Im5 Do Q /Other Do", &HashSet::from([b"Im5".to_vec()]));
        assert_eq!(n, 1);
        assert_eq!(stripped, b"q  Q /Other Do");
        assert!(
            !extracted.elements.iter().any(|e| e.kind == ElemKind::Path && e.page == 0 && (e.x - 200.0).abs() < 5.0),
            "只出现一次的路径不应留下来"
        );
        let bars: Vec<_> = extracted.elements.iter().filter(|e| e.kind == ElemKind::Path).collect();
        assert!(bars.len() >= 2);

        let fp = marks[0].fingerprint();
        let edits: Vec<_> = extracted
            .elements
            .iter()
            .filter(|e| same_mark(&e.fingerprint(), &fp))
            .flat_map(|e| e.edits.iter().copied())
            .collect();
        edit::apply(&mut doc, &edits).unwrap();
        let again = extract(&doc).unwrap();
        assert!(again.elements.iter().all(|e| e.content != "text:WATERMARK"));
        assert_eq!(
            again.elements.iter().filter(|e| e.content == "text:OnlyPage1").count(),
            1
        );
        assert_eq!(
            again.elements.iter().filter(|e| e.content == "text:OnlyPage2").count(),
            1
        );

        let image_fp = shared.unwrap().fingerprint();
        let mut more: Vec<_> = extracted
            .elements
            .iter()
            .filter(|e| same_mark(&e.fingerprint(), &image_fp) || (e.kind == ElemKind::Path && same_mark(&e.fingerprint(), &bars[0].fingerprint())))
            .flat_map(|e| e.edits.iter().copied())
            .collect();
        more.sort_by_key(|edit| edit.op);
        more.dedup();
        edit::apply(&mut doc, &more).unwrap();
        let stripped = extract(&doc).unwrap();
        assert!(stripped.elements.iter().all(|e| !same_mark(&e.fingerprint(), &image_fp)));
        assert!(stripped.elements.iter().all(|e| e.kind != ElemKind::Path));
        assert_eq!(
            stripped.elements.iter().filter(|e| e.content == "text:OnlyPage1").count(),
            1
        );
    }

    #[test]
    fn path_scan_skips_unrelated_streams() {
        let mut payload = vec![b'x'; 100];
        let marker = b"/Subtype /Image";
        payload[10..10 + marker.len()].copy_from_slice(marker);
        let mut body = Vec::new();
        body.extend_from_slice(b"<< /Length 100 >>\nstream\n");
        body.extend_from_slice(&payload);
        body.extend_from_slice(b"\nendstream\n");
        body.extend_from_slice(b"<< /Subtype /Image /Width 1 /Length 4 >>\nstream\nabcd\nendstream\n");
        let mut big = vec![b' '; 1024 * 1024 + 64];
        big.extend_from_slice(&body);
        let dir = std::env::temp_dir().join(format!("pdf-wipe-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.pdf");
        std::fs::write(&path, &big).unwrap();
        let scanned = keys_skipping_streams(&mut std::fs::File::open(&path).unwrap(), big.len() as u64).unwrap();
        assert_eq!(scanned, vec![fnv_hex(b"abcd")]);

        let saved = dir.join("sample.pdf");
        sample().save(&saved).unwrap();
        let bytes = std::fs::read(&saved).unwrap();
        let mut file = std::fs::File::open(&saved).unwrap();
        let skipped = keys_skipping_streams(&mut file, bytes.len() as u64).unwrap();
        assert_eq!(skipped, image_keys_in_file(&bytes));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

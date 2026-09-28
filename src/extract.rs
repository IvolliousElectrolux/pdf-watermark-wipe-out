//! 从内容流里抽出可点选的元素: 文字, 图片, 表单, 以及会在多页重复的路径.
//!
//! 整页大的 Form 会拆开往下看. 小的 Form (常见的水印图章) 整块当成一个元素.

use std::collections::{HashMap, HashSet};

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
                            visiting,
                            out,
                            paths,
                        );
                    }
                }
            }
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
        let bytes = stream.get_plain_content().unwrap_or_else(|_| stream.content.clone());
        let hash = fnv_hex(&bytes);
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

fn fnv_hex(data: &[u8]) -> String {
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
}

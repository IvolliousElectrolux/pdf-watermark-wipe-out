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
    paint: Option<[u8; 3]>,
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
    paint: Option<[u8; 3]>,
}

pub struct Extracted {
    pub pages: Vec<PageGeom>,
    pub elements: Vec<Elem>,
}

pub fn extract(doc: &Document) -> Result<Extracted, String> {
    extract_with(doc, true)
}

/// 点选的指纹里没有路径时, 不收集路径. 乐谱里的音符路径很多, 跳过能少做一大截.
/// 颜色指纹会连路径和图片一起看, 并且只出现一页的这种颜色也留下.
pub fn extract_for(doc: &Document, marks: &[crate::model::Fingerprint]) -> Result<Extracted, String> {
    let want_color = marks.iter().any(|mark| mark.kind == "color");
    let record_paths = marks.iter().any(|mark| mark.kind == "path");
    let mut ink = ShapeInk::default();
    extract_opts(doc, record_paths, want_color, false, &mut ink)
}

/// 第一处 `#f4767b` 的形状指纹. 黑色路径直接跳过, 大图不解码.
pub fn pink_shape_keys(path: &std::path::Path) -> Result<Vec<String>, String> {
    let doc = Document::load(path).map_err(|err| format!("打不开 PDF: {err}"))?;
    let mut ink = ShapeInk {
        on: true,
        ..ShapeInk::default()
    };
    let _ = extract_opts(&doc, false, true, true, &mut ink)?;
    Ok(shape_keys_of(&ink))
}

pub(crate) fn extract_with(doc: &Document, record_paths: bool) -> Result<Extracted, String> {
    let mut ink = ShapeInk::default();
    extract_opts(doc, record_paths, false, false, &mut ink)
}

struct ShapeInk {
    on: bool,
    pts: Vec<(f32, f32)>,
    texts: Vec<String>,
    images: Vec<u64>,
}

impl Default for ShapeInk {
    fn default() -> Self {
        Self {
            on: false,
            pts: Vec::new(),
            texts: Vec::new(),
            images: Vec::new(),
        }
    }
}

fn extract_opts(
    doc: &Document,
    record_paths: bool,
    want_color: bool,
    stop_early: bool,
    ink: &mut ShapeInk,
) -> Result<Extracted, String> {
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
                    want_color,
                    ink,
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
                    want_color,
                    ink,
                    &mut HashSet::new(),
                    &mut raw,
                    &mut paths,
                );
            }
        }
        for item in merge_text(raw) {
            push_elem(&mut elements, page_index, &frame, item);
        }
        if stop_early
            && (elements.iter().any(|elem| elem.paint.is_some())
                || paths.iter().any(|path| path.paint.is_some()))
        {
            break;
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
        paint: raw.paint,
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
        if pages_hit < 2 && path.paint.is_none() {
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
            paint: path.paint,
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
    want_color: bool,
    ink: &mut ShapeInk,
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
                            if ink.on && raw.paint.is_some() {
                                ink.texts.push(raw.preview.clone());
                            }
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
                            want_color,
                            ink,
                            visiting,
                            out,
                            paths,
                        );
                    }
                }
            }
            "m" | "l" | "c" | "v" | "y" | "h" | "re" | "n" | "S" | "s" | "f" | "F" | "f*" | "B"
            | "B*" | "b" | "b*"
                if !record_paths && !(want_color && g_is_pink(&g)) => {}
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
                    ink,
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
    want_color: bool,
    ink: &mut ShapeInk,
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
        let content = match smask_hash(doc, stream) {
            Some(mask) => format!("image:{hash}|{mask}"),
            None => format!("image:{hash}"),
        };
        out.push(Raw {
            kind: ElemKind::Image,
            content,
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
            paint: if want_color {
                pink_image_paint(stream, ink)
            } else {
                None
            },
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
    // 颜色匹配要进到小表单里面, 只去掉这种颜色, 不把整块表单删掉.
    let descend = huge || want_color;
    if descend {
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
                want_color,
                ink,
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
            paint: None,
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
    ink: &mut ShapeInk,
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
        paint: mark_paint(operator, g),
    });
    if ink.on && paths.last().is_some_and(|path| path.paint.is_some()) {
        if !ink.pts.is_empty() {
            ink.pts.push((f32::NAN, f32::NAN));
        }
        for (x, y) in pts.iter().take(160) {
            if ink.pts.len() >= 6000 {
                break;
            }
            let (dx, dy) = frame.map_point(*x, *y);
            ink.pts.push((dx, dy));
        }
    }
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
        paint: text_paint(g),
    })
}

fn g_is_pink(g: &GState) -> bool {
    crate::model::near_mark_color(crate::model::rgb_bytes(g.fill))
        || crate::model::near_mark_color(crate::model::rgb_bytes(g.stroke))
}

fn mark_paint(operator: &str, g: &GState) -> Option<[u8; 3]> {
    let filled = matches!(operator, "f" | "F" | "f*" | "B" | "B*" | "b" | "b*");
    let stroked = matches!(operator, "S" | "s" | "B" | "B*" | "b" | "b*");
    if filled {
        let rgb = crate::model::rgb_bytes(g.fill);
        if crate::model::near_mark_color(rgb) {
            return Some(rgb);
        }
    }
    if stroked {
        let rgb = crate::model::rgb_bytes(g.stroke);
        if crate::model::near_mark_color(rgb) {
            return Some(rgb);
        }
    }
    None
}

fn text_paint(g: &GState) -> Option<[u8; 3]> {
    let fill = crate::model::rgb_bytes(g.fill);
    if crate::model::near_mark_color(fill) {
        return Some(fill);
    }
    let stroke = crate::model::rgb_bytes(g.stroke);
    crate::model::near_mark_color(stroke).then_some(stroke)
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
                    if prev.paint.is_none() {
                        prev.paint = item.paint;
                    }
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
    visit_image_streams(file, file_len, |_dict, bytes| {
        keys.insert(fnv_hex(bytes));
        false
    })?;
    let mut keys: Vec<_> = keys.into_iter().collect();
    keys.sort();
    Ok(keys)
}

/// 返回 true 则停止继续找.
fn visit_image_streams(
    file: &mut std::fs::File,
    file_len: u64,
    mut visit: impl FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), std::io::Error> {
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
            LengthHit::Stream {
                data_at,
                length,
                is_image,
                dict_start,
                stream_at,
            } => {
                let data_pos = at + data_at as u64;
                let end = match data_pos.checked_add(length as u64) {
                    Some(end) if end <= file_len => end,
                    _ => {
                        window.drain(..rel + 7);
                        at += (rel as u64) + 7;
                        continue;
                    }
                };
                let stop = if is_image {
                    let bytes = read_span(file, &mut file_pos, at, &window, data_pos, length)?;
                    let dict = if dict_start < stream_at && stream_at <= window.len() {
                        window[dict_start..stream_at].to_vec()
                    } else {
                        Vec::new()
                    };
                    visit(&dict, &bytes)
                } else {
                    false
                };
                jump_to(file, &mut file_pos, &mut at, &mut window, end)?;
                if stop {
                    break;
                }
            }
        }
    }
    Ok(())
}

enum LengthHit {
    Ignore { advance: usize },
    NeedMore,
    Stream {
        data_at: usize,
        length: usize,
        is_image: bool,
        dict_start: usize,
        stream_at: usize,
    },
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
        dict_start,
        stream_at,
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

/// 按图片字节去掉对应的 `Do`. 钥匙写成 `彩色图|遮罩` 时, 遮罩相同的另一张图也去掉.
/// 不解析音符路径.
pub fn strip_image_hashes(doc: &mut Document, hashes: &[String]) -> Result<usize, String> {
    let (image_hashes, mask_hashes) = split_image_keys(hashes);
    if image_hashes.is_empty() && mask_hashes.is_empty() {
        return Ok(0);
    }
    let mut listed = Vec::new();
    for (id, obj) in &doc.objects {
        let Ok(stream) = obj.as_stream() else {
            continue;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .and_then(Object::as_name)
            .unwrap_or(b"");
        if subtype != b"Image" {
            continue;
        }
        let mask = stream
            .dict
            .get(b"SMask")
            .ok()
            .and_then(|value| value.as_reference().ok());
        listed.push((*id, fnv_hex(&stream.content), mask));
    }
    let by_id: HashMap<ObjectId, String> = listed
        .iter()
        .map(|(id, hash, _)| (*id, hash.clone()))
        .collect();
    let mut targets = HashSet::new();
    for (id, hash, mask) in &listed {
        if image_hashes.contains(hash.as_str()) {
            targets.insert(*id);
        }
        if let Some(mask_id) = mask {
            if by_id
                .get(mask_id)
                .is_some_and(|mask_hash| mask_hashes.contains(mask_hash.as_str()))
            {
                targets.insert(*id);
            }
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

fn smask_hash(doc: &Document, stream: &Stream) -> Option<String> {
    let id = stream.dict.get(b"SMask").ok()?.as_reference().ok()?;
    let mask = doc.get_object(id).ok()?.as_stream().ok()?;
    Some(fnv_hex(&mask.content))
}

/// `彩色图` 或 `彩色图|遮罩`. 旧记录只有彩色图.
fn split_image_keys(hashes: &[String]) -> (HashSet<&str>, HashSet<&str>) {
    let mut images = HashSet::new();
    let mut masks = HashSet::new();
    for item in hashes {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        match item.split_once('|') {
            Some((image, mask)) => {
                if !image.is_empty() {
                    images.insert(image);
                }
                if !mask.is_empty() {
                    masks.insert(mask);
                }
            }
            None => {
                images.insert(item);
            }
        }
    }
    (images, masks)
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

pub struct Gray {
    pub w: u32,
    pub h: u32,
    pub pix: Vec<u8>,
}

/// 按精确字节钥匙取出一张图, 解码成灰度. 解不了就返回 None, 该类保持原样.
pub fn gray_for_hash(path: &std::path::Path, want: &str) -> Option<Gray> {
    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len <= 1024 * 1024 {
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).ok()?;
        return gray_for_hash_buf(&buf, want);
    }
    let mut found = None;
    visit_image_streams(&mut file, file_len, |dict, bytes| {
        if fnv_hex(bytes) != want {
            return false;
        }
        found = decode_image(dict, bytes);
        true
    })
    .ok()?;
    found
}

pub(crate) fn gray_for_hash_buf(buf: &[u8], want: &str) -> Option<Gray> {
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
            if buf.get(end).is_none_or(|byte| !is_pdf_name(*byte)) {
                if let Some((dict, data)) = image_dict_and_data(buf, at) {
                    if fnv_hex(data) == want {
                        return decode_image(dict, data);
                    }
                }
            }
        }
        i = j.max(at + 8);
    }
    None
}

fn image_dict_and_data(buf: &[u8], subtype_at: usize) -> Option<(&[u8], &[u8])> {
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
    Some((dict, data))
}

fn pink_image_paint(stream: &Stream, ink: &mut ShapeInk) -> Option<[u8; 3]> {
    if !ink.on {
        return image_is_pink(stream).then_some(crate::model::MARK_RGB);
    }
    let bits = image_shape_bits(stream)?;
    ink.images.push(bits);
    Some(crate::model::MARK_RGB)
}

fn image_shape_bits(stream: &Stream) -> Option<u64> {
    let w = dict_u32(&stream.dict, b"Width")?;
    let h = dict_u32(&stream.dict, b"Height")?;
    if w > 1600 || h > 1600 {
        return None;
    }
    let mask = image_pink_mask(stream)?;
    dhash(mask.w, mask.h, &mask.pix)
}

fn image_is_pink(stream: &Stream) -> bool {
    let data = if stream.dict.get(b"Filter").is_ok() {
        stream
            .get_plain_content()
            .unwrap_or_else(|_| stream.content.clone())
    } else {
        stream.content.clone()
    };
    if data.starts_with(&[0xFF, 0xD8]) {
        return jpeg_has_pink(&data);
    }
    let Some(w) = dict_u32(&stream.dict, b"Width") else {
        return false;
    };
    let Some(h) = dict_u32(&stream.dict, b"Height") else {
        return false;
    };
    if w == 0 || h == 0 || w > 8000 || h > 8000 {
        return false;
    }
    if dict_u32_either(&stream.dict, b"BitsPerComponent").unwrap_or(8) != 8 {
        return false;
    }
    let colors = match dict_name(&stream.dict, b"ColorSpace").as_deref() {
        Some(b"DeviceGray") | Some(b"G") => 1,
        Some(b"DeviceCMYK") | Some(b"CMYK") => 4,
        _ => 3,
    };
    let predictor = dict_u32_either(&stream.dict, b"Predictor").unwrap_or(1) as usize;
    let row = match (w as usize).checked_mul(colors) {
        Some(row) => row,
        None => return false,
    };
    let samples = if predictor >= 10 {
        match png_unfilter(&data, row, colors, h as usize) {
            Some(samples) => samples,
            None => return false,
        }
    } else if predictor == 2 {
        match tiff_unpredict(&data, row, colors, h as usize) {
            Some(samples) => samples,
            None => return false,
        }
    } else if predictor == 1 {
        let need = match row.checked_mul(h as usize) {
            Some(need) => need,
            None => return false,
        };
        if data.len() < need {
            return false;
        }
        data[..need].to_vec()
    } else {
        return false;
    };
    samples_have_pink(colors, &samples)
}

fn image_pink_mask(stream: &Stream) -> Option<Gray> {
    let data = if stream.dict.get(b"Filter").is_ok() {
        stream
            .get_plain_content()
            .unwrap_or_else(|_| stream.content.clone())
    } else {
        stream.content.clone()
    };
    if data.starts_with(&[0xFF, 0xD8]) {
        let img = image::load_from_memory(&data).ok()?;
        return mask_of(3, img.to_rgb8().as_raw(), img.width(), img.height());
    }
    if !image_is_pink(stream) {
        return None;
    }
    let w = dict_u32(&stream.dict, b"Width")?;
    let h = dict_u32(&stream.dict, b"Height")?;
    let colors = match dict_name(&stream.dict, b"ColorSpace").as_deref() {
        Some(b"DeviceGray") | Some(b"G") => 1,
        Some(b"DeviceCMYK") | Some(b"CMYK") => 4,
        _ => 3,
    };
    let predictor = dict_u32_either(&stream.dict, b"Predictor").unwrap_or(1) as usize;
    let row = (w as usize).checked_mul(colors)?;
    let samples = if predictor >= 10 {
        png_unfilter(&data, row, colors, h as usize)?
    } else if predictor == 2 {
        tiff_unpredict(&data, row, colors, h as usize)?
    } else if predictor == 1 {
        let need = row.checked_mul(h as usize)?;
        if data.len() < need {
            return None;
        }
        data[..need].to_vec()
    } else {
        return None;
    };
    mask_of(colors, &samples, w, h)
}

fn mask_of(colors: usize, samples: &[u8], w: u32, h: u32) -> Option<Gray> {
    if colors == 0 || w == 0 || h == 0 {
        return None;
    }
    let n = (w as usize).checked_mul(h as usize)?;
    if samples.len() < n * colors {
        return None;
    }
    if !samples_have_pink(colors, samples) {
        return None;
    }
    let mut pix = vec![255u8; n];
    for i in 0..n {
        let o = i * colors;
        let rgb = match colors {
            1 => {
                let g = samples[o];
                [g, g, g]
            }
            4 => cmyk_u8(
                samples[o],
                samples.get(o + 1).copied().unwrap_or(0),
                samples.get(o + 2).copied().unwrap_or(0),
                samples.get(o + 3).copied().unwrap_or(0),
            ),
            _ => [
                samples[o],
                samples.get(o + 1).copied().unwrap_or(0),
                samples.get(o + 2).copied().unwrap_or(0),
            ],
        };
        if crate::model::near_mark_color_image(rgb) {
            pix[i] = 0;
        }
    }
    Some(Gray { w, h, pix })
}

fn jpeg_has_pink(data: &[u8]) -> bool {
    let Ok(img) = image::load_from_memory(data) else {
        return false;
    };
    if img.width() == 0 || img.height() == 0 || img.width() > 8000 || img.height() > 8000 {
        return false;
    }
    let rgb = img.to_rgb8();
    samples_have_pink(3, rgb.as_raw())
}

fn samples_have_pink(colors: usize, samples: &[u8]) -> bool {
    if colors == 0 {
        return false;
    }
    let n = samples.len() / colors;
    if n == 0 {
        return false;
    }
    let step = (n / 8000).max(1);
    let mut seen = 0u32;
    let mut pink = 0u32;
    let mut ink = 0u32;
    let mut i = 0;
    while i < n {
        let o = i * colors;
        let rgb = match colors {
            1 => {
                let g = samples[o];
                [g, g, g]
            }
            4 => cmyk_u8(
                samples[o],
                samples.get(o + 1).copied().unwrap_or(0),
                samples.get(o + 2).copied().unwrap_or(0),
                samples.get(o + 3).copied().unwrap_or(0),
            ),
            _ => [
                samples[o],
                samples.get(o + 1).copied().unwrap_or(0),
                samples.get(o + 2).copied().unwrap_or(0),
            ],
        };
        seen += 1;
        let lo = rgb[0].min(rgb[1]).min(rgb[2]);
        if lo < 245 {
            ink += 1;
        }
        if crate::model::near_mark_color_image(rgb) {
            pink += 1;
        }
        i += step;
    }
    if seen <= 64 {
        return pink > 0;
    }
    pink >= 24 && pink * 2 >= ink.max(1)
}

fn cmyk_u8(c: u8, m: u8, y: u8, k: u8) -> [u8; 3] {
    let c = f32::from(c) / 255.0;
    let m = f32::from(m) / 255.0;
    let y = f32::from(y) / 255.0;
    let k = f32::from(k) / 255.0;
    [
        ((1.0 - c) * (1.0 - k) * 255.0).round() as u8,
        ((1.0 - m) * (1.0 - k) * 255.0).round() as u8,
        ((1.0 - y) * (1.0 - k) * 255.0).round() as u8,
    ]
}

fn dict_u32(dict: &Dictionary, key: &[u8]) -> Option<u32> {
    let n = number(dict.get(key).ok()?)?;
    (n >= 1.0).then_some(n as u32)
}

fn dict_u32_either(dict: &Dictionary, key: &[u8]) -> Option<u32> {
    if let Some(n) = dict_u32(dict, key) {
        return Some(n);
    }
    let parms = dict.get(b"DecodeParms").ok()?.as_dict().ok()?;
    dict_u32(parms, key)
}

fn dict_name(dict: &Dictionary, key: &[u8]) -> Option<Vec<u8>> {
    match dict.get(key).ok()? {
        Object::Name(name) => Some(name.clone()),
        Object::Array(items) => items.iter().find_map(|item| match item {
            Object::Name(name) => Some(name.clone()),
            _ => None,
        }),
        _ => None,
    }
}

fn decode_image(dict: &[u8], data: &[u8]) -> Option<Gray> {
    if data.starts_with(&[0xFF, 0xD8]) || filter_has(dict, b"DCTDecode") {
        let img = image::load_from_memory(data).ok()?;
        if img.width() == 0 || img.height() == 0 || img.width() > 8000 || img.height() > 8000 {
            return None;
        }
        let gray = img.to_luma8();
        return Some(Gray {
            w: gray.width(),
            h: gray.height(),
            pix: gray.into_raw(),
        });
    }
    let raw = if filter_has(dict, b"FlateDecode") {
        inflate(data)?
    } else if filter_has(dict, b"DCTDecode") {
        return None;
    } else {
        data.to_vec()
    };
    let w = pdf_nat(dict, b"/Width")? as u32;
    let h = pdf_nat(dict, b"/Height")? as u32;
    if w == 0 || h == 0 || w > 8000 || h > 8000 {
        return None;
    }
    let bpc = pdf_nat(dict, b"/BitsPerComponent").unwrap_or(8);
    if bpc != 8 {
        return None;
    }
    let colors = pdf_nat(dict, b"/Colors").unwrap_or_else(|| colors_of(dict));
    if colors == 0 || colors > 4 {
        return None;
    }
    let predictor = pdf_nat(dict, b"/Predictor").unwrap_or(1);
    let row = (w as usize).checked_mul(colors)?;
    let samples = if predictor >= 10 {
        png_unfilter(&raw, row, colors, h as usize)?
    } else if predictor == 2 {
        tiff_unpredict(&raw, row, colors, h as usize)?
    } else if predictor == 1 {
        let need = row.checked_mul(h as usize)?;
        if raw.len() < need {
            return None;
        }
        raw[..need].to_vec()
    } else {
        return None;
    };
    to_gray(w, h, colors, &samples)
}

fn filter_has(dict: &[u8], name: &[u8]) -> bool {
    let Some(at) = memchr::memmem::find(dict, b"/Filter") else {
        return false;
    };
    let end = (at + 80).min(dict.len());
    dict[at..end].windows(name.len()).any(|item| item == name)
}

fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut zlib = flate2::read::ZlibDecoder::new(data);
    if zlib.read_to_end(&mut out).is_ok() && !out.is_empty() {
        return Some(out);
    }
    out.clear();
    let mut raw = flate2::read::DeflateDecoder::new(data);
    raw.read_to_end(&mut out).ok()?;
    (!out.is_empty()).then_some(out)
}

fn colors_of(dict: &[u8]) -> usize {
    let Some(name) = name_after(dict, b"/ColorSpace") else {
        return 3;
    };
    match name {
        b"DeviceGray" | b"G" => 1,
        b"DeviceCMYK" | b"CMYK" => 4,
        _ => 3,
    }
}

fn name_after<'a>(dict: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut i = 0;
    while i + key.len() < dict.len() {
        let Some(rel) = memchr::memmem::find(&dict[i..], key) else {
            return None;
        };
        let at = i + rel;
        let end = at + key.len();
        if dict.get(end).is_some_and(|byte| is_pdf_name(*byte)) {
            i = end;
            continue;
        }
        let mut j = skip_pdf_ws(dict, end);
        if dict.get(j) == Some(&b'[') {
            j = skip_pdf_ws(dict, j + 1);
        }
        if dict.get(j) != Some(&b'/') {
            i = end;
            continue;
        }
        j += 1;
        let start = j;
        while dict.get(j).is_some_and(|byte| is_pdf_name(*byte)) {
            j += 1;
        }
        if j == start {
            i = end;
            continue;
        }
        return Some(&dict[start..j]);
    }
    None
}

fn pdf_nat(dict: &[u8], key: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + key.len() < dict.len() {
        let Some(rel) = memchr::memmem::find(&dict[i..], key) else {
            return None;
        };
        let at = i + rel;
        let end = at + key.len();
        if dict.get(end).is_some_and(|byte| is_pdf_name(*byte)) {
            i = end;
            continue;
        }
        let j = skip_pdf_ws(dict, end);
        let mut k = j;
        while dict.get(k).is_some_and(|byte| byte.is_ascii_digit()) {
            k += 1;
        }
        if k == j {
            i = end;
            continue;
        }
        let after = skip_pdf_ws(dict, k);
        if dict.get(after).is_some_and(|byte| byte.is_ascii_digit()) {
            i = k;
            continue;
        }
        return std::str::from_utf8(&dict[j..k]).ok()?.parse().ok();
    }
    None
}

fn png_unfilter(raw: &[u8], row: usize, colors: usize, height: usize) -> Option<Vec<u8>> {
    if row == 0 || colors == 0 || height == 0 {
        return None;
    }
    let stride = row + 1;
    if raw.len() < stride * height {
        return None;
    }
    let bpp = colors;
    let mut out = vec![0u8; row * height];
    let mut prev = vec![0u8; row];
    for y in 0..height {
        let filter = raw[y * stride];
        let src = &raw[y * stride + 1..y * stride + 1 + row];
        let dst = y * row;
        for i in 0..row {
            let x = src[i];
            let a = if i >= bpp { out[dst + i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let val = match filter {
                0 => x,
                1 => x.wrapping_add(a),
                2 => x.wrapping_add(b),
                3 => x.wrapping_add(((u16::from(a) + u16::from(b)) / 2) as u8),
                4 => x.wrapping_add(paeth(a, b, c)),
                _ => return None,
            };
            out[dst + i] = val;
        }
        prev.copy_from_slice(&out[dst..dst + row]);
    }
    Some(out)
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a = i16::from(a);
    let b = i16::from(b);
    let c = i16::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

fn tiff_unpredict(raw: &[u8], row: usize, colors: usize, height: usize) -> Option<Vec<u8>> {
    let need = row.checked_mul(height)?;
    if colors == 0 || raw.len() < need {
        return None;
    }
    let mut out = raw[..need].to_vec();
    for y in 0..height {
        let base = y * row;
        for i in colors..row {
            out[base + i] = out[base + i].wrapping_add(out[base + i - colors]);
        }
    }
    Some(out)
}

fn to_gray(w: u32, h: u32, colors: usize, samples: &[u8]) -> Option<Gray> {
    let n = (w as usize).checked_mul(h as usize)?;
    if samples.len() < n * colors {
        return None;
    }
    let mut pix = vec![0u8; n];
    for i in 0..n {
        let o = i * colors;
        pix[i] = match colors {
            1 => samples[o],
            4 => {
                let c = f32::from(samples[o]) / 255.0;
                let m = f32::from(samples[o + 1]) / 255.0;
                let y = f32::from(samples[o + 2]) / 255.0;
                let k = f32::from(samples[o + 3]) / 255.0;
                let r = (1.0 - c) * (1.0 - k);
                let g = (1.0 - m) * (1.0 - k);
                let b = (1.0 - y) * (1.0 - k);
                ((0.299 * r + 0.587 * g + 0.114 * b).clamp(0.0, 1.0) * 255.0) as u8
            }
            _ => {
                let r = u16::from(samples[o]);
                let g = u16::from(samples.get(o + 1).copied().unwrap_or(255));
                let b = u16::from(samples.get(o + 2).copied().unwrap_or(255));
                ((r * 77 + g * 150 + b * 29) / 256) as u8
            }
        };
    }
    Some(Gray { w, h, pix })
}

fn shape_keys_of(ink: &ShapeInk) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(bits) = raster_dhash(&ink.pts) {
        keys.push(format!("{bits:016x}"));
    }
    for bits in &ink.images {
        let hex = format!("{bits:016x}");
        if !keys.contains(&hex) {
            keys.push(hex);
        }
    }
    if keys.is_empty() && !ink.texts.is_empty() {
        let mut texts = ink.texts.clone();
        texts.sort();
        texts.dedup();
        keys.push(format!("t:{}", fnv_hex(texts.join("\n").as_bytes())));
    }
    keys
}

fn raster_dhash(pts: &[(f32, f32)]) -> Option<u64> {
    let valid: Vec<(f32, f32)> = pts.iter().copied().filter(|p| p.0.is_finite() && p.1.is_finite()).collect();
    if valid.len() < 2 {
        return None;
    }
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for (x, y) in &valid {
        min_x = min_x.min(*x);
        min_y = min_y.min(*y);
        max_x = max_x.max(*x);
        max_y = max_y.max(*y);
    }
    let span_x = (max_x - min_x).max(1.0);
    let span_y = (max_y - min_y).max(1.0);
    const N: u32 = 96;
    let mut pix = vec![255u8; (N * N) as usize];
    let mut sub = Vec::new();
    let flush = |sub: &mut Vec<(f32, f32)>, pix: &mut [u8]| {
        if sub.len() >= 3 && sub.len() <= 5 {
            fill_box(pix, N, sub, min_x, min_y, span_x, span_y);
        }
        for pair in sub.windows(2) {
            draw_line(pix, N, pair[0], pair[1], min_x, min_y, span_x, span_y);
        }
        sub.clear();
    };
    for point in pts {
        if !point.0.is_finite() || !point.1.is_finite() {
            flush(&mut sub, &mut pix);
            continue;
        }
        sub.push(*point);
    }
    flush(&mut sub, &mut pix);
    dhash(N, N, &pix)
}

fn to_grid(x: f32, y: f32, n: u32, min_x: f32, min_y: f32, span_x: f32, span_y: f32) -> (i32, i32) {
    let scale = (n - 1) as f32 / span_x.max(span_y);
    let ox = ((n - 1) as f32 - span_x * scale) * 0.5;
    let oy = ((n - 1) as f32 - span_y * scale) * 0.5;
    let gx = (ox + (x - min_x) * scale).round() as i32;
    let gy = (oy + (y - min_y) * scale).round() as i32;
    (gx.clamp(0, n as i32 - 1), gy.clamp(0, n as i32 - 1))
}

fn fill_box(pix: &mut [u8], n: u32, pts: &[(f32, f32)], min_x: f32, min_y: f32, span_x: f32, span_y: f32) {
    let mut x0 = n as i32;
    let mut y0 = n as i32;
    let mut x1 = 0i32;
    let mut y1 = 0i32;
    for (x, y) in pts {
        let (gx, gy) = to_grid(*x, *y, n, min_x, min_y, span_x, span_y);
        x0 = x0.min(gx);
        y0 = y0.min(gy);
        x1 = x1.max(gx);
        y1 = y1.max(gy);
    }
    for y in y0..=y1 {
        for x in x0..=x1 {
            pix[(y as u32 * n + x as u32) as usize] = 0;
        }
    }
}

fn draw_line(
    pix: &mut [u8],
    n: u32,
    a: (f32, f32),
    b: (f32, f32),
    min_x: f32,
    min_y: f32,
    span_x: f32,
    span_y: f32,
) {
    let (mut x0, mut y0) = to_grid(a.0, a.1, n, min_x, min_y, span_x, span_y);
    let (x1, y1) = to_grid(b.0, b.1, n, min_x, min_y, span_x, span_y);
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx - dy;
    loop {
        stamp(pix, n, x0, y0);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = err * 2;
        if e2 > -dy {
            err -= dy;
            x0 += sx;
        }
        if e2 < dx {
            err += dx;
            y0 += sy;
        }
    }
}

fn stamp(pix: &mut [u8], n: u32, x: i32, y: i32) {
    for dy in -1..=1 {
        for dx in -1..=1 {
            let xx = x + dx;
            let yy = y + dy;
            if xx >= 0 && yy >= 0 && xx < n as i32 && yy < n as i32 {
                pix[(yy as u32 * n + xx as u32) as usize] = 0;
            }
        }
    }
}

/// 裁掉四周底色后做成 8×8 差分指纹. 位置不同、分辨率接近的同一张水印会对上.
pub(crate) fn dhash(w: u32, h: u32, pix: &[u8]) -> Option<u64> {
    if w < 4 || h < 4 || pix.len() < (w as usize) * (h as usize) {
        return None;
    }
    let (x0, y0, x1, y1) = hash_rect(w, h, pix);
    let cw = x1 - x0;
    let ch = y1 - y0;
    if cw < 4 || ch < 4 {
        return None;
    }
    let mut samples = [0u8; 9 * 8];
    let mut min_v = 255u8;
    let mut max_v = 0u8;
    for gy in 0..8u32 {
        for gx in 0..9u32 {
            let value = box_sample(pix, w, x0, y0, cw, ch, gx, gy);
            samples[(gy * 9 + gx) as usize] = value;
            min_v = min_v.min(value);
            max_v = max_v.max(value);
        }
    }
    if u16::from(max_v) - u16::from(min_v) < 12 {
        return None;
    }
    let mut bits = 0u64;
    for y in 0..8u32 {
        for x in 0..8u32 {
            if samples[(y * 9 + x) as usize] > samples[(y * 9 + x + 1) as usize] {
                bits |= 1u64 << (y * 8 + x);
            }
        }
    }
    Some(bits)
}

fn hash_rect(w: u32, h: u32, pix: &[u8]) -> (u32, u32, u32, u32) {
    let bg = border_luma(w, h, pix);
    let mut x0 = w;
    let mut y0 = h;
    let mut x1 = 0u32;
    let mut y1 = 0u32;
    let mut ink = 0u32;
    for y in 0..h {
        for x in 0..w {
            let value = pix[(y * w + x) as usize];
            if (i16::from(value) - i16::from(bg)).unsigned_abs() <= 18 {
                continue;
            }
            ink += 1;
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x + 1);
            y1 = y1.max(y + 1);
        }
    }
    let full = w.saturating_mul(h);
    let area = x1.saturating_sub(x0).saturating_mul(y1.saturating_sub(y0));
    if ink < 16 || area < 16 || area * 10 > full * 7 {
        return (0, 0, w, h);
    }
    (x0, y0, x1, y1)
}

fn border_luma(w: u32, h: u32, pix: &[u8]) -> u8 {
    let corners = [
        pix[0],
        pix[(w - 1) as usize],
        pix[((h - 1) * w) as usize],
        pix[(h * w - 1) as usize],
    ];
    let sum: u16 = corners.iter().map(|item| u16::from(*item)).sum();
    (sum / 4) as u8
}

fn box_sample(pix: &[u8], w: u32, x0: u32, y0: u32, cw: u32, ch: u32, gx: u32, gy: u32) -> u8 {
    let xa = x0 + cw * gx / 9;
    let xb = (x0 + cw * (gx + 1) / 9).max(xa + 1);
    let ya = y0 + ch * gy / 8;
    let yb = (y0 + ch * (gy + 1) / 8).max(ya + 1);
    let mut sum = 0u32;
    let mut n = 0u32;
    for y in ya..yb.min(y0 + ch) {
        for x in xa..xb.min(x0 + cw) {
            sum += u32::from(pix[(y * w + x) as usize]);
            n += 1;
        }
    }
    if n == 0 {
        255
    } else {
        (sum / n) as u8
    }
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
    fn shared_soft_mask_strips_the_other_image() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let mask_id = doc.add_object(Object::Stream(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            b"MASK".to_vec(),
        )));
        let image = |doc: &mut Document, bytes: &[u8], masked: bool| {
            let mut dict = dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            };
            if masked {
                dict.set("SMask", Object::Reference(mask_id));
            }
            doc.add_object(Object::Stream(Stream::new(dict, bytes.to_vec())))
        };
        let image_a = image(&mut doc, b"AAAA", true);
        let image_b = image(&mut doc, b"BBBB", true);
        let image_c = image(&mut doc, b"CCCC", false);
        let content = lopdf::content::Content {
            operations: vec![
                op("q", vec![]),
                op("cm", vec![40.into(), 0.into(), 0.into(), 40.into(), 10.into(), 10.into()]),
                op("Do", vec!["ImA".into()]),
                op("Q", vec![]),
                op("q", vec![]),
                op("cm", vec![40.into(), 0.into(), 0.into(), 40.into(), 60.into(), 10.into()]),
                op("Do", vec!["ImB".into()]),
                op("Q", vec![]),
                op("q", vec![]),
                op("cm", vec![40.into(), 0.into(), 0.into(), 40.into(), 110.into(), 10.into()]),
                op("Do", vec!["ImC".into()]),
                op("Q", vec![]),
            ],
        };
        let content_id = doc.add_object(Object::Stream(Stream::new(
            dictionary! {},
            content.encode().unwrap(),
        )));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "Contents" => Object::Reference(content_id),
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! {
                    "ImA" => Object::Reference(image_a),
                    "ImB" => Object::Reference(image_b),
                    "ImC" => Object::Reference(image_c),
                },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Count" => 1,
                "Kids" => vec![Object::Reference(page_id)],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", Object::Reference(catalog_id));

        let extracted = extract(&doc).unwrap();
        let picked = extracted
            .elements
            .iter()
            .find(|elem| elem.content == format!("image:{}|{}", fnv_hex(b"AAAA"), fnv_hex(b"MASK")))
            .expect("带遮罩的图应记下遮罩钥匙");
        let key = picked.content.trim_start_matches("image:").to_string();
        let removed = strip_image_hashes(&mut doc, &[key]).unwrap();
        assert_eq!(removed, 2);
        let plain = doc
            .get_object(content_id)
            .unwrap()
            .as_stream()
            .unwrap()
            .get_plain_content()
            .unwrap();
        let text = String::from_utf8_lossy(&plain);
        assert!(!text.contains("ImA"), "{text}");
        assert!(!text.contains("ImB"), "{text}");
        assert!(text.contains("ImC"), "{text}");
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

    #[test]
    fn shifted_stamp_keeps_the_same_print() {
        let left = stamp(48, 36, 2, 3);
        let right = stamp(48, 36, 20, 14);
        let a = dhash(left.0, left.1, &left.2).unwrap();
        let b = dhash(right.0, right.1, &right.2).unwrap();
        assert_eq!(a, b, "同一图案挪个位置, 指纹应相同");
        let other = stripes(48, 36);
        let c = dhash(other.0, other.1, &other.2).unwrap();
        assert_ne!(a, c, "横条纹和这个图案的指纹不应相同");
    }

    fn stripes(w: u32, h: u32) -> (u32, u32, Vec<u8>) {
        let mut pix = vec![255u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                if y % 4 < 2 {
                    pix[(y * w + x) as usize] = 30;
                }
            }
        }
        (w, h, pix)
    }

    fn stamp(w: u32, h: u32, x: u32, y: u32) -> (u32, u32, Vec<u8>) {
        let mut pix = vec![255u8; (w * h) as usize];
        for yy in y..y + 14 {
            for xx in x..x + 10 {
                let edge = xx == x || xx == x + 9 || yy == y || yy == y + 13;
                let bar = xx > x + 3 && yy > y + 5 && yy < y + 9;
                if edge || bar {
                    pix[(yy * w + xx) as usize] = 36;
                }
            }
        }
        (w, h, pix)
    }

    #[test]
    fn shifted_outline_keeps_the_same_shape() {
        let square = |ox: f32, oy: f32| {
            vec![
                (ox, oy),
                (ox + 40.0, oy),
                (ox + 40.0, oy + 24.0),
                (ox + 20.0, oy + 24.0),
                (ox, oy + 24.0),
                (ox, oy + 12.0),
                (ox, oy),
            ]
        };
        let a = raster_dhash(&square(8.0, 12.0)).unwrap();
        let b = raster_dhash(&square(180.0, 420.0)).unwrap();
        assert_eq!(a, b, "同一形状挪个位置, 指纹应相同");
        let ell = vec![
            (0.0, 0.0),
            (0.0, 50.0),
            (14.0, 50.0),
            (14.0, 14.0),
            (46.0, 14.0),
            (46.0, 0.0),
            (0.0, 0.0),
        ];
        let c = raster_dhash(&ell).unwrap();
        assert_ne!(a, c, "方块和 L 形不应是同一形状");
    }

    #[test]
    fn pink_color_matches_anywhere() {
        use crate::model::{color_mark, hits};
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let mut pink_px = Vec::new();
        for _ in 0..4 {
            pink_px.extend_from_slice(&[0xf4, 0x76, 0x7b]);
        }
        let img_pink = doc.add_object(Object::Stream(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 2,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
            },
            pink_px,
        )));
        let img_gray = doc.add_object(Object::Stream(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            vec![40],
        )));
        let pink = 244.0_f32 / 255.0;
        let mid = 118.0_f32 / 255.0;
        let last = 123.0_f32 / 255.0;
        let ops = vec![
            op("rg", vec![Object::Real(pink), Object::Real(mid), Object::Real(last)]),
            op("re", vec![30.into(), 30.into(), 80.into(), 24.into()]),
            op("f", vec![]),
            op("re", vec![300.into(), 500.into(), 40.into(), 40.into()]),
            op("f", vec![]),
            op("BT", vec![]),
            op("Tf", vec!["F1".into(), 18.into()]),
            op("Tm", vec![1.into(), 0.into(), 0.into(), 1.into(), 80.into(), 200.into()]),
            op("Tj", vec![Object::string_literal("Preview")]),
            op("ET", vec![]),
            op("rg", vec![0.into(), 0.into(), 0.into()]),
            op("BT", vec![]),
            op("Tf", vec!["F1".into(), 12.into()]),
            op("Tm", vec![1.into(), 0.into(), 0.into(), 1.into(), 72.into(), 760.into()]),
            op("Tj", vec![Object::string_literal("Sonata")]),
            op("ET", vec![]),
            op("rg", vec![1.into(), 0.into(), 0.into()]),
            op("re", vec![10.into(), 700.into(), 20.into(), 12.into()]),
            op("f", vec![]),
            op("q", vec![]),
            op("cm", vec![40.into(), 0.into(), 0.into(), 20.into(), 100.into(), 200.into()]),
            op("Do", vec!["ImP".into()]),
            op("Q", vec![]),
            op("q", vec![]),
            op("cm", vec![20.into(), 0.into(), 0.into(), 20.into(), 400.into(), 200.into()]),
            op("Do", vec!["ImG".into()]),
            op("Q", vec![]),
        ];
        let content = lopdf::content::Content { operations: ops };
        let content_id = doc.add_object(Object::Stream(Stream::new(
            dictionary! {},
            content.encode().unwrap(),
        )));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "Contents" => Object::Reference(content_id),
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => Object::Reference(font_id) },
                "XObject" => dictionary! {
                    "ImP" => Object::Reference(img_pink),
                    "ImG" => Object::Reference(img_gray),
                },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Count" => 1,
                "Kids" => vec![Object::Reference(page_id)],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", Object::Reference(catalog_id));

        let mark = color_mark();
        assert!(same_mark(&mark, &color_mark()));
        let extracted = extract_for(&doc, &[mark.clone()]).unwrap();
        let matched: Vec<_> = extracted.elements.iter().filter(|elem| hits(elem, &mark)).collect();
        assert!(matched.len() >= 4, "两块路径, 一行字, 一张粉图, 实际 {}", matched.len());
        assert!(matched.iter().any(|elem| elem.kind == ElemKind::Text && elem.content.contains("Preview")));
        assert!(matched.iter().filter(|elem| elem.kind == ElemKind::Path).count() >= 2);
        assert!(matched.iter().any(|elem| elem.kind == ElemKind::Image));
        assert!(extracted.elements.iter().any(|elem| elem.content.contains("Sonata") && elem.paint.is_none()));
        assert!(extracted
            .elements
            .iter()
            .any(|elem| elem.kind == ElemKind::Image && elem.paint.is_none()));
        let edits = crate::model::edits_of(&matched);
        edit::apply(&mut doc, &edits).unwrap();
        let again = extract_for(&doc, &[mark.clone()]).unwrap();
        assert!(again.elements.iter().all(|elem| !hits(elem, &mark)));
        assert_eq!(again.elements.iter().filter(|elem| elem.content.contains("Sonata")).count(), 1);
        assert!(again.elements.iter().any(|elem| elem.kind == ElemKind::Image));
    }

}

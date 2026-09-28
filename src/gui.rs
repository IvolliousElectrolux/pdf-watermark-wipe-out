//! 打开 PDF, 在页面上点选或框选水印, 去掉每一页相同的元素.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::actions;
use gpui::prelude::*;
use gpui::{
    canvas, div, point, px, quad, rgb, rgba, size, App, Application, Bounds, Context, ExternalPaths,
    FocusHandle, Focusable, InteractiveElement, IntoElement, KeyBinding, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, RenderImage, ScrollDelta,
    ScrollWheelEvent, SharedString, StatefulInteractiveElement, Styled, Window, WindowBounds,
    WindowOptions,
};
use image::{Frame, RgbaImage};
use smallvec::smallvec;

use crate::batch::BatchReport;
use crate::model::{self, same_mark, Elem, Fingerprint, MemoryItem, PageGeom};
use crate::session::{self, Cmd, Evt, Opened, Updated};
use crate::ui_font;

actions!(
    wipe,
    [OpenFile, PrevPage, NextPage, FitView, RemoveSelected, SaveAs]
);

struct Mark {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    hot: bool,
}

struct Layout {
    scale: f32,
    ox: f32,
    oy: f32,
    page_w: f32,
    page_h: f32,
}

enum Drag {
    Pan { last_x: f32, last_y: f32 },
    Select { x0: f32, y0: f32, x1: f32, y1: f32, shift: bool },
}

pub struct WipeApp {
    focus_handle: FocusHandle,
    cmd: async_channel::Sender<Cmd>,
    source: Option<PathBuf>,
    output: PathBuf,
    saved: bool,
    pages: Vec<PageGeom>,
    elements: Vec<Elem>,
    repeated: HashSet<u64>,
    page: u32,
    image: Option<Arc<RenderImage>>,
    gpu_drop: Vec<Arc<RenderImage>>,
    view_bounds: Bounds<Pixels>,
    zoom: f32,
    pan: Point<f32>,
    user_zoomed: bool,
    selection: Vec<Fingerprint>,
    match_pages: usize,
    match_count: usize,
    drag: Option<Drag>,
    memory: Vec<MemoryItem>,
    batch_recursive: bool,
    batch_report: Option<Arc<BatchReport>>,
    status: SharedString,
    busy: bool,
    preview_error: Option<String>,
}

impl WipeApp {
    fn new(cx: &mut Context<Self>) -> Self {
        let (cmd, rx) = session::start();
        cx.spawn(async move |this, cx| {
            while let Ok(evt) = rx.recv().await {
                if this.update(cx, |app, cx| app.on_event(evt, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            focus_handle: cx.focus_handle(),
            cmd,
            source: None,
            output: PathBuf::new(),
            saved: false,
            pages: Vec::new(),
            elements: Vec::new(),
            repeated: HashSet::new(),
            page: 0,
            image: None,
            gpu_drop: Vec::new(),
            view_bounds: Bounds::default(),
            zoom: 1.0,
            pan: point(0.0, 0.0),
            user_zoomed: false,
            selection: Vec::new(),
            match_pages: 0,
            match_count: 0,
            drag: None,
            memory: Vec::new(),
            batch_recursive: true,
            batch_report: None,
            status: "打开 PDF. 没有对上记忆时, 点选或框选水印, 再去掉每一页相同的元素.".into(),
            busy: false,
            preview_error: None,
        }
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.cmd.try_send(cmd);
    }

    fn on_event(&mut self, evt: Evt, cx: &mut Context<Self>) {
        match evt {
            Evt::Failed(err) => {
                self.busy = false;
                self.status = err.into();
            }
            Evt::Memory(items) => {
                self.memory = items;
            }
            Evt::BatchProgress { done, total, name } => {
                self.busy = true;
                self.status = format!("正在处理 {}/{total}  {}", done + 1, clip(&name, 48)).into();
            }
            Evt::BatchDone(report) => {
                self.busy = false;
                let unmatched = report.unmatched.len();
                let failed = report.failed.len();
                self.status = format!(
                    "批量完成. 已去掉 {} 个, 没有对应水印 {unmatched} 个, 失败 {failed} 个.",
                    report.wiped
                )
                .into();
                self.batch_report = Some(Arc::new(report));
            }
            Evt::Opened(opened) => self.apply_opened(opened),
            Evt::Updated(updated) => self.apply_updated(updated),
            Evt::Page { page, image } => {
                if page == self.page {
                    self.busy = false;
                    match image {
                        Ok(rgb) => {
                            self.preview_error = None;
                            self.set_image(rgb);
                        }
                        Err(err) => {
                            self.preview_error = Some(err.clone());
                            self.status = err.into();
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    fn apply_opened(&mut self, opened: Opened) {
        self.busy = false;
        self.source = Some(opened.source.clone());
        self.output = opened.output.clone();
        self.saved = opened.saved;
        self.pages = opened.pages;
        self.elements = opened.elements;
        self.page = 0;
        self.user_zoomed = false;
        self.selection.clear();
        self.drag = None;
        self.memory = opened.memory;
        self.preview_error = opened.preview_error;
        self.rebuild_index();
        if let Some(rgb) = opened.image {
            self.set_image(rgb);
        } else {
            self.clear_image();
        }
        let name = opened
            .source
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("PDF");
        self.status = if opened.removed > 0 {
            format!(
                "「{name}」对上记忆, 已去掉 {} 处, 写到 {}",
                opened.removed,
                opened.output.display()
            )
            .into()
        } else {
            format!("「{name}」没有对上记忆. 点选或框选一个水印, 再去除并记住.").into()
        };
    }

    fn apply_updated(&mut self, updated: Updated) {
        self.busy = false;
        self.output = updated.output.clone();
        self.saved = updated.saved;
        self.pages = updated.pages;
        self.elements = updated.elements;
        self.page = updated.page.min(self.pages.len().saturating_sub(1) as u32);
        self.selection.clear();
        self.drag = None;
        self.memory = updated.memory;
        self.preview_error = updated.preview_error;
        self.rebuild_index();
        if let Some(rgb) = updated.image {
            self.set_image(rgb);
        }
        if updated.removed > 0 {
            self.status = format!(
                "去掉 {} 处, 新记住 {} 条, 写到 {}",
                updated.removed,
                updated.remembered,
                updated.output.display()
            )
            .into();
        } else if updated.saved {
            self.status = format!("已保存 {}", updated.output.display()).into();
        }
    }

    fn set_image(&mut self, rgb: image::RgbImage) {
        if let Some(old) = self.image.replace(rgb_to_render(&rgb)) {
            self.gpu_drop.push(old);
        }
    }

    fn clear_image(&mut self) {
        if let Some(old) = self.image.take() {
            self.gpu_drop.push(old);
        }
    }

    fn rebuild_index(&mut self) {
        self.repeated.clear();
        let mut groups: std::collections::HashMap<(String, i32, i32), HashSet<u32>> =
            std::collections::HashMap::new();
        for elem in &self.elements {
            let bucket = (
                (elem.nx / model::POS_TOL).round() as i32,
                (elem.ny / model::POS_TOL).round() as i32,
            );
            groups
                .entry((elem.content.clone(), bucket.0, bucket.1))
                .or_default()
                .insert(elem.page);
        }
        for elem in &self.elements {
            let bucket = (
                (elem.nx / model::POS_TOL).round() as i32,
                (elem.ny / model::POS_TOL).round() as i32,
            );
            if groups
                .get(&(elem.content.clone(), bucket.0, bucket.1))
                .is_some_and(|pages| pages.len() >= 2)
            {
                self.repeated.insert(elem.id);
            }
        }
        self.recompute_matches();
    }

    fn recompute_matches(&mut self) {
        let mut pages = HashSet::new();
        let mut count = 0;
        for elem in &self.elements {
            if self
                .selection
                .iter()
                .any(|mark| same_mark(&elem.fingerprint(), mark))
            {
                count += 1;
                pages.insert(elem.page);
            }
        }
        self.match_count = count;
        self.match_pages = pages.len();
    }

    fn open_files(&mut self, cx: &mut Context<Self>) {
        let Some(file) = rfd::FileDialog::new()
            .set_title("打开 PDF")
            .add_filter("PDF", &["pdf"])
            .pick_file()
        else {
            return;
        };
        self.open_path(file, cx);
    }

    fn open_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        {
            self.status = "只打开 PDF.".into();
            cx.notify();
            return;
        }
        self.busy = true;
        self.status = format!("正在读取 {}", path.display()).into();
        self.send(Cmd::Open(path));
        cx.notify();
    }

    fn show_page(&mut self, page: u32, cx: &mut Context<Self>) {
        if self.pages.is_empty() || self.busy {
            return;
        }
        let page = page.min(self.pages.len() as u32 - 1);
        if page == self.page && self.image.is_some() {
            return;
        }
        self.page = page;
        self.user_zoomed = false;
        self.busy = true;
        self.send(Cmd::Render { page });
        cx.notify();
    }

    fn fit(&mut self, cx: &mut Context<Self>) {
        self.user_zoomed = false;
        self.pan = point(0.0, 0.0);
        cx.notify();
    }

    fn remove_selected(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.selection.is_empty() || self.source.is_none() {
            return;
        }
        self.busy = true;
        self.status = "正在去掉选中的元素…".into();
        self.send(Cmd::Remove {
            marks: self.selection.clone(),
            page: self.page,
        });
        cx.notify();
    }

    fn save_as(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.source.is_none() {
            return;
        }
        let mut dialog = rfd::FileDialog::new()
            .set_title("另存 PDF")
            .add_filter("PDF", &["pdf"]);
        if let Some(name) = self.output.file_name().and_then(|s| s.to_str()) {
            dialog = dialog.set_file_name(name);
        }
        let Some(path) = dialog.save_file() else {
            return;
        };
        let path = if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        {
            path
        } else {
            path.with_extension("pdf")
        };
        self.busy = true;
        self.send(Cmd::SaveAs {
            path,
            page: self.page,
        });
        cx.notify();
    }

    fn batch_dirs(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.memory.is_empty() {
            self.status = "还没有记住的水印. 先点选一处, 去除并记住, 再批量处理.".into();
            cx.notify();
            return;
        }
        let range = if self.batch_recursive {
            "含子目录"
        } else {
            "仅当前目录"
        };
        let Some(src) = rfd::FileDialog::new()
            .set_title(format!("选择要处理的目录 ({range})"))
            .pick_folder()
        else {
            return;
        };
        let mut out_dialog =
            rfd::FileDialog::new().set_title(format!("选择输出目录 ({range})"));
        if let Some(parent) = src.parent().filter(|path| path.is_dir()) {
            out_dialog = out_dialog.set_directory(parent);
        }
        let Some(dst) = out_dialog.pick_folder() else {
            return;
        };
        self.busy = true;
        self.batch_report = None;
        self.status = format!("正在扫描 ({range}) {}", src.display()).into();
        self.send(Cmd::Batch {
            src,
            dst,
            recursive: self.batch_recursive,
        });
        cx.notify();
    }

    fn batch_recursive_btn(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self.batch_recursive;
        let enabled = !self.busy;
        div()
            .id("batch-recursive")
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .text_sm()
            .cursor_pointer()
            .bg(if on { rgb(0x1d4ed8) } else { rgb(0xffffff) })
            .border_color(if on { rgb(0x1e40af) } else { rgb(0x94a3b8) })
            .text_color(if on { rgb(0xffffff) } else { rgb(0x334155) })
            .child(if on { "含子目录" } else { "仅此层" })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if enabled {
                        this.batch_recursive = !this.batch_recursive;
                    }
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
    }

    fn toggle_mark(&mut self, mark: Fingerprint, shift: bool) {
        if shift {
            if let Some(index) = self
                .selection
                .iter()
                .position(|item| same_mark(item, &mark))
            {
                self.selection.remove(index);
            } else {
                self.selection.push(mark);
            }
        } else {
            self.selection.clear();
            self.selection.push(mark);
        }
        self.recompute_matches();
    }

    fn select_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, shift: bool) {
        let left = x0.min(x1);
        let right = x0.max(x1);
        let bottom = y0.min(y1);
        let top = y0.max(y1);
        if !shift {
            self.selection.clear();
        }
        for elem in &self.elements {
            if elem.page != self.page {
                continue;
            }
            let (cx, cy) = (elem.x + elem.w * 0.5, elem.y + elem.h * 0.5);
            if cx < left || cx > right || cy < bottom || cy > top {
                continue;
            }
            let mark = elem.fingerprint();
            if self.selection.iter().any(|item| same_mark(item, &mark)) {
                continue;
            }
            if self.selection.len() >= 400 {
                self.status = "框里的元素太多, 先缩小范围.".into();
                break;
            }
            self.selection.push(mark);
        }
        self.recompute_matches();
    }

    fn hit(&self, x: f32, y: f32) -> Option<&Elem> {
        let mut best: Option<(&Elem, f32)> = None;
        for elem in &self.elements {
            if elem.page != self.page {
                continue;
            }
            if x < elem.x || y < elem.y || x > elem.x + elem.w || y > elem.y + elem.h {
                continue;
            }
            let area = (elem.w * elem.h).max(0.01);
            if best.map(|(_, prev)| area < prev).unwrap_or(true) {
                best = Some((elem, area));
            }
        }
        best.map(|(elem, _)| elem)
    }

    fn layout_for(&self, vw: f32, vh: f32) -> Option<Layout> {
        let page = self.pages.get(self.page as usize)?;
        if vw < 2.0 || vh < 2.0 || page.width < 1.0 || page.height < 1.0 {
            return None;
        }
        let (scale, ox, oy) = if self.user_zoomed {
            (self.zoom, self.pan.x, self.pan.y)
        } else {
            let scale = ((vw - 24.0) / page.width)
                .min((vh - 24.0) / page.height)
                .max(0.05);
            (
                scale,
                (vw - page.width * scale) * 0.5,
                (vh - page.height * scale) * 0.5,
            )
        };
        Some(Layout {
            scale,
            ox,
            oy,
            page_w: page.width,
            page_h: page.height,
        })
    }

    fn screen_to_pdf(&self, layout: &Layout, sx: f32, sy: f32) -> (f32, f32) {
        let x = (sx - layout.ox) / layout.scale;
        let y = layout.page_h - (sy - layout.oy) / layout.scale;
        (x, y)
    }

    fn pointer_pdf(&self, pos: Point<Pixels>) -> Option<(f32, f32)> {
        let layout = self.layout_for(
            f32::from(self.view_bounds.size.width),
            f32::from(self.view_bounds.size.height),
        )?;
        let sx = f32::from(pos.x) - f32::from(self.view_bounds.origin.x);
        let sy = f32::from(pos.y) - f32::from(self.view_bounds.origin.y);
        Some(self.screen_to_pdf(&layout, sx, sy))
    }

    fn zoom_at(&mut self, sx: f32, sy: f32, factor: f32) {
        let Some(layout) = self.layout_for(
            f32::from(self.view_bounds.size.width),
            f32::from(self.view_bounds.size.height),
        ) else {
            return;
        };
        let (px, py) = self.screen_to_pdf(&layout, sx, sy);
        let scale = (layout.scale * factor).clamp(0.05, 16.0);
        self.user_zoomed = true;
        self.zoom = scale;
        self.pan = point(sx - px * scale, sy - (layout.page_h - py) * scale);
    }

    fn overlays(&self) -> Vec<Mark> {
        let mut out = Vec::new();
        if self.selection.is_empty() {
            for elem in &self.elements {
                if elem.page == self.page && self.repeated.contains(&elem.id) {
                    out.push(mark_of(elem, false));
                    if out.len() >= 240 {
                        break;
                    }
                }
            }
        } else {
            for elem in &self.elements {
                if elem.page != self.page {
                    continue;
                }
                if self
                    .selection
                    .iter()
                    .any(|item| same_mark(&elem.fingerprint(), item))
                {
                    out.push(mark_of(elem, true));
                    if out.len() >= 400 {
                        break;
                    }
                }
            }
        }
        out
    }

    fn btn(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .text_sm()
            .cursor_pointer()
            .bg(if enabled { rgb(0x1d4ed8) } else { rgb(0xe2e8f0) })
            .border_color(if enabled { rgb(0x1e40af) } else { rgb(0xcbd5e1) })
            .text_color(if enabled { rgb(0xffffff) } else { rgb(0x64748b) })
            .child(label)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    if enabled {
                        on_click(this, window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
    }

    fn on_view_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window);
        if ev.button == MouseButton::Right || ev.button == MouseButton::Middle {
            if let Some(layout) = self.layout_for(
                f32::from(self.view_bounds.size.width),
                f32::from(self.view_bounds.size.height),
            ) {
                if !self.user_zoomed {
                    self.zoom = layout.scale;
                    self.pan = point(layout.ox, layout.oy);
                    self.user_zoomed = true;
                }
            }
            self.drag = Some(Drag::Pan {
                last_x: f32::from(ev.position.x),
                last_y: f32::from(ev.position.y),
            });
            cx.notify();
            return;
        }
        if ev.button != MouseButton::Left {
            return;
        }
        let Some((x, y)) = self.pointer_pdf(ev.position) else {
            return;
        };
        self.drag = Some(Drag::Select {
            x0: x,
            y0: y,
            x1: x,
            y1: y,
            shift: ev.modifiers.shift,
        });
        cx.notify();
    }

    fn on_view_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        match self.drag {
            Some(Drag::Pan { last_x, last_y }) => {
                let x = f32::from(ev.position.x);
                let y = f32::from(ev.position.y);
                self.pan.x += x - last_x;
                self.pan.y += y - last_y;
                self.user_zoomed = true;
                self.drag = Some(Drag::Pan {
                    last_x: x,
                    last_y: y,
                });
                cx.notify();
            }
            Some(Drag::Select { x0, y0, shift, .. }) => {
                let Some((x, y)) = self.pointer_pdf(ev.position) else {
                    return;
                };
                self.drag = Some(Drag::Select {
                    x0,
                    y0,
                    x1: x,
                    y1: y,
                    shift,
                });
                cx.notify();
            }
            None => {}
        }
    }

    fn on_view_up(&mut self, ev: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        if let Drag::Select { x0, y0, x1, y1, shift } = drag {
            let layout = self.layout_for(
                f32::from(self.view_bounds.size.width),
                f32::from(self.view_bounds.size.height),
            );
            let moved = layout.is_some_and(|layout| {
                let dx = (x1 - x0) * layout.scale;
                let dy = (y1 - y0) * layout.scale;
                dx * dx + dy * dy > 16.0
            });
            if moved {
                self.select_rect(x0, y0, x1, y1, shift);
            } else if let Some(elem) = self.hit(x0, y0) {
                let mark = elem.fingerprint();
                let preview = elem.preview.clone();
                let kind = elem.kind.label();
                self.toggle_mark(mark, shift || ev.modifiers.shift);
                self.status = format!(
                    "选中{kind}「{}」. 各页共 {} 处, {} 页.",
                    clip(&preview, 24),
                    self.match_count,
                    self.match_pages
                )
                .into();
            }
        }
        cx.notify();
    }

    fn on_scroll(&mut self, ev: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let dy = match ev.delta {
            ScrollDelta::Pixels(p) => f32::from(p.y),
            ScrollDelta::Lines(lines) => lines.y * 24.0,
        };
        if dy.abs() < 0.1 {
            return;
        }
        let factor = if dy > 0.0 { 1.1 } else { 1.0 / 1.1 };
        let sx = f32::from(ev.position.x) - f32::from(self.view_bounds.origin.x);
        let sy = f32::from(ev.position.y) - f32::from(self.view_bounds.origin.y);
        self.zoom_at(sx, sy, factor);
        cx.notify();
    }
}

fn mark_of(elem: &Elem, hot: bool) -> Mark {
    Mark {
        x: elem.x,
        y: elem.y,
        w: elem.w,
        h: elem.h,
        hot,
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn rgb_to_render(rgb: &image::RgbImage) -> Arc<RenderImage> {
    let (w, h) = rgb.dimensions();
    let src = rgb.as_raw();
    let mut buf = vec![0u8; src.len() / 3 * 4];
    for (dst, px) in buf.chunks_exact_mut(4).zip(src.chunks_exact(3)) {
        dst[0] = px[2];
        dst[1] = px[1];
        dst[2] = px[0];
        dst[3] = 255;
    }
    let rgba = RgbaImage::from_raw(w, h, buf).expect("rgba");
    Arc::new(RenderImage::new(smallvec![Frame::new(rgba)]))
}

fn paint_page(
    bounds: Bounds<Pixels>,
    window: &mut Window,
    image: Option<Arc<RenderImage>>,
    layout: Option<Layout>,
    marks: &[Mark],
    drag: Option<(f32, f32, f32, f32)>,
) {
    let Some(layout) = layout else {
        return;
    };
    let origin = bounds.origin;
    let page_bounds = Bounds {
        origin: point(origin.x + px(layout.ox), origin.y + px(layout.oy)),
        size: size(px(layout.page_w * layout.scale), px(layout.page_h * layout.scale)),
    };
    window.paint_quad(quad(
        page_bounds,
        px(0.),
        rgb(0xffffff),
        px(0.),
        rgb(0xffffff),
        Default::default(),
    ));
    if let Some(image) = image {
        let _ = window.paint_image(page_bounds, gpui::Corners::default(), image, 0, false);
    }
    for mark in marks {
        let screen = pdf_box(&layout, origin, mark.x, mark.y, mark.w, mark.h);
        let fill = if mark.hot {
            rgba(0xdc262644)
        } else {
            rgba(0xf59e0b22)
        };
        let border = if mark.hot { rgb(0xdc2626) } else { rgb(0xd97706) };
        window.paint_quad(quad(
            screen,
            px(0.),
            fill,
            px(if mark.hot { 2. } else { 1. }),
            border,
            Default::default(),
        ));
    }
    if let Some((x0, y0, x1, y1)) = drag {
        let left = x0.min(x1);
        let bottom = y0.min(y1);
        let screen = pdf_box(&layout, origin, left, bottom, (x1 - x0).abs(), (y1 - y0).abs());
        window.paint_quad(quad(
            screen,
            px(0.),
            rgba(0x2563eb33),
            px(1.),
            rgb(0x2563eb),
            Default::default(),
        ));
    }
}

fn pdf_box(layout: &Layout, origin: Point<Pixels>, x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds {
        origin: point(
            origin.x + px(layout.ox + x * layout.scale),
            origin.y + px(layout.oy + (layout.page_h - y - h) * layout.scale),
        ),
        size: size(px((w * layout.scale).max(1.0)), px((h * layout.scale).max(1.0))),
    }
}

impl Focusable for WipeApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WipeApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.gpu_drop.drain(..) {
            let _ = window.drop_image(image);
        }
        let can_nav = !self.pages.is_empty() && !self.busy;
        let page_label: SharedString = if self.pages.is_empty() {
            "未打开".into()
        } else {
            format!("{} / {}", self.page + 1, self.pages.len()).into()
        };
        let marks = self.overlays();
        let drag = match self.drag {
            Some(Drag::Select { x0, y0, x1, y1, .. }) => Some((x0, y0, x1, y1)),
            _ => None,
        };
        let image = self.image.clone();
        let user_zoomed = self.user_zoomed;
        let zoom = self.zoom;
        let pan = self.pan;
        let page_w = self.pages.get(self.page as usize).map(|p| p.width);
        let page_h = self.pages.get(self.page as usize).map(|p| p.height);
        let entity = cx.entity().clone();
        let preview_error = self.preview_error.clone();
        let has_file = self.source.is_some();
        let selection_empty = self.selection.is_empty();
        let busy = self.busy;
        let match_pages = self.match_pages;
        let match_count = self.match_count;
        let repeated_here = self
            .elements
            .iter()
            .filter(|elem| elem.page == self.page && self.repeated.contains(&elem.id))
            .count();
        let memory = self.memory.clone();
        let output = self.output.display().to_string();
        let saved = self.saved;

        div()
            .key_context("Wipe")
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0xf8fafc))
            .text_color(rgb(0x0f172a))
            .font_family(ui_font())
            .on_action(cx.listener(|this, _: &OpenFile, _, cx| this.open_files(cx)))
            .on_action(cx.listener(|this, _: &PrevPage, _, cx| {
                if this.page > 0 {
                    let page = this.page - 1;
                    this.show_page(page, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NextPage, _, cx| {
                let page = this.page.saturating_add(1);
                this.show_page(page, cx);
            }))
            .on_action(cx.listener(|this, _: &FitView, _, cx| this.fit(cx)))
            .on_action(cx.listener(|this, _: &RemoveSelected, _, cx| this.remove_selected(cx)))
            .on_action(cx.listener(|this, _: &SaveAs, _, cx| this.save_as(cx)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                if let Some(path) = paths.paths().iter().find(|path| {
                    path.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
                }) {
                    this.open_path(path.clone(), cx);
                }
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(0xcbd5e1))
                    .bg(rgb(0xffffff))
                    .child(self.btn("open", "打开 PDF", true, |this, _, cx| this.open_files(cx), cx))
                    .child(self.btn(
                        "prev",
                        "上一页",
                        can_nav && self.page > 0,
                        |this, _, cx| {
                            let page = this.page.saturating_sub(1);
                            this.show_page(page, cx);
                        },
                        cx,
                    ))
                    .child(
                        div()
                            .min_w(px(72.))
                            .text_center()
                            .text_sm()
                            .child(page_label),
                    )
                    .child(self.btn(
                        "next",
                        "下一页",
                        can_nav && (self.page as usize + 1) < self.pages.len(),
                        |this, _, cx| {
                            let page = this.page.saturating_add(1);
                            this.show_page(page, cx);
                        },
                        cx,
                    ))
                    .child(self.btn("fit", "适配", has_file, |this, _, cx| this.fit(cx), cx))
                    .child(self.btn(
                        "wipe",
                        "去除并记住",
                        has_file && !busy && !selection_empty,
                        |this, _, cx| this.remove_selected(cx),
                        cx,
                    ))
                    .child(self.btn(
                        "save",
                        "另存为",
                        has_file && !busy,
                        |this, _, cx| this.save_as(cx),
                        cx,
                    ))
                    .child(self.batch_recursive_btn(cx))
                    .child(self.btn(
                        "batch",
                        "按记忆批量",
                        !busy,
                        |this, _, cx| this.batch_dirs(cx),
                        cx,
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .id("page-view")
                            .flex_1()
                            .relative()
                            .overflow_hidden()
                            .bg(rgb(0x334155))
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_view_down))
                            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_view_down))
                            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_view_down))
                            .on_mouse_move(cx.listener(Self::on_view_move))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_view_up))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_view_up))
                            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_view_up))
                            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_view_up))
                            .on_mouse_up_out(MouseButton::Right, cx.listener(Self::on_view_up))
                            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_view_up))
                            .on_scroll_wheel(cx.listener(Self::on_scroll))
                            .child(
                                canvas(
                                    move |bounds, _, cx| {
                                        entity.update(cx, |this, _| this.view_bounds = bounds);
                                    },
                                    move |bounds, _, window, _| {
                                        let layout = match (page_w, page_h) {
                                            (Some(page_w), Some(page_h)) => layout_of(
                                                f32::from(bounds.size.width),
                                                f32::from(bounds.size.height),
                                                page_w,
                                                page_h,
                                                user_zoomed,
                                                zoom,
                                                pan,
                                            ),
                                            _ => None,
                                        };
                                        paint_page(bounds, window, image.clone(), layout, &marks, drag);
                                    },
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .children(preview_error.map(|err| {
                                div()
                                    .absolute()
                                    .top(px(12.))
                                    .left(px(12.))
                                    .right(px(12.))
                                    .p_2()
                                    .rounded_md()
                                    .bg(rgba(0x7f1d1dee))
                                    .text_color(rgb(0xffffff))
                                    .text_sm()
                                    .child(err)
                            })),
                    )
                    .child(self.side_panel(
                        match_pages,
                        match_count,
                        repeated_here,
                        saved,
                        output,
                        memory,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_3()
                    .py_1()
                    .border_t_1()
                    .border_color(rgb(0xcbd5e1))
                    .text_xs()
                    .text_color(rgb(0x475569))
                    .child(self.status.clone()),
            )
    }
}

impl WipeApp {
    fn side_panel(
        &self,
        match_pages: usize,
        match_count: usize,
        repeated_here: usize,
        saved: bool,
        output: String,
        memory: Vec<MemoryItem>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let batch_report = self.batch_report.clone();
        let selection = if self.selection.is_empty() {
            format!("本页有 {repeated_here} 处在其他页重复. 单击选中, Shift 追加, 或拖拽框选.")
        } else {
            let warn = if self.selection.iter().any(|mark| mark.covers_page()) {
                " 有元素几乎铺满页面."
            } else {
                ""
            };
            format!("将去掉 {match_pages} 页上的 {match_count} 处.{warn}")
        };
        div()
            .w(px(300.))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(rgb(0xcbd5e1))
            .bg(rgb(0xffffff))
            .child(
                div()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(0xe2e8f0))
                    .child(div().text_sm().font_weight(gpui::FontWeight::SEMIBOLD).child("这一处"))
                    .child(div().text_sm().text_color(rgb(0x334155)).child(selection))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x64748b))
                            .child(if saved {
                                format!("输出: {output}")
                            } else if output.is_empty() {
                                "还没有写入文件".to_string()
                            } else {
                                format!("去除后写到: {output}")
                            }),
                    ),
            )
            .children(batch_report.map(batch_report_view))
            .child(
                div()
                    .px_3()
                    .pt_3()
                    .pb_1()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(format!("已记住 ({})", memory.len())),
            )
            .child(
                div()
                    .id("memory-list")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .px_3()
                    .pb_3()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(memory.into_iter().map(|item| memory_row(item, cx)))
                    .when(self.memory.is_empty(), |row| {
                        row.child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x64748b))
                                .child("去掉之后会记在这里. 之后可用「按记忆批量」处理整个目录."),
                        )
                    }),
            )
    }
}

fn batch_report_view(report: Arc<BatchReport>) -> impl IntoElement {
    let range = if report.recursive {
        "含子目录"
    } else {
        "仅当前目录"
    };
    let unmatched_n = report.unmatched.len();
    let failed_n = report.failed.len();
    let wiped = report.wiped;
    let removed = report.removed;
    let pdfs = report.pdfs;
    let skipped = report.skipped_cleaned;
    let mut summary = format!(
        "{range}. 已去掉 {wiped} 个 ({removed} 处), 没有对应水印 {unmatched_n} 个, 失败 {failed_n} 个."
    );
    if skipped > 0 {
        summary.push_str(&format!(" 跳过已处理 {skipped} 个."));
    }
    let output = format!("输出: {}", report.dst.display());
    let report_path = format!("报告: {}", report.report_path.display());
    let report_error = report.report_error.clone();
    let show_unmatched: Vec<String> = report
        .unmatched
        .iter()
        .take(400)
        .map(|path| path.display().to_string())
        .collect();
    let hidden_unmatched = unmatched_n.saturating_sub(show_unmatched.len());
    let show_failed: Vec<String> = report
        .failed
        .iter()
        .take(40)
        .map(|(path, err)| format!("{}: {err}", path.display()))
        .collect();
    let empty_dir = if pdfs == 0 && skipped > 0 {
        format!("没有新的 PDF. 跳过了 {skipped} 个已经是去水印结果的文件.")
    } else if pdfs == 0 {
        "这个目录里没有 PDF.".to_string()
    } else {
        String::new()
    };

    div()
        .flex_shrink_0()
        .p_3()
        .flex()
        .flex_col()
        .gap_2()
        .border_b_1()
        .border_color(rgb(0xe2e8f0))
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child("批量结果"),
        )
        .child(div().text_xs().text_color(rgb(0x334155)).child(summary))
        .child(div().text_xs().text_color(rgb(0x64748b)).child(output))
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x64748b))
                .child(report_path),
        )
        .when(report_error.is_some(), |col| {
            let err = report_error.clone().unwrap_or_default();
            col.child(div().text_xs().text_color(rgb(0xb91c1c)).child(err))
        })
        .when(!empty_dir.is_empty(), |col| {
            col.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x64748b))
                    .child(empty_dir.clone()),
            )
        })
        .when(unmatched_n == 0 && pdfs > 0 && failed_n == 0, |col| {
            col.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x047857))
                    .child("全部 PDF 都对上了记忆."),
            )
        })
        .when(unmatched_n > 0, |col| {
            col.child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0xb45309))
                    .child("没有对应水印"),
            )
            .child(
                div()
                    .id("unmatched-list")
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(show_unmatched.into_iter().map(|line| {
                        div().text_xs().overflow_hidden().child(line)
                    }))
                    .when(hidden_unmatched > 0, |list| {
                        list.child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x64748b))
                                .child(format!("还有 {hidden_unmatched} 个, 见报告文件.")),
                        )
                    }),
            )
        })
        .when(failed_n > 0, |col| {
            col.child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0xb91c1c))
                    .child("失败"),
            )
            .child(
                div()
                    .id("failed-list")
                    .max_h(px(100.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(show_failed.into_iter().map(|line| {
                        div().text_xs().text_color(rgb(0x7f1d1d)).overflow_hidden().child(line)
                    })),
            )
        })
}

fn memory_row(item: MemoryItem, cx: &mut Context<WipeApp>) -> impl IntoElement {
    let id = item.id.clone();
    let kind = model::ElemKind::parse(&item.kind)
        .map(|kind| kind.label())
        .unwrap_or(item.kind.as_str());
    let title = format!("{kind}  {}", clip(&item.preview, 18));
    let place = format!(
        "位置 {:.0}%, {:.0}%",
        item.nx * 100.0,
        item.ny * 100.0
    );
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .rounded_md()
        .bg(rgb(0xf8fafc))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(div().text_xs().overflow_hidden().child(title))
                .child(div().text_xs().text_color(rgb(0x64748b)).child(place)),
        )
        .child(
            div()
                .id(SharedString::from(format!("forget-{id}")))
                .px_1()
                .text_xs()
                .text_color(rgb(0xb91c1c))
                .cursor_pointer()
                .child("忘记")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.send(Cmd::Forget(id.clone()));
                        cx.stop_propagation();
                        cx.notify();
                    }),
                ),
        )
}

fn layout_of(
    vw: f32,
    vh: f32,
    page_w: f32,
    page_h: f32,
    user_zoomed: bool,
    zoom: f32,
    pan: Point<f32>,
) -> Option<Layout> {
    if vw < 2.0 || vh < 2.0 || page_w < 1.0 || page_h < 1.0 {
        return None;
    }
    let (scale, ox, oy) = if user_zoomed {
        (zoom, pan.x, pan.y)
    } else {
        let scale = ((vw - 24.0) / page_w).min((vh - 24.0) / page_h).max(0.05);
        (scale, (vw - page_w * scale) * 0.5, (vh - page_h * scale) * 0.5)
    };
    Some(Layout {
        scale,
        ox,
        oy,
        page_w,
        page_h,
    })
}

pub fn run() {
    Application::new().run(|cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("ctrl-o", OpenFile, Some("Wipe")),
            KeyBinding::new("left", PrevPage, Some("Wipe")),
            KeyBinding::new("right", NextPage, Some("Wipe")),
            KeyBinding::new("ctrl-0", FitView, Some("Wipe")),
            KeyBinding::new("ctrl-enter", RemoveSelected, Some("Wipe")),
            KeyBinding::new("ctrl-s", SaveAs, Some("Wipe")),
        ]);
        let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("PDF 水印去除".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| {
                    let app = WipeApp::new(cx);
                    app.focus_handle.focus(window);
                    app
                })
            },
        )
        .unwrap();
        cx.activate(true);
    });
}

//! 后台打开, 比对记忆, 去掉水印, 再光栅化当前页.

use std::path::{Path, PathBuf};

use lopdf::Document;
use pdfium_render::prelude::Pdfium;

use crate::extract;
use crate::model::{self, Elem, Fingerprint, MemoryFile, MemoryItem, PageGeom};
use crate::pdfium_lib;

pub enum Cmd {
    Open {
        path: PathBuf,
        apply_memory: bool,
        record_paths: bool,
    },
    Render { page: u32 },
    Remove { marks: Vec<Fingerprint>, page: u32 },
    SaveAs { path: PathBuf, page: u32 },
    Forget(String),
    ScanClasses { src: PathBuf, dst: PathBuf },
    ScanColor { src: PathBuf, dst: PathBuf },
    ApplyClass {
        src: PathBuf,
        dst: PathBuf,
        files: Vec<PathBuf>,
        marks: Vec<Fingerprint>,
        note: String,
    },
}

pub struct Opened {
    pub source: PathBuf,
    pub output: PathBuf,
    pub saved: bool,
    pub pages: Vec<PageGeom>,
    pub elements: Vec<Elem>,
    pub removed: usize,
    pub image: Option<image::RgbImage>,
    pub preview_error: Option<String>,
    pub memory: Vec<MemoryItem>,
}

pub struct Updated {
    pub output: PathBuf,
    pub saved: bool,
    pub pages: Vec<PageGeom>,
    pub elements: Vec<Elem>,
    pub removed: usize,
    pub remembered: usize,
    pub image: Option<image::RgbImage>,
    pub preview_error: Option<String>,
    pub memory: Vec<MemoryItem>,
    pub page: u32,
}

pub enum Evt {
    Failed(String),
    Opened(Opened),
    Page {
        page: u32,
        image: Result<image::RgbImage, String>,
    },
    Updated(Updated),
    Memory(Vec<MemoryItem>),
    BatchProgress {
        done: usize,
        total: usize,
        name: String,
    },
    ScanProgress {
        done: usize,
        total: usize,
        name: String,
    },
    Classes(crate::group::ClassScan),
    ClassDone(crate::batch::BatchReport),
}

struct Session {
    doc: Document,
    output: PathBuf,
    /// 和磁盘上的预览文件一致时用这个路径渲染.
    preview_file: PathBuf,
    pages: Vec<PageGeom>,
    elements: Vec<Elem>,
    /// 去掉元素后没有重新解析, 操作下标已经对不上内容流.
    stale: bool,
}

pub fn start() -> (async_channel::Sender<Cmd>, async_channel::Receiver<Evt>) {
    let (cmd_tx, cmd_rx) = async_channel::unbounded();
    let (evt_tx, evt_rx) = async_channel::unbounded();
    std::thread::Builder::new()
        .name("pdf-wipe".into())
        .spawn(move || worker(cmd_rx, evt_tx))
        .expect("pdf worker");
    let _ = cmd_tx.try_send(Cmd::Forget(String::new()));
    (cmd_tx, evt_rx)
}

fn worker(rx: async_channel::Receiver<Cmd>, tx: async_channel::Sender<Evt>) {
    let pdfium = pdfium_lib::bind_pdfium();
    let mut session: Option<Session> = None;
    let mut memory = model::load_memory();
    while let Ok(cmd) = rx.recv_blocking() {
        match cmd {
            Cmd::Forget(id) => {
                if !id.is_empty() {
                    memory.items.retain(|item| item.id != id);
                    if let Err(err) = model::save_memory(&memory) {
                        let _ = tx.send_blocking(Evt::Failed(err));
                        continue;
                    }
                }
                let _ = tx.send_blocking(Evt::Memory(memory.items.clone()));
            }
            Cmd::Open {
                path,
                apply_memory,
                record_paths,
            } => match open_path(&pdfium, &mut memory, &path, apply_memory, record_paths)
            {
                Ok((opened, next)) => {
                    session = Some(next);
                    let _ = tx.send_blocking(Evt::Opened(opened));
                }
                Err(err) => {
                    let _ = tx.send_blocking(Evt::Failed(err));
                }
            },
            Cmd::Render { page } => {
                let Some(session) = session.as_ref() else {
                    continue;
                };
                let image = render_file(&pdfium, &session.preview_file, page);
                let _ = tx.send_blocking(Evt::Page { page, image });
            }
            Cmd::Remove { marks, page } => {
                let Some(current) = session.as_mut() else {
                    continue;
                };
                match remove_marks(&pdfium, current, &mut memory, &marks, page) {
                    Ok(updated) => {
                        let _ = tx.send_blocking(Evt::Updated(updated));
                    }
                    Err(err) => {
                        let _ = tx.send_blocking(Evt::Failed(err));
                    }
                }
            }
            Cmd::SaveAs { path, page } => {
                let Some(current) = session.as_mut() else {
                    continue;
                };
                match save_as(&pdfium, current, &path, page, &memory) {
                    Ok(updated) => {
                        let _ = tx.send_blocking(Evt::Updated(updated));
                    }
                    Err(err) => {
                        let _ = tx.send_blocking(Evt::Failed(err));
                    }
                }
            }
            Cmd::ScanColor { src, dst } => {
                let progress_tx = tx.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::group::scan_color(&src, &dst, |done, total, name| {
                        let _ = progress_tx.send_blocking(Evt::ScanProgress { done, total, name });
                    })
                }));
                match result {
                    Ok(Ok(scan)) => {
                        let _ = tx.send_blocking(Evt::Classes(scan));
                    }
                    Ok(Err(err)) => {
                        let _ = tx.send_blocking(Evt::Failed(err));
                    }
                    Err(_) => {
                        let _ = tx.send_blocking(Evt::Failed(
                            "按颜色扫描中断了, 可以再试一次.".to_string(),
                        ));
                    }
                }
            }
            Cmd::ScanClasses { src, dst } => {
                let progress_tx = tx.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::group::scan(&src, &dst, |done, total, name| {
                        let _ = progress_tx.send_blocking(Evt::ScanProgress { done, total, name });
                    })
                }));
                match result {
                    Ok(Ok(scan)) => {
                        let _ = tx.send_blocking(Evt::Classes(scan));
                    }
                    Ok(Err(err)) => {
                        let _ = tx.send_blocking(Evt::Failed(err));
                    }
                    Err(_) => {
                        let _ = tx.send_blocking(Evt::Failed(
                            "分类扫描中断了, 可以再试一次.".to_string(),
                        ));
                    }
                }
            }
            Cmd::ApplyClass {
                src,
                dst,
                files,
                marks,
                note,
            } => match crate::batch::apply_files(&files, &src, &dst, &marks, &note, |done, total, name| {
                let _ = tx.send_blocking(Evt::BatchProgress { done, total, name });
            }) {
                Ok(report) => {
                    let _ = tx.send_blocking(Evt::ClassDone(report));
                }
                Err(err) => {
                    let _ = tx.send_blocking(Evt::Failed(err));
                }
            },
        }
    }
}

fn pull(doc: &Document, record_paths: bool, marks: &[Fingerprint]) -> Result<extract::Extracted, String> {
    if marks.iter().any(|mark| mark.kind == "color") {
        extract::extract_for(doc, marks)
    } else {
        extract::extract_with(doc, record_paths)
    }
}

fn open_path(
    pdfium: &Result<Pdfium, String>,
    memory: &mut MemoryFile,
    path: &Path,
    apply_memory: bool,
    record_paths: bool,
) -> Result<(Opened, Session), String> {
    let mut doc = Document::load(path).map_err(|e| format!("打不开 PDF: {e}"))?;
    let marks: Vec<Fingerprint> = if apply_memory {
        memory.items.iter().map(|item| item.fingerprint()).collect()
    } else {
        Vec::new()
    };
    let mut extracted = pull(&doc, record_paths, &marks)?;
    let hits = model::matching(&extracted.elements, &marks);
    let removed = hits.len();
    let output = model::output_path(path);
    let mut saved = false;
    if removed > 0 {
        let edits = model::edits_of(&hits);
        crate::edit::apply(&mut doc, &edits)?;
        doc.save(&output).map_err(|e| format!("写入失败: {e}"))?;
        extracted = pull(&doc, record_paths, &marks)?;
        saved = true;
    }
    let preview_file = if saved {
        output.clone()
    } else {
        path.to_path_buf()
    };
    let (image, preview_error) = match render_file(pdfium, &preview_file, 0) {
        Ok(image) => (Some(image), None),
        Err(err) => (None, Some(err)),
    };
    let opened = Opened {
        source: path.to_path_buf(),
        output: output.clone(),
        saved,
        pages: extracted.pages.clone(),
        elements: extracted.elements.clone(),
        removed,
        image,
        preview_error,
        memory: memory.items.clone(),
    };
    let session = Session {
        doc,
        output,
        preview_file,
        pages: extracted.pages,
        elements: extracted.elements,
        stale: false,
    };
    Ok((opened, session))
}

fn remove_marks(
    pdfium: &Result<Pdfium, String>,
    session: &mut Session,
    memory: &mut MemoryFile,
    marks: &[Fingerprint],
    page: u32,
) -> Result<Updated, String> {
    let want_color = marks.iter().any(|mark| mark.kind == "color");
    if session.stale || want_color {
        let extracted = pull(&session.doc, true, marks)?;
        session.pages = extracted.pages;
        session.elements = extracted.elements;
        session.stale = false;
    }
    let hits = model::matching(&session.elements, marks);
    if hits.is_empty() {
        if want_color {
            return Err("这一份里没有 #f4767b.".to_string());
        }
        return Err("当前选中在各页都没有可去掉的相同元素.".to_string());
    }
    let removed = hits.len();
    let edits = model::edits_of(&hits);
    drop(hits);
    crate::edit::apply(&mut session.doc, &edits)?;
    let mut remembered = 0;
    for mark in marks {
        if model::remember(memory, mark) {
            remembered += 1;
        }
    }
    model::save_memory(memory)?;
    session
        .elements
        .retain(|elem| !marks.iter().any(|mark| model::hits(elem, mark)));
    session.stale = true;
    finish_edit(pdfium, session, memory, page, removed, remembered, true)
}

fn save_as(
    pdfium: &Result<Pdfium, String>,
    session: &mut Session,
    path: &Path,
    page: u32,
    memory: &MemoryFile,
) -> Result<Updated, String> {
    session.output = path.to_path_buf();
    session
        .doc
        .save(&session.output)
        .map_err(|e| format!("写入失败: {e}"))?;
    session.preview_file = session.output.clone();
    let extracted = extract::extract(&session.doc)?;
    session.pages = extracted.pages;
    session.elements = extracted.elements;
    let (image, preview_error) = match render_file(pdfium, &session.preview_file, page) {
        Ok(image) => (Some(image), None),
        Err(err) => (None, Some(err)),
    };
    Ok(Updated {
        output: session.output.clone(),
        saved: true,
        pages: session.pages.clone(),
        elements: session.elements.clone(),
        removed: 0,
        remembered: 0,
        image,
        preview_error,
        memory: memory.items.clone(),
        page,
    })
}

fn finish_edit(
    pdfium: &Result<Pdfium, String>,
    session: &mut Session,
    memory: &MemoryFile,
    page: u32,
    removed: usize,
    remembered: usize,
    write: bool,
) -> Result<Updated, String> {
    if write {
        session
            .doc
            .save(&session.output)
            .map_err(|e| format!("写入失败: {e}"))?;
        session.preview_file = session.output.clone();
    }
    let page = page.min(session.pages.len().saturating_sub(1) as u32);
    let (image, preview_error) = match render_file(pdfium, &session.preview_file, page) {
        Ok(image) => (Some(image), None),
        Err(err) => (None, Some(err)),
    };
    Ok(Updated {
        output: session.output.clone(),
        saved: write,
        pages: session.pages.clone(),
        elements: session.elements.clone(),
        removed,
        remembered,
        image,
        preview_error,
        memory: memory.items.clone(),
        page,
    })
}

fn render_file(
    pdfium: &Result<Pdfium, String>,
    path: &Path,
    page: u32,
) -> Result<image::RgbImage, String> {
    let pdfium = pdfium.as_ref().map_err(|e| e.clone())?;
    let doc = pdfium
        .load_pdf_from_file(path, None)
        .map_err(|e| format!("预览打不开: {e}"))?;
    pdfium_lib::render_page(&doc, page as u16, 1600)
}

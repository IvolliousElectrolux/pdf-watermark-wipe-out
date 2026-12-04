//! 按已记住的指纹, 处理一个目录里的 PDF, 写到另一个目录.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use lopdf::Document;

use crate::model::{self, Fingerprint, MemoryFile};

#[derive(Clone, Debug)]
pub struct BatchReport {
    pub heading: String,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub recursive: bool,
    pub same_dir: bool,
    pub memory: usize,
    pub pdfs: usize,
    pub wiped: usize,
    pub removed: usize,
    pub skipped_cleaned: usize,
    pub kept: usize,
    pub unmatched: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
    pub report_path: PathBuf,
    pub report_error: Option<String>,
}

pub fn run(
    memory: &MemoryFile,
    src: &Path,
    dst: &Path,
    recursive: bool,
    mut progress: impl FnMut(usize, usize, String),
) -> Result<BatchReport, String> {
    if memory.items.is_empty() {
        return Err("还没有记住的水印.".to_string());
    }
    if !src.is_dir() {
        return Err(format!("不是目录: {}", src.display()));
    }
    std::fs::create_dir_all(dst)
        .map_err(|err| format!("建不起输出目录 {}: {err}", dst.display()))?;
    let collected = collect_pdfs(src, dst, recursive)?;
    let marks: Vec<Fingerprint> = memory.items.iter().map(|item| item.fingerprint()).collect();
    let total = collected.files.len();
    let mut wiped = 0usize;
    let mut removed = 0usize;
    let mut kept = 0usize;
    let mut unmatched = Vec::new();
    let mut failed = Vec::new();
    for (path, err) in collected.errors {
        failed.push((relative_to(&path, src), err));
    }
    for (index, path) in collected.files.iter().enumerate() {
        let name = relative_to(path, src).display().to_string();
        progress(index, total, name);
        match wipe_one(path, src, dst, &marks) {
            Ok(WipeOutcome::Wiped { removed: n }) => {
                wiped += 1;
                removed += n;
            }
            Ok(WipeOutcome::Kept) => kept += 1,
            Ok(WipeOutcome::Unmatched) => unmatched.push(relative_to(path, src)),
            Err(err) => failed.push((relative_to(path, src), err)),
        }
    }
    failed.sort_by(|a, b| a.0.cmp(&b.0));
    let same_dir = same_dir(src, dst);
    let report_path = dst.join("没有对应水印.txt");
    let mut report = BatchReport {
        heading: "批量结果".to_string(),
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
        recursive,
        same_dir,
        memory: memory.items.len(),
        pdfs: total,
        wiped,
        removed,
        skipped_cleaned: collected.skipped_cleaned,
        kept,
        unmatched,
        failed,
        report_path,
        report_error: None,
    };
    let body = report_body(&report);
    if let Err(err) = write_report(&report.report_path, &body) {
        report.report_error = Some(err);
    }
    Ok(report)
}

enum WipeOutcome {
    Wiped { removed: usize },
    Kept,
    Unmatched,
}

pub enum FileOutcome {
    Wiped { removed: usize, output: PathBuf },
    Unmatched,
}

pub fn process_file(memory: &MemoryFile, path: &Path, output: &Path) -> Result<FileOutcome, String> {
    if memory.items.is_empty() {
        return Err("还没有记住的水印.".to_string());
    }
    if same_file(output, path) {
        return Err("输出路径和原稿相同, 已跳过.".to_string());
    }
    let marks: Vec<Fingerprint> = memory.items.iter().map(|item| item.fingerprint()).collect();
    let mut doc = Document::load(path).map_err(|err| format!("打不开 PDF: {err}"))?;
    let extracted = crate::extract::extract_for(&doc, &marks)?;
    let hits = model::matching(&extracted.elements, &marks);
    if hits.is_empty() {
        return Ok(FileOutcome::Unmatched);
    }
    let removed = hits.len();
    crate::edit::apply(&mut doc, &model::edits_of(&hits))?;
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| format!("建不起目录: {err}"))?;
        }
    }
    doc.save(output)
        .map_err(|err| format!("写入失败: {err}"))?;
    Ok(FileOutcome::Wiped {
        removed,
        output: output.to_path_buf(),
    })
}

fn copy_one(path: &Path, src: &Path, dst: &Path) -> Result<bool, String> {
    let output = dst.join(relative_to(path, src));
    if same_file(&output, path) {
        return Err("输出路径和原稿相同, 已跳过.".to_string());
    }
    if let (Ok(src_meta), Ok(dst_meta)) = (std::fs::metadata(path), std::fs::metadata(&output)) {
        if src_meta.len() > 0 && src_meta.len() == dst_meta.len() {
            return Ok(true);
        }
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| format!("建不起目录: {err}"))?;
        }
    }
    std::fs::copy(path, &output).map_err(|err| format!("复制失败: {err}"))?;
    Ok(false)
}

fn output_is_complete(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let len = meta.len();
    if len < 16 {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let tail = len.min(2048);
    if file.seek(SeekFrom::End(-(tail as i64))).is_err() {
        return false;
    }
    let mut buf = vec![0u8; tail as usize];
    if file.read_exact(&mut buf).is_err() {
        return false;
    }
    buf.windows(5).any(|item| item == b"%%EOF")
}

fn wipe_one(
    path: &Path,
    src: &Path,
    dst: &Path,
    marks: &[Fingerprint],
) -> Result<WipeOutcome, String> {
    if marks.iter().all(|mark| mark.kind == "image") {
        return wipe_images(path, src, dst, marks);
    }
    let output = model::batch_output_path(path, src, dst);
    if same_file(&output, path) {
        return Err("输出路径和原稿相同, 已跳过.".to_string());
    }
    if output_is_complete(&output) {
        return Ok(WipeOutcome::Kept);
    }
    let mut doc = Document::load(path).map_err(|err| format!("打不开 PDF: {err}"))?;
    let extracted = crate::extract::extract_for(&doc, marks)?;
    let hits = model::matching(&extracted.elements, marks);
    if hits.is_empty() {
        return Ok(WipeOutcome::Unmatched);
    }
    let removed = hits.len();
    let edits = model::edits_of(&hits);
    crate::edit::apply(&mut doc, &edits)?;
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| format!("建不起目录: {err}"))?;
        }
    }
    doc.save(&output)
        .map_err(|err| format!("写入失败: {err}"))?;
    Ok(WipeOutcome::Wiped { removed })
}

fn wipe_images(
    path: &Path,
    src: &Path,
    dst: &Path,
    marks: &[Fingerprint],
) -> Result<WipeOutcome, String> {
    let hashes: Vec<String> = marks
        .iter()
        .map(|mark| mark.content.trim_start_matches("image:").to_string())
        .collect();
    let output = model::batch_output_path(path, src, dst);
    if same_file(&output, path) {
        return Err("输出路径和原稿相同, 已跳过.".to_string());
    }
    if output_is_complete(&output) {
        return Ok(WipeOutcome::Kept);
    }
    let mut doc = Document::load(path).map_err(|err| format!("打不开 PDF: {err}"))?;
    let removed = crate::extract::strip_image_hashes(&mut doc, &hashes)?;
    if removed == 0 {
        return Ok(WipeOutcome::Unmatched);
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| format!("建不起目录: {err}"))?;
        }
    }
    doc.save(&output).map_err(|err| format!("写入失败: {err}"))?;
    Ok(WipeOutcome::Wiped { removed })
}

#[derive(Default)]
pub(crate) struct Collected {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) skipped_cleaned: usize,
    pub(crate) errors: Vec<(PathBuf, String)>,
}

pub(crate) fn collect_pdfs(src: &Path, dst: &Path, recursive: bool) -> Result<Collected, String> {
    let mut out = Collected::default();
    let mut seen = HashSet::new();
    let skip = output_dir_to_skip(src, dst);
    walk(src, recursive, skip.as_deref(), &mut seen, &mut out, true)?;
    out.files.sort();
    Ok(out)
}

fn walk(
    dir: &Path,
    recursive: bool,
    skip_dir: Option<&Path>,
    seen: &mut HashSet<PathBuf>,
    out: &mut Collected,
    is_root: bool,
) -> Result<(), String> {
    let seen_key = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if !seen.insert(seen_key) {
        return Ok(());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if is_root => {
            return Err(format!("读不了目录 {}: {err}", dir.display()));
        }
        Err(err) => {
            out.errors
                .push((dir.to_path_buf(), format!("读不了目录: {err}")));
            return Ok(());
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                out.errors
                    .push((dir.to_path_buf(), format!("读不了目录项: {err}")));
                continue;
            }
        };
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                out.errors
                    .push((path, format!("读不了类型: {err}")));
                continue;
            }
        };
        if ft.is_dir() {
            if !recursive {
                continue;
            }
            if let Some(skip) = skip_dir {
                if let Ok(canon) = path.canonicalize() {
                    if canon.starts_with(skip) {
                        continue;
                    }
                }
            }
            walk(&path, true, skip_dir, seen, out, false)?;
        } else if ft.is_file() && is_pdf(&path) {
            if model::is_cleaned_output(&path) {
                out.skipped_cleaned += 1;
                continue;
            }
            out.files.push(path);
        }
    }
    Ok(())
}

fn output_dir_to_skip(src: &Path, dst: &Path) -> Option<PathBuf> {
    let src = src.canonicalize().ok()?;
    let dst = dst.canonicalize().ok()?;
    if dst != src && dst.starts_with(&src) {
        Some(dst)
    } else {
        None
    }
}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

fn relative_to(path: &Path, root: &Path) -> PathBuf {
    model::relative_under(path, root).unwrap_or_else(|| path.to_path_buf())
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub fn apply_files(
    files: &[PathBuf],
    src: &Path,
    dst: &Path,
    marks: &[Fingerprint],
    note: &str,
    progress: impl FnMut(usize, usize, String) + Send,
) -> Result<BatchReport, String> {
    std::fs::create_dir_all(dst)
        .map_err(|err| format!("建不起输出目录 {}: {err}", dst.display()))?;
    let total = files.len();
    let wiped_n = AtomicUsize::new(0);
    let removed_n = AtomicUsize::new(0);
    let kept_n = AtomicUsize::new(0);
    let unmatched = Mutex::new(Vec::new());
    let failed = Mutex::new(Vec::new());
    let progress = Mutex::new(progress);
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let jobs = 2.min(total.max(1));
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= files.len() {
                        break;
                    }
                    let path = &files[index];
                    let outcome = if marks.is_empty() {
                        copy_one(path, src, dst).map(|skipped| {
                            if skipped {
                                WipeOutcome::Kept
                            } else {
                                WipeOutcome::Wiped { removed: 0 }
                            }
                        })
                    } else {
                        wipe_one(path, src, dst, marks)
                    };
                    match outcome {
                        Ok(WipeOutcome::Wiped { removed: n }) => {
                            wiped_n.fetch_add(1, Ordering::Relaxed);
                            removed_n.fetch_add(n, Ordering::Relaxed);
                        }
                        Ok(WipeOutcome::Kept) => {
                            kept_n.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(WipeOutcome::Unmatched) => {
                            unmatched.lock().expect("write").push(relative_to(path, src));
                        }
                        Err(err) => {
                            failed.lock().expect("write").push((relative_to(path, src), err));
                        }
                    }
                    let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if finished <= 2 || finished == total || finished % 8 == 0 {
                        let name = relative_to(path, src).display().to_string();
                        progress.lock().expect("write")(finished.saturating_sub(1), total, name);
                    }
                }
            });
        }
    });
    let wiped = wiped_n.load(Ordering::Relaxed);
    let removed = removed_n.load(Ordering::Relaxed);
    let kept = kept_n.load(Ordering::Relaxed);
    let mut unmatched = unmatched.into_inner().expect("write");
    let mut failed = failed.into_inner().expect("write");
    failed.sort_by(|a, b| a.0.cmp(&b.0));
    unmatched.sort();
    let report_path = dst.join("没有对应水印.txt");
    let mut report = BatchReport {
        heading: note.to_string(),
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
        recursive: true,
        same_dir: same_dir(src, dst),
        memory: marks.len(),
        pdfs: total,
        wiped,
        removed,
        skipped_cleaned: 0,
        kept,
        unmatched,
        failed,
        report_path,
        report_error: None,
    };
    let body = report_body(&report);
    if let Err(err) = write_report(&report.report_path, &body) {
        report.report_error = Some(err);
    }
    let log = if marks.is_empty() {
        format!(
            "{note}\n原样复制 {} 个文件; 已有同样大小跳过 {}; 失败 {}\n\n",
            report.wiped,
            report.kept,
            report.failed.len()
        )
    } else {
        format!(
            "{note}\n已去掉 {} 个文件, {} 处; 已有完整输出跳过 {}; 没有对应 {}; 失败 {}\n\n",
            report.wiped,
            report.removed,
            report.kept,
            report.unmatched.len(),
            report.failed.len()
        )
    };
    if let Err(err) = append_log(&dst.join("按图片分类.txt"), &log) {
        if report.report_error.is_none() {
            report.report_error = Some(err);
        }
    }
    Ok(report)
}

fn report_body(report: &BatchReport) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "{}", report.heading);
    let range = if report.recursive {
        "含子目录"
    } else {
        "仅当前目录"
    };
    let _ = writeln!(text, "来源: {}", report.src.display());
    let _ = writeln!(text, "输出: {}", report.dst.display());
    let _ = writeln!(text, "范围: {range}");
    if report.memory == 0 {
        let _ = writeln!(text, "没有要去掉的元素, 按原来的相对路径原样复制.");
    } else {
        let _ = writeln!(text, "记忆: {} 条", report.memory);
        let _ = writeln!(text, "输出文件名: 原名.去水印.pdf, 子目录照原样保留.");
    }
    if report.same_dir {
        let _ = writeln!(text, "输出和来源是同一目录, 不覆盖原稿.");
    }
    let _ = writeln!(text, "PDF: {}", report.pdfs);
    let _ = writeln!(text, "已去掉: {} 个文件, {} 处", report.wiped, report.removed);
    if report.kept > 0 {
        let _ = writeln!(text, "已有输出, 跳过: {}", report.kept);
    }
    let _ = writeln!(text, "没有对应水印: {}", report.unmatched.len());
    let _ = writeln!(text, "失败: {}", report.failed.len());
    if report.skipped_cleaned > 0 {
        let _ = writeln!(text, "跳过已去水印: {}", report.skipped_cleaned);
    }
    let _ = writeln!(text);
    let _ = writeln!(text, "没有对应水印");
    if report.unmatched.is_empty() {
        let _ = writeln!(text, "(无)");
    } else {
        for path in &report.unmatched {
            let _ = writeln!(text, "{}", path.display());
        }
    }
    if !report.failed.is_empty() {
        let _ = writeln!(text);
        let _ = writeln!(text, "失败");
        for (path, err) in &report.failed {
            let err = err.replace(['\r', '\n'], " ");
            let _ = writeln!(text, "{}: {err}", path.display());
        }
    }
    text
}

fn append_log(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| format!("建不起目录: {err}"))?;
        }
    }
    let new_file = !path.exists();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("写分类记录失败: {err}"))?;
    if new_file {
        file.write_all(&[0xEF, 0xBB, 0xBF])
            .map_err(|err| format!("写分类记录失败: {err}"))?;
    }
    file.write_all(text.as_bytes())
        .map_err(|err| format!("写分类记录失败: {err}"))
}

fn write_report(path: &Path, body: &str) -> Result<(), String> {
    let mut bytes = Vec::with_capacity(3 + body.len());
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(body.as_bytes());
    std::fs::write(path, bytes).map_err(|err| format!("写报告失败: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rm(PathBuf);
    impl Drop for Rm {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn collect_respects_recursive_and_skips_output() {
        let root = std::env::temp_dir().join(format!("pdf-wipe-batch-{}", std::process::id()));
        let _rm = Rm(root.clone());
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("a.pdf"), b"%PDF").unwrap();
        std::fs::write(root.join("sub").join("b.pdf"), b"%PDF").unwrap();
        std::fs::write(root.join("a.去水印.pdf"), b"%PDF").unwrap();
        std::fs::write(root.join("out").join("c.pdf"), b"%PDF").unwrap();
        std::fs::write(root.join("note.txt"), b"x").unwrap();

        let collected = collect_pdfs(&root, &root.join("out"), true).unwrap();
        let rels: Vec<_> = collected
            .files
            .iter()
            .map(|path| path.strip_prefix(&root).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            rels,
            vec![
                PathBuf::from("a.pdf"),
                PathBuf::from("sub").join("b.pdf"),
            ]
        );
        assert_eq!(collected.skipped_cleaned, 1);

        let flat = collect_pdfs(&root, &root.join("out"), false).unwrap();
        assert_eq!(flat.files.len(), 1);
        assert!(flat.files[0].ends_with("a.pdf"));
        assert_eq!(flat.skipped_cleaned, 1);
    }
}

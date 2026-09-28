//! 按已记住的指纹, 处理一个目录里的 PDF, 写到另一个目录.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use lopdf::Document;

use crate::model::{self, Fingerprint, MemoryFile};

#[derive(Clone, Debug)]
pub struct BatchReport {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub recursive: bool,
    pub same_dir: bool,
    pub memory: usize,
    pub pdfs: usize,
    pub wiped: usize,
    pub removed: usize,
    pub skipped_cleaned: usize,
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
            Ok(WipeOutcome::Unmatched) => unmatched.push(relative_to(path, src)),
            Err(err) => failed.push((relative_to(path, src), err)),
        }
    }
    failed.sort_by(|a, b| a.0.cmp(&b.0));
    let same_dir = same_dir(src, dst);
    let report_path = dst.join("没有对应水印.txt");
    let mut report = BatchReport {
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
        recursive,
        same_dir,
        memory: memory.items.len(),
        pdfs: total,
        wiped,
        removed,
        skipped_cleaned: collected.skipped_cleaned,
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
    Unmatched,
}

fn wipe_one(
    path: &Path,
    src: &Path,
    dst: &Path,
    marks: &[Fingerprint],
) -> Result<WipeOutcome, String> {
    let mut doc = Document::load(path).map_err(|err| format!("打不开 PDF: {err}"))?;
    let extracted = crate::extract::extract(&doc)?;
    let hits = model::matching(&extracted.elements, marks);
    if hits.is_empty() {
        return Ok(WipeOutcome::Unmatched);
    }
    let removed = hits.len();
    let edits = model::edits_of(&hits);
    crate::edit::apply(&mut doc, &edits)?;
    let output = model::batch_output_path(path, src, dst);
    if same_file(&output, path) {
        return Err("输出路径和原稿相同, 已跳过.".to_string());
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| format!("建不起目录: {err}"))?;
        }
    }
    doc.save(&output)
        .map_err(|err| format!("写入失败: {err}"))?;
    Ok(WipeOutcome::Wiped { removed })
}

#[derive(Default)]
struct Collected {
    files: Vec<PathBuf>,
    skipped_cleaned: usize,
    errors: Vec<(PathBuf, String)>,
}

fn collect_pdfs(src: &Path, dst: &Path, recursive: bool) -> Result<Collected, String> {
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
    path.strip_prefix(root)
        .map(|rel| rel.to_path_buf())
        .unwrap_or_else(|_| path.to_path_buf())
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

fn report_body(report: &BatchReport) -> String {
    let mut text = String::new();
    let range = if report.recursive {
        "含子目录"
    } else {
        "仅当前目录"
    };
    let _ = writeln!(text, "来源: {}", report.src.display());
    let _ = writeln!(text, "输出: {}", report.dst.display());
    let _ = writeln!(text, "范围: {range}");
    let _ = writeln!(text, "记忆: {} 条", report.memory);
    let _ = writeln!(text, "输出文件名: 原名.去水印.pdf, 子目录照原样保留.");
    if report.same_dir {
        let _ = writeln!(text, "输出和来源是同一目录, 不覆盖原稿.");
    }
    let _ = writeln!(text, "PDF: {}", report.pdfs);
    let _ = writeln!(text, "已去掉: {} 个文件, {} 处", report.wiped, report.removed);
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

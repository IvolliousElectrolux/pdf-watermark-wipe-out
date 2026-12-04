//! 按画出来的图片字节归类.
//!
//! 一份 PDF 里如果有好几张图, 归到出现次数最多的那张. 两张图的文件因此会跟只含那张共用图的矢量文件放在同一类.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::batch;
use crate::model;

const CACHE_NAME: &str = "图片分类.json";

#[derive(Clone, Debug)]
pub struct ImageClass {
    pub key: String,
    pub label: String,
    pub files: Vec<PathBuf>,
    pub sample: PathBuf,
}

#[derive(Clone, Debug)]
pub struct ClassScan {
    pub classes: Vec<ImageClass>,
    pub failed: Vec<(PathBuf, String)>,
    pub cache_path: PathBuf,
    pub reused: usize,
    pub reread: usize,
}

pub(crate) struct ScannedFile {
    pub path: PathBuf,
    pub images: Vec<String>,
}

pub fn scan(
    src: &Path,
    dst: &Path,
    progress: impl FnMut(usize, usize, String) + Send,
) -> Result<ClassScan, String> {
    if !src.is_dir() {
        return Err(format!("不是目录: {}", src.display()));
    }
    let collected = batch::collect_pdfs(src, dst, true)?;
    let total = collected.files.len();
    let mut failed = Vec::new();
    for (path, err) in collected.errors {
        failed.push((
            model::relative_under(&path, src).unwrap_or(path),
            err,
        ));
    }
    let cache_path = dst.join(CACHE_NAME);
    let cached = load_cache(&cache_path, src);
    let mut progress = progress;
    progress(0, total, "核对图片分类.json".to_string());
    let mut reused_files = Vec::new();
    let mut jobs = Vec::new();
    for path in &collected.files {
        let rel = model::relative_under(path, src).unwrap_or_else(|| path.to_path_buf());
        let key = rel_key(&rel);
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) => {
                failed.push((rel, format!("读不了 PDF: {err}")));
                continue;
            }
        };
        let len = meta.len();
        let mtime_ms = mtime_ms(&meta);
        if let Some(hit) = cached.get(&key) {
            if hit.len == len && hit.mtime_ms == mtime_ms {
                reused_files.push(ScannedFile {
                    path: path.clone(),
                    images: hit.images.clone(),
                });
                continue;
            }
        }
        jobs.push(ReadJob {
            path: path.clone(),
            rel,
        });
    }
    let reused = reused_files.len();
    let reread = jobs.len();
    progress(
        reused,
        total,
        if jobs.is_empty() {
            "沿用记录".to_string()
        } else {
            "开始读取有变动的文件".to_string()
        },
    );
    let failed = Mutex::new(failed);
    let scanned = Mutex::new(reused_files);
    let progress = Mutex::new(progress);
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    if !jobs.is_empty() {
        let workers = 1.min(jobs.len());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let jobs = &jobs;
                let failed = &failed;
                let scanned = &scanned;
                let progress = &progress;
                let next = &next;
                let done = &done;
                let cache_path = &cache_path;
                scope.spawn(move || {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= jobs.len() {
                            break;
                        }
                        let job = &jobs[index];
                        match crate::extract::image_keys_of_path(&job.path) {
                            Ok(images) => scanned.lock().expect("scan").push(ScannedFile {
                                path: job.path.clone(),
                                images,
                            }),
                            Err(err) => failed.lock().expect("scan").push((job.rel.clone(), err)),
                        }
                        let finished = reused + done.fetch_add(1, Ordering::Relaxed) + 1;
                        if finished <= reused + 3 || finished == total || finished % 8 == 0 {
                            progress.lock().expect("scan")(finished, total, job.rel.display().to_string());
                        }
                        if finished % 200 == 0 {
                            let guard = scanned.lock().expect("scan");
                            let _ = save_cache(&cache_path, src, &guard);
                        }
                    }
                });
            }
        });
    }
    let mut failed = failed.into_inner().expect("scan");
    failed.sort_by(|a, b| a.0.cmp(&b.0));
    let scanned = scanned.into_inner().expect("scan");
    if let Err(err) = save_cache(&cache_path, src, &scanned) {
        failed.push((PathBuf::from(CACHE_NAME), err));
    }
    Ok(ClassScan {
        classes: assign_classes(&scanned),
        failed,
        cache_path,
        reused,
        reread,
    })
}

struct ReadJob {
    path: PathBuf,
    rel: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct ClassCache {
    version: u32,
    src: String,
    note: String,
    files: Vec<CachedPdf>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedPdf {
    path: String,
    len: u64,
    mtime_ms: u64,
    images: Vec<String>,
}

fn load_cache(path: &Path, src: &Path) -> HashMap<String, CachedPdf> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    let Ok(file) = serde_json::from_slice::<ClassCache>(&bytes) else {
        return HashMap::new();
    };
    if file.version != 1 || path_key(Path::new(&file.src)) != path_key(src) {
        return HashMap::new();
    }
    file.files.into_iter().map(|item| (item.path.clone(), item)).collect()
}

fn save_cache(path: &Path, src: &Path, files: &[ScannedFile]) -> Result<(), String> {
    let mut entries = Vec::with_capacity(files.len());
    for file in files {
        let rel = model::relative_under(&file.path, src).unwrap_or_else(|| file.path.clone());
        let meta = std::fs::metadata(&file.path).map_err(|err| format!("读不了 PDF: {err}"))?;
        entries.push(CachedPdf {
            path: rel_key(&rel),
            len: meta.len(),
            mtime_ms: mtime_ms(&meta),
            images: file.images.clone(),
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let body = ClassCache {
        version: 1,
        src: src.to_string_lossy().into_owned(),
        note: "按文件大小和修改时间沿用. 删掉这个文件会重新读取 PDF.".to_string(),
        files: entries,
    };
    let bytes = serde_json::to_vec_pretty(&body).map_err(|err| format!("写分类记录失败: {err}"))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| format!("建不起目录: {err}"))?;
        }
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|err| format!("写分类记录失败: {err}"))?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path).map_err(|err| format!("写分类记录失败: {err}"))?;
    }
    Ok(())
}

fn rel_key(path: &Path) -> String {
    let mut out = String::new();
    for (index, component) in path.components().enumerate() {
        if index > 0 {
            out.push('/');
        }
        out.push_str(&component.as_os_str().to_string_lossy());
    }
    out
}

fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_millis() as u64)
        .unwrap_or(0)
}

fn path_key(path: &Path) -> String {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = canon.to_string_lossy();
    let text = text
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| text.strip_prefix(r"\\?\").unwrap_or(&text).to_string());
    text.to_ascii_lowercase()
}

pub(crate) fn assign_classes(files: &[ScannedFile]) -> Vec<ImageClass> {
    let mut freq: HashMap<&str, usize> = HashMap::new();
    for file in files {
        for image in &file.images {
            *freq.entry(image.as_str()).or_default() += 1;
        }
    }
    let mut groups: HashMap<String, Vec<Member>> = HashMap::new();
    for file in files {
        let key = dominant(&file.images, &freq).to_string();
        groups.entry(key).or_default().push(Member {
            path: file.path.clone(),
            images: file.images.len(),
        });
    }
    let mut classes: Vec<ImageClass> = groups
        .into_iter()
        .map(|(key, mut members)| {
            members.sort_by(|a, b| a.images.cmp(&b.images).then_with(|| a.path.cmp(&b.path)));
            let sample = members[0].path.clone();
            let mut paths: Vec<_> = members.into_iter().map(|member| member.path).collect();
            paths.sort();
            let label = if key.is_empty() {
                "没有图片元素".to_string()
            } else {
                format!("图片 {key}")
            };
            ImageClass {
                key,
                label,
                files: paths,
                sample,
            }
        })
        .collect();
    classes.sort_by(|a, b| b.files.len().cmp(&a.files.len()).then_with(|| a.key.cmp(&b.key)));
    classes
}

struct Member {
    path: PathBuf,
    images: usize,
}

fn dominant<'a>(images: &'a [String], freq: &HashMap<&str, usize>) -> &'a str {
    let mut best: Option<&str> = None;
    let mut best_n = 0usize;
    for image in images {
        let n = freq.get(image.as_str()).copied().unwrap_or(0);
        let replace = match best {
            None => true,
            Some(prev) => n > best_n || (n == best_n && image.as_str() < prev),
        };
        if replace {
            best = Some(image.as_str());
            best_n = n;
        }
    }
    best.unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, images: &[&str]) -> ScannedFile {
        ScannedFile {
            path: PathBuf::from(path),
            images: images.iter().map(|item| (*item).to_string()).collect(),
        }
    }

    #[test]
    fn two_image_file_joins_the_shared_picture() {
        let files = vec![
            file("v1.pdf", &["W"]),
            file("v2.pdf", &["W"]),
            file("two.pdf", &["W", "C"]),
            file("other.pdf", &["Z"]),
            file("plain.pdf", &[]),
        ];
        let classes = assign_classes(&files);
        assert_eq!(classes.len(), 3);
        assert_eq!(classes[0].key, "W");
        assert_eq!(
            classes[0].files,
            vec![
                PathBuf::from("two.pdf"),
                PathBuf::from("v1.pdf"),
                PathBuf::from("v2.pdf")
            ]
        );
        assert_eq!(classes[0].sample, PathBuf::from("v1.pdf"));
        assert_eq!(classes[1].key, "");
        assert_eq!(classes[1].sample, PathBuf::from("plain.pdf"));
        assert_eq!(classes[2].key, "Z");
    }

    #[test]
    fn second_scan_reuses_the_record() {
        let root = std::env::temp_dir().join(format!("pdf-wipe-class-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("a.pdf"),
            b"<< /Subtype /Image /Width 1 /Length 4 >>\nstream\nabcd\nendstream",
        )
        .unwrap();
        let first = scan(&src, &dst, |_, _, _| {}).unwrap();
        assert_eq!(first.reread, 1);
        assert_eq!(first.reused, 0);
        assert!(first.cache_path.is_file());
        let second = scan(&src, &dst, |_, _, _| {}).unwrap();
        assert_eq!(second.reused, 1);
        assert_eq!(second.reread, 0);
        assert_eq!(second.classes[0].files.len(), 1);
        std::fs::write(
            src.join("a.pdf"),
            b"<< /Subtype /Image /Length 3 >>\nstream\nxyz\nendstream",
        )
        .unwrap();
        let third = scan(&src, &dst, |_, _, _| {}).unwrap();
        assert_eq!(third.reread, 1);
        assert_eq!(third.reused, 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}

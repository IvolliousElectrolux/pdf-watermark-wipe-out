//! 按画出来的图片归类.
//!
//! 先按压缩后的字节分成精确类, 再把看起来几乎一样的并到一起
//! (位置、分辨率或压缩方式不同, 图案接近即可).
//! 一份 PDF 里如果有好几张图, 归到出现次数最多的那一类.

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
    /// 被并进其他类的精确字节种数.
    pub joined: usize,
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
    let LoadedCache {
        files: cached,
        prints: known_prints,
    } = load_cache(&cache_path, src);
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
                let known_prints = &known_prints;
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
                            let _ = save_cache(cache_path, src, &guard, known_prints);
                        }
                    }
                });
            }
        });
    }
    let mut failed = failed.into_inner().expect("scan");
    failed.sort_by(|a, b| a.0.cmp(&b.0));
    let scanned = scanned.into_inner().expect("scan");
    let mut progress = progress.into_inner().expect("scan");
    let mut prints = known_prints;
    let mut sample: HashMap<String, PathBuf> = HashMap::new();
    for file in &scanned {
        for image in &file.images {
            if image.is_empty() {
                continue;
            }
            sample.entry(image.clone()).or_insert_with(|| file.path.clone());
        }
    }
    let missing: Vec<String> = sample
        .keys()
        .filter(|key| !prints.contains_key(*key))
        .cloned()
        .collect();
    let miss_n = missing.len();
    for (index, key) in missing.iter().enumerate() {
        let name = sample
            .get(key)
            .and_then(|path| model::relative_under(path, src))
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| key.clone());
        progress(index, miss_n.max(1), format!("比对相近水印 {name}"));
        let hex = sample.get(key).and_then(|path| {
            let gray = crate::extract::gray_for_hash(path, key)?;
            let bits = crate::extract::dhash(gray.w, gray.h, &gray.pix)?;
            Some(format!("{bits:016x}"))
        });
        if let Some(hex) = hex {
            prints.insert(key.clone(), hex);
        }
    }
    let fold = fold_keys(&prints);
    let joined = fold.iter().filter(|(key, id)| key != id).count();
    let grouped: Vec<ScannedFile> = scanned
        .iter()
        .map(|file| {
            let mut images = Vec::new();
            for image in &file.images {
                let id = fold.get(image).cloned().unwrap_or_else(|| image.clone());
                if !images.contains(&id) {
                    images.push(id);
                }
            }
            ScannedFile {
                path: file.path.clone(),
                images,
            }
        })
        .collect();
    let mut classes = assign_classes(&grouped);
    let mut variants: HashMap<String, usize> = HashMap::new();
    for id in fold.values() {
        *variants.entry(id.clone()).or_default() += 1;
    }
    for class in &mut classes {
        let n = variants.get(&class.key).copied().unwrap_or(1);
        if n > 1 {
            class.label = format!("相近水印, {n} 种字节");
        }
    }
    let mut stored = HashMap::new();
    for key in sample.keys() {
        if let Some(hex) = prints.get(key) {
            stored.insert(key.clone(), hex.clone());
        }
    }
    if let Err(err) = save_cache(&cache_path, src, &scanned, &stored) {
        failed.push((PathBuf::from(CACHE_NAME), err));
    }
    Ok(ClassScan {
        classes,
        failed,
        cache_path,
        reused,
        reread,
        joined,
    })
}

const COLOR_CACHE: &str = "颜色f4767b.json";

/// 按 `#f4767b` 的形状归类. 文件多的一类排在前面. 不改 `图片分类.json`.
pub fn scan_color(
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
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|err| format!("建不起目录: {err}"))?;
        }
    }
    if !dst.exists() {
        std::fs::create_dir_all(dst).map_err(|err| format!("建不起目录: {err}"))?;
    }
    let cache_path = dst.join(COLOR_CACHE);
    let cached = load_color_cache(&cache_path, src);
    let mut progress = progress;
    progress(0, total, "核对颜色记录".to_string());
    let mut known = Vec::new();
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
        let mtime = mtime_ms(&meta);
        if let Some(hit) = cached.get(&key) {
            if hit.len == len && hit.mtime_ms == mtime {
                known.push(hit.clone());
                continue;
            }
        }
        jobs.push(ReadJob {
            path: path.clone(),
            rel,
        });
    }
    let reused = known.len();
    let reread = jobs.len();
    progress(reused, total, "开始按 #f4767b 查看".to_string());
    let failed = Mutex::new(failed);
    let known = Mutex::new(known);
    let progress = Mutex::new(progress);
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    if !jobs.is_empty() {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(4, 8)
            .min(jobs.len());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let jobs = &jobs;
                let failed = &failed;
                let known = &known;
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
                        let meta = std::fs::metadata(&job.path).ok();
                        let len = meta.as_ref().map(|item| item.len()).unwrap_or(0);
                        let mtime = meta.as_ref().map(mtime_ms).unwrap_or(0);
                        match crate::extract::pink_shape_keys(&job.path) {
                            Ok(shapes) => known.lock().expect("color").push(ColorRow {
                                path: rel_key(&job.rel),
                                len,
                                mtime_ms: mtime,
                                shapes,
                            }),
                            Err(err) => failed.lock().expect("color").push((job.rel.clone(), err)),
                        }
                        let finished = reused + done.fetch_add(1, Ordering::Relaxed) + 1;
                        if finished <= reused + 3 || finished == total || finished % 4 == 0 {
                            progress.lock().expect("color")(
                                finished,
                                total,
                                job.rel.display().to_string(),
                            );
                        }
                        if finished % 40 == 0 {
                            let guard = known.lock().expect("color");
                            let _ = save_color_cache(cache_path, src, &guard);
                        }
                    }
                });
            }
        });
    }
    let mut failed = failed.into_inner().expect("color");
    failed.sort_by(|a, b| a.0.cmp(&b.0));
    let known = known.into_inner().expect("color");
    if let Err(err) = save_color_cache(&cache_path, src, &known) {
        failed.push((PathBuf::from(COLOR_CACHE), err));
    }
    let mut scanned = Vec::new();
    for row in &known {
        if row.shapes.is_empty() {
            continue;
        }
        scanned.push(ScannedFile {
            path: src.join(row.path.replace('/', std::path::MAIN_SEPARATOR_STR)),
            images: row.shapes.clone(),
        });
    }
    let mut prints = HashMap::new();
    for file in &scanned {
        for key in &file.images {
            if key.len() == 16 {
                prints.insert(key.clone(), key.clone());
            }
        }
    }
    let fold = fold_keys(&prints);
    let joined = fold.iter().filter(|(key, id)| key != id).count();
    let grouped: Vec<ScannedFile> = scanned
        .iter()
        .map(|file| {
            let mut images = Vec::new();
            for image in &file.images {
                let id = fold.get(image).cloned().unwrap_or_else(|| image.clone());
                if !images.contains(&id) {
                    images.push(id);
                }
            }
            ScannedFile {
                path: file.path.clone(),
                images,
            }
        })
        .collect();
    let mut variants: HashMap<String, usize> = HashMap::new();
    for id in fold.values() {
        *variants.entry(id.clone()).or_default() += 1;
    }
    let mut classes = assign_classes(&grouped);
    classes.retain(|class| !class.key.is_empty());
    for class in &mut classes {
        let n = class.files.len();
        let near = variants.get(&class.key).copied().unwrap_or(1) > 1;
        class.label = if near {
            format!("#f4767b 相近形状, {n} 个文件")
        } else {
            format!("#f4767b 形状, {n} 个文件")
        };
    }
    Ok(ClassScan {
        classes,
        failed,
        cache_path,
        reused,
        reread,
        joined,
    })
}

#[derive(Clone, Serialize, Deserialize)]
struct ColorRow {
    path: String,
    len: u64,
    mtime_ms: u64,
    shapes: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct ColorCacheFile {
    version: u32,
    src: String,
    files: Vec<serde_json::Value>,
}

fn load_color_cache(path: &Path, src: &Path) -> HashMap<String, ColorRow> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    let Ok(file) = serde_json::from_slice::<ColorCacheFile>(&bytes) else {
        return HashMap::new();
    };
    if file.version != 3 || path_key(Path::new(&file.src)) != path_key(src) {
        return HashMap::new();
    }
    let mut out = HashMap::new();
    for item in file.files {
        let Some(path) = item.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        let len = item.get("len").and_then(|v| v.as_u64()).unwrap_or(0);
        let mtime_ms = item.get("mtime_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        let shapes = if let Some(list) = item.get("shapes").and_then(|v| v.as_array()) {
            list.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()
        } else if item.get("pink").and_then(|v| v.as_bool()) == Some(false) {
            Vec::new()
        } else {
            continue;
        };
        out.insert(
            path.to_string(),
            ColorRow {
                path: path.to_string(),
                len,
                mtime_ms,
                shapes,
            },
        );
    }
    out
}

fn save_color_cache(path: &Path, src: &Path, files: &[ColorRow]) -> Result<(), String> {
    let file = ColorCacheFile {
        version: 3,
        src: src.display().to_string(),
        files: files
            .iter()
            .filter_map(|row| serde_json::to_value(row).ok())
            .collect(),
    };
    let bytes = serde_json::to_vec(&file).map_err(|err| format!("写颜色记录失败: {err}"))?;
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir).map_err(|err| format!("写颜色记录失败: {err}"))?;
        }
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|err| format!("写颜色记录失败: {err}"))?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path).map_err(|err| format!("写颜色记录失败: {err}"))?;
    }
    Ok(())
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
    #[serde(default)]
    prints: Vec<CachedPrint>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedPdf {
    path: String,
    len: u64,
    mtime_ms: u64,
    images: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedPrint {
    key: String,
    dhash: String,
}

struct LoadedCache {
    files: HashMap<String, CachedPdf>,
    prints: HashMap<String, String>,
}

fn empty_cache() -> LoadedCache {
    LoadedCache {
        files: HashMap::new(),
        prints: HashMap::new(),
    }
}

fn load_cache(path: &Path, src: &Path) -> LoadedCache {
    let Ok(bytes) = std::fs::read(path) else {
        return empty_cache();
    };
    let Ok(file) = serde_json::from_slice::<ClassCache>(&bytes) else {
        return empty_cache();
    };
    if (file.version != 1 && file.version != 2) || path_key(Path::new(&file.src)) != path_key(src) {
        return empty_cache();
    }
    LoadedCache {
        files: file.files.into_iter().map(|item| (item.path.clone(), item)).collect(),
        prints: file.prints.into_iter().map(|item| (item.key, item.dhash)).collect(),
    }
}

fn save_cache(
    path: &Path,
    src: &Path,
    files: &[ScannedFile],
    prints: &HashMap<String, String>,
) -> Result<(), String> {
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
    let mut print_list: Vec<CachedPrint> = prints
        .iter()
        .map(|(key, dhash)| CachedPrint {
            key: key.clone(),
            dhash: dhash.clone(),
        })
        .collect();
    print_list.sort_by(|a, b| a.key.cmp(&b.key));
    let body = ClassCache {
        version: 2,
        src: src.to_string_lossy().into_owned(),
        note: "按文件大小和修改时间沿用精确字节. prints 是相近水印的指纹. 删掉这个文件会重新读取 PDF.".to_string(),
        files: entries,
        prints: print_list,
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

const NEAR_BITS: u32 = 10;

/// 指纹足够近的精确字节钥匙收成同一类. 代表是这一组里字典序最小的钥匙.
fn fold_keys(prints: &HashMap<String, String>) -> HashMap<String, String> {
    let mut keyed = Vec::new();
    for (key, hex) in prints {
        let Some(bits) = u64::from_str_radix(hex, 16).ok().filter(|_| hex.len() == 16) else {
            continue;
        };
        keyed.push((key.as_str(), bits));
    }
    let n = keyed.len();
    let mut parent: Vec<usize> = (0..n).collect();
    for i in 0..n {
        for j in (i + 1)..n {
            if (keyed[i].1 ^ keyed[j].1).count_ones() <= NEAR_BITS {
                let mut a = i;
                let mut b = j;
                while parent[a] != a {
                    parent[a] = parent[parent[a]];
                    a = parent[a];
                }
                while parent[b] != b {
                    parent[b] = parent[parent[b]];
                    b = parent[b];
                }
                if a != b {
                    parent[b] = a;
                }
            }
        }
    }
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        let mut root = i;
        while parent[root] != root {
            parent[root] = parent[parent[root]];
            root = parent[root];
        }
        groups.entry(root).or_default().push(i);
    }
    let mut out = HashMap::new();
    for group in groups.into_values() {
        let rep = group.iter().map(|index| keyed[*index].0).min().unwrap_or("");
        for index in group {
            out.insert(keyed[index].0.to_string(), rep.to_string());
        }
    }
    out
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
    fn same_print_folds_two_byte_keys() {
        let mut prints = HashMap::new();
        prints.insert("bbb".into(), format!("{:016x}", 1u64));
        prints.insert("aaa".into(), format!("{:016x}", 0u64));
        prints.insert("ccc".into(), format!("{:016x}", u64::MAX));
        let fold = fold_keys(&prints);
        assert_eq!(fold.get("aaa").map(String::as_str), Some("aaa"));
        assert_eq!(fold.get("bbb").map(String::as_str), Some("aaa"));
        assert_eq!(fold.get("ccc").map(String::as_str), Some("ccc"));
        let files = vec![file("a.pdf", &["aaa"]), file("b.pdf", &["bbb"]), file("c.pdf", &["ccc"])];
        let grouped: Vec<ScannedFile> = files
            .iter()
            .map(|item| ScannedFile {
                path: item.path.clone(),
                images: item
                    .images
                    .iter()
                    .map(|image| fold.get(image).cloned().unwrap_or_else(|| image.clone()))
                    .collect(),
            })
            .collect();
        let classes = assign_classes(&grouped);
        assert_eq!(classes[0].files.len(), 2);
        assert_eq!(classes[1].files.len(), 1);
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

//! 元素指纹: 内容相同, 并且在页面上的相对位置, 大小也相同.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 位置容差, 约占页面的 0.8% (A4 上大约 5 pt).
pub const POS_TOL: f32 = 0.008;

/// 屏幕上吸出来的颜色 `#f4767b`. 这是红字以大约 60% 透明度盖在白底上之后的颜色.
pub const MARK_RGB: [u8; 3] = [0xf4, 0x76, 0x7b];

/// PDF 里实际写的填色 `0.929 0.11 0.141 rg`, 约 `#ed1c24`.
pub const INK_RGB: [u8; 3] = [237, 28, 36];

pub fn rgb_bytes(c: [f32; 3]) -> [u8; 3] {
    c.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn near_rgb(rgb: [u8; 3], target: [u8; 3], tol: u8) -> bool {
    rgb[0].abs_diff(target[0]) <= tol
        && rgb[1].abs_diff(target[1]) <= tol
        && rgb[2].abs_diff(target[2]) <= tol
}

/// 矢量填色按通道 ±6, 够盖住 `rg` 写成三位小数时的舍入.
pub fn near_mark_color(rgb: [u8; 3]) -> bool {
    near_rgb(rgb, MARK_RGB, 6) || near_rgb(rgb, INK_RGB, 6)
}

/// 图片像素放宽到 ±14, JPEG 会把纯色拉开一点.
pub fn near_mark_color_image(rgb: [u8; 3]) -> bool {
    near_rgb(rgb, MARK_RGB, 14) || near_rgb(rgb, INK_RGB, 14)
}

pub fn color_mark() -> Fingerprint {
    Fingerprint {
        kind: "color".to_string(),
        content: "color:f4767b".to_string(),
        preview: "颜色 #f4767b".to_string(),
        nx: 0.0,
        ny: 0.0,
        nw: 0.0,
        nh: 0.0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElemKind {
    Text,
    Image,
    Form,
    Path,
}

impl ElemKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "文字",
            Self::Image => "图片",
            Self::Form => "表单",
            Self::Path => "路径",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Form => "form",
            Self::Path => "path",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "text" => Some(Self::Text),
            "image" => Some(Self::Image),
            "form" => Some(Self::Form),
            "path" => Some(Self::Path),
            _ => None,
        }
    }
}

/// 改内容流时的一处操作. 下标对着提取当时的操作列表.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Edit {
    pub key: StreamKey,
    pub op: u32,
    pub mode: EditMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamKey {
    /// 这一页的内容流被拼成一段后再编号.
    Page(u32, u16),
    /// 单个内容流对象 (页面唯一流, 或 Form XObject).
    Stream(u32, u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EditMode {
    /// 文字显示改成不画出, 后面的字位置不动.
    BlankText,
    /// 路径改成 `n`, 构造还在, 只是不填不描.
    EndPath,
    /// 删掉这条操作 (XObject 的 Do).
    Drop,
}

#[derive(Clone, Debug)]
pub struct Elem {
    pub id: u64,
    pub page: u32,
    pub kind: ElemKind,
    pub content: String,
    pub preview: String,
    /// 显示坐标系: 原点在页面左下, y 向上, 已按 /Rotate 转正.
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub nx: f32,
    pub ny: f32,
    pub nw: f32,
    pub nh: f32,
    pub edits: Vec<Edit>,
    /// 画出时用的 RGB. 只有 `#f4767b` 会记下来.
    pub paint: Option<[u8; 3]>,
}

impl Elem {
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint {
            kind: self.kind.key().to_string(),
            content: self.content.clone(),
            preview: self.preview.clone(),
            nx: self.nx,
            ny: self.ny,
            nw: self.nw,
            nh: self.nh,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Fingerprint {
    pub kind: String,
    pub content: String,
    pub preview: String,
    pub nx: f32,
    pub ny: f32,
    pub nw: f32,
    pub nh: f32,
}

impl Fingerprint {
    pub fn covers_page(&self) -> bool {
        self.nw >= 0.9 && self.nh >= 0.9
    }
}

pub fn same_mark(a: &Fingerprint, b: &Fingerprint) -> bool {
    if a.kind == "color" || b.kind == "color" {
        return a.kind == "color" && b.kind == "color" && a.content == b.content;
    }
    a.content == b.content
        && (a.nx - b.nx).abs() <= POS_TOL
        && (a.ny - b.ny).abs() <= POS_TOL
        && size_near(a.nw, b.nw)
        && size_near(a.nh, b.nh)
}

/// 颜色指纹对上任何涂了 `#f4767b` 的元素, 不看位置和形状.
pub fn hits(elem: &Elem, mark: &Fingerprint) -> bool {
    if mark.kind == "color" {
        return elem.paint.is_some_and(near_mark_color);
    }
    same_mark(&elem.fingerprint(), mark)
}

fn size_near(a: f32, b: f32) -> bool {
    let d = (a - b).abs();
    d <= 0.012 || d <= 0.3 * a.max(b)
}

#[derive(Clone, Debug)]
pub struct PageGeom {
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryItem {
    pub id: String,
    pub kind: String,
    pub content: String,
    pub preview: String,
    pub nx: f32,
    pub ny: f32,
    pub nw: f32,
    pub nh: f32,
}

impl MemoryItem {
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint {
            kind: self.kind.clone(),
            content: self.content.clone(),
            preview: self.preview.clone(),
            nx: self.nx,
            ny: self.ny,
            nw: self.nw,
            nh: self.nh,
        }
    }

    pub fn from_fingerprint(id: String, fp: &Fingerprint) -> Self {
        Self {
            id,
            kind: fp.kind.clone(),
            content: fp.content.clone(),
            preview: fp.preview.clone(),
            nx: fp.nx,
            ny: fp.ny,
            nw: fp.nw,
            nh: fp.nh,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryFile {
    pub version: u32,
    pub items: Vec<MemoryItem>,
}

impl Default for MemoryFile {
    fn default() -> Self {
        Self {
            version: 1,
            items: Vec::new(),
        }
    }
}

pub fn memory_path() -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return std::path::PathBuf::from(home)
                .join("Library/Application Support/pdf-watermark-wipe-out/memory.json");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return std::path::PathBuf::from(appdata)
                .join("pdf-watermark-wipe-out")
                .join("memory.json");
        }
        if let Ok(home) = std::env::var("HOME") {
            return std::path::PathBuf::from(home)
                .join(".config")
                .join("pdf-watermark-wipe-out")
                .join("memory.json");
        }
    }
    std::path::PathBuf::from("pdf-watermark-wipe-out-memory.json")
}

pub fn load_memory() -> MemoryFile {
    let path = memory_path();
    let Ok(text) = std::fs::read_to_string(path) else {
        return MemoryFile::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_memory(file: &MemoryFile) -> Result<(), String> {
    let path = memory_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(file).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| e.to_string())
}

pub fn remember(file: &mut MemoryFile, fp: &Fingerprint) -> bool {
    if file.items.iter().any(|item| same_mark(&item.fingerprint(), fp)) {
        return false;
    }
    let id = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(file.items.len() as u128)
    );
    file.items.push(MemoryItem::from_fingerprint(id, fp));
    true
}

pub(crate) fn matching<'a>(elements: &'a [Elem], marks: &[Fingerprint]) -> Vec<&'a Elem> {
    elements
        .iter()
        .filter(|elem| marks.iter().any(|mark| hits(elem, mark)))
        .collect()
}

pub(crate) fn edits_of(elements: &[&Elem]) -> Vec<Edit> {
    let mut edits = Vec::new();
    for elem in elements {
        edits.extend(elem.edits.iter().copied());
    }
    edits.sort_by_key(|edit| {
        let key = match edit.key {
            StreamKey::Page(n, g) => (0u8, n, g),
            StreamKey::Stream(n, g) => (1u8, n, g),
        };
        (key, edit.op, edit.mode as u8)
    });
    edits.dedup();
    edits
}

pub fn is_cleaned_stem(stem: &str) -> bool {
    stem.ends_with(".去水印") || stem.contains(".去水印-")
}

pub fn is_cleaned_output(path: &Path) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(is_cleaned_stem)
}

pub fn cleaned_file_name(source: &Path) -> std::ffi::OsString {
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    if is_cleaned_stem(stem) {
        return source
            .file_name()
            .unwrap_or_else(|| OsStr::new("output.pdf"))
            .to_os_string();
    }
    format!("{stem}.去水印.pdf").into()
}

/// 输出写到源文件旁边, 不覆盖原稿. 已经是「去水印」文件时就地覆盖.
pub fn output_path(source: &Path) -> PathBuf {
    let dir = source.parent().unwrap_or_else(|| Path::new("."));
    if is_cleaned_output(source) {
        return source.to_path_buf();
    }
    dir.join(cleaned_file_name(source))
}

/// 批量输出: 用来源目录里的相对路径, 写到另一个目录. 对不上前缀时只用文件名, 避免把绝对路径拼回去盖住原稿.
pub fn batch_output_path(source: &Path, src_root: &Path, dst_root: &Path) -> PathBuf {
    let rel = relative_under(source, src_root).unwrap_or_else(|| {
        PathBuf::from(
            source
                .file_name()
                .unwrap_or_else(|| OsStr::new("output.pdf")),
        )
    });
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    dst_root.join(parent).join(cleaned_file_name(source))
}

pub(crate) fn relative_under(path: &Path, root: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(root) {
        if !rel.as_os_str().is_empty() {
            return Some(rel.to_path_buf());
        }
    }
    let path_c: Vec<_> = path.components().collect();
    let root_c: Vec<_> = root.components().collect();
    if path_c.len() <= root_c.len() {
        return None;
    }
    let same = path_c
        .iter()
        .zip(&root_c)
        .all(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()));
    if !same {
        return None;
    }
    let mut rel = PathBuf::new();
    for component in &path_c[root_c.len()..] {
        rel.push(component.as_os_str());
    }
    Some(rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_output_keeps_subdirs() {
        let out = batch_output_path(
            &Path::new("in").join("box").join("a.pdf"),
            Path::new("in"),
            Path::new("out"),
        );
        assert_eq!(out, Path::new("out").join("box").join("a.去水印.pdf"));
    }

    #[test]
    fn cleaned_name_stays() {
        let out = batch_output_path(
            &Path::new("in").join("a.去水印.pdf"),
            Path::new("in"),
            Path::new("out"),
        );
        assert_eq!(out, Path::new("out").join("a.去水印.pdf"));
    }

    #[test]
    fn batch_output_falls_back_to_file_name() {
        let out = batch_output_path(
            &Path::new("other").join("a.pdf"),
            Path::new("in"),
            Path::new("out"),
        );
        assert_eq!(out, Path::new("out").join("a.去水印.pdf"));
    }
}

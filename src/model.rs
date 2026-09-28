//! 元素指纹: 内容相同, 并且在页面上的相对位置, 大小也相同.

use serde::{Deserialize, Serialize};

/// 位置容差, 约占页面的 0.8% (A4 上大约 5 pt).
pub const POS_TOL: f32 = 0.008;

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
    a.content == b.content
        && (a.nx - b.nx).abs() <= POS_TOL
        && (a.ny - b.ny).abs() <= POS_TOL
        && size_near(a.nw, b.nw)
        && size_near(a.nh, b.nh)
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

/// 输出写到源文件旁边, 不覆盖原稿. 已经是「去水印」文件时就地覆盖.
pub fn output_path(source: &std::path::Path) -> std::path::PathBuf {
    let dir = source.parent().unwrap_or_else(|| std::path::Path::new("."));
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    if stem.ends_with(".去水印") || stem.contains(".去水印-") {
        return source.to_path_buf();
    }
    dir.join(format!("{stem}.去水印.pdf"))
}

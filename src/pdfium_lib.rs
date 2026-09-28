//! 页面预览用 pdfium. 库文件跟 score_sync 一样: 环境变量, exe 旁边, 或开发目录里的 vendor.

use std::path::{Path, PathBuf};

use pdfium_render::prelude::*;

fn lib_name() -> &'static str {
    #[cfg(windows)]
    {
        "pdfium.dll"
    }
    #[cfg(target_os = "macos")]
    {
        "libpdfium.dylib"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "libpdfium.so"
    }
}

fn find_in_path_env() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let name = lib_name();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn find_pdfium_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("PDFIUM_DYNAMIC_LIB_PATH") {
        let pb = PathBuf::from(&p);
        if pb.is_file() {
            return Some(pb);
        }
        let dll = pb.join(lib_name());
        if dll.is_file() {
            return Some(dll);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [
                dir.join(lib_name()),
                dir.join("pdfium").join(lib_name()),
                dir.join("../Frameworks").join(lib_name()),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let vendor = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../score_sync/vendor")
        .join(lib_name());
    if vendor.is_file() {
        return Some(vendor);
    }
    find_in_path_env()
}

pub fn bind_pdfium() -> Result<Pdfium, String> {
    let path = find_pdfium_path().ok_or_else(|| {
        format!(
            "找不到 {} . 放到程序旁边, 或设置 PDFIUM_DYNAMIC_LIB_PATH.",
            lib_name()
        )
    })?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let bindings = Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(dir))
        .or_else(|_| Pdfium::bind_to_library(&path))
        .map_err(|e| format!("加载 {} 失败: {e}", path.display()))?;
    Ok(Pdfium::new(bindings))
}

pub fn render_page(doc: &PdfDocument<'_>, index: u16, max_side: u32) -> Result<image::RgbImage, String> {
    let page = doc.pages().get(index).map_err(|e| e.to_string())?;
    let w = page.width().value.max(1.0);
    let h = page.height().value.max(1.0);
    let scale = (max_side as f32 / w.max(h)).clamp(0.35, 3.5);
    let cfg = PdfRenderConfig::new()
        .scale_page_width_by_factor(scale)
        .scale_page_height_by_factor(scale);
    page.render_with_config(&cfg)
        .map_err(|e| e.to_string())
        .map(|bmp| bmp.as_image().into_rgb8())
}

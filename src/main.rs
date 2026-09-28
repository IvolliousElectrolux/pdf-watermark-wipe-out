//! 打开 PDF, 点选一处水印, 去掉每一页上位置和内容都相同的元素.
//! 指纹记在本机, 下次打开同样水印的文件会直接去掉.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod batch;
mod edit;
mod extract;
mod geom;
mod gui;
mod model;
mod pdfium_lib;
mod session;

fn main() {
    gui::run();
}

pub fn ui_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "PingFang SC"
    } else if cfg!(windows) {
        "Microsoft YaHei UI"
    } else {
        "sans-serif"
    }
}

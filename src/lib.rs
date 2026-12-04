//! 打开 PDF, 点选一处水印, 去掉每一页上位置和内容都相同的元素.
//! 指纹记在本机, 下次打开同样水印的文件会直接去掉.

mod batch;
mod edit;
mod extract;
mod geom;
mod group;
mod gui;
mod model;
mod pdfium_lib;
mod session;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicIsize, Ordering};

static CONSOLE: AtomicIsize = AtomicIsize::new(0);

pub fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let gui = args.is_empty() || args.iter().any(|arg| arg == "--gui");
    bind_console(!gui);
    if gui {
        gui::run();
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        emit(
            "pdf-watermark-wipe-out 按已记住的水印批量处理 PDF\n\
             \n\
             pdf-watermark-wipe-out.exe                     双击打开窗口, 按相同图片逐类点选\n\
             pdf-watermark-wipe-out.com 目录                 递归处理, 在每个 PDF 旁边写出 原名.去水印.pdf\n\
             pdf-watermark-wipe-out.com 目录 -o 另一目录      递归处理, 按相同的相对路径写出",
        );
        return ExitCode::SUCCESS;
    }
    match run_cli(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            emit(&err);
            ExitCode::from(1)
        }
    }
}

fn run_cli(args: &[String]) -> Result<(), String> {
    let mut inputs = Vec::new();
    let mut out: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-o" || arg == "--output" {
            out = Some(
                iter.next()
                    .cloned()
                    .ok_or_else(|| "缺少 -o 后面的输出目录".to_string())?,
            );
        } else if arg.starts_with('-') {
            return Err(format!("未知参数 {arg}"));
        } else {
            inputs.push(PathBuf::from(arg));
        }
    }
    if inputs.is_empty() {
        return Err("没有输入路径".to_string());
    }
    let memory = model::load_memory();
    if memory.items.is_empty() {
        return Err(format!(
            "还没有记住的水印. 先用窗口点选一处并记住, 记忆在 {}",
            model::memory_path().display()
        ));
    }
    let explicit_pdf = out.as_ref().and_then(|target| {
        let path = PathBuf::from(target);
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
            .then_some(path)
    });
    if explicit_pdf.is_some() && (inputs.len() != 1 || inputs[0].is_dir()) {
        return Err("多个文件或目录时 -o 需要是目录".to_string());
    }
    let multi = inputs.len() > 1;
    let mut failed = 0usize;
    for input in &inputs {
        if !input.exists() {
            failed += 1;
            emit(&format!("{}: 找不到", input.display()));
            continue;
        }
        if input.is_dir() {
            let dst = if let Some(dir) = &out {
                let dir = PathBuf::from(dir);
                if multi {
                    let name = input.file_name().unwrap_or_else(|| std::ffi::OsStr::new("output"));
                    dir.join(name)
                } else {
                    dir
                }
            } else {
                input.clone()
            };
            match batch::run(&memory, input, &dst, true, |index, total, name| {
                emit(&format!("{name}  {}/{total}", index + 1));
            }) {
                Ok(report) => {
                    failed += report.failed.len();
                    emit(&format!(
                        "{} -> {}  已去掉 {} 个文件, {} 处; 没有对应水印 {}; 失败 {}",
                        input.display(),
                        dst.display(),
                        report.wiped,
                        report.removed,
                        report.unmatched.len(),
                        report.failed.len()
                    ));
                    for (path, err) in &report.failed {
                        emit(&format!("  {}: {err}", path.display()));
                    }
                    if let Some(err) = &report.report_error {
                        emit(err);
                    }
                }
                Err(err) => {
                    failed += 1;
                    emit(&format!("{}: {err}", input.display()));
                }
            }
            continue;
        }
        let output = if let Some(path) = &explicit_pdf {
            path.clone()
        } else if let Some(dir) = &out {
            PathBuf::from(dir).join(model::cleaned_file_name(input))
        } else {
            model::output_path(input)
        };
        match batch::process_file(&memory, input, &output) {
            Ok(batch::FileOutcome::Wiped { removed, output }) => {
                emit(&format!(
                    "{} -> {} (去掉 {removed} 处)",
                    input.display(),
                    output.display()
                ));
            }
            Ok(batch::FileOutcome::Unmatched) => {
                emit(&format!("{}: 没有对应水印", input.display()));
            }
            Err(err) => {
                failed += 1;
                emit(&format!("{}: {err}", input.display()));
            }
        }
    }
    if failed > 0 {
        return Err(format!("{failed} 项没有完成"));
    }
    Ok(())
}

fn emit(text: &str) {
    #[cfg(windows)]
    {
        let handle = CONSOLE.load(Ordering::Relaxed) as *mut std::ffi::c_void;
        if !handle.is_null() && console_write(handle, text) {
            return;
        }
    }
    eprintln!("{text}");
}

fn bind_console(cli: bool) {
    #[cfg(windows)]
    unsafe {
        bind_console_win(cli);
    }
    #[cfg(not(windows))]
    {
        let _ = cli;
    }
}

#[cfg(windows)]
unsafe fn bind_console_win(cli: bool) {
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFFFFFF;
    const CP_UTF8: u32 = 65001;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFFFFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFFFFF4;

    if !cli {
        return;
    }
    let mut attached = false;
    if wincon::GetConsoleWindow().is_null() && wincon::AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
        attached = true;
    }
    if wincon::GetConsoleWindow().is_null() {
        return;
    }
    wincon::SetConsoleOutputCP(CP_UTF8);
    let handle = if attached {
        let name = [
            'C' as u16, 'O' as u16, 'N' as u16, 'O' as u16, 'U' as u16, 'T' as u16, '$' as u16, 0,
        ];
        let out = wincon::CreateFileW(
            name.as_ptr(),
            0x40000000,
            0x1 | 0x2,
            std::ptr::null_mut(),
            3,
            0,
            std::ptr::null_mut(),
        );
        let err = wincon::CreateFileW(
            name.as_ptr(),
            0x40000000,
            0x1 | 0x2,
            std::ptr::null_mut(),
            3,
            0,
            std::ptr::null_mut(),
        );
        if !invalid_handle(out) {
            wincon::SetStdHandle(STD_OUTPUT_HANDLE, out);
        }
        if !invalid_handle(err) {
            wincon::SetStdHandle(STD_ERROR_HANDLE, err);
        }
        if invalid_handle(err) { out } else { err }
    } else {
        wincon::GetStdHandle(STD_ERROR_HANDLE)
    };
    if !invalid_handle(handle) {
        CONSOLE.store(handle as isize, Ordering::Relaxed);
    }
}

#[cfg(windows)]
fn invalid_handle(handle: *mut std::ffi::c_void) -> bool {
    handle.is_null() || handle as isize == -1
}

#[cfg(windows)]
fn console_write(handle: *mut std::ffi::c_void, text: &str) -> bool {
    let mut line = String::with_capacity(text.len() + 1);
    line.push_str(text);
    if !text.ends_with('\n') {
        line.push('\n');
    }
    unsafe {
        let wide: Vec<u16> = line.encode_utf16().collect();
        let mut written = 0u32;
        if wincon::WriteConsoleW(
            handle,
            wide.as_ptr(),
            wide.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        ) != 0
        {
            return true;
        }
        let bytes = line.as_bytes();
        wincon::WriteFile(
            handle,
            bytes.as_ptr().cast(),
            bytes.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        ) != 0
    }
}

#[cfg(windows)]
mod wincon {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn AttachConsole(process_id: u32) -> i32;
        pub fn GetConsoleWindow() -> *mut c_void;
        pub fn GetStdHandle(std_handle: u32) -> *mut c_void;
        pub fn SetStdHandle(std_handle: u32, handle: *mut c_void) -> i32;
        pub fn SetConsoleOutputCP(code_page: u32) -> i32;
        pub fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
        pub fn WriteConsoleW(
            handle: *mut c_void,
            buffer: *const u16,
            chars: u32,
            written: *mut u32,
            reserved: *mut c_void,
        ) -> i32;
        pub fn WriteFile(
            handle: *mut c_void,
            buffer: *const c_void,
            bytes: u32,
            written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }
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

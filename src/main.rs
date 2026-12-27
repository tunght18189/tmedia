// Bản release không mở cửa sổ console.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use tmedia::{app, crash, paths};

fn main() -> ExitCode {
    // Thư mục dữ liệu trước, rồi panic hook, rồi mới mở cửa sổ.
    let paths = paths::paths();
    crash::install_hook(paths.crash_log());

    // Các đối số là file cần mở, phát ngay theo đúng thứ tự. Đường dẫn tương đối chỉ đúng với thư
    // mục đang đứng lúc này, mà danh sách phát được nhớ cho những lần mở app sau.
    let files = std::env::args_os().skip(1).map(PathBuf::from);
    let files = files.map(|p| std::path::absolute(&p).unwrap_or(p));

    match app::run(app::Startup::read(paths, files.collect())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = crash::write_crash(
                &paths.crash_log(),
                env!("CARGO_PKG_VERSION"),
                &format!("Lỗi khởi động: {e:#}"),
                "main",
                "",
            );
            ExitCode::FAILURE
        }
    }
}

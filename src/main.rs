// Bản release không mở cửa sổ console.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

use tmedia::{app, crash, paths, settings::Settings};

fn main() -> ExitCode {
    // Thư mục dữ liệu trước, rồi panic hook, rồi mới mở cửa sổ.
    let paths = paths::paths();
    crash::install_hook(paths.crash_log());

    let settings_path = paths.settings_file();
    let settings = Settings::load(&settings_path);

    // Đối số đầu tiên (nếu có) là file cần mở và phát ngay.
    let initial_file = std::env::args_os().nth(1).map(std::path::PathBuf::from);

    match app::run(settings, settings_path, initial_file) {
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

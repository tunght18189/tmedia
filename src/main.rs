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

    match app::run(settings, settings_path) {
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

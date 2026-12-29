// Bản release không mở cửa sổ console.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use tmedia::{app, crash, instance, paths};

fn main() -> ExitCode {
    // Thư mục dữ liệu trước, rồi panic hook, rồi mới mở cửa sổ.
    let paths = paths::paths();
    crash::install_hook(paths.crash_log());

    instance::name_process(paths);

    // Các đối số là file cần mở. TMedia đang chạy thì chuyển cho cửa sổ đó rồi thoát.
    let files = instance::files_from(std::env::args_os().skip(1).map(PathBuf::from));
    let Some(entry) = instance::enter(paths, files) else {
        return ExitCode::SUCCESS;
    };

    match app::run(app::Startup::read(paths, entry)) {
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

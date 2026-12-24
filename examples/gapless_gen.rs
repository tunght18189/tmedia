//! Tạo file thử nối bài (gapless): sin 440 Hz, -30 dBFS, bản liền và bản cắt đôi ở đỉnh sin.
//! Không phát tiếng, không ghi đè file có sẵn.
//!
//! cargo run --release --example gapless_gen -- "thu-muc-dich"
//!
//! Sau đó mở hai file "nua-1" và "nua-2" trong TMedia: chỗ nối phải không nghe ra, giống bản "lien".

use std::path::PathBuf;
use std::process::ExitCode;

use tmedia::engine::gapless_files::write_all;

const HALF_SECS: f64 = 5.0;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(dir), None) = (args.next(), args.next()) else {
        eprintln!("Cách dùng: gapless_gen <thư mục đích>");
        return ExitCode::FAILURE;
    };
    match write_all(&PathBuf::from(dir), HALF_SECS) {
        Ok(files) => {
            for pair in [files.wav, files.dsf] {
                for p in [pair.whole, pair.first, pair.second] {
                    println!("{}", p.display());
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Không tạo được file: {e}");
            ExitCode::FAILURE
        }
    }
}

//! Ghi `crash.log` khi panic hoặc khi app không khởi động được.

use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Nối thêm một bản ghi lỗi vào `path`.
pub fn write_crash(
    path: &Path,
    version: &str,
    message: &str,
    location: &str,
    backtrace: &str,
) -> io::Result<()> {
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "==== TMedia {version} | {} UTC ====", utc_now())?;
    writeln!(f, "Lỗi: {message}")?;
    writeln!(f, "Vị trí: {location}")?;
    if !backtrace.is_empty() {
        writeln!(f, "Backtrace:\n{backtrace}")?;
    }
    writeln!(f)?;
    f.flush()
}

thread_local! {
    /// Luồng này đang chạy [`quietly`].
    static QUIET: Cell<bool> = const { Cell::new(false) };
    static QUIET_MESSAGE: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn message_of(payload: &dyn std::any::Any) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "(panic không có thông điệp)".to_string()
    }
}

/// Chạy `f` trên dữ liệu không đáng tin (thẻ nhạc). Panic trong `f` thành `Err` kèm lý do, không
/// ghi `crash.log`. Chỉ áp dụng cho luồng đang gọi: panic ở luồng khác vẫn được ghi.
pub fn quietly<R>(f: impl FnOnce() -> R) -> Result<R, String> {
    let outer = QUIET.replace(true);
    let result = catch_unwind(AssertUnwindSafe(f));
    QUIET.set(outer);
    let seen = QUIET_MESSAGE.take();
    result.map_err(|p| seen.unwrap_or_else(|| message_of(&*p)))
}

/// Cài panic hook ghi vào `log_path`, sau đó vẫn gọi hook mặc định.
pub fn install_hook(log_path: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = message_of(info.payload());
        if QUIET.get() {
            QUIET_MESSAGE.set(Some(message));
            return;
        }
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "(không rõ)".to_string());
        let backtrace = Backtrace::force_capture().to_string();
        let _ = write_crash(
            &log_path,
            env!("CARGO_PKG_VERSION"),
            &message,
            &location,
            &backtrace,
        );
        default_hook(info);
    }));
}

/// Thời gian UTC dạng `YYYY-MM-DD HH:MM:SS`, không cần thư viện ngoài.
fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_utc(secs)
}

fn format_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Thuật toán civil_from_days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_crash_appends_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("crash.log");
        write_crash(&log, "9.9.9", "hỏng lần 1", "a.rs:1:1", "frame 0").expect("write 1");
        write_crash(&log, "9.9.9", "hỏng lần 2", "b.rs:2:2", "").expect("write 2");
        let text = std::fs::read_to_string(&log).expect("read");
        assert_eq!(text.matches("==== TMedia 9.9.9").count(), 2);
        assert!(text.contains("Lỗi: hỏng lần 1"));
        assert!(text.contains("Vị trí: a.rs:1:1"));
        assert!(text.contains("Backtrace:\nframe 0"));
        assert!(text.contains("Lỗi: hỏng lần 2"));
    }

    #[test]
    fn write_crash_fails_on_missing_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("khong-co").join("crash.log");
        assert!(write_crash(&log, "0", "x", "y", "").is_err());
    }

    #[test]
    fn quiet_panics_are_not_logged_but_others_are() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("crash.log");
        install_hook(log.clone());
        assert_eq!(quietly(|| 5), Ok(5));
        let r = quietly(|| {
            // Panic ở luồng khác trong lúc đó vẫn phải được ghi.
            let other = std::thread::spawn(|| panic!("luồng khác hỏng"));
            assert!(other.join().is_err());
            panic!("thẻ hỏng {}", 7)
        });
        assert_eq!(r, Err::<(), _>("thẻ hỏng 7".to_string()));
        // Sau đó luồng này lại ghi như cũ.
        assert!(catch_unwind(|| panic!("hỏng thật")).is_err());
        let text = std::fs::read_to_string(&log).expect("có crash.log");
        assert!(text.contains("luồng khác hỏng") && text.contains("hỏng thật"));
        assert!(!text.contains("thẻ hỏng 7"));
    }

    #[test]
    fn utc_format() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00");
        assert_eq!(format_utc(1_709_210_096), "2024-02-29 12:34:56");
    }
}

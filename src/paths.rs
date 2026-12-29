//! Vị trí lưu dữ liệu và chế độ portable.
//!
//! Chế độ PORTABLE khi một trong các điều kiện sau đúng:
//!   - cạnh file exe có thư mục `TMedia-data`
//!   - cạnh file exe có file `portable.txt`
//!   - tên file exe có chữ "portable" (ví dụ `TMedia-Portable.exe`)
//!
//! Khi đó dữ liệu nằm trong `TMedia-data` cạnh exe; ngược lại trong `%APPDATA%\TMedia`.
//! Nếu không tạo hoặc không ghi được thư mục đó thì dùng `%TEMP%\TMedia` (không panic).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::session;

pub const APP_NAME: &str = "TMedia";
pub const PORTABLE_DIR: &str = "TMedia-data";

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub portable: bool,
    /// true nếu thư mục mong muốn không dùng được và đã chuyển sang %TEMP%\TMedia
    pub fallback: bool,
    pub exe_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl AppPaths {
    pub fn crash_log(&self) -> PathBuf {
        self.data_dir.join("crash.log")
    }

    pub fn settings_file(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    pub fn library_file(&self) -> PathBuf {
        self.data_dir.join("library.db")
    }

    pub fn playlists_dir(&self) -> PathBuf {
        self.data_dir.join("playlists")
    }

    pub fn session_files(&self) -> session::Files {
        session::Files {
            session: self.data_dir.join("session.json"),
            place: self.data_dir.join("session-pos.json"),
        }
    }

    /// Bản do bộ cài đặt vào máy, không phải bản portable hay file exe chạy lẻ.
    pub fn is_installed(&self) -> bool {
        !self.portable && self.exe_dir.join("unins000.exe").is_file()
    }

    /// Cửa sổ nào khoá được file này thì được ghi cài đặt và phiên.
    pub fn lock_file(&self) -> PathBuf {
        self.data_dir.join("tmedia.lock")
    }
}

pub fn exe_is_portable(exe: &Path) -> bool {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let name = exe
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    dir.join(PORTABLE_DIR).is_dir()
        || dir.join("portable.txt").is_file()
        || name.contains("portable")
}

/// Tạo thư mục (nếu chưa có) và thử ghi một file nhỏ.
fn ensure_writable(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let probe = dir.join(".tmedia-write-test");
    fs::write(&probe, b"ok")?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// Chọn thư mục dữ liệu: `preferred` nếu ghi được, không thì `temp`.
/// Trả về (thư mục, đã fallback hay chưa).
pub fn choose_data_dir(preferred: PathBuf, temp: PathBuf) -> (PathBuf, bool) {
    if ensure_writable(&preferred).is_ok() {
        return (preferred, false);
    }
    // Kể cả khi %TEMP% cũng không ghi được vẫn trả về nó; các chỗ ghi file tự bỏ qua lỗi.
    let _ = ensure_writable(&temp);
    (temp, true)
}

fn compute() -> AppPaths {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("TMedia.exe"));
    let exe_dir = exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let portable = exe_is_portable(&exe);
    let preferred = if portable {
        exe_dir.join(PORTABLE_DIR)
    } else {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| exe_dir.clone())
            .join(APP_NAME)
    };
    let temp = std::env::temp_dir().join(APP_NAME);
    let (data_dir, fallback) = choose_data_dir(preferred, temp);
    AppPaths {
        portable,
        fallback,
        exe_dir,
        data_dir,
    }
}

pub fn paths() -> &'static AppPaths {
    static P: OnceLock<AppPaths> = OnceLock::new();
    P.get_or_init(compute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_by_exe_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(exe_is_portable(&dir.path().join("TMedia-Portable.exe")));
        assert!(!exe_is_portable(&dir.path().join("TMedia.exe")));
    }

    #[test]
    fn portable_by_data_dir_or_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("TMedia.exe");
        assert!(!exe_is_portable(&exe));
        fs::create_dir(dir.path().join(PORTABLE_DIR)).expect("mkdir");
        assert!(exe_is_portable(&exe));

        let dir2 = tempfile::tempdir().expect("tempdir");
        fs::write(dir2.path().join("portable.txt"), "").expect("write");
        assert!(exe_is_portable(&dir2.path().join("TMedia.exe")));
    }

    #[test]
    fn uses_preferred_when_writable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let preferred = dir.path().join("data");
        let (d, fb) = choose_data_dir(preferred.clone(), dir.path().join("temp"));
        assert_eq!(d, preferred);
        assert!(!fb);
        assert!(preferred.is_dir());
    }

    #[test]
    fn falls_back_when_preferred_unusable() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Một file thường chặn đường tạo thư mục con.
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, "x").expect("write");
        let temp = dir.path().join("temp");
        let (d, fb) = choose_data_dir(blocker.join("TMedia"), temp.clone());
        assert_eq!(d, temp);
        assert!(fb);
        assert!(temp.is_dir());
    }
}

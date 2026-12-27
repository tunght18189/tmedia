//! Đọc và ghi file dữ liệu của app sao cho lúc nào trên đĩa cũng có một bản nguyên vẹn, và khoá để
//! chỉ một cửa sổ TMedia được ghi. Chỉ dùng cho thư mục dữ liệu, không bao giờ cho file nhạc.

use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const RETRIES: usize = 5;
const RETRY_GAP: Duration = Duration::from_millis(20);

/// Nối vào cuối tên, giữ đuôi cũ: `settings.json` thành `settings.json.bak`.
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Phần mềm chống virus hay sao lưu có thể giữ file trong chốc lát: thử lại vài lần trước khi coi
/// là lỗi.
pub fn retry<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 1..RETRIES {
        match f() {
            Err(e) if e.kind() != io::ErrorKind::NotFound => thread::sleep(RETRY_GAP),
            done => return done,
        }
    }
    f()
}

/// Đọc cả file. `None`: chưa có file.
pub fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match retry(|| fs::read(path)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Ghi ra file tạm cạnh đó, chờ xuống tới đĩa, rồi đổi tên đè lên bản cũ. App bị tắt hay mất điện
/// giữa chừng thì bản cũ còn nguyên.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = with_suffix(path, ".tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    retry(|| fs::rename(&tmp, path))
}

/// Đường dẫn trong file JSON. Windows cho phép tên file không phải Unicode hợp lệ: tên như vậy lưu
/// bằng mã UTF-16, để một file không làm hỏng cả lần lưu.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SavedPath {
    Text(String),
    Wide(Vec<u16>),
}

impl From<&Path> for SavedPath {
    fn from(path: &Path) -> Self {
        match path.to_str() {
            Some(s) => Self::Text(s.into()),
            None => Self::Wide(to_wide(path)),
        }
    }
}

impl From<SavedPath> for PathBuf {
    fn from(path: SavedPath) -> Self {
        match path {
            SavedPath::Text(s) => s.into(),
            SavedPath::Wide(w) => from_wide(&w),
        }
    }
}

#[cfg(windows)]
fn to_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().collect()
}

#[cfg(windows)]
fn from_wide(w: &[u16]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    std::ffi::OsString::from_wide(w).into()
}

#[cfg(not(windows))]
fn to_wide(path: &Path) -> Vec<u16> {
    path.to_string_lossy().encode_utf16().collect()
}

#[cfg(not(windows))]
fn from_wide(w: &[u16]) -> PathBuf {
    String::from_utf16_lossy(w).into()
}

/// Quyền ghi dữ liệu của app. Bỏ đi thì cửa sổ khác giành được; app bị tắt ngang thì Windows tự
/// nhả.
#[derive(Debug)]
pub struct Claim {
    /// `None`: ổ không khoá được file nên không biết có cửa sổ khác hay không.
    _lock: Option<File>,
}

/// Giành quyền ghi. `None`: một cửa sổ TMedia khác đang giữ. Chờ tới `patience` vì cửa sổ kia có
/// thể đang đóng dở.
pub fn claim(lock_file: &Path, patience: Duration) -> Option<Claim> {
    let open = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_file);
    let Ok(file) = open else {
        return Some(Claim { _lock: None });
    };
    let deadline = Instant::now() + patience;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(Claim { _lock: Some(file) }),
            Err(TryLockError::Error(_)) => return Some(Claim { _lock: None }),
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return None,
            Err(TryLockError::WouldBlock) => thread::sleep(RETRY_GAP),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_replaces_the_file_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.json");
        assert_eq!(read(&path).expect("chưa có file"), None);
        for text in ["một", "hai dài hơn", "3"] {
            write_atomic(&path, text.as_bytes()).expect("ghi");
            assert_eq!(
                read(&path).expect("đọc").as_deref(),
                Some(text.as_bytes()),
                "không còn đuôi của bản dài hơn"
            );
        }
        let names = fs::read_dir(dir.path()).expect("liệt kê");
        assert_eq!(names.count(), 1, "file tạm không còn");
    }

    #[test]
    fn failed_write_keeps_the_old_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.json");
        write_atomic(&path, b"cu").expect("ghi");
        // Thư mục trùng tên file tạm: không tạo được file tạm.
        fs::create_dir(dir.path().join("a.json.tmp")).expect("mkdir");
        assert!(write_atomic(&path, b"moi").is_err());
        assert_eq!(read(&path).expect("đọc").as_deref(), Some(&b"cu"[..]));
        // Đích là thư mục: không đè được, và không treo.
        let blocked = dir.path().join("thu-muc");
        fs::create_dir(&blocked).expect("mkdir");
        assert!(write_atomic(&blocked, b"x").is_err());
        assert!(blocked.is_dir());
        assert!(read(&blocked).is_err(), "có đó mà không đọc được là lỗi");
    }

    #[test]
    fn a_file_held_for_a_moment_is_retried() {
        let busy = || io::Error::from(io::ErrorKind::PermissionDenied);
        let mut left = RETRIES - 1;
        let done = retry(|| match left {
            0 => Ok("xong"),
            _ => {
                left -= 1;
                Err(busy())
            }
        });
        assert_eq!(done.expect("lần cuối được"), "xong");

        let mut tries = 0;
        let gave_up = retry(|| -> io::Result<()> {
            tries += 1;
            Err(busy())
        });
        assert!(gave_up.is_err());
        assert_eq!(tries, RETRIES, "có giới hạn");

        // Không có file thì thử lại cũng vô ích.
        let mut tries = 0;
        let missing = retry(|| -> io::Result<()> {
            tries += 1;
            Err(io::ErrorKind::NotFound.into())
        });
        assert!(missing.is_err());
        assert_eq!(tries, 1);
    }

    #[test]
    fn paths_survive_json_even_when_not_unicode() {
        let odd = from_wide(&[0x44, 0x3A, 0x5C, 0xD800, 0x2E, 0x66]);
        let paths: [PathBuf; 4] = [
            r"D:\Nhạc\Trịnh Công Sơn\Diễm xưa.flac".into(),
            "\\\\nas\\nhac\\a \"b\".dsf".into(),
            "".into(),
            odd,
        ];
        for p in paths {
            let json = serde_json::to_string(&SavedPath::from(p.as_path())).expect("ghi");
            let back: SavedPath = serde_json::from_str(&json).expect("đọc");
            assert_eq!(PathBuf::from(back), p, "{json}");
        }
        #[cfg(windows)]
        {
            let json = serde_json::to_string(&SavedPath::from(Path::new("D:/a"))).expect("ghi");
            assert_eq!(json, "\"D:/a\"", "tên bình thường phải đọc được bằng mắt");
        }
    }

    #[test]
    fn only_one_window_holds_the_claim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tmedia.lock");
        let first = claim(&path, Duration::ZERO).expect("cửa sổ đầu");
        assert!(claim(&path, Duration::ZERO).is_none(), "cửa sổ thứ hai");
        assert!(claim(&path, RETRY_GAP * 3).is_none(), "chờ cũng không được");
        drop(first);
        let second = claim(&path, Duration::ZERO).expect("cửa sổ đầu đã đóng");
        assert!(claim(&path, Duration::ZERO).is_none());
        drop(second);
    }

    #[test]
    fn a_window_that_is_still_closing_is_waited_for() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tmedia.lock");
        let closing = claim(&path, Duration::ZERO).expect("cửa sổ đang đóng");
        let t = thread::spawn(move || {
            thread::sleep(RETRY_GAP * 2);
            drop(closing);
        });
        assert!(claim(&path, Duration::from_secs(20)).is_some());
        t.join().expect("join");
    }

    #[test]
    fn a_folder_that_cannot_lock_still_lets_the_app_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("khong-co").join("tmedia.lock");
        assert!(claim(&path, Duration::ZERO).is_some());
    }
}

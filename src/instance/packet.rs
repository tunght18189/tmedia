//! Dạng dữ liệu của một lần gửi: phần đầu cố định rồi các đường dẫn UTF-16, mỗi cái kết thúc bằng 0.
//! Dữ liệu tới từ tiến trình khác nên sai một chỗ là bỏ cả gói.

use std::ffi::OsString;
use std::path::PathBuf;

use super::acceptable;

/// Tên và phiên bản của dạng dữ liệu.
const MAGIC: [u8; 8] = *b"TMedia\0\x01";
pub(super) const HEAD: usize = 24;
pub(super) const MAX_BYTES: usize = 256 * 1024;
pub(super) const MAX_PATHS: usize = 10_000;

/// Phần đầu đã kiểm tra.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Head {
    /// Phân biệt các vé của cùng một tiến trình.
    pub nonce: u64,
    /// Số byte phía sau.
    pub bytes: usize,
    count: usize,
}

/// `None`: vượt giới hạn, hoặc có đường dẫn không gửi được.
pub(super) fn encode(nonce: u64, paths: &[PathBuf]) -> Option<Vec<u8>> {
    if paths.len() > MAX_PATHS || !paths.iter().all(|p| acceptable(p)) {
        return None;
    }
    let mut body = Vec::new();
    for p in paths {
        for unit in wide(p).into_iter().chain([0]) {
            body.extend(unit.to_le_bytes());
        }
    }
    if body.len() > MAX_BYTES {
        return None;
    }
    let mut out = MAGIC.to_vec();
    out.extend(nonce.to_le_bytes());
    out.extend((body.len() as u32).to_le_bytes());
    out.extend((paths.len() as u32).to_le_bytes());
    out.extend(body);
    Some(out)
}

pub(super) fn head(bytes: &[u8; HEAD]) -> Option<Head> {
    let (magic, rest) = bytes.split_first_chunk::<8>()?;
    let (nonce, rest) = rest.split_first_chunk::<8>()?;
    let (len, rest) = rest.split_first_chunk::<4>()?;
    let (count, _) = rest.split_first_chunk::<4>()?;
    let head = Head {
        nonce: u64::from_le_bytes(*nonce),
        bytes: u32::from_le_bytes(*len) as usize,
        count: u32::from_le_bytes(*count) as usize,
    };
    let fits = head.bytes <= MAX_BYTES && head.count <= MAX_PATHS;
    (*magic == MAGIC && fits).then_some(head)
}

pub(super) fn body(head: &Head, bytes: &[u8]) -> Option<Vec<PathBuf>> {
    let (units, odd) = bytes.as_chunks::<2>();
    if bytes.len() != head.bytes || !odd.is_empty() {
        return None;
    }
    let units: Vec<u16> = units.iter().map(|u| u16::from_le_bytes(*u)).collect();
    let paths: Vec<PathBuf> = match units.split_last() {
        None => Vec::new(),
        Some((0, rest)) => rest.split(|u| *u == 0).map(from_wide).collect(),
        Some(_) => return None,
    };
    (paths.len() == head.count && paths.iter().all(|p| acceptable(p))).then_some(paths)
}

#[cfg(windows)]
fn wide(p: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().collect()
}
#[cfg(windows)]
fn from_wide(w: &[u16]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    OsString::from_wide(w).into()
}
#[cfg(not(windows))]
fn wide(p: &std::path::Path) -> Vec<u16> {
    p.to_string_lossy().encode_utf16().collect()
}
#[cfg(not(windows))]
fn from_wide(w: &[u16]) -> PathBuf {
    OsString::from(String::from_utf16_lossy(w)).into()
}

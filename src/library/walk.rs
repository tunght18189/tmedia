//! Duyệt một thư mục gốc của thư viện: chỉ đọc danh sách thư mục, không mở file nào.

use std::fs;
use std::path::Path;

use super::covers::picture_rank;
use super::drive::is_cloud_only;
use super::scan::is_audio;

/// Một file nhạc thấy trong danh sách thư mục.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileMeta {
    /// Đường dẫn tính từ thư mục gốc.
    pub rel: String,
    pub size: u64,
    /// Lần sửa cuối, đơn vị 100 ns của Windows.
    pub mtime: i64,
    pub attributes: u32,
}

impl FileMeta {
    pub fn cloud_only(&self) -> bool {
        is_cloud_only(self.attributes)
    }
}

#[derive(Debug, Default)]
pub struct Walked {
    pub files: Vec<FileMeta>,
    /// Ảnh bìa cạnh nhạc (`cover.jpg`...).
    pub pictures: Vec<FileMeta>,
    /// Thư mục con không đọc được (đường dẫn tính từ gốc).
    pub unreadable: Vec<String>,
    /// Chính thư mục gốc không đọc được.
    pub root_error: Option<String>,
    /// File có tên không phải Unicode hợp lệ, đã bỏ qua.
    pub bad_names: usize,
}

#[cfg(windows)]
fn times_and_attributes(m: &fs::Metadata) -> (i64, u32) {
    use std::os::windows::fs::MetadataExt;
    (m.last_write_time() as i64, m.file_attributes())
}

#[cfg(not(windows))]
fn times_and_attributes(m: &fs::Metadata) -> (i64, u32) {
    let t = m.modified().ok();
    let t = t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    (t.map_or(0, |d| (d.as_nanos() / 100) as i64), 0)
}

/// Đi hết `root`. `progress` nhận số file đã thấy, trả false để huỷ (kết quả là `None`).
///
/// Không theo symlink và junction. File đám mây cũng là reparse point nhưng `FileType` của Rust
/// không coi chúng là symlink, nên vẫn được nhận như file thường.
pub fn walk(root: &Path, progress: &dyn Fn(usize) -> bool) -> Option<Walked> {
    let mut out = Walked::default();
    let mut stack = vec![String::new()];
    while let Some(dir) = stack.pop() {
        if !progress(out.files.len()) {
            return None;
        }
        let entries = match fs::read_dir(root.join(&dir)) {
            Ok(e) => e,
            Err(e) if dir.is_empty() => {
                out.root_error = Some(e.to_string());
                return Some(out);
            }
            Err(_) => {
                out.unreadable.push(dir);
                continue;
            }
        };
        let mut broken = false;
        for entry in entries {
            if !progress(out.files.len()) {
                return None;
            }
            // Trên Windows cả hai lấy từ danh sách thư mục, không hỏi lại từng file.
            let Ok((entry, kind, meta)) = entry.and_then(|e| {
                let (k, m) = (e.file_type()?, e.metadata()?);
                Ok((e, k, m))
            }) else {
                broken = true;
                continue;
            };
            let name = entry.file_name();
            let picture =
                kind.is_file() && name.to_str().is_some_and(|n| picture_rank(n).is_some());
            let wanted = kind.is_dir() || (kind.is_file() && is_audio(Path::new(&name)));
            if !wanted && !picture {
                continue;
            }
            let Some(name) = name.to_str() else {
                out.bad_names += 1;
                continue;
            };
            let rel = if dir.is_empty() {
                name.to_string()
            } else {
                format!("{dir}{}{name}", std::path::MAIN_SEPARATOR)
            };
            if kind.is_dir() {
                stack.push(rel);
                continue;
            }
            let (mtime, attributes) = times_and_attributes(&meta);
            let list = if picture {
                &mut out.pictures
            } else {
                &mut out.files
            };
            list.push(FileMeta {
                rel,
                size: meta.len(),
                mtime,
                attributes,
            });
        }
        if broken {
            out.unreadable.push(dir);
        }
    }
    Some(out)
}

/// Ảnh bìa nằm ngay trong `dir` (tính từ `root`). Không mở file nào.
pub fn pictures_in(root: &Path, dir: &str) -> Vec<FileMeta> {
    let entries = fs::read_dir(root.join(dir)).into_iter().flatten().flatten();
    let meta = |e: fs::DirEntry| {
        let name = e.file_name().into_string().ok()?;
        picture_rank(&name)?;
        let meta = e.metadata().ok().filter(fs::Metadata::is_file)?;
        let (mtime, attributes) = times_and_attributes(&meta);
        let rel = match dir {
            "" => name,
            _ => format!("{dir}{}{name}", std::path::MAIN_SEPARATOR),
        };
        Some(FileMeta {
            rel,
            size: meta.len(),
            mtime,
            attributes,
        })
    };
    entries.filter_map(meta).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn touch(root: &Path, rel: &str, bytes: &[u8]) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().expect("cha")).expect("mkdir");
        fs::write(p, bytes).expect("write");
    }

    #[test]
    fn lists_audio_files_with_size_and_time() {
        let tmp = tempfile::tempdir().expect("tempdir");
        touch(tmp.path(), "Trịnh/CD1/01.flac", b"12345");
        touch(tmp.path(), "a.DSF", b"1");
        touch(tmp.path(), "Trịnh/cover.jpg", b"1");
        let mut w = walk(tmp.path(), &|_| true).expect("không huỷ");
        w.files.sort_by(|a, b| a.rel.cmp(&b.rel));
        let sep = std::path::MAIN_SEPARATOR;
        let rels: Vec<_> = w.files.iter().map(|f| f.rel.clone()).collect();
        assert_eq!(rels, [format!("Trịnh{sep}CD1{sep}01.flac"), "a.DSF".into()]);
        assert_eq!(w.files[0].size, 5);
        assert!(w.files[0].mtime > 0 && !w.files[0].cloud_only());
        assert!(w.root_error.is_none() && w.unreadable.is_empty());
    }

    #[test]
    fn missing_root_is_reported_and_cancel_gives_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let w = walk(&tmp.path().join("không-có"), &|_| true).expect("không huỷ");
        assert!(w.root_error.is_some() && w.files.is_empty());
        for i in 0..5 {
            touch(tmp.path(), &format!("{i}.flac"), b"");
        }
        let left = Cell::new(3);
        let keep = |_| left.replace(left.get() - 1) > 0;
        assert!(walk(tmp.path(), &keep).is_none());
    }

    /// File OneDrive đã tải về là reparse point nhưng không phải symlink. Dựng một reparse point
    /// kiểu riêng (không cần quyền quản trị) để kiểm đúng điều đó.
    #[cfg(windows)]
    #[test]
    fn reparse_point_that_is_not_a_link_is_a_normal_file() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

        let tmp = tempfile::tempdir().expect("tempdir");
        touch(tmp.path(), "a.flac", b"");
        // REPARSE_GUID_DATA_BUFFER: tag (4), độ dài dữ liệu (2), dự trữ (2), GUID (16), dữ liệu.
        let mut buf = 0x0000_1234u32.to_le_bytes().to_vec();
        buf.extend([4, 0, 0, 0]);
        buf.extend([7u8; 16]);
        buf.extend([1, 2, 3, 4]);
        let f = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(tmp.path().join("a.flac"))
                .expect("open")
        };
        let mut got = 0;
        // SAFETY: handle đang mở; bộ đệm vào đúng độ dài; không có bộ đệm ra.
        let ok = unsafe {
            DeviceIoControl(
                f.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                buf.as_ptr().cast(),
                buf.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        drop(f);
        let w = walk(tmp.path(), &|_| true).expect("không huỷ");
        assert_eq!(w.files.len(), 1);
        assert_ne!(w.files[0].attributes & 0x400, 0, "phải là reparse point");
        assert!(!w.files[0].cloud_only());
    }
}

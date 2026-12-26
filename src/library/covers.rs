//! Ảnh bìa: chọn nguồn (thuần), tạo ảnh thu nhỏ, và dọn thư mục `covers/`.
//!
//! Chỉ luồng thư viện dùng module này. Không ghi hay xoá gì ngoài `covers/`.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::{ImageReader, Limits};

use super::db::{RootRow, TagState};
use super::model::{Library, Track};
use super::names::split_rel;
use super::tags;
use super::walk::FileMeta;
use crate::crash::quietly;

/// Cạnh dài nhất của ảnh thu nhỏ.
pub const THUMB: u32 = 320;
/// Ảnh nguồn lớn hơn thì coi như hỏng.
pub const MAX_BYTES: u64 = 20 * 1024 * 1024;
const MAX_SIDE: u32 = 8000;
/// Đủ cho 8000 x 8000 RGBA.
const MAX_ALLOC: u64 = 256 * 1024 * 1024;
const QUALITY: u8 = 85;
/// Đổi khi sửa cách tạo ảnh, để lần quét sau tạo lại.
const VERSION: &str = "1";

const STEMS: [&str; 3] = ["cover", "folder", "front"];
const EXTS: [&str; 3] = ["jpg", "jpeg", "png"];

/// Thư mục ảnh thu nhỏ, cạnh file dữ liệu thư viện.
pub fn dir_beside(library: &Path) -> PathBuf {
    library.with_file_name("covers")
}

/// Thứ tự ưu tiên của một file ảnh bìa; `None`: không phải ảnh bìa.
pub fn picture_rank(name: &str) -> Option<usize> {
    let name = name.to_lowercase();
    let (stem, ext) = name.rsplit_once('.')?;
    let stem = STEMS.iter().position(|s| *s == stem)?;
    let ext = EXTS.iter().position(|e| *e == ext)?;
    Some(stem * EXTS.len() + ext)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Ảnh nhúng trong file nhạc.
    Embedded(PathBuf),
    /// File ảnh cạnh nhạc.
    File(PathBuf),
}

impl Source {
    pub fn path(&self) -> &Path {
        match self {
            Source::Embedded(p) | Source::File(p) => p,
        }
    }
}

/// Việc tạo bìa cho một album: thử lần lượt `sources`, lấy ảnh đầu tiên không hỏng.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub root: i64,
    pub key: String,
    /// Các nguồn kèm kích thước và ngày sửa: không đổi thì khỏi tạo lại.
    pub sig: String,
    pub sources: Vec<Source>,
    /// Người dùng đã đồng ý cho tải file về.
    pub recall: bool,
    /// Có nguồn bị bỏ qua vì file chưa tải về.
    pub partial: bool,
}

/// Lên danh sách nguồn cho các album của `root`. `pictures`: ảnh bìa thấy khi duyệt thư mục.
/// `folder`: chỉ album ở thư mục này.
///
/// File chưa tải về bị bỏ qua trừ khi `recall`. Album chỉ còn file chưa tải thì không có mặt
/// trong kết quả, để bìa đã có (nếu có) được giữ nguyên.
pub fn plan(
    lib: &Library,
    root: &RootRow,
    pictures: &[FileMeta],
    folder: Option<&str>,
    recall: bool,
) -> Vec<Plan> {
    let mut by_dir: std::collections::HashMap<String, Vec<(usize, &FileMeta)>> = Default::default();
    for p in pictures {
        let (dir, name) = split_rel(&p.rel);
        if let Some(rank) = picture_rank(name) {
            by_dir
                .entry(dir.to_lowercase())
                .or_default()
                .push((rank, p));
        }
    }
    let mut out = Vec::new();
    for album in &lib.albums {
        let tracks: Vec<&Track> = album.tracks.iter().map(|&i| &lib.tracks[i]).collect();
        let Some(first) = tracks.first().filter(|t| t.root == root.id) else {
            continue;
        };
        if album.gone || folder.is_some_and(|f| f != first.folder) {
            continue;
        }
        let mut blocked = false;
        let mut sources = Vec::new();
        let mut sig = VERSION.to_string();
        let mut add = |source: Source, size: u64, mtime: i64| {
            let kind = match source {
                Source::Embedded(_) => 'E',
                Source::File(_) => 'F',
            };
            sig.push_str(&format!(
                "|{kind}{}:{size}:{mtime}",
                source.path().display()
            ));
            sources.push(source);
        };
        // Ảnh nhúng của bài đọc được đầu tiên ở mỗi đĩa.
        let mut discs = HashSet::new();
        for t in tracks.iter().filter(|t| !t.missing) {
            if t.cloud && !recall {
                blocked = true;
            } else if t.state != TagState::Pending && discs.insert(t.disc_no.unwrap_or(1)) {
                add(Source::Embedded(t.path.clone()), t.size, t.mtime);
            }
        }
        // Thư mục album trước, rồi thư mục từng đĩa.
        let mut dirs = vec![first.folder.to_lowercase()];
        for t in &tracks {
            let rel = t.path.strip_prefix(&root.path).unwrap_or(&t.path);
            let dir = split_rel(&rel.to_string_lossy()).0.to_lowercase();
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        for dir in &dirs {
            let mut found = by_dir.get(dir).cloned().unwrap_or_default();
            found.sort_by_key(|(rank, _)| *rank);
            for (_, p) in found {
                if p.cloud_only() && !recall {
                    blocked = true;
                } else {
                    add(Source::File(root.path.join(&p.rel)), p.size, p.mtime);
                }
            }
        }
        if sources.is_empty() && blocked {
            continue;
        }
        out.push(Plan {
            root: root.id,
            key: album.key(),
            sig,
            sources,
            recall,
            partial: blocked,
        });
    }
    out
}

/// Đọc (các) ảnh từ một nguồn. `Err`: đĩa hoặc mạng lỗi, nên thử lại lần sau.
pub fn load(source: &Source, recall: bool) -> io::Result<Vec<Vec<u8>>> {
    match source {
        Source::Embedded(p) => tags::pictures(p, recall),
        Source::File(p) => {
            let mut bytes = Vec::new();
            let mut file = tags::open(p, recall)?.take(MAX_BYTES + 1);
            file.read_to_end(&mut bytes)?;
            Ok(vec![bytes])
        }
    }
}

/// Ảnh JPEG thu nhỏ. `None`: ảnh hỏng, quá lớn, hoặc định dạng lạ.
pub fn thumbnail(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    // Bộ giải mã gặp dữ liệu lạ có thể panic.
    quietly(|| {
        let mut reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_SIDE);
        limits.max_image_height = Some(MAX_SIDE);
        limits.max_alloc = Some(MAX_ALLOC);
        reader.limits(limits);
        let image = reader.decode().ok()?;
        let small = if image.width().max(image.height()) > THUMB {
            image.thumbnail(THUMB, THUMB)
        } else {
            image
        };
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, QUALITY)
            .encode_image(&small.to_rgb8())
            .ok()?;
        Some(out)
    })
    .ok()
    .flatten()
}

/// Tên file trong `covers/`, đổi theo nội dung nguồn để giao diện không hiện nhầm ảnh cũ.
pub fn file_name(key: &str, sig: &str) -> String {
    // FNV-1a: chỉ cần ổn định và ít trùng, không cần chống giả mạo.
    let hash = |seed: u64| {
        let bytes = key.bytes().chain([0]).chain(sig.bytes());
        bytes.fold(0xcbf2_9ce4_8422_2325 ^ seed, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    };
    format!("{:016x}{:016x}.jpg", hash(0), hash(0x9e37_79b9_7f4a_7c15))
}

/// Đúng dạng tên do [`file_name`] đặt (hoặc file tạm của nó).
fn is_ours(name: &str) -> bool {
    let stem = name
        .strip_suffix(".jpg")
        .or_else(|| name.strip_suffix(".tmp"));
    stem.is_some_and(|s| s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// `covers/` là thư mục thật. Nếu nó là symlink hay junction thì có thể trỏ vào chỗ của người
/// dùng: không ghi, không xoá gì.
fn is_real_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && !m.is_symlink())
}

/// Các ảnh đang có trong `covers/`.
pub fn list(dir: &Path) -> HashSet<String> {
    if !is_real_dir(dir) {
        return HashSet::new();
    }
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| is_ours(n))
        .collect()
}

/// Chắc chắn không còn file này (khác với tạm thời không đọc được).
pub fn is_lost(dir: &Path, name: &str) -> bool {
    fs::symlink_metadata(dir.join(name)).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

pub fn store(dir: &Path, name: &str, jpeg: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    if !is_real_dir(dir) || !is_ours(name) {
        return Err(io::Error::other("thư mục covers không phải thư mục thường"));
    }
    let to = dir.join(name);
    let tmp = to.with_extension("tmp");
    fs::write(&tmp, jpeg)?;
    fs::rename(&tmp, &to)
}

/// Xoá các ảnh không còn dùng. Chỉ đụng tới file nằm ngay trong `covers/` và mang đúng dạng tên
/// do TMedia đặt.
pub fn tidy(dir: &Path, keep: &HashSet<String>) {
    for name in list(dir) {
        if !keep.contains(&name) {
            let _ = fs::remove_file(dir.join(name));
        }
    }
}

#[cfg(test)]
pub mod testutil {
    use image::{DynamicImage, ImageFormat, RgbImage};
    use std::io::Cursor;

    /// Ảnh một màu.
    pub fn picture(format: ImageFormat, w: u32, h: u32, color: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_pixel(w, h, image::Rgb(color));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::from(img)
            .write_to(&mut out, format)
            .expect("mã hoá");
        out.into_inner()
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::picture;
    use super::*;
    use image::ImageFormat::{Jpeg, Png, WebP};

    #[test]
    fn picture_names_have_an_order() {
        let mut names = [
            "front.jpg",
            "Folder.PNG",
            "cover.png",
            "FOLDER.jpg",
            "Cover.JPEG",
            "cover.jpg",
        ];
        names.sort_by_key(|n| picture_rank(n));
        assert_eq!(
            names,
            [
                "cover.jpg",
                "Cover.JPEG",
                "cover.png",
                "FOLDER.jpg",
                "Folder.PNG",
                "front.jpg"
            ]
        );
        for no in ["cover", "cover.gif", "cover2.jpg", "back.jpg", "x.mp3"] {
            assert_eq!(picture_rank(no), None, "{no}");
        }
    }

    #[test]
    fn thumbnails_fit_and_keep_the_shape() {
        for (format, w, h, want) in [
            (Jpeg, 1000, 500, (320, 160)),
            (Png, 400, 800, (160, 320)),
            (WebP, 640, 640, (320, 320)),
            (Png, 100, 80, (100, 80)),
        ] {
            let t = thumbnail(&picture(format, w, h, [200, 30, 30])).expect("ảnh tốt");
            let t = image::load_from_memory(&t).expect("jpeg").to_rgb8();
            assert_eq!(t.dimensions(), want);
            assert!(t.get_pixel(10, 10)[0] > 150);
        }
    }

    #[test]
    fn broken_and_oversized_pictures_are_refused() {
        let good = picture(Png, 300, 300, [1, 2, 3]);
        assert!(thumbnail(&good[..good.len() / 2]).is_none());
        assert!(thumbnail(b"khong phai anh").is_none());
        assert!(thumbnail(&[]).is_none());
        // Khai 60000 x 60000 trong khi file bé tí: phải từ chối trước khi xin bộ nhớ.
        let mut huge = good.clone();
        huge[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        huge[20..24].copy_from_slice(&60_000u32.to_be_bytes());
        let (r, peak) = tags::memory::peak(|| thumbnail(&huge));
        assert!(r.is_none() && peak < 4 << 20, "{peak}");
        assert!(thumbnail(&picture(Png, MAX_SIDE + 1, 1, [0; 3])).is_none());
        assert!(thumbnail(&vec![0; MAX_BYTES as usize + 1]).is_none());
        // Byte ngẫu nhiên trong ảnh: hỏng thì thôi, không được panic ra ngoài.
        for i in 0..400 {
            let mut b = picture(if i % 2 == 0 { Jpeg } else { Png }, 40, 40, [9, 9, 9]);
            let n = b.len();
            b[(i * 7919) % n] ^= 0x5A;
            b[(i * 104_729) % n] ^= 0xFF;
            let _ = thumbnail(&b);
        }
    }

    #[test]
    fn tidy_touches_only_our_files_inside_the_folder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("covers");
        let (a, b) = (file_name("a", "1"), file_name("b", "1"));
        assert_ne!(a, b);
        assert_ne!(a, file_name("a", "2"));
        store(&dir, &a, b"a").expect("ghi");
        store(&dir, &b, b"b").expect("ghi");
        let left = dir.join(b.replace(".jpg", ".tmp"));
        fs::write(&left, b"x").expect("ghi");
        // File lạ của người dùng, thư mục con, và file ngoài covers/.
        fs::write(dir.join("anh-cua-toi.jpg"), b"x").expect("ghi");
        fs::create_dir(dir.join(file_name("c", "1"))).expect("mkdir");
        fs::write(tmp.path().join(&b), b"x").expect("ghi");
        tidy(&dir, &HashSet::from([a.clone()]));
        assert!(dir.join(&a).is_file());
        assert!(!dir.join(&b).exists() && !left.exists());
        assert!(dir.join("anh-cua-toi.jpg").is_file());
        assert!(dir.join(file_name("c", "1")).is_dir());
        assert!(tmp.path().join(&b).is_file());
        assert!(store(&dir, "..\\thoat.jpg", b"x").is_err());
        assert_eq!(list(&dir), HashSet::from([a]));
        // Không có thư mục thì không làm gì.
        tidy(&tmp.path().join("khong-co"), &HashSet::new());
    }

    /// `covers/` bị thay bằng junction trỏ vào thư mục nhạc: không được xoá qua đó.
    #[cfg(windows)]
    #[test]
    fn a_covers_folder_that_points_elsewhere_is_left_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (real, link) = (tmp.path().join("that"), tmp.path().join("covers"));
        let name = file_name("a", "1");
        fs::create_dir(&real).expect("mkdir");
        fs::write(real.join(&name), b"x").expect("ghi");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([&link, &real])
            .output()
            .expect("chạy mklink");
        assert!(made.status.success());
        tidy(&link, &HashSet::new());
        assert!(real.join(&name).is_file());
        assert!(store(&link, &name, b"moi").is_err());
        assert_eq!(fs::read(real.join(&name)).expect("đọc"), b"x");
    }
}

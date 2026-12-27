//! Xuất playlist ra file `.m3u8` ở chỗ người dùng chọn. Đây là chỗ duy nhất trong app ghi ra ngoài
//! thư mục dữ liệu: chỉ ghi file đuôi `.m3u8`, và lỗi giữa chừng thì file cũ còn nguyên.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use super::m3u::clean;
use super::model::Song;
use crate::store::retry;

const EXT: &str = "m3u8";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub written: usize,
    /// Muốn đường dẫn tương đối nhưng bài nằm ở ổ khác.
    pub elsewhere: usize,
    /// Tên file không viết được bằng UTF-8.
    pub skipped: usize,
}

/// Nội dung file. `dir`: thư mục chứa file, để ghi đường dẫn tương đối; `None`: ghi tuyệt đối.
pub fn render(name: &str, songs: &[Song], dir: Option<&Path>) -> (String, Report) {
    let one_line = |s: &str| s.replace(|c: char| c.is_control(), " ");
    let mut out = format!("#EXTM3U\r\n#PLAYLIST:{}\r\n", one_line(name));
    let mut report = Report::default();
    for song in songs {
        let near = dir.and_then(|d| relative(&song.path, d));
        let far = dir.is_some() && near.is_none();
        let Some(path) = near.as_deref().unwrap_or(&song.path).to_str() else {
            report.skipped += 1;
            continue;
        };
        report.written += 1;
        report.elsewhere += usize::from(far);
        let secs = song.ms.map_or(-1, |ms| ((ms + 500) / 1000) as i64);
        let mut title = one_line(&song.title);
        if !song.artist.is_empty() {
            title = format!("{} - {title}", one_line(&song.artist));
        }
        // Dòng bắt đầu bằng # là chú thích, và khoảng trắng đầu dòng bị bỏ khi đọc.
        let hidden = path.starts_with(|c: char| c == '#' || c.is_whitespace());
        let here = if hidden { ".\\" } else { "" };
        let _ = write!(out, "#EXTINF:{secs},{title}\r\n{here}{path}\r\n");
    }
    (out, report)
}

/// `None`: khác ổ hoặc khác thư mục chia sẻ.
fn relative(path: &Path, dir: &Path) -> Option<PathBuf> {
    let (path, dir) = (clean(path)?, clean(dir)?);
    let same = |a: &Component, b: &Component| {
        let low = |c: &Component| c.as_os_str().to_string_lossy().to_lowercase();
        a == b || low(a) == low(b)
    };
    let (mut p, mut d) = (path.components().peekable(), dir.components().peekable());
    let (Some(root), Some(home)) = (p.next(), d.next()) else {
        return None;
    };
    if !matches!(root, Component::Prefix(_)) || !same(&root, &home) {
        return None;
    }
    while let (Some(a), Some(b)) = (p.peek(), d.peek())
        && same(a, b)
    {
        p.next();
        d.next();
    }
    let up = d.map(|_| Component::ParentDir);
    Some(up.chain(p).collect())
}

/// Tên gợi ý trong hộp lưu file.
pub fn file_name(playlist: &str) -> String {
    let bad = |c: char| c.is_control() || "<>:\"/\\|?*".contains(c);
    let name = playlist.replace(bad, "_");
    let name = name.trim().trim_end_matches('.');
    let name = if name.is_empty() { "playlist" } else { name };
    format!("{name}.{EXT}")
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// Người dùng gõ đuôi khác, kể cả đuôi file nhạc, thì thêm `.m3u8` vào sau.
pub fn with_ext(path: PathBuf) -> PathBuf {
    if has_ext(&path, EXT) {
        path
    } else if has_ext(&path, "m3u") {
        path.with_extension(EXT)
    } else {
        crate::store::with_suffix(&path, ".m3u8")
    }
}

#[derive(Debug)]
pub enum SaveError {
    /// Đã có file này mà người dùng chưa được hỏi.
    Exists,
    Io(io::Error),
}

pub fn save(path: &Path, text: &str, replace: bool) -> Result<(), SaveError> {
    save_with(path, replace, |f| f.write_all(text.as_bytes()))
}

fn save_with(
    path: &Path,
    replace: bool,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), SaveError> {
    let refuse = |why: &str| SaveError::Io(io::Error::new(io::ErrorKind::InvalidInput, why));
    // "bai.flac:x.m3u8" là một phần nằm trong chính file nhạc.
    let name = path.file_name().map(|n| n.to_string_lossy());
    if !has_ext(path, EXT) || name.is_none_or(|n| n.contains(':')) {
        return Err(refuse("tên file không hợp lệ"));
    }
    let dir = path.parent().ok_or_else(|| refuse("không có thư mục"))?;
    let exists = fs::symlink_metadata(path).is_ok();
    if exists && !replace {
        return Err(SaveError::Exists);
    }
    let (tmp, mut file) = temp_in(dir).map_err(SaveError::Io)?;
    let filled = fill(&mut file).and_then(|()| file.sync_all());
    drop(file);
    let done = filled.and_then(|()| retry(|| fs::rename(&tmp, path)));
    if done.is_err() {
        let _ = retry(|| fs::remove_file(&tmp));
    }
    done.map_err(SaveError::Io)
}

/// File tạm mới tinh: không bao giờ mở đè lên file có sẵn của người dùng.
fn temp_in(dir: &Path) -> io::Result<(PathBuf, File)> {
    let mut n = 0;
    loop {
        let tmp = dir.join(format!(".tmedia-{}-{n}.tmp", std::process::id()));
        match File::options().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::engine::player::testing::{Rng, random_seed};
    use crate::playlist::check::Probe;
    use crate::playlist::m3u::{Finder, M3u, read};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use unicode_normalization::UnicodeNormalization;

    fn songs(paths: &[PathBuf]) -> Vec<Song> {
        paths.iter().map(|p| Song::bare(p)).collect()
    }

    /// `real`: hỏi đĩa thật; không thì mọi ổ đều vắng.
    fn import(file: &Path, real: bool) -> M3u {
        let probe = if real {
            Probe::real()
        } else {
            Probe {
                root: Box::new(|_| false),
                file: Box::new(|p| panic!("hỏi {p:?} trên ổ vắng")),
            }
        };
        let (go, count) = (AtomicBool::new(false), AtomicUsize::new(0));
        let list = read(file, &mut Finder::new(&probe), &go, &count);
        list.expect("không bị huỷ").expect("đọc được")
    }

    fn paths(list: &M3u) -> Vec<PathBuf> {
        let all = list.items.iter();
        all.map(|i| i.song.path.to_path_buf()).collect()
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let all = fs::read_dir(dir).expect("đọc thư mục");
        let name = |e: io::Result<fs::DirEntry>| e.expect("đọc").file_name();
        let mut all: Vec<_> = all
            .map(|e| name(e).to_string_lossy().into_owned())
            .collect();
        all.sort();
        all
    }

    #[test]
    fn importing_an_export_gives_the_same_list() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("Nhạc của tôi");
        let nfc = "Diễm xưa.flac".nfc().collect::<String>();
        let nfd = "Diễm xưa.flac".nfd().collect::<String>();
        assert_ne!(nfc, nfd);
        // Hai file cùng tên chỉ khác cách ghi dấu, nằm cạnh nhau.
        let inside = [
            &nfc,
            &nfd,
            "#1 hit.flac",
            " cách đầu.mp3",
            "100%20.flac",
            "Trịnh/#x/Hạ trắng.dsf",
        ];
        let mut want: Vec<PathBuf> = inside.iter().map(|n| home.join(n)).collect();
        want.push(tmp.path().join("ngoài.flac"));
        for p in &want {
            fs::create_dir_all(p.parent().expect("có")).expect("mkdir");
            fs::write(p, "").expect("ghi");
        }
        let local = want.len();
        want.push(want[1].clone());
        want.push(want[2].clone());
        want.push("Q:\\Khác ổ\\#bài.flac".into());
        want.push("\\\\máy\\thư-mục\\Hạ trắng.flac".into());
        want.push("\\\\máy\\thư-mục\\#2.flac".into());
        let elsewhere = 3;

        for absolute in [false, true] {
            let file = home.join("Xuất.m3u8");
            let dir = file.parent().filter(|_| !absolute);
            let (text, report) = render("Nhạc Trịnh #1", &songs(&want), dir);
            save(&file, &text, true).expect("ghi");
            assert_eq!(report.written, want.len());
            assert_eq!(report.elsewhere, if absolute { 0 } else { elsewhere });
            assert!(!text.starts_with('\u{feff}'));
            let temp = tmp.path().display().to_string();
            assert_eq!(text.contains(&temp), absolute, "{text}");

            // Ổ vắng hết: vẫn phải ra đúng từng đường dẫn.
            let list = import(&file, false);
            assert_eq!(paths(&list), want);
            assert_eq!(list.name, "Nhạc Trịnh #1");
        }
        let near = &want[..local + 2];
        let file = home.join("Xuất.m3u8");
        let (text, _) = render("x", &songs(near), Some(&home));
        save(&file, &text, true).expect("ghi");
        let list = import(&file, true);
        assert_eq!((paths(&list).as_slice(), list.missing()), (near, 0));

        // Chép cả thư mục đi nơi khác: đường dẫn tương đối vẫn trúng.
        let moved = tmp.path().join("ổ khác");
        fs::rename(&home, &moved).expect("dời");
        assert_eq!(import(&moved.join("Xuất.m3u8"), true).missing(), 0);
    }

    #[test]
    fn titles_and_lengths_survive() {
        let mut list = songs(&[
            "C:\\a.flac".into(),
            "C:\\b.flac".into(),
            "C:\\c.flac".into(),
        ]);
        (list[0].title, list[0].artist) = ("Hạ trắng".into(), "Khánh\r\nLy".into());
        list[0].ms = Some(237_400);
        list[1].title = "Tên, có phẩy".into();
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("a.m3u8");
        save(&file, &render("a\nb.flac", &list, None).0, false).expect("ghi");
        let got = import(&file, false);
        assert_eq!((got.items.len(), got.name.as_str()), (3, "a b.flac"));
        let first = &got.items[0].song;
        assert_eq!((&*first.title, &*first.artist), ("Hạ trắng", "Khánh  Ly"));
        assert_eq!(first.ms, Some(237_000));
        assert_eq!(&*got.items[1].song.title, "Tên, có phẩy");
        assert_eq!(got.items[1].song.ms, None);
    }

    #[test]
    fn random_lists_survive() {
        let mut rng = Rng::new(random_seed());
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("a.m3u8");
        let roots = ["C:\\", "D:\\", "\\\\máy\\nhạc\\", "\\\\máy\\khác\\"];
        let chars: Vec<char> = "ab#% .-+&'~;=[]ạắĐơ\u{301}\u{323}日😀é!,".chars().collect();
        for _ in 0..100 {
            let name = |rng: &mut Rng| {
                let n = 1 + rng.below(6);
                let s: String = (0..n).map(|_| chars[rng.below(chars.len())]).collect();
                // Windows không cho tên thư mục kết thúc bằng dấu cách hay dấu chấm.
                format!("{s}x")
            };
            let dir = |rng: &mut Rng| {
                let mut p = PathBuf::from(roots[rng.below(roots.len())]);
                for _ in 0..rng.below(4) {
                    // Ít tên, để nhiều đường dẫn có phần chung.
                    p.push(["Nhạc", "#CD", "a b"][rng.below(3)]);
                }
                p
            };
            let want: Vec<PathBuf> = (0..1 + rng.below(8))
                .map(|_| dir(&mut rng).join(name(&mut rng) + ".flac"))
                .collect();
            let home = dir(&mut rng);
            for base in [None, Some(home.as_path())] {
                let (text, _) = render("x", &songs(&want), base);
                save(&file, &text, true).expect("ghi");
                // Đọc như thể file nằm trong `home`.
                let lines = text.lines().filter(|l| !l.starts_with('#'));
                let got: Vec<PathBuf> = match base {
                    None => paths(&import(&file, false)),
                    Some(b) => lines.map(|l| clean(&b.join(l)).expect("có")).collect(),
                };
                assert_eq!(got, want, "từ {base:?}:\n{text}");
            }
        }
    }

    #[test]
    fn names_never_end_up_on_a_music_file() {
        let ext = |s: &str| with_ext(s.into()).display().to_string();
        assert_eq!(ext("D:\\a.m3u8"), "D:\\a.m3u8");
        assert_eq!(ext("D:\\a.M3U8"), "D:\\a.M3U8");
        assert_eq!(ext("D:\\a.m3u"), "D:\\a.m3u8");
        assert_eq!(ext("D:\\a.flac"), "D:\\a.flac.m3u8");
        assert_eq!(ext("D:\\Vol. 2"), "D:\\Vol. 2.m3u8");
        assert_eq!(file_name("AC/DC: \"Live\"?"), "AC_DC_ _Live__.m3u8");
        assert_eq!(file_name(" ... "), "playlist.m3u8");

        let tmp = tempfile::tempdir().expect("tempdir");
        let song = tmp.path().join("a.flac");
        fs::write(&song, "nhạc").expect("ghi");
        for bad in ["a.flac", "a.flac:x.m3u8", "a.m3u"] {
            let r = save(&tmp.path().join(bad), "x", true);
            assert!(matches!(r, Err(SaveError::Io(_))), "{bad}");
        }
        assert_eq!(fs::read_to_string(&song).expect("đọc"), "nhạc");
        assert_eq!(files_in(tmp.path()), ["a.flac"]);
    }

    #[test]
    fn a_failed_export_keeps_the_old_file_and_leaves_no_temp() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("a.m3u8");
        // File của người dùng trùng tên file tạm: không được đụng.
        let theirs = format!(".tmedia-{}-0.tmp", std::process::id());
        fs::write(tmp.path().join(&theirs), "của tôi").expect("ghi");
        save(&file, "cũ", false).expect("ghi");
        assert!(matches!(save(&file, "mới", false), Err(SaveError::Exists)));

        let half = save_with(&file, true, |f| {
            f.write_all(b"nua chung")?;
            Err(io::Error::other("đầy ổ"))
        });
        assert!(matches!(half, Err(SaveError::Io(e)) if e.to_string() == "đầy ổ"));
        assert_eq!(fs::read_to_string(&file).expect("đọc"), "cũ");
        assert_eq!(files_in(tmp.path()), [theirs.as_str(), "a.m3u8"]);

        // Ghi xong nhưng không đổi tên đè lên được.
        let dir = tmp.path().join("b.m3u8");
        fs::create_dir(&dir).expect("mkdir");
        assert!(matches!(save(&dir, "mới", true), Err(SaveError::Io(_))));
        assert!(save(&tmp.path().join("không có/c.m3u8"), "x", true).is_err());
        assert_eq!(files_in(tmp.path()), [theirs.as_str(), "a.m3u8", "b.m3u8"]);

        save(&file, "mới", true).expect("ghi đè");
        assert_eq!(fs::read_to_string(&file).expect("đọc"), "mới");
        let kept = fs::read_to_string(tmp.path().join(&theirs));
        assert_eq!(kept.expect("đọc"), "của tôi");
        assert_eq!(files_in(tmp.path()).len(), 3);
    }

    /// Nửa ký tự UTF-16 là tên file hợp lệ trên Windows nhưng không viết được bằng UTF-8.
    #[test]
    fn names_that_are_not_unicode_are_counted() {
        use std::os::windows::ffi::OsStringExt;
        let odd =
            std::ffi::OsString::from_wide(&[0x43, 0x3A, 0x5C, 0xD800, 0x2E, 0x6D, 0x70, 0x33]);
        let (text, report) = render("x", &songs(&[odd.into(), "C:\\a.mp3".into()]), None);
        assert_eq!((report.written, report.skipped), (1, 1));
        assert_eq!(text.lines().count(), 4);
    }
}

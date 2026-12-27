//! Đọc file `.m3u`/`.m3u8` thành danh sách bài. Chỉ mở chính file M3U; với file nhạc thì chỉ hỏi
//! hệ thống tập tin xem có đó không, nên file đám mây không bị tải về.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use unicode_normalization::UnicodeNormalization;

use super::check::{Probe, root_of};
use super::model::Song;
use crate::library::scan::is_audio;

pub const EXTS: &[&str] = &["m3u8", "m3u"];

/// Mỗi dòng thường khoảng 100 byte, nên chừng này là cỡ trăm nghìn bài.
const MAX_BYTES: u64 = 10 * 1024 * 1024;
const MAX_SONGS: usize = 100_000;
/// Tên bài, nghệ sĩ dài hơn chừng này thì cắt.
const MAX_TEXT: usize = 300;

pub fn is_m3u(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str());
    ext.is_some_and(|e| EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub song: Song,
    /// File có trên đĩa lúc đọc.
    pub found: bool,
}

/// Nội dung một file M3U.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct M3u {
    /// Theo `#PLAYLIST`, không có thì theo tên file.
    pub name: String,
    pub items: Vec<Item>,
    /// Số địa chỉ mạng đã bỏ qua.
    pub network: usize,
    /// Số dòng đã bỏ qua vì không phải file nhạc.
    pub other: usize,
}

impl M3u {
    pub fn missing(&self) -> usize {
        self.items.iter().filter(|i| !i.found).count()
    }
}

/// Hỏi đĩa xem file có đó không, nhớ câu trả lời. Gốc ổ được hỏi trước, một lần: ổ hay NAS không
/// có thì mọi file trên đó coi như mất mà không hỏi từng file.
pub struct Finder<'a> {
    probe: &'a Probe,
    roots: HashMap<Option<PathBuf>, bool>,
    files: HashMap<PathBuf, bool>,
}

impl<'a> Finder<'a> {
    pub fn new(probe: &'a Probe) -> Self {
        Self {
            probe,
            roots: HashMap::new(),
            files: HashMap::new(),
        }
    }

    fn online(&mut self, path: &Path) -> bool {
        let probe = self.probe;
        let ask = |root: &Option<PathBuf>| root.as_deref().is_none_or(|r| (probe.root)(r));
        let root = root_of(path);
        *self.roots.entry(root).or_insert_with_key(ask)
    }

    fn exists(&mut self, path: &Path) -> bool {
        if !self.online(path) {
            return false;
        }
        if let Some(found) = self.files.get(path) {
            return *found;
        }
        let found = (self.probe.file)(path);
        self.files.insert(path.to_path_buf(), found);
        found
    }
}

/// Đọc một file M3U. `None`: bị huỷ.
pub fn read(
    path: &Path,
    finder: &mut Finder,
    cancel: &AtomicBool,
    count: &AtomicUsize,
) -> Option<Result<M3u, String>> {
    let texts = match load(path).and_then(|bytes| decode(&bytes)) {
        Ok(texts) => texts,
        Err(e) => return Some(Err(e)),
    };
    // Không rõ bảng mã thì lấy bảng tìm thấy nhiều file nhất; bằng nhau thì bảng đứng trước.
    let start = count.load(Ordering::Relaxed);
    let mut best: Option<(usize, M3u)> = None;
    for text in &texts {
        count.store(start, Ordering::Relaxed);
        let list = match parse(text, path, finder, cancel, count)? {
            Ok(list) => list,
            Err(e) => return Some(Err(e)),
        };
        let found = list.items.len() - list.missing();
        if best.as_ref().is_none_or(|(n, _)| found > *n) {
            best = Some((found, list));
        }
    }
    let list = best.map(|(_, list)| list).unwrap_or_default();
    Some(if list.items.is_empty() {
        Err(match list.network + list.other {
            0 => "file trống".to_string(),
            _ if list.other == 0 => "chỉ có địa chỉ mạng, TMedia chưa phát được".to_string(),
            _ => "không có dòng nào là file nhạc".to_string(),
        })
    } else {
        Ok(list)
    })
}

fn load(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    // Đọc quá một byte là đủ biết file lớn hơn giới hạn, kể cả khi nó đang dài ra.
    let read = file.take(MAX_BYTES + 1).read_to_end(&mut bytes);
    read.map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("file lớn hơn {} MB", MAX_BYTES / 1024 / 1024));
    }
    Ok(bytes)
}

/// Nội dung file theo một bảng mã.
#[derive(Debug, PartialEq, Eq)]
struct Text {
    body: String,
    /// Đọc bằng bảng mã cũ của Windows, nên dấu tiếng Việt có thể tách rời khỏi chữ.
    legacy: bool,
}

/// Các cách đọc có thể đúng, hay gặp nhất trước.
fn decode(bytes: &[u8]) -> Result<Vec<Text>, String> {
    let sure = |body: String| {
        let binary = |c: char| c.is_ascii_control() && !"\t\n\r\u{c}\u{1a}".contains(c);
        if body.contains(binary) {
            return Err("không phải file văn bản".to_string());
        }
        Ok(vec![Text {
            body,
            legacy: false,
        }])
    };
    let wide = |of: fn([u8; 2]) -> u16| {
        let units = bytes[2..].as_chunks().0.iter().map(|b| of(*b));
        String::from_utf16_lossy(&units.collect::<Vec<_>>())
    };
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return sure(wide(u16::from_le_bytes));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return sure(wide(u16::from_be_bytes));
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if let Ok(s) = std::str::from_utf8(bytes) {
        return sure(s.to_string());
    }
    let ascii: String = bytes
        .iter()
        .filter(|b| b.is_ascii())
        .map(|b| *b as char)
        .collect();
    sure(ascii)?;
    let mut texts: Vec<Text> = Vec::new();
    for page in code_pages() {
        let Some(body) = from_code_page(bytes, page) else {
            continue;
        };
        if texts.iter().all(|t| t.body != body) {
            texts.push(Text { body, legacy: true });
        }
    }
    if texts.is_empty() {
        return Err("không đọc được bảng mã".to_string());
    }
    Ok(texts)
}

/// Bảng mã của máy này, rồi tiếng Việt, rồi Tây Âu.
#[cfg(windows)]
fn code_pages() -> Vec<u32> {
    // SAFETY: hàm không nhận tham số nào.
    let own = unsafe { windows_sys::Win32::Globalization::GetACP() };
    let mut pages = vec![own, 1258, 1252];
    pages.retain(|p| *p != 65001); // UTF-8: đã thử
    pages.dedup();
    pages
}

#[cfg(windows)]
fn from_code_page(bytes: &[u8], page: u32) -> Option<String> {
    use windows_sys::Win32::Globalization::MultiByteToWideChar;
    let len = i32::try_from(bytes.len()).ok().filter(|n| *n > 0)?;
    // SAFETY: con trỏ và độ dài cùng của `bytes`; độ dài đích 0 nghĩa là chỉ hỏi kích thước.
    let need =
        unsafe { MultiByteToWideChar(page, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    let mut wide = vec![0u16; usize::try_from(need).ok().filter(|n| *n > 0)?];
    // SAFETY: như trên, và `wide` có đúng `need` phần tử.
    let got = unsafe { MultiByteToWideChar(page, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), need) };
    wide.truncate(usize::try_from(got).ok().filter(|n| *n > 0)?);
    Some(String::from_utf16_lossy(&wide))
}

#[cfg(not(windows))]
fn code_pages() -> Vec<u32> {
    vec![1252]
}

#[cfg(not(windows))]
fn from_code_page(bytes: &[u8], _page: u32) -> Option<String> {
    Some(bytes.iter().map(|b| *b as char).collect())
}

fn parse(
    text: &Text,
    file: &Path,
    finder: &mut Finder,
    cancel: &AtomicBool,
    count: &AtomicUsize,
) -> Option<Result<M3u, String>> {
    let base = file.parent().unwrap_or(Path::new(""));
    let mut list = M3u::default();
    let mut info = None;
    for line in text.body.split(['\r', '\n']) {
        // Ký tự 0x1A: dấu hết file của các chương trình rất cũ.
        let line = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{1a}');
        if line.is_empty() {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if line.starts_with('#') {
            if let Some(rest) = tag(line, "#EXTINF:") {
                info = Some(Info::parse(rest));
            } else if let Some(name) = tag(line, "#PLAYLIST:") {
                list.name = short(name);
            }
            continue;
        }
        let info = info.take().unwrap_or_default();
        let place = match local_path(line) {
            Some(path) => locate(&path, text.legacy, base, finder),
            None => {
                list.network += 1;
                continue;
            }
        };
        let Some((path, found)) = place else {
            list.other += 1;
            continue;
        };
        if list.items.len() == MAX_SONGS {
            return Some(Err(format!("nhiều hơn {MAX_SONGS} bài")));
        }
        let song = info.song(&path);
        list.items.push(Item { song, found });
        count.fetch_add(1, Ordering::Relaxed);
    }
    if list.name.is_empty() {
        let stem = file.file_stem().unwrap_or_default();
        list.name = short(&stem.to_string_lossy());
    }
    Some(Ok(list))
}

fn short(s: &str) -> String {
    s.trim().chars().take(MAX_TEXT).collect()
}

fn tag<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (head, rest) = line.split_at_checked(name.len())?;
    head.eq_ignore_ascii_case(name).then_some(rest)
}

/// Dòng `#EXTINF:237,Nghệ sĩ - Tên bài`.
#[derive(Default)]
struct Info {
    ms: Option<u64>,
    artist: String,
    title: String,
}

impl Info {
    fn parse(rest: &str) -> Self {
        let (time, name) = rest.split_once(',').unwrap_or((rest, ""));
        // Sau số giây có thể còn thuộc tính: `-1 tvg-id="x"`.
        let secs = time.split_whitespace().next().and_then(|t| t.parse().ok());
        let secs = secs.filter(|s: &f64| s.is_finite() && *s > 0.0);
        let (artist, title) = match name.split_once(" - ") {
            Some((a, t)) if !a.trim().is_empty() && !t.trim().is_empty() => (a, t),
            _ => ("", name),
        };
        Self {
            ms: secs.map(|s| (s * 1000.0).round() as u64),
            artist: short(artist),
            title: short(title),
        }
    }

    fn song(self, path: &Path) -> Song {
        let bare = Song::bare(path);
        Song {
            title: if self.title.is_empty() {
                bare.title
            } else {
                self.title.into()
            },
            artist: self.artist.into(),
            ms: self.ms,
            ..bare
        }
    }
}

/// Đường dẫn ghi trên một dòng, dấu `/` đã đổi thành `\`. `None`: địa chỉ mạng.
fn local_path(line: &str) -> Option<String> {
    let Some((scheme, rest)) = line.split_once("://").filter(|(s, _)| {
        s.len() > 1
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    }) else {
        return Some(line.replace('/', "\\"));
    };
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let rest = percent_decode(rest).map_or(rest.to_string(), Cow::into_owned);
    let rest = rest.replace('/', "\\");
    let rest = tag(&rest, "localhost\\").map_or(rest.clone(), |r| format!("\\{r}"));
    let path = rest.trim_start_matches('\\');
    Some(if path.as_bytes().get(1) == Some(&b':') {
        path.to_string()
    } else if rest.len() - path.len() == 1 {
        rest
    } else {
        // `file://máy/thư-mục` hoặc `file:////máy/thư-mục`.
        format!("\\\\{path}")
    })
}

/// `None`: không có gì để giải mã, hoặc giải ra không phải UTF-8.
fn percent_decode(s: &str) -> Option<Cow<'_, str>> {
    let hex = |b: Option<&u8>| (*b? as char).to_digit(16);
    let bytes = s.as_bytes();
    let (mut out, mut i, mut any) = (Vec::with_capacity(bytes.len()), 0, false);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(a), Some(b)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push((a * 16 + b) as u8);
            (i, any) = (i + 3, true);
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    if !any || out.contains(&0) {
        return None;
    }
    String::from_utf8(out).ok().map(Cow::Owned)
}

/// Bỏ `.` và `..`. `None`: đường dẫn tới thiết bị (`\\.\`).
pub(super) fn clean(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Prefix(p) => {
                if matches!(p.kind(), Prefix::DeviceNS(_)) {
                    return None;
                }
                out.push(p.as_os_str());
                out.push("\\");
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    Some(out)
}

/// File mà một dòng nói tới, và nó có đó không. `None`: không phải file nhạc.
fn locate(text: &str, legacy: bool, base: &Path, finder: &mut Finder) -> Option<(PathBuf, bool)> {
    let at = |text: &str| clean(&base.join(text)).filter(|p| is_audio(p));
    let nfc = |s: &str| s.nfc().collect::<String>();
    // Bảng mã cũ tách dấu khỏi chữ, còn tên file trên Windows hầu hết dựng sẵn.
    let first = at(&if legacy { nfc(text) } else { text.to_string() })?;
    if finder.exists(&first) {
        return Some((first, true));
    }
    if !finder.online(&first) {
        return Some((first, false));
    }
    let decoded = percent_decode(text);
    for form in [Some(text), decoded.as_deref()].into_iter().flatten() {
        // File chép từ máy Mac có dấu tách rời, và vài phần mềm ghi tên theo kiểu địa chỉ web.
        for form in [form.to_string(), nfc(form), form.nfd().collect()] {
            if let Some(path) = at(&form)
                && finder.exists(&path)
            {
                return Some((path, true));
            }
        }
    }
    Some((first, false))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize as Count;

    /// Thư mục thật chứa file M3U; file nhạc trong đó là file rỗng thật.
    struct Desk(tempfile::TempDir);

    impl Desk {
        fn new(music: &[&str]) -> Self {
            let desk = Self(tempfile::tempdir().expect("tempdir"));
            for name in music {
                let path = desk.0.path().join(name);
                fs::create_dir_all(path.parent().expect("có")).expect("mkdir");
                fs::write(path, "").expect("ghi");
            }
            desk
        }
        fn read_with(&self, bytes: &[u8], probe: &Probe) -> Result<M3u, String> {
            let file = self.0.path().join("Danh sách.m3u");
            fs::write(&file, bytes).expect("ghi");
            let go = AtomicBool::new(false);
            read(&file, &mut Finder::new(probe), &go, &Count::new(0)).expect("không bị huỷ")
        }
        fn read(&self, bytes: impl AsRef<[u8]>) -> M3u {
            let list = self.read_with(bytes.as_ref(), &Probe::real());
            list.expect("đọc được")
        }
        /// Đường dẫn tính từ thư mục này; dấu `!` ở đầu là không tìm thấy.
        fn names(&self, list: &M3u) -> Vec<String> {
            let name = |i: &Item| {
                let path = i.song.path.strip_prefix(self.0.path());
                let path = path.unwrap_or(&i.song.path).display();
                format!("{}{path}", if i.found { "" } else { "!" })
            };
            list.items.iter().map(name).collect()
        }
    }

    #[test]
    fn relative_paths_and_loose_formatting() {
        let desk = Desk::new(&["a.flac", "CD 1/b.MP3", "CD 2/c.dsf", "d.wav"]);
        let list = desk.read(
            "#extm3u\r\n\r\n#PLAYLIST: Lái xe \r\n#EXTINF:237,Khánh Ly - Diễm xưa\r\na.flac\r\n\
             \r\n   \r\nCD 1/b.mp3  \r\nCD 2\\..\\CD 2/./c.dsf\n# ghi chú\n\
             #EXTINF:-1 tvg-id=\"x\",Chỉ có tên\nd.wav\rkhông-có.flac\r\n#EXTINF:12,Cuối\u{1a}",
        );
        assert_eq!(list.name, "Lái xe");
        assert_eq!(
            desk.names(&list),
            [
                "a.flac",
                "CD 1\\b.mp3",
                "CD 2\\c.dsf",
                "d.wav",
                "!không-có.flac"
            ]
        );
        assert_eq!((list.missing(), list.network, list.other), (1, 0, 0));
        let song = |i: usize| {
            let s = &list.items[i].song;
            (&*s.title, &*s.artist, s.ms)
        };
        assert_eq!(song(0), ("Diễm xưa", "Khánh Ly", Some(237_000)));
        assert_eq!(song(1), ("b", "", None), "thiếu #EXTINF thì theo tên file");
        assert_eq!(song(3), ("Chỉ có tên", "", None));
        assert_eq!(song(4), ("không-có", "", None));
    }

    #[test]
    fn absolute_paths_urls_and_other_lines() {
        let desk = Desk::new(&["a b.flac", "Bài.mp3", "100%.flac"]);
        let dir = desk.0.path().display().to_string();
        let slashed = dir.replace('\\', "/");
        let list = desk.read(format!(
            "\u{feff}{dir}\\a b.flac\n{slashed}/a b.flac\n{}\\a b.flac\nfile:///{}/a%20b.flac\n\
             file://localhost/{slashed}/a%20b.flac\nB%C3%A0i.mp3\n100%.flac\n\
             http://radio.example/a.mp3\nHTTPS://x/y.flac\nmms://x/y\n\
             bia.jpg\nCD1\nkhac.m3u\n\\\\.\\COM1\\x.flac",
            &dir[2..],
            slashed,
        ));
        assert_eq!(list.name, "Danh sách");
        let a = "a b.flac";
        assert_eq!(desk.names(&list), [a, a, a, a, a, "Bài.mp3", "100%.flac"]);
        assert_eq!((list.network, list.other), (3, 4));

        assert_eq!(
            local_path("file://máy/nhạc/a.mp3").as_deref(),
            Some("\\\\máy\\nhạc\\a.mp3")
        );
        assert_eq!(
            local_path("file:////máy/nhạc/a.mp3").as_deref(),
            Some("\\\\máy\\nhạc\\a.mp3")
        );
        assert_eq!(
            local_path("file:///nhạc/a.mp3").as_deref(),
            Some("\\nhạc\\a.mp3")
        );
    }

    #[test]
    fn old_code_pages() {
        // Windows-1258: "Hạ trắng", "Đời", dấu nặng, sắc, huyền là ký tự riêng đi sau nguyên âm.
        let desk = Desk::new(&["Hạ trắng.mp3", "Đời.mp3"]);
        let list = desk.read(
            b"#EXTINF:9,Tr\xF2nh - Ha\xF2 tr\xE3\xECng\nHa\xF2 tr\xE3\xECng.mp3\n\xD0\xF5\xCCi.mp3",
        );
        assert_eq!(desk.names(&list), ["Hạ trắng.mp3", "Đời.mp3"]);

        // Windows-1252: cùng các byte đó nhưng là chữ khác ở 1258 (ã thành ă, õ thành ơ).
        let desk = Desk::new(&["São João.mp3", "Põe à Café.mp3"]);
        let list = desk.read(
            b"#EXTINF:9,Jos\xE9 - S\xE3o Jo\xE3o\nS\xE3o Jo\xE3o.mp3\nP\xF5e \xE0 Caf\xE9.mp3",
        );
        assert_eq!(desk.names(&list), ["São João.mp3", "Põe à Café.mp3"]);
        let song = &list.items[0].song;
        assert_eq!((&*song.artist, &*song.title), ("José", "São João"));
    }

    #[test]
    fn utf16_and_combining_marks() {
        let nfd = |s: &str| s.nfd().collect::<String>();
        let (made, split) = ("Hạ trắng.mp3", nfd("Diễm xưa.mp3"));
        let desk = Desk::new(&[made, &split]);
        // Trong file ghi ngược lại với trên đĩa.
        let text = format!("{}\nDiễm xưa.mp3\n", nfd(made));
        assert_eq!(desk.names(&desk.read(&text)), [made, &split]);
        let le = text.encode_utf16().flat_map(u16::to_le_bytes);
        let bytes: Vec<u8> = [0xFF, 0xFE].into_iter().chain(le).collect();
        assert_eq!(desk.names(&desk.read(bytes)), [made, &split]);
        let be = text.encode_utf16().flat_map(u16::to_be_bytes);
        let bytes: Vec<u8> = [0xFE, 0xFF].into_iter().chain(be).collect();
        assert_eq!(desk.names(&desk.read(bytes)), [made, &split]);
    }

    #[test]
    fn files_that_are_not_playlists_are_refused() {
        let desk = Desk::new(&[]);
        let error = |bytes: &[u8]| desk.read_with(bytes, &Probe::real()).expect_err("phải lỗi");
        assert_eq!(error(b""), "file trống");
        assert_eq!(error(b"#EXTM3U\r\n\r\n"), "file trống");
        assert!(error(b"fLaC\0\0\0\"\x10\0a.flac\n").contains("văn bản"));
        assert!(error(b"\xFF\xFB\x90\x64\x01\x02a.flac\n").contains("văn bản"));
        assert!(error(b"http://x/a.mp3").contains("địa chỉ mạng"));
        assert!(error(b"<html>\n<body>").contains("không có dòng nào"));
        let line = "a.flac\n";
        let fits = line.repeat(MAX_SONGS);
        assert_eq!(desk.read(&fits).items.len(), MAX_SONGS);
        assert!(error((fits + line).as_bytes()).contains("nhiều hơn"));
        let big = "#".repeat(MAX_BYTES as usize + 1);
        assert_eq!(error(big.as_bytes()), "file lớn hơn 10 MB");
        assert!(
            desk.read_with(&big.as_bytes()[1..], &Probe::real())
                .is_err()
        );
    }

    /// Ổ hay NAS không có: hỏi gốc một lần, không hỏi file nào, và vẫn giữ mọi dòng.
    #[test]
    fn a_missing_drive_is_asked_once() {
        let (roots, files) = (Arc::new(Count::new(0)), Arc::new(Count::new(0)));
        let (r, f) = (roots.clone(), files.clone());
        let probe = Probe {
            root: Box::new(move |p| {
                r.fetch_add(1, Ordering::SeqCst);
                p.starts_with("C:\\")
            }),
            file: Box::new(move |p| {
                assert!(p.starts_with("C:\\"), "hỏi file trên ổ không có: {p:?}");
                f.fetch_add(1, Ordering::SeqCst);
                true
            }),
        };
        // Có byte không phải UTF-8, để cả ba bảng mã đều được thử.
        let mut bytes = b"C:\\a.flac\nC:\\a.flac\n".to_vec();
        for i in 0..200 {
            bytes.extend(format!("Q:\\{i}.flac\n\\\\nas\\nhac\\{i}\\").bytes());
            bytes.extend(b"\xE3.flac\n");
        }
        let list = Desk::new(&[]).read_with(&bytes, &probe).expect("đọc được");
        assert_eq!((list.items.len(), list.missing()), (402, 400));
        assert_eq!(roots.load(Ordering::SeqCst), 3);
        assert_eq!(files.load(Ordering::SeqCst), 1, "bài trùng chỉ hỏi một lần");
    }

    #[test]
    fn cancel_stops_reading() {
        let desk = Desk::new(&[]);
        let file = desk.0.path().join("x.m3u8");
        fs::write(&file, "a.flac").expect("ghi");
        let (probe, stop) = (Probe::real(), AtomicBool::new(true));
        assert_eq!(
            read(&file, &mut Finder::new(&probe), &stop, &Count::new(0)),
            None
        );
    }
}

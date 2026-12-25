//! Đọc thẻ và thông số của một file nhạc. Chỉ đọc, không bao giờ ghi.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use lofty::config::{GlobalOptions, ParseOptions, apply_global_options};
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag, TagType};
use unicode_normalization::UnicodeNormalization;

use crate::crash::quietly;
use crate::engine::decode::{DffSource, DsfSource, Source, StreamInfo};

/// Tăng khi sửa cách đọc thẻ, để lần quét sau đọc lại mọi file.
pub const READER_VERSION: i64 = 1;

/// Bộ nhớ tối đa cho một lần cấp phát khi đọc thẻ. lofty nạp cả thẻ ID3v2 một lần, gồm cả ảnh bìa
/// nhúng, nên phải đủ cho bìa lớn. Thẻ dài hơn thì bỏ qua, bài dùng tên file.
const MAX_TAG_BYTES: usize = 32 * 1024 * 1024;

/// Dài hơn chừng này ký tự thì cắt: thẻ hỏng, hoặc lời bài hát để nhầm chỗ.
const MAX_TEXT: usize = 500;
/// Số nghệ sĩ hoặc thể loại tối đa của một bài.
const MAX_LIST: usize = 50;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tags {
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub album_artists: Vec<String>,
    pub genres: Vec<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub year: Option<u32>,
    pub compilation: bool,
    pub duration_ms: Option<u64>,
    pub codec: Option<String>,
    pub sample_rate: Option<u32>,
    pub bits: Option<u32>,
    pub channels: Option<u32>,
    pub dsd_rate: Option<u32>,
}

/// Đọc được file. `problem`: phần không hiểu được, nếu có.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadTags {
    pub tags: Tags,
    pub problem: Option<String>,
}

/// Ghi lại lỗi đọc thật (rút ổ, mất mạng), để phân biệt với file hỏng.
struct Watch<'a> {
    file: &'a File,
    error: Arc<Mutex<Option<io::Error>>>,
}

impl Watch<'_> {
    fn note<T>(&self, r: io::Result<T>) -> io::Result<T> {
        if let Err(e) = &r
            && !matches!(
                e.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::InvalidInput
            )
        {
            *self.error.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(io::Error::new(e.kind(), e.to_string()));
        }
        r
    }
}

impl Read for Watch<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let r = self.file.read(buf);
        self.note(r)
    }
}

impl Seek for Watch<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let r = self.file.seek(to);
        self.note(r)
    }
}

/// Mở chỉ để đọc. `recall`: cho phép Windows tải file đám mây về.
pub(super) fn open(path: &Path, recall: bool) -> io::Result<File> {
    let mut o = File::options();
    o.read(true);
    #[cfg(windows)]
    if !recall {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_NO_RECALL;
        o.custom_flags(FILE_FLAG_OPEN_NO_RECALL);
    }
    #[cfg(not(windows))]
    let _ = recall;
    o.open(path)
}

/// Đọc thẻ của `path`. `Err` chỉ khi không đọc được đĩa hoặc mạng; file hỏng thì trả về những gì
/// còn hiểu được kèm `problem`.
pub fn read(path: &Path, recall: bool) -> io::Result<ReadTags> {
    // Tuỳ chọn của lofty là riêng từng luồng, nên đặt ngay ở đây.
    apply_global_options(GlobalOptions::new().allocation_limit(MAX_TAG_BYTES));
    let mut file = open(path, recall)?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    let ext = path.extension().unwrap_or_default().to_ascii_lowercase();
    let dsd = match &magic[..n] {
        b"DSD " => Some(FileType::Dsf),
        b"FRM8" => Some(FileType::Dff),
        _ => None,
    };

    let error = Arc::new(Mutex::new(None));
    let reader = || Watch {
        file: &file,
        error: error.clone(),
    };
    // Bộ đọc thẻ gặp dữ liệu lạ có thể panic: chỉ hỏng một file, không hỏng cả lần quét.
    let guarded = |f: &mut dyn FnMut() -> Result<Tags, String>| {
        let _ = (&file).seek(SeekFrom::Start(0));
        quietly(f).unwrap_or_else(|why| Err(format!("dữ liệu lạ ({why})")))
    };

    let mut out = ReadTags::default();
    if let Some(kind) = dsd {
        out.tags.codec = Some(if kind == FileType::Dsf { "dsf" } else { "dff" }.into());
        let info = guarded(&mut || {
            let r = BufReader::new(reader());
            let info = if kind == FileType::Dsf {
                DsfSource::new(r).map(|s| dsd_props(s.info()))
            } else {
                DffSource::new(r).map(|s| dsd_props(s.info()))
            };
            info.map_err(|e| e.to_string())
        });
        match info {
            Ok(t) => out.tags = t,
            Err(e) => out.problem = Some(e),
        }
        let text = guarded(&mut || {
            let o = ParseOptions::new().read_cover_art(false);
            let o = { o }.read_properties(false);
            let f = Probe::with_file_type(BufReader::new(reader()), kind).options(o);
            let f = f.read().map_err(|e| chain(&e))?;
            Ok(merge(&f))
        });
        match text {
            Ok(t) => {
                out.tags = Tags {
                    duration_ms: out.tags.duration_ms,
                    codec: out.tags.codec,
                    sample_rate: out.tags.sample_rate,
                    bits: out.tags.bits,
                    channels: out.tags.channels,
                    dsd_rate: out.tags.dsd_rate,
                    ..t
                }
            }
            Err(e) => {
                out.problem
                    .get_or_insert(format!("thẻ không đọc được: {e}"));
            }
        }
    } else {
        let parse = |with_tags: bool| {
            let o = ParseOptions::new().read_cover_art(false);
            let o = { o }.read_tags(with_tags);
            let p = Probe::new(BufReader::new(reader())).options(o);
            let mut p = p.guess_file_type().map_err(|e| e.to_string())?;
            if p.file_type().is_none() {
                let t = FileType::from_ext(&ext).ok_or("không nhận ra định dạng")?;
                p = p.set_file_type(t);
            }
            let f = p.read().map_err(|e| chain(&e))?;
            let mut t = if with_tags {
                merge(&f)
            } else {
                Tags::default()
            };
            pcm_props(&f, &mut t);
            Ok(t)
        };
        match guarded(&mut || parse(true)) {
            Ok(t) => out.tags = t,
            Err(e) => {
                // Thẻ hỏng nhưng phần nhạc có thể vẫn tốt.
                out.tags = guarded(&mut || parse(false)).unwrap_or_default();
                out.problem = Some(e);
            }
        }
    }
    let error = error.lock().unwrap_or_else(PoisonError::into_inner).take();
    match error {
        Some(e) if out.problem.is_some() && e.kind() != io::ErrorKind::UnexpectedEof => Err(e),
        _ => Ok(out),
    }
}

/// Ảnh nhúng trong file nhạc, bìa trước đứng đầu. Không có hoặc thẻ hỏng thì trống; `Err` chỉ khi
/// không đọc được đĩa hoặc mạng.
pub fn pictures(path: &Path, recall: bool) -> io::Result<Vec<Vec<u8>>> {
    apply_global_options(GlobalOptions::new().allocation_limit(MAX_TAG_BYTES));
    let mut file = open(path, recall)?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    let error = Arc::new(Mutex::new(None));
    let reader = BufReader::new(Watch {
        file: &file,
        error: error.clone(),
    });
    let options = ParseOptions::new().read_properties(false);
    let ext = path.extension().unwrap_or_default().to_ascii_lowercase();
    let found = quietly(|| {
        let probe = match &magic[..n] {
            b"DSD " => Probe::with_file_type(reader, FileType::Dsf),
            b"FRM8" => Probe::with_file_type(reader, FileType::Dff),
            _ => {
                let p = Probe::new(reader).guess_file_type().ok()?;
                match p.file_type() {
                    Some(_) => p,
                    None => p.set_file_type(FileType::from_ext(&ext)?),
                }
            }
        };
        let file = probe.options(options).read().ok()?;
        let mut all: Vec<_> = file.tags().iter().flat_map(|t| t.pictures()).collect();
        all.sort_by_key(|p| p.pic_type() != PictureType::CoverFront);
        Some(all.into_iter().map(|p| p.data().to_vec()).collect())
    });
    let found: Vec<Vec<u8>> = found.ok().flatten().unwrap_or_default();
    let error = error.lock().unwrap_or_else(PoisonError::into_inner).take();
    match error {
        Some(e) if found.is_empty() && e.kind() != io::ErrorKind::UnexpectedEof => Err(e),
        _ => Ok(found),
    }
}

/// Lỗi kèm các nguyên nhân bên trong.
fn chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut inner = e.source();
    while let Some(e) = inner {
        text.push_str(&format!(": {e}"));
        inner = e.source();
    }
    text
}

fn dsd_props(i: &StreamInfo) -> Tags {
    let rate = u64::from(i.sample_rate.max(1));
    Tags {
        duration_ms: i.total_frames.map(|n| n.saturating_mul(1000) / rate),
        codec: Some(i.codec.clone()),
        sample_rate: Some(i.sample_rate),
        bits: Some(1),
        channels: Some(i.channels.into()),
        dsd_rate: Some(i.sample_rate),
        ..Default::default()
    }
}

fn pcm_props(f: &TaggedFile, t: &mut Tags) {
    let p = f.properties();
    let ms = p.duration().as_millis() as u64;
    t.duration_ms = (ms > 0).then_some(ms);
    t.sample_rate = p.sample_rate();
    t.bits = p.bit_depth().map(u32::from);
    t.channels = p.channels().map(u32::from);
    let codec = match f.file_type() {
        FileType::Flac => "flac",
        FileType::Mpeg => "mp3",
        FileType::Wav => "wav",
        FileType::Mp4 => "m4a",
        FileType::Aac => "aac",
        FileType::Vorbis => "ogg",
        FileType::Opus => "opus",
        _ => "khác",
    };
    t.codec = Some(codec.into());
}

/// Gộp các thẻ trong file: thẻ chính của định dạng trước, ID3v1 (cụt 30 ký tự) sau cùng.
fn merge(f: &TaggedFile) -> Tags {
    let primary = f.primary_tag_type();
    let mut tags: Vec<&Tag> = f.tags().iter().collect();
    tags.sort_by_key(|t| match t.tag_type() {
        t if t == primary => 0,
        TagType::Id3v1 => 2,
        _ => 1,
    });
    let raw = |keys: &[ItemKey]| -> Vec<String> {
        for tag in &tags {
            for key in keys {
                let v: Vec<String> = tag.get_strings(*key).filter_map(clean).collect();
                if !v.is_empty() {
                    return v;
                }
            }
        }
        Vec::new()
    };
    let first = |keys: &[ItemKey]| raw(keys).into_iter().next();
    let number = |key: ItemKey| first(&[key]).and_then(|s| leading_number(&s));
    Tags {
        title: first(&[ItemKey::TrackTitle]),
        artists: list(raw(&[ItemKey::TrackArtists, ItemKey::TrackArtist])),
        album: first(&[ItemKey::AlbumTitle]),
        album_artists: list(raw(&[ItemKey::AlbumArtists, ItemKey::AlbumArtist])),
        genres: list(raw(&[ItemKey::Genre])),
        track_no: number(ItemKey::TrackNumber),
        disc_no: number(ItemKey::DiscNumber),
        year: first(&[ItemKey::RecordingDate, ItemKey::Year])
            .and_then(|s| leading_number(&s))
            .filter(|y| (1000..=9999).contains(y)),
        compilation: first(&[ItemKey::FlagCompilation])
            .is_some_and(|s| s == "1" || s.eq_ignore_ascii_case("true")),
        ..Default::default()
    }
}

/// "3/12" là 3; 0 là không có.
fn leading_number(s: &str) -> Option<u32> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    s[..n].parse().ok().filter(|n| *n > 0)
}

/// Tách theo ";". Không tách "/": "AC/DC" là một tên.
fn list(raw: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.iter().flat_map(|s| s.split(';')) {
        let part = part.trim();
        if !part.is_empty() && out.len() < MAX_LIST && !out.iter().any(|o| o == part) {
            out.push(part.into());
        }
    }
    out
}

/// Chuỗi UTF-8 bị khai nhầm là Latin-1 ("Tráº§n"): đọc lại cho đúng. Chỉ khi chắc chắn, tức là
/// mọi ký tự vừa một byte và các byte đó đúng là UTF-8.
fn undo_latin1(s: &str) -> Option<String> {
    if s.is_ascii() {
        return None;
    }
    let bytes: Option<Vec<u8>> = s.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect();
    String::from_utf8(bytes?).ok()
}

/// Chữ để lưu: dựng sẵn (NFC), bỏ ký tự điều khiển, cắt nếu quá dài. Trống thì `None`.
fn clean(s: &str) -> Option<String> {
    let fixed = undo_latin1(s);
    let text: String = fixed
        .as_deref()
        .unwrap_or(s)
        .nfc()
        .take(MAX_TEXT)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
pub(crate) mod testutil {
    use crate::engine::decode::testutil::{DsfSpec, dff_bytes, dsf_bytes, noise_bytes};

    /// Thẻ ID3v2.4 tối thiểu, chữ UTF-8.
    pub fn id3(frames: &[(&str, &str)]) -> Vec<u8> {
        id3_encoded(frames, 3)
    }

    /// `encoding`: 0 = khai Latin-1, 3 = UTF-8. Byte luôn là UTF-8.
    pub fn id3_encoded(frames: &[(&str, &str)], encoding: u8) -> Vec<u8> {
        let synchsafe = |n: usize| [21, 14, 7, 0].map(|s| (n >> s & 0x7F) as u8);
        let mut body = Vec::new();
        for (id, text) in frames {
            body.extend(id.as_bytes());
            body.extend(synchsafe(text.len() + 1));
            body.extend([0, 0, encoding]);
            body.extend(text.as_bytes());
        }
        let mut out = b"ID3\x04\x00\x00".to_vec();
        out.extend(synchsafe(body.len()));
        out.extend(body);
        out
    }

    /// DSF DSD64 stereo dài một giây, kèm thẻ ở cuối.
    pub fn dsf(tag: &[u8]) -> Vec<u8> {
        let ch = noise_bytes(1, 352_800);
        let mut f = dsf_bytes(&[ch.clone(), ch], &DsfSpec::default());
        let at = f.len() as u64;
        f[20..28].copy_from_slice(&at.to_le_bytes());
        f.extend(tag);
        let len = f.len() as u64;
        f[12..20].copy_from_slice(&len.to_le_bytes());
        f
    }

    /// DFF DSD64 stereo dài một giây, kèm chunk "ID3 ".
    pub fn dff(tag: &[u8]) -> Vec<u8> {
        let mut f = dff_bytes(&noise_bytes(1, 705_600), 2, 2_822_400, b"DSD ");
        // COMT của file mẫu chung cố ý không hợp lệ; ở đây chỉ cần một chunk lạ.
        if let Some(i) = f.windows(4).position(|w| w == b"COMT") {
            f[i..i + 4].copy_from_slice(b"XTRA");
        }
        f.extend(b"ID3 ");
        f.extend((tag.len() as u64).to_be_bytes());
        f.extend(tag);
        if tag.len() % 2 == 1 {
            f.push(0);
        }
        let len = f.len() as u64 - 12;
        f[4..12].copy_from_slice(&len.to_be_bytes());
        f
    }

    /// MP3 im lặng: các khung MPEG-1 Layer III 128 kbps 44,1 kHz rỗng.
    pub fn mp3(tag: &[u8], frames: usize) -> Vec<u8> {
        let mut f = tag.to_vec();
        for _ in 0..frames {
            f.extend([0xFF, 0xFB, 0x90, 0x00]);
            f.extend([0u8; 413]);
        }
        f
    }

    /// WAV 16/44.1 stereo dài một giây, kèm chunk "id3 ".
    pub fn wav(tag: &[u8]) -> Vec<u8> {
        let data = vec![0u8; 176_400];
        let mut body = b"WAVEfmt ".to_vec();
        body.extend(16u32.to_le_bytes());
        for v in [1u16, 2] {
            body.extend(v.to_le_bytes());
        }
        body.extend(44_100u32.to_le_bytes());
        body.extend(176_400u32.to_le_bytes());
        for v in [4u16, 16] {
            body.extend(v.to_le_bytes());
        }
        body.extend(b"data");
        body.extend((data.len() as u32).to_le_bytes());
        body.extend(data);
        if !tag.is_empty() {
            body.extend(b"id3 ");
            body.extend((tag.len() as u32).to_le_bytes());
            body.extend(tag);
            if tag.len() % 2 == 1 {
                body.push(0);
            }
        }
        let mut f = b"RIFF".to_vec();
        f.extend((body.len() as u32).to_le_bytes());
        f.extend(body);
        f
    }
}

/// Đếm bộ nhớ từng luồng xin, để test giới hạn thật thay vì tin vào tuỳ chọn.
#[cfg(test)]
pub(super) mod memory {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static NOW: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    struct Counting;

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    fn count(n: isize) {
        let _ = NOW.try_with(|now| {
            now.set(now.get() + n);
            let _ = PEAK.try_with(|p| p.set(p.get().max(now.get())));
        });
    }

    // SAFETY: chuyển nguyên mọi lời gọi cho `System`; phần đếm không cấp phát.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            count(l.size() as isize);
            unsafe { System.alloc(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            count(-(l.size() as isize));
            unsafe { System.dealloc(p, l) }
        }
    }

    /// Bộ nhớ nhiều nhất luồng này giữ thêm trong lúc chạy `f`.
    pub fn peak<R>(f: impl FnOnce() -> R) -> (R, usize) {
        let start = NOW.get();
        PEAK.set(start);
        let r = f();
        (r, (PEAK.get() - start).max(0) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;
    use crate::engine::decode::testutil::noise_bytes;
    use std::fs;
    use std::path::PathBuf;

    const FRAMES: &[(&str, &str)] = &[
        ("TIT2", "Diễm Xưa"),
        ("TPE1", "Khánh Ly; Trịnh Công Sơn"),
        ("TALB", "Ca khúc Trịnh Công Sơn"),
        ("TPE2", "Khánh Ly"),
        ("TRCK", "3/12"),
        ("TPOS", "2/2"),
        ("TDRC", "1998-05-01"),
        ("TCON", "Nhạc Trịnh"),
    ];

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, bytes).expect("write");
        p
    }

    #[test]
    fn reads_every_format_with_vietnamese_text() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tag = id3(FRAMES);
        for (name, bytes, codec, dsd) in [
            ("a.dsf", dsf(&tag), "dsf", Some(2_822_400)),
            ("a.dff", dff(&tag), "dff", Some(2_822_400)),
            ("a.mp3", mp3(&tag, 40), "mp3", None),
            ("a.wav", wav(&tag), "wav", None),
        ] {
            let r = read(&write(tmp.path(), name, &bytes), false).expect("đọc được");
            assert_eq!(r.problem, None, "{name}");
            let t = r.tags;
            assert_eq!(t.title.as_deref(), Some("Diễm Xưa"), "{name}");
            assert_eq!(t.artists, ["Khánh Ly", "Trịnh Công Sơn"], "{name}");
            assert_eq!(t.album.as_deref(), Some("Ca khúc Trịnh Công Sơn"));
            assert_eq!(t.album_artists, ["Khánh Ly"]);
            assert_eq!(
                (t.track_no, t.disc_no, t.year),
                (Some(3), Some(2), Some(1998))
            );
            assert_eq!(t.genres, ["Nhạc Trịnh"]);
            assert_eq!(t.codec.as_deref(), Some(codec));
            assert_eq!(t.dsd_rate, dsd, "{name}");
            assert_eq!(t.channels, Some(2), "{name}");
            assert!(
                t.duration_ms.is_some_and(|d| (900..=1100).contains(&d)),
                "{name}: {t:?}"
            );
        }
    }

    #[test]
    fn untagged_files_still_have_properties() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (name, bytes) in [
            ("a.dsf", dsf(&[])),
            ("a.wav", wav(&[])),
            ("a.mp3", mp3(&[], 40)),
        ] {
            let r = read(&write(tmp.path(), name, &bytes), false).expect("đọc được");
            assert_eq!(r.tags.title, None, "{name}");
            assert!(r.tags.duration_ms.is_some(), "{name}: {r:?}");
        }
    }

    #[test]
    fn text_is_composed_and_mislabeled_utf8_is_fixed() {
        let nfd: String = "Trịnh Công Sơn".nfd().collect();
        assert_eq!(clean(&nfd).as_deref(), Some("Trịnh Công Sơn"));
        assert_eq!(clean(" \0\u{feff}"), None);
        assert_eq!(clean("a\nb").as_deref(), Some("a b"));
        // Latin-1 thật thì giữ nguyên.
        assert_eq!(clean("Café").as_deref(), Some("Café"));
        assert_eq!(
            clean(&"ô".repeat(5000)).map(|s| s.chars().count()),
            Some(MAX_TEXT)
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let f = mp3(&id3_encoded(&[("TIT2", "Trần Tiến")], 0), 40);
        let r = read(&write(tmp.path(), "a.mp3", &f), false).expect("đọc được");
        assert_eq!(r.tags.title.as_deref(), Some("Trần Tiến"));
    }

    #[test]
    fn lists_split_on_semicolon_only() {
        let l = |s: &str| list(vec![s.to_string()]);
        assert_eq!(l("AC/DC"), ["AC/DC"]);
        assert_eq!(l("A; B;;A "), ["A", "B"]);
        assert_eq!(leading_number("03/12"), Some(3));
        assert_eq!(leading_number("0"), None);
        assert_eq!(leading_number("abc"), None);
    }

    /// File nhỏ nhưng khai thẻ hàng trăm MB: bị từ chối, không xin chừng ấy bộ nhớ.
    #[test]
    fn huge_declared_sizes_do_not_use_memory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Kích thước lớn nhất thẻ ID3v2 khai được: 256 MB.
        let mut huge = id3(FRAMES);
        huge[6..10].copy_from_slice(&[0x7F; 4]);
        // Thẻ bình thường nhưng một frame khai 256 MB.
        let mut frame = id3(FRAMES);
        frame[14..18].copy_from_slice(&[0x7F; 4]);
        // FLAC: chuỗi đầu tiên của VORBIS_COMMENT khai 4 GB; MP4: atom khai gần 4 GB.
        let mut flac = b"fLaC\x00\x00\x00\x22".to_vec();
        flac.extend([0x10, 0, 0x10, 0, 0, 0, 0, 0, 0, 0]);
        flac.extend([0x0A, 0xC4, 0x42, 0xF0, 0, 0, 0xAC, 0x44]);
        flac.extend([0; 16]);
        flac.extend([
            0x84, 0, 0, 8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        let mut mp4 = b"\x00\x00\x00\x14ftypM4A \x00\x00\x00\x00M4A ".to_vec();
        mp4.extend(b"\xFF\xFF\xFF\x00moov\xFF\xFF\xFE\x00udta\xFF\xFF\xFD\x00meta");
        for (name, bytes) in [
            ("a.mp3", mp3(&huge, 40)),
            ("a.dsf", dsf(&huge)),
            ("a.dff", dff(&huge)),
            ("a.wav", wav(&huge)),
            ("b.mp3", mp3(&frame, 40)),
            ("b.dsf", dsf(&frame)),
            ("b.dff", dff(&frame)),
            ("b.wav", wav(&frame)),
            ("c.flac", flac),
            ("c.m4a", mp4),
        ] {
            let path = write(tmp.path(), name, &bytes);
            let (r, peak) = memory::peak(|| read(&path, false));
            assert!(r.is_ok(), "{name}: {r:?}");
            assert!(
                peak <= MAX_TAG_BYTES + (4 << 20),
                "{name}: {} MB",
                peak >> 20
            );
        }
        // Phần nhạc của file có thẻ hỏng vẫn đọc được thông số.
        let r = read(&tmp.path().join("a.dsf"), false).expect("đọc được");
        assert!(r.problem.is_some() && r.tags.duration_ms.is_some());
    }

    /// Bìa nhúng lớn (thường gặp ở bản hi-res) không làm mất thẻ.
    #[test]
    fn large_embedded_cover_does_not_lose_the_tags() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let picture = "x".repeat(20 << 20);
        let tag = id3(&[("TIT2", "Diễm Xưa"), ("APIC", &picture)]);
        let r = read(&write(tmp.path(), "a.dsf", &dsf(&tag)), false).expect("đọc được");
        assert_eq!(r.problem, None);
        assert_eq!(r.tags.title.as_deref(), Some("Diễm Xưa"));
    }

    /// File cắt cụt hoặc bị phá ở chỗ bất kỳ: không panic ra ngoài, không báo nhầm là mất ổ.
    #[test]
    fn damaged_files_never_fail_the_read() {
        let seed = std::env::var("TMEDIA_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| {
                let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                t.map_or(1, |d| d.as_nanos() as u64)
            });
        println!("TMEDIA_SEED={seed}");
        let tmp = tempfile::tempdir().expect("tempdir");
        let tag = id3(FRAMES);
        let rnd = noise_bytes(seed, 4 * 60 * 9);
        let mut rnd = rnd
            .chunks(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as usize);
        let mut next = move || rnd.next().unwrap_or(0);
        for (name, good) in [
            ("x.dsf", dsf(&tag)),
            ("x.dff", dff(&tag)),
            ("x.mp3", mp3(&tag, 10)),
            ("x.wav", wav(&tag)),
        ] {
            for round in 0..15 {
                let mut b = good.clone();
                if round % 3 == 0 {
                    b.truncate(next() % b.len());
                } else {
                    // Phá phần đầu hoặc phần thẻ ở cuối, nơi có các con số độ dài.
                    let span = 200.min(b.len());
                    let from = if round % 3 == 1 { 0 } else { b.len() - span };
                    for _ in 0..4 {
                        b[from + next() % span] = next() as u8;
                    }
                }
                let r = read(&write(tmp.path(), name, &b), false);
                assert!(r.is_ok(), "{name} vòng {round}: {r:?}");
            }
        }
        let r = read(
            &write(tmp.path(), "rac.flac", &noise_bytes(seed, 5000)),
            false,
        );
        assert!(r.expect("đọc được").problem.is_some());
        assert!(read(&tmp.path().join("không-có.flac"), false).is_err());
    }
}

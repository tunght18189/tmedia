//! Đổi các file và thư mục người dùng chọn thành danh sách file nhạc, ở luồng nền.
//! Chỉ xét đuôi file, không mở file nhạc nào. File M3U thì đọc ra các bài ghi trong đó.

use std::cmp::Ordering;
use std::fs;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Chars;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as Atomic};
use std::sync::{Arc, mpsc};
use std::thread;

use crate::playlist::check::Probe;
use crate::playlist::m3u::{self, Finder, M3u, is_m3u};

/// Đuôi file nhạc mở được.
pub const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "wav", "m4a", "mp4", "aac", "ogg", "oga", "dsf", "dff",
];

pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_EXTS.iter().any(|a| a.eq_ignore_ascii_case(e)))
}

/// Danh sách đầu vào đến từ đâu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Các bài đang có trong app (thư viện, playlist): giữ nguyên thứ tự, nhận mọi đuôi.
    App,
    /// Dòng lệnh, Explorer, tiến trình khác: giữ nguyên thứ tự, bỏ file không phải nhạc.
    Outside,
    /// Hộp chọn file: sắp lại, nhận mọi đuôi (người dùng chỉ đích danh).
    Dialog,
    /// Thả từ Explorer: sắp lại, bỏ file không phải nhạc (bìa, .cue, .log đi kèm album).
    Drop,
}

/// So sánh tự nhiên, không phân biệt hoa thường: "2.flac" đứng trước "10.flac".
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    /// Lấy hết dãy chữ số, bỏ các số 0 ở đầu.
    fn number(it: &mut Peekable<Chars>) -> String {
        let mut s = String::new();
        while let Some(c) = it.next_if(char::is_ascii_digit) {
            if c != '0' || !s.is_empty() {
                s.push(c);
            }
        }
        s
    }
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        let ord = match (x.peek(), y.peek()) {
            // Chỉ khác hoa thường hoặc số 0 ở đầu: vẫn cần một thứ tự cố định.
            (None, None) => return a.cmp(b),
            (None, _) => Ordering::Less,
            (_, None) => Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let (m, n) = (number(&mut x), number(&mut y));
                m.len().cmp(&n.len()).then_with(|| m.cmp(&n))
            }
            _ => {
                let c = x.next().into_iter().flat_map(char::to_lowercase);
                c.cmp(y.next().into_iter().flat_map(char::to_lowercase))
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
}

pub fn sort_paths(paths: &mut [PathBuf]) {
    paths.sort_by_cached_key(|p| NaturalKey(p.to_string_lossy().into_owned()));
}

#[derive(PartialEq, Eq)]
struct NaturalKey(String);

impl Ord for NaturalKey {
    fn cmp(&self, other: &Self) -> Ordering {
        natural_cmp(&self.0, &other.0)
    }
}
impl PartialOrd for NaturalKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub files: Vec<PathBuf>,
    /// Thư mục không đọc được, đã bỏ qua.
    pub unreadable: Vec<PathBuf>,
    /// Số file được thả vào mà không phải nhạc, đã bỏ.
    pub not_audio: usize,
    /// Các file M3U đọc được. Chỉ có khi không kèm file nhạc hay thư mục nào.
    pub lists: Vec<M3u>,
    /// Các file M3U không đọc được, và vì sao.
    pub bad_lists: Vec<(PathBuf, String)>,
    /// Số file M3U bị bỏ vì đi kèm file nhạc: chọn hết một thư mục album thì mỗi bài chỉ vào một
    /// lần.
    pub extra_lists: usize,
}

impl Found {
    /// Các bài có trên đĩa, kể cả bài trong file M3U.
    pub fn playable(&mut self) -> Vec<PathBuf> {
        let mut files = std::mem::take(&mut self.files);
        let items = self.lists.iter().flat_map(|l| &l.items);
        let found = items.filter(|i| i.found);
        files.extend(found.map(|i| i.song.path.to_path_buf()));
        files
    }
}

/// Đi hết `inputs`. File chỉ định đích danh được nhận kể cả khi không tồn tại (player sẽ báo
/// lỗi), và với mọi đuôi trừ khi tới từ ngoài app. `None` nếu bị huỷ.
fn collect(
    mut inputs: Vec<PathBuf>,
    origin: Origin,
    cancel: &AtomicBool,
    count: &AtomicUsize,
) -> Option<Found> {
    // Explorer trả các mục đã chọn theo thứ tự khó đoán.
    if matches!(origin, Origin::Dialog | Origin::Drop) {
        sort_paths(&mut inputs);
    }
    let only_music = matches!(origin, Origin::Drop | Origin::Outside);
    let mut found = Found::default();
    let mut lists = Vec::new();
    let mut with_music = false;
    for input in inputs {
        let is_dir = input.is_dir();
        if !is_dir && is_m3u(&input) {
            lists.push(input);
            continue;
        }
        with_music |= is_dir || !only_music || is_audio(&input);
        if !is_dir {
            if only_music && !is_audio(&input) {
                found.not_audio += 1;
                continue;
            }
            found.files.push(input);
            count.fetch_add(1, Atomic::Relaxed);
            continue;
        }
        // Trong một thư mục: file trước, rồi từng thư mục con.
        let mut stack = vec![input];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                found.unreadable.push(dir);
                continue;
            };
            let (mut files, mut dirs) = (Vec::new(), Vec::new());
            for entry in entries {
                if cancel.load(Atomic::Relaxed) {
                    return None;
                }
                let Ok((entry, kind)) = entry.and_then(|e| e.file_type().map(|k| (e, k))) else {
                    if found.unreadable.last() != Some(&dir) {
                        found.unreadable.push(dir.clone());
                    }
                    continue;
                };
                let path = entry.path();
                // Không đi vào symlink hay junction (cả hai đều là `is_symlink`): có thể vòng lại.
                if kind.is_dir() {
                    dirs.push(path);
                } else if is_audio(&path) && (kind.is_file() || path.is_file()) {
                    files.push(path);
                    count.fetch_add(1, Atomic::Relaxed);
                }
            }
            sort_paths(&mut files);
            sort_paths(&mut dirs);
            found.files.append(&mut files);
            stack.extend(dirs.into_iter().rev());
        }
    }
    if with_music {
        found.extra_lists = lists.len();
        lists.clear();
    }
    let probe = Probe::real();
    let mut finder = Finder::new(&probe);
    for path in lists {
        match m3u::read(&path, &mut finder, cancel, count)? {
            Ok(list) => found.lists.push(list),
            Err(e) => found.bad_lists.push((path, e)),
        }
    }
    (!cancel.load(Atomic::Relaxed)).then_some(found)
}

/// Một lần quét đang chạy. Bỏ đi là huỷ, không chờ luồng nền (ổ mạng có thể treo).
#[derive(Debug)]
pub struct Scan {
    rx: mpsc::Receiver<Option<Found>>,
    cancel: Arc<AtomicBool>,
    count: Arc<AtomicUsize>,
}

impl Scan {
    pub fn spawn(inputs: Vec<PathBuf>, origin: Origin) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let (stop, n) = (cancel.clone(), count.clone());
        thread::Builder::new()
            .name("tmedia-scan".into())
            .spawn(move || {
                let _ = tx.send(collect(inputs, origin, &stop, &n));
            })?;
        Ok(Self { rx, cancel, count })
    }

    /// Số file đã thấy.
    pub fn count(&self) -> usize {
        self.count.load(Atomic::Relaxed)
    }

    /// Kết quả, khi đã quét xong.
    pub fn poll(&self) -> Option<Found> {
        match self.rx.try_recv() {
            Ok(found) => Some(found.unwrap_or_default()),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Found::default()),
        }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancel.store(true, Atomic::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn run(inputs: Vec<PathBuf>) -> Found {
        run_from(inputs, Origin::App)
    }
    fn run_from(inputs: Vec<PathBuf>, origin: Origin) -> Found {
        collect(
            inputs,
            origin,
            &AtomicBool::new(false),
            &AtomicUsize::new(0),
        )
        .expect("không bị huỷ")
    }

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        fs::create_dir_all(p.parent().expect("có thư mục cha")).expect("tạo thư mục");
        fs::write(&p, b"").expect("tạo file");
        p
    }

    #[test]
    fn natural_order() {
        let want = [
            "", "1.flac", "2 b", "02 c", "10.flac", "Bài 2", "bài 10", "bài 10a", "c",
        ];
        for (i, a) in want.iter().enumerate() {
            for (j, b) in want.iter().enumerate() {
                assert_eq!(natural_cmp(a, b), i.cmp(&j), "{a:?} và {b:?}");
            }
        }
        // Số dài hơn mọi kiểu số nguyên.
        let (a, b) = ("9".repeat(40), format!("1{}", "0".repeat(40)));
        assert_eq!(natural_cmp(&a, &b), Ordering::Less);
        // Bằng nhau về số: vẫn có thứ tự, không báo trùng.
        assert_eq!(natural_cmp("01", "1"), Ordering::Less);
        assert_eq!(natural_cmp("A", "a"), Ordering::Less);
    }

    #[test]
    fn folder_lists_files_before_subfolders_in_natural_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let d = tmp.path();
        let want = [
            touch(d, "Z.FLAC"),
            touch(d, "CD2/1.dsf"),
            touch(d, "CD2/phụ/x.mp3"),
            touch(d, "CD10/2.dff"),
            touch(d, "CD10/10.dff"),
        ];
        touch(d, "bìa.jpg");
        touch(d, "không đuôi");
        fs::create_dir(d.join("rỗng")).expect("tạo thư mục");
        let found = run(vec![d.to_path_buf()]);
        assert_eq!(found.files, want);
        assert_eq!(found.unreadable, [] as [PathBuf; 0]);
    }

    #[test]
    fn named_files_are_kept_as_given() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let inputs = vec![touch(tmp.path(), "b.la"), tmp.path().join("không-có.flac")];
        assert_eq!(run(inputs.clone()).files, inputs);
    }

    #[test]
    fn files_from_outside_are_filtered_by_extension() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let d = tmp.path();
        let song = touch(d, "a.DSF");
        let inner = touch(d, "cd/b.flac");
        touch(d, "cd/c.log");
        let extra = [touch(d, "cover.jpg"), touch(d, "x.cue"), touch(d, "y.log")];
        let mut inputs = vec![song.clone(), d.join("cd")];
        inputs.extend(extra.clone());

        for origin in [Origin::Drop, Origin::Outside] {
            let found = run_from(inputs.clone(), origin);
            assert_eq!(found.files, [song.clone(), inner.clone()]);
            // File lạ nằm trong thư mục là chuyện bình thường, không tính.
            assert_eq!(found.not_audio, 3);
        }
        for origin in [Origin::Dialog, Origin::App] {
            let found = run_from(inputs.clone(), origin);
            assert!(extra.iter().all(|x| found.files.contains(x)), "{origin:?}");
            assert_eq!(found.not_audio, 0);
        }
    }

    /// Junction tạo được mà không cần quyền quản trị.
    #[cfg(windows)]
    #[test]
    fn does_not_follow_junctions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let song = touch(tmp.path(), "nhac/a.flac");
        let link = tmp.path().join("nhac").join("vong");
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(tmp.path())
            .output()
            .expect("chạy mklink");
        assert!(ok.status.success() && link.is_dir());
        assert_eq!(run(vec![tmp.path().to_path_buf()]).files, [song]);
        // Người dùng chỉ đích danh thì vẫn vào.
        assert_eq!(run(vec![link]).files.len(), 1);
    }

    #[test]
    fn cancel_and_background_scan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let b = touch(tmp.path(), "b10.flac");
        let a = touch(tmp.path(), "b9.flac");
        let dir = vec![tmp.path().to_path_buf()];
        assert_eq!(
            collect(
                dir,
                Origin::Dialog,
                &AtomicBool::new(true),
                &AtomicUsize::new(0)
            ),
            None
        );
        let scan = Scan::spawn(vec![b.clone(), a.clone()], Origin::Dialog).expect("tạo luồng");
        let t = Instant::now();
        let found = loop {
            if let Some(f) = scan.poll() {
                break f;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "quét quá lâu");
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(found.files, [a, b]);
        assert_eq!(scan.count(), 2);
    }
}

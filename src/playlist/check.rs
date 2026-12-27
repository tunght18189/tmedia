//! Bài nào trong playlist đang không truy cập được. Chỉ hỏi hệ thống tập tin về mục đó, không đọc
//! nội dung file nào, nên file đám mây không bị tải về.
//!
//! Hỏi gốc ổ trước: ổ không có thì cả nhóm coi như mất, không chờ từng file. Mỗi gốc một luồng, để
//! một NAS treo không giữ kết quả của các ổ khác. Luồng treo thì bị bỏ mặc.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use super::model::{Entry, Missing};

/// Nhiều gốc hơn chừng này thì các gốc còn lại đi chung luồng cuối.
const MAX_THREADS: usize = 8;
/// Báo kết quả sau mỗi chừng này file.
const BATCH: usize = 500;

/// Cách hỏi đĩa; test thay bằng bản giả.
pub struct Probe {
    /// Gốc ổ hoặc thư mục chia sẻ có đó không.
    pub root: Box<dyn Fn(&Path) -> bool + Send + Sync>,
    pub file: Box<dyn Fn(&Path) -> bool + Send + Sync>,
}

impl Probe {
    pub fn real() -> Self {
        Self {
            root: Box::new(|p| match fs::metadata(p) {
                Ok(_) => true,
                // Có đó nhưng chỉ được vào thư mục con.
                Err(e) => e.kind() == io::ErrorKind::PermissionDenied,
            }),
            file: Box::new(|p| fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir())),
        }
    }
}

#[derive(Default)]
struct State {
    /// Lần kiểm tra hiện tại; luồng của lần cũ thì thôi.
    run: u64,
    /// Số luồng của lần này chưa xong.
    running: usize,
    /// Các file đã hỏi.
    known: HashSet<Arc<Path>>,
    missing: Arc<Missing>,
}

type Shared = Arc<Mutex<State>>;

fn lock(s: &Mutex<State>) -> MutexGuard<'_, State> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Checker {
    shared: Shared,
    probe: Arc<Probe>,
}

/// `D:\` hoặc `\\nas\nhac\`. `None`: đường dẫn không có gốc.
pub(super) fn root_of(path: &Path) -> Option<PathBuf> {
    let mut parts = path.components();
    let prefix @ Component::Prefix(_) = parts.next()? else {
        return None;
    };
    let mut root = PathBuf::from(prefix.as_os_str());
    root.push(parts.next().filter(|c| *c == Component::RootDir)?);
    Some(root)
}

/// Ghi kết quả của một nhóm. `false`: đã có lần kiểm tra mới hơn.
fn publish(shared: &Mutex<State>, run: u64, results: &mut Vec<(Arc<Path>, bool)>) -> bool {
    let mut s = lock(shared);
    if s.run != run {
        return false;
    }
    let settled = |(p, found): &(Arc<Path>, bool)| s.missing.contains(p) != *found;
    if !results.iter().all(settled) {
        let missing = Arc::make_mut(&mut s.missing);
        for (path, found) in results.iter() {
            if *found {
                missing.remove(path);
            } else {
                missing.insert(path.clone());
            }
        }
    }
    s.known.extend(results.drain(..).map(|(p, _)| p));
    true
}

fn check_group(shared: &Mutex<State>, probe: &Probe, run: u64, groups: Vec<Group>) {
    for (root, paths) in groups {
        let online = root.is_none_or(|r| (probe.root)(&r));
        let mut results = Vec::new();
        for path in paths {
            let found = online && (probe.file)(&path);
            results.push((path, found));
            if results.len() >= BATCH && !publish(shared, run, &mut results) {
                return;
            }
        }
        if !publish(shared, run, &mut results) {
            return;
        }
    }
}

type Group = (Option<PathBuf>, Vec<Arc<Path>>);

/// Trừ một luồng khi xong, kể cả khi nó panic.
struct Running(Shared, u64);

impl Drop for Running {
    fn drop(&mut self) {
        let mut s = lock(&self.0);
        if s.run == self.1 {
            s.running -= 1;
        }
    }
}

fn start(shared: &Shared, run: u64, work: impl FnOnce() + Send + 'static) {
    let token = Running(shared.clone(), run);
    // Không tạo được luồng thì `token` bị bỏ cùng closure; các bài giữ trạng thái cũ.
    let _ = thread::Builder::new()
        .name("tmedia-playlist-check".into())
        .spawn(move || {
            let _token = token;
            work();
        });
}

impl Checker {
    pub fn new(probe: Probe) -> Self {
        Self {
            shared: Shared::default(),
            probe: Arc::new(probe),
        }
    }

    pub fn missing(&self) -> Arc<Missing> {
        lock(&self.shared).missing.clone()
    }

    pub fn is_busy(&self) -> bool {
        lock(&self.shared).running > 0
    }

    /// Bắt đầu kiểm tra, bỏ lần đang chạy. `all` = false: chỉ các file chưa hỏi lần nào.
    pub fn check(&self, entries: Arc<Vec<Entry>>, all: bool) {
        let run = {
            let mut s = lock(&self.shared);
            s.run += 1;
            s.running = 1;
            s.run
        };
        let (shared, probe) = (self.shared.clone(), self.probe.clone());
        start(&self.shared, run, move || {
            let mut seen = if all {
                HashSet::new()
            } else {
                lock(&shared).known.clone()
            };
            let mut groups: HashMap<Option<PathBuf>, Vec<Arc<Path>>> = HashMap::new();
            for e in entries.iter() {
                if seen.insert(e.song.path.clone()) {
                    let group = groups.entry(root_of(&e.song.path)).or_default();
                    group.push(e.song.path.clone());
                }
            }
            let mut threads: Vec<Vec<Group>> = Vec::new();
            for g in groups {
                if threads.len() < MAX_THREADS {
                    threads.push(vec![g]);
                } else if let Some(last) = threads.last_mut() {
                    last.push(g);
                }
            }
            {
                let mut s = lock(&shared);
                if s.run != run {
                    return;
                }
                s.running += threads.len();
            }
            for groups in threads {
                let (state, probe) = (shared.clone(), probe.clone());
                start(&shared, run, move || {
                    check_group(&state, &probe, run, groups);
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::{PlaylistCmd, Playlists, Song};
    use super::*;
    use crate::library::model::Library;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn entries(paths: &[&str]) -> Arc<Vec<Entry>> {
        let lib = Library::default();
        let songs = paths.iter().map(|p| Song::find(&lib, Path::new(p)));
        let mut lists = Playlists::default();
        let cmd = PlaylistCmd::Create {
            name: "x".into(),
            songs: songs.collect(),
        };
        let id = lists.apply(cmd).expect("tạo");
        lists.get(id).expect("có").entries.clone()
    }

    fn wait(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "quá lâu: {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn gone(c: &Checker) -> Vec<String> {
        let mut v: Vec<String> = c
            .missing()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        v.sort();
        v
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_drive_is_asked_once_for_the_whole_group() {
        let (roots, files) = (Arc::new(Mutex::new(vec![])), Arc::new(AtomicUsize::new(0)));
        let (r, f) = (roots.clone(), files.clone());
        let c = Checker::new(Probe {
            root: Box::new(move |p| {
                r.lock().expect("khoá").push(p.display().to_string());
                !p.starts_with("X:\\") && !p.starts_with(r"\\nas\nhac")
            }),
            file: Box::new(move |p| {
                f.fetch_add(1, Ordering::SeqCst);
                !p.ends_with("mat.flac")
            }),
        });
        let list = entries(&[
            r"X:\a.flac",
            r"D:\a.flac",
            r"X:\b\c.flac",
            r"\\nas\nhac\d.dsf",
            r"D:\mat.flac",
            r"D:\a.flac",
        ]);
        c.check(list.clone(), true);
        wait("xong", || !c.is_busy());
        assert_eq!(
            gone(&c),
            [
                r"D:\mat.flac",
                r"X:\a.flac",
                r"X:\b\c.flac",
                r"\\nas\nhac\d.dsf"
            ]
        );
        let mut asked = roots.lock().expect("khoá").clone();
        asked.sort();
        assert_eq!(asked, [r"D:\", r"X:\", r"\\nas\nhac\"]);
        assert_eq!(
            files.load(Ordering::SeqCst),
            2,
            "chỉ ổ còn đó, mỗi file một lần"
        );
        // Đã hỏi rồi thì lần sửa playlist sau không hỏi lại.
        c.check(list, false);
        wait("xong", || !c.is_busy());
        assert_eq!(files.load(Ordering::SeqCst), 2);
    }

    #[cfg(windows)]
    #[test]
    fn a_hanging_drive_does_not_hold_the_others_back() {
        let hang = Arc::new(AtomicBool::new(true));
        let h = hang.clone();
        let c = Checker::new(Probe {
            root: Box::new(move |p| {
                while p.starts_with("X:\\") && h.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(2));
                }
                true
            }),
            file: Box::new(|_| false),
        });
        c.check(entries(&[r"X:\treo.flac", r"D:\mat.flac"]), true);
        wait("ổ kia", || gone(&c) == [r"D:\mat.flac"]);
        assert!(c.is_busy());
        // Xem playlist khác: kết quả tới muộn của lần cũ bị bỏ.
        c.check(entries(&[r"E:\khac.flac"]), true);
        wait("lần mới", || !c.is_busy());
        hang.store(false, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(gone(&c), [r"D:\mat.flac", r"E:\khac.flac"]);
        assert!(!c.is_busy());
    }

    #[test]
    fn real_files_come_and_go() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("a.flac");
        fs::create_dir(dir.path().join("thu-muc.flac")).expect("mkdir");
        let folder = dir.path().join("thu-muc.flac");
        let list = entries(&[&file.display().to_string(), &folder.display().to_string()]);
        let c = Checker::new(Probe::real());
        c.check(list.clone(), true);
        wait("xong", || !c.is_busy());
        assert_eq!(c.missing().len(), 2);
        fs::write(&file, "x").expect("ghi");
        c.check(list, true);
        wait("xong", || !c.is_busy());
        assert_eq!(gone(&c), [folder.display().to_string()]);
    }
}

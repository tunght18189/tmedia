//! Luồng thư viện: giữ kết nối SQLite duy nhất, quét và đọc thẻ, gửi bản chụp cho giao diện.
//!
//! Giao diện chỉ gửi [`LibraryCmd`] và chép [`LibraryState`]; không bao giờ chờ đĩa hay SQLite.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::db::{Change, Db, RootRow, TagState, TrackRow, is_corrupt};
use super::drive::{self, BackgroundMode, DriveInfo, DriveKind, is_cloud_only};
use super::model::Library;
use super::names::{album_folder, split_rel};
use super::tags::{self, READER_VERSION, ReadTags};
use super::walk::{Walked, walk};
use crate::settings::LibraryFolder;

/// Số thay đổi ghi trong một transaction.
const BATCH: usize = 200;
/// Đang quét thì cập nhật giao diện thưa nhất chừng này.
const PUBLISH_EVERY: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryCmd {
    AddRoot(PathBuf),
    /// Chỉ gỡ khỏi thư viện, không đụng tới file nhạc.
    RemoveRoot(i64),
    /// Tắt (false) thì quét lại ngay và đọc thẻ: có thể tải nhiều file về.
    SetNoTags(i64, bool),
    Scan,
    /// Quét rồi đọc lại thẻ của mọi bài, trừ thư mục "Không đọc thẻ" và file chưa tải về.
    RereadTags,
    /// Đọc thẻ mọi bài chưa đọc của một thư mục album, do người dùng bấm. Có thể tải file về.
    ReadAlbum {
        root: i64,
        folder: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: usize,
    /// `None`: đang duyệt thư mục, `done` là số file đã thấy.
    pub total: Option<usize>,
    /// File hoặc thư mục đang đọc.
    pub current: String,
}

/// Những gì giao diện cần; chép rẻ vì phần lớn nằm sau `Arc`.
#[derive(Clone, Debug, Default)]
pub struct LibraryState {
    /// `false`: chưa mở xong file dữ liệu.
    pub ready: bool,
    /// Lý do thư viện không dùng được. Phát nhạc vẫn bình thường.
    pub disabled: Option<String>,
    pub library: Arc<Library>,
    /// Tăng mỗi khi `library` đổi.
    pub version: u64,
    pub progress: Option<Progress>,
    pub notices: Arc<Vec<String>>,
    /// Số lệnh đã làm xong (kể cả bị huỷ).
    pub finished: u64,
}

type ReadFn = dyn Fn(&Path, bool) -> io::Result<ReadTags> + Send;
type ProbeFn = dyn Fn(&Path) -> DriveInfo + Send;

/// Cách đọc thẻ và hỏi loại ổ; test thay bằng bản giả.
pub struct Access {
    pub read: Box<ReadFn>,
    pub probe: Box<ProbeFn>,
}

impl Access {
    pub fn real() -> Self {
        Self {
            read: Box::new(tags::read),
            probe: Box::new(drive::probe),
        }
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<LibraryState>,
    /// Người dùng bấm huỷ việc đang làm.
    cancel: AtomicBool,
    /// App đang đóng.
    closed: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, LibraryState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn stopping(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed)
    }
}

/// Tay cầm cho giao diện. Bỏ đi thì luồng tự kết thúc; không chờ, vì ổ mạng có thể đang treo.
pub struct LibraryHandle {
    tx: mpsc::Sender<LibraryCmd>,
    shared: Arc<Shared>,
}

impl LibraryHandle {
    /// `folders`: bản sao danh sách thư mục trong cài đặt, chỉ dùng khi file dữ liệu vừa được tạo.
    pub fn spawn(db: PathBuf, folders: Vec<LibraryFolder>, access: Access) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let spawned = thread::Builder::new()
            .name("tmedia-library".into())
            .spawn(move || Worker::run(db, folders, access, rx, s));
        if let Err(e) = spawned {
            shared.lock().disabled = Some(e.to_string());
        }
        Self { tx, shared }
    }

    pub fn send(&self, cmd: LibraryCmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }

    pub fn state(&self) -> LibraryState {
        self.shared.lock().clone()
    }
}

impl Drop for LibraryHandle {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
    }
}

fn now_secs() -> u64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH);
    t.map_or(0, |d| d.as_secs())
}

/// Hai đường dẫn trùng nhau hoặc lồng nhau (không phân biệt hoa thường như Windows).
fn overlaps(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let (a, b) = (key(a), key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// File đang chỉ có trên mạng, hỏi ngay trước khi mở: có thể đã đổi từ lúc duyệt thư mục.
#[cfg(windows)]
fn cloud_now(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| is_cloud_only(m.file_attributes()))
}

#[cfg(not(windows))]
fn cloud_now(_: &Path) -> bool {
    is_cloud_only(0)
}

struct Worker {
    path: PathBuf,
    db: Db,
    access: Access,
    shared: Arc<Shared>,
    published: Instant,
    /// Việc tự thêm, làm trước lệnh mới.
    todo: VecDeque<LibraryCmd>,
}

impl Worker {
    fn run(
        path: PathBuf,
        folders: Vec<LibraryFolder>,
        access: Access,
        rx: mpsc::Receiver<LibraryCmd>,
        shared: Arc<Shared>,
    ) {
        let opened = match Db::open_or_recover(&path, now_secs()) {
            Ok(o) => o,
            Err(e) => {
                shared.lock().disabled = Some(e);
                return;
            }
        };
        let mut w = Self {
            path,
            db: opened.db,
            access,
            shared,
            published: Instant::now(),
            todo: VecDeque::new(),
        };
        if let Some(kept) = &opened.kept {
            w.notice_recovered(kept);
        }
        if opened.fresh {
            w.restore_folders(&folders);
        }
        w.publish();
        w.shared.lock().ready = true;

        loop {
            let cmd = match w.todo.pop_front() {
                Some(cmd) => cmd,
                None => {
                    let Ok(cmd) = rx.recv() else { return };
                    // Báo của việc tự làm (dựng lại dữ liệu) thì giữ tới khi người dùng ra lệnh.
                    w.shared.lock().notices = Arc::default();
                    cmd
                }
            };
            if w.shared.closed.load(Ordering::Relaxed) {
                return;
            }
            w.shared.cancel.store(false, Ordering::Relaxed);
            let result = w.execute(cmd);
            w.shared.lock().progress = None;
            if let Err(e) = result
                && !w.recover(&e)
            {
                return;
            }
            w.publish();
            w.shared.lock().finished += 1;
        }
    }

    // ---------- báo cho giao diện ----------

    fn publish(&mut self) {
        self.published = Instant::now();
        let data = self.db.roots().and_then(|r| Ok((r, self.db.tracks(None)?)));
        match data {
            Ok((roots, tracks)) => {
                let new = Arc::new(Library::build(roots, tracks));
                let mut s = self.shared.lock();
                let old = std::mem::replace(&mut s.library, new);
                s.version += 1;
                // Bản cũ có thể lớn: bỏ sau khi đã mở khoá.
                drop(s);
                drop(old);
            }
            Err(e) => self.notice(format!("Không đọc được dữ liệu thư viện: {e}")),
        }
    }

    fn notice(&self, text: String) {
        let mut s = self.shared.lock();
        let list = Arc::make_mut(&mut s.notices);
        if !list.contains(&text) {
            list.push(text);
        }
    }

    fn notice_recovered(&self, kept: &Path) {
        let name = kept.file_name().unwrap_or(kept.as_os_str());
        self.notice(format!(
            "File dữ liệu thư viện bị hỏng. Đã giữ bản cũ là {} và tạo bản mới.",
            name.to_string_lossy()
        ));
    }

    fn progress(&self, done: usize, total: Option<usize>, current: &str) {
        let mut s = self.shared.lock();
        let p = s.progress.get_or_insert_default();
        (p.done, p.total) = (done, total);
        if p.current != current {
            p.current = current.to_string();
        }
    }

    // ---------- file dữ liệu hỏng ----------

    fn restore_folders(&mut self, folders: &[LibraryFolder]) {
        for f in folders {
            let info = (self.access.probe)(&f.path);
            let no_tags = f.no_tags || info.kind == DriveKind::Virtual;
            let path = f.path.to_string_lossy();
            let added = self
                .db
                .add_root(&path, info.kind, info.trusted_serial(), no_tags);
            if let Err(e) = added {
                self.notice(format!("Không thêm lại được {path}: {e}"));
            }
        }
        if !folders.is_empty() {
            self.todo.push_back(LibraryCmd::Scan);
        }
    }

    /// Lỗi khi đang chạy. Trả false nếu thư viện không dùng tiếp được.
    fn recover(&mut self, e: &rusqlite::Error) -> bool {
        if !is_corrupt(e) {
            self.notice(format!("Không ghi được dữ liệu thư viện: {e}"));
            return true;
        }
        // File hỏng không còn đáng tin: lấy danh sách thư mục từ bản chụp đang hiện.
        let folders: Vec<LibraryFolder> = {
            let roots = &self.shared.lock().library.roots;
            let folder = |r: &RootRow| LibraryFolder {
                path: r.path.clone(),
                no_tags: r.no_tags,
            };
            roots.iter().map(folder).collect()
        };
        // Phải đóng file hỏng thì mới đổi tên được: thay tạm bằng dữ liệu trong bộ nhớ.
        let reopened = Db::open(Path::new(":memory:"))
            .map_err(|_| "không đủ bộ nhớ".to_string())
            .and_then(|(empty, _)| {
                drop(std::mem::replace(&mut self.db, empty));
                Db::open_or_recover(&self.path, now_secs())
            });
        match reopened {
            Ok(o) => {
                self.db = o.db;
                if let Some(kept) = &o.kept {
                    self.notice_recovered(kept);
                }
                if o.fresh {
                    self.restore_folders(&folders);
                }
                true
            }
            Err(e) => {
                self.shared.lock().disabled = Some(e);
                false
            }
        }
    }

    // ---------- lệnh ----------

    fn execute(&mut self, cmd: LibraryCmd) -> rusqlite::Result<()> {
        match cmd {
            LibraryCmd::AddRoot(path) => self.add_root(path),
            LibraryCmd::RemoveRoot(id) => self.db.remove_root(id),
            LibraryCmd::SetNoTags(id, on) => {
                self.db.set_no_tags(id, on)?;
                self.publish();
                match self.db.root(id)? {
                    Some(root) if !on => self.scan(vec![root], false),
                    _ => Ok(()),
                }
            }
            LibraryCmd::Scan | LibraryCmd::RereadTags => {
                let roots = self.db.roots()?;
                self.scan(roots, cmd == LibraryCmd::RereadTags)
            }
            LibraryCmd::ReadAlbum { root, folder } => {
                let Some(root) = self.db.root(root)? else {
                    return Ok(());
                };
                let mut tracks = self.db.tracks(Some(root.id))?;
                tracks.retain(|t| {
                    t.state == TagState::Pending
                        && !t.missing
                        && album_folder(split_rel(&t.rel).0).0 == folder
                });
                self.read_tags(&root, tracks, true)
            }
        }
    }

    fn add_root(&mut self, path: PathBuf) -> rusqlite::Result<()> {
        let Some(text) = path.to_str() else {
            self.notice("Đường dẫn có ký tự không đọc được".into());
            return Ok(());
        };
        if let Some(r) = self.db.roots()?.iter().find(|r| overlaps(&r.path, &path)) {
            self.notice(format!(
                "{text} trùng hoặc lồng với {} đã có trong thư viện",
                r.path.display()
            ));
            return Ok(());
        }
        self.progress(0, None, text);
        let info = (self.access.probe)(&path);
        let no_tags = info.kind == DriveKind::Virtual;
        let id = self
            .db
            .add_root(text, info.kind, info.trusted_serial(), no_tags)?;
        self.publish();
        match self.db.root(id)? {
            Some(root) => self.scan(vec![root], false),
            None => Ok(()),
        }
    }

    // ---------- quét ----------

    /// `reread`: đọc lại cả những bài không đổi.
    fn scan(&mut self, roots: Vec<RootRow>, reread: bool) -> rusqlite::Result<()> {
        let _background = BackgroundMode::enter();
        for root in roots {
            if self.shared.stopping() {
                break;
            }
            self.scan_root(root, reread)?;
        }
        Ok(())
    }

    fn scan_root(&mut self, mut root: RootRow, reread: bool) -> rusqlite::Result<()> {
        let shown = root.path.display().to_string();
        self.progress(0, None, &shown);
        let shared = self.shared.clone();
        let last = std::cell::Cell::new(0);
        let found = walk(&root.path, &|n| {
            if n != last.replace(n)
                && let Some(p) = &mut shared.lock().progress
            {
                p.done = n;
            }
            !shared.stopping()
        });
        // Huỷ khi chưa duyệt xong: chưa biết gì chắc chắn nên không đổi gì.
        let Some(found) = found else { return Ok(()) };
        let known = self.db.tracks(Some(root.id))?;

        // Gốc không còn, hoặc còn mà trống trơn: có thể ổ chưa cắm hay chưa đăng nhập. Giữ mọi bài.
        if found.root_error.is_some() || (found.files.is_empty() && !known.is_empty()) {
            self.db.root_offline(root.id)?;
            let why = match &found.root_error {
                Some(e) => format!("không đọc được ({e})"),
                None => "không còn file nhạc nào".to_string(),
            };
            self.notice(format!(
                "{shown}: {why}. Giữ nguyên {} bài trong thư viện, đánh dấu không truy cập được.",
                known.len()
            ));
            return Ok(());
        }
        if !found.unreadable.is_empty() {
            self.notice(format!(
                "{shown}: {} thư mục con không đọc được, vd. {}",
                found.unreadable.len(),
                found.unreadable[0]
            ));
        }
        if found.bad_names > 0 {
            self.notice(format!(
                "{shown}: bỏ qua {} file có tên không đọc được",
                found.bad_names
            ));
        }

        self.check_drive(&mut root)?;

        self.record_listing(&root, &found, &known)?;
        self.publish();
        if !root.no_tags {
            let mut tracks = self.db.tracks(Some(root.id))?;
            tracks.retain(|t| {
                let stale = t.reader_version < READER_VERSION;
                !t.missing && !t.cloud && (reread || stale || t.state == TagState::Pending)
            });
            self.read_tags(&root, tracks, false)?;
        }
        if !self.shared.stopping() && self.db.root(root.id)?.is_some_and(|r| r.online) {
            self.db.root_scanned(root.id, now_secs() as i64)?;
        }
        Ok(())
    }

    /// Hỏi lại loại ổ: cùng đường dẫn nhưng ổ có thể đã khác. Sửa `root` theo kết quả.
    fn check_drive(&mut self, root: &mut RootRow) -> rusqlite::Result<()> {
        let now = (self.access.probe)(&root.path);
        let serial = now.trusted_serial();
        match (now.kind, root.kind) {
            (DriveKind::Virtual, DriveKind::Virtual) => {}
            // Chưa hỏi được: giữ loại ổ đã biết, nhưng lần này cũng chưa dám mở file.
            (DriveKind::Virtual, _) if now.uncertain => {
                if !root.no_tags {
                    self.notice(format!(
                        "{}: chưa xác định được loại ổ ({}), lần quét này không đọc thẻ.",
                        root.path.display(),
                        now.reason
                    ));
                }
                root.no_tags = true;
            }
            // Nay là ổ ảo: không đọc thẻ tới khi người dùng cho phép.
            (DriveKind::Virtual, _) => {
                self.db.set_virtual(root.id)?;
                (root.kind, root.no_tags) = (DriveKind::Virtual, true);
            }
            // Cùng loại mà khác số sê-ri có thể là một ổ khác: giữ số cũ để còn nhận ra.
            (new, old) if new != old || (root.serial.is_none() && serial.is_some()) => {
                self.db.set_drive(root.id, new, serial)?;
                (root.kind, root.serial) = (new, serial);
            }
            _ => {}
        }
        Ok(())
    }

    /// Ghi kết quả duyệt thư mục. Bài không thấy chỉ bị đánh dấu, không bị gỡ.
    fn record_listing(
        &mut self,
        root: &RootRow,
        found: &Walked,
        known: &[TrackRow],
    ) -> rusqlite::Result<()> {
        let old: HashMap<&str, &TrackRow> = known.iter().map(|t| (t.rel.as_str(), t)).collect();
        let mut changes = Vec::new();
        for f in &found.files {
            let cloud = f.cloud_only();
            match old.get(f.rel.as_str()) {
                Some(t) if t.size == f.size && t.mtime == f.mtime => {
                    if t.missing || t.cloud != cloud {
                        changes.push(Change::Flags {
                            id: t.id,
                            cloud,
                            missing: false,
                        });
                    }
                }
                _ => changes.push(Change::Seen {
                    root: root.id,
                    file: f.clone(),
                    keep: !root.no_tags && !cloud,
                }),
            }
        }
        let seen: HashSet<&str> = found.files.iter().map(|f| f.rel.as_str()).collect();
        let gone = known
            .iter()
            .filter(|t| !t.missing && !seen.contains(t.rel.as_str()));
        changes.extend(gone.map(|t| Change::Flags {
            id: t.id,
            cloud: t.cloud,
            missing: true,
        }));
        let now = now_secs() as i64;
        for batch in changes.chunks(BATCH) {
            self.db.apply(batch, now)?;
        }
        // Tới được gốc: bỏ dấu ngoại tuyến kể cả khi phần đọc thẻ bị huỷ.
        self.db.root_scanned(root.id, now)
    }

    /// `recall`: người dùng đã đồng ý cho tải file về.
    fn read_tags(
        &mut self,
        root: &RootRow,
        mut tracks: Vec<TrackRow>,
        recall: bool,
    ) -> rusqlite::Result<()> {
        // Theo thứ tự trên đĩa để đầu đọc ít phải chạy qua lại.
        tracks.sort_by(|a, b| a.rel.cmp(&b.rel));
        let total = tracks.len();
        let mut batch = Vec::new();
        let mut result = Ok(());
        let mut lost = false;
        for (i, t) in tracks.into_iter().enumerate() {
            if self.shared.stopping() {
                break;
            }
            self.progress(i, Some(total), &t.rel);
            let path = root.path.join(&t.rel);
            if !recall && cloud_now(&path) {
                batch.push(Change::Flags {
                    id: t.id,
                    cloud: true,
                    missing: false,
                });
                continue;
            }
            batch.push(match (self.access.read)(&path, recall) {
                Ok(read) => Change::Tags { id: t.id, read },
                Err(e) => {
                    // Mất cả ổ thì dừng, thay vì chờ từng file.
                    lost = std::fs::read_dir(&root.path).is_err();
                    Change::ReadFailed {
                        id: t.id,
                        error: e.to_string(),
                    }
                }
            });
            if lost {
                break;
            }
            if batch.len() >= BATCH || self.published.elapsed() >= PUBLISH_EVERY {
                result = self.db.apply(&batch, 0);
                batch.clear();
                if result.is_err() {
                    break;
                }
                if self.published.elapsed() >= PUBLISH_EVERY {
                    self.publish();
                }
            }
        }
        result?;
        self.db.apply(&batch, 0)?;
        if lost {
            self.db.root_offline(root.id)?;
            self.notice(format!(
                "{}: mất kết nối khi đang đọc. Giữ nguyên các bài, đánh dấu không truy cập được.",
                root.path.display()
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::Track;
    use super::super::tags::testutil::{dsf, id3, mp3, wav};
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicUsize;

    /// Thư viện thật trên thư mục tạm; đếm số file được mở, loại ổ là giả.
    struct Rig {
        tmp: tempfile::TempDir,
        opened: Arc<AtomicUsize>,
        kind: Arc<Mutex<(DriveKind, bool)>>,
        serial: Arc<AtomicUsize>,
        /// Mỗi lần đọc chờ chừng này ms.
        slow: Arc<AtomicUsize>,
        lib: Option<LibraryHandle>,
    }

    impl Rig {
        fn new(kind: DriveKind) -> Self {
            let mut rig = Self {
                tmp: tempfile::tempdir().expect("tempdir"),
                opened: Arc::default(),
                kind: Arc::new(Mutex::new((kind, false))),
                serial: Arc::new(AtomicUsize::new(1)),
                slow: Arc::default(),
                lib: None,
            };
            fs::create_dir(rig.music()).expect("mkdir");
            rig.start(vec![]);
            rig
        }
        fn music(&self) -> PathBuf {
            self.tmp.path().join("Nhạc")
        }
        fn db(&self) -> PathBuf {
            self.tmp.path().join("library.db")
        }
        fn start(&mut self, folders: Vec<LibraryFolder>) {
            let (n, kind, slow) = (self.opened.clone(), self.kind.clone(), self.slow.clone());
            let serial = self.serial.clone();
            let access = Access {
                read: Box::new(move |p, recall| {
                    n.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(slow.load(Ordering::SeqCst) as u64));
                    tags::read(p, recall)
                }),
                probe: Box::new(move |_| {
                    let (kind, uncertain) = *kind.lock().expect("khoá");
                    DriveInfo {
                        kind,
                        uncertain,
                        serial: Some(serial.load(Ordering::SeqCst) as u32),
                        ..Default::default()
                    }
                }),
            };
            self.lib = Some(LibraryHandle::spawn(self.db(), folders, access));
            self.wait(|s| s.ready || s.disabled.is_some());
        }
        fn handle(&self) -> &LibraryHandle {
            self.lib.as_ref().expect("đang chạy")
        }
        fn wait(&self, done: impl Fn(&LibraryState) -> bool) -> LibraryState {
            let t = Instant::now();
            loop {
                let s = self.handle().state();
                if done(&s) {
                    return s;
                }
                assert!(t.elapsed() < Duration::from_secs(20), "chờ quá lâu: {s:?}");
                thread::sleep(Duration::from_millis(2));
            }
        }
        /// Gửi lệnh rồi chờ làm xong.
        fn run(&self, cmd: LibraryCmd) -> LibraryState {
            let n = self.handle().state().finished;
            self.handle().send(cmd);
            self.wait(|s| s.finished > n)
        }
        fn put(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let p = self.music().join(rel);
            fs::create_dir_all(p.parent().expect("cha")).expect("mkdir");
            fs::write(&p, bytes).expect("ghi");
            p
        }
        fn add(&self) -> LibraryState {
            self.run(LibraryCmd::AddRoot(self.music()))
        }
        fn set_drive(&self, kind: DriveKind, uncertain: bool) {
            *self.kind.lock().expect("khoá") = (kind, uncertain);
        }
        fn opens(&self) -> usize {
            self.opened.swap(0, Ordering::SeqCst)
        }
    }

    fn titles(s: &LibraryState) -> Vec<&str> {
        s.library.tracks.iter().map(|t| t.title.as_str()).collect()
    }
    fn tagged(title: &str) -> Vec<u8> {
        mp3(&id3(&[("TIT2", title)]), 20)
    }
    fn track<'a>(s: &'a LibraryState, name: &str) -> &'a Track {
        let mut all = s.library.tracks.iter();
        all.find(|t| t.path.ends_with(name)).expect("có bài")
    }

    #[test]
    fn rescan_opens_only_new_or_changed_files() {
        let rig = Rig::new(DriveKind::Local);
        rig.put("A/1.mp3", &tagged("Một"));
        rig.put("A/2.mp3", &tagged("Hai"));
        rig.put("A/bia.jpg", b"x");
        let s = rig.add();
        assert_eq!(titles(&s), ["Một", "Hai"]);
        assert!(s.notices.is_empty(), "{:?}", s.notices);
        assert_eq!(rig.opens(), 2);

        rig.run(LibraryCmd::Scan);
        assert_eq!(rig.opens(), 0, "không đổi gì thì không mở file nào");

        rig.put("A/2.mp3", &tagged("Hai sửa lại"));
        rig.put("A/3.mp3", &tagged("Ba"));
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!(rig.opens(), 2);
        assert_eq!(titles(&s), ["Một", "Hai sửa lại", "Ba"]);
    }

    #[test]
    fn scanning_never_changes_music_files() {
        let rig = Rig::new(DriveKind::Local);
        let tag = id3(&[("TIT2", "Diễm Xưa")]);
        let mut files = Vec::new();
        for (name, bytes) in [
            ("a.mp3", mp3(&tag, 20)),
            ("b.wav", wav(&tag)),
            ("c.dsf", dsf(&tag)),
            ("hỏng.flac", b"khong phai flac".to_vec()),
        ] {
            let p = rig.put(name, &bytes);
            let mut perm = fs::metadata(&p).expect("meta").permissions();
            perm.set_readonly(true);
            fs::set_permissions(&p, perm).expect("chỉ đọc");
            let time = fs::metadata(&p).expect("meta").modified().expect("giờ");
            files.push((p, bytes, time));
        }
        let s = rig.add();
        assert_eq!(s.library.tracks.len(), 4);
        for (p, bytes, time) in files {
            assert_eq!(fs::read(&p).expect("đọc"), bytes);
            let meta = fs::metadata(&p).expect("meta");
            assert_eq!(meta.modified().expect("giờ"), time);
            // Để thư mục tạm xoá được.
            #[allow(clippy::permissions_set_readonly_false)]
            {
                let mut perm = meta.permissions();
                perm.set_readonly(false);
                fs::set_permissions(&p, perm).expect("trả quyền");
            }
        }
        assert_eq!(fs::read_dir(rig.music()).expect("thư mục").count(), 4);
        // File hỏng vẫn có mặt, theo tên file, kèm lý do; không làm hỏng các bài khác.
        let bad = track(&s, "hỏng.flac");
        assert_eq!((bad.title.as_str(), bad.state), ("hỏng", TagState::Damaged));
        assert!(bad.error.is_some());
        assert_eq!(track(&s, "c.dsf").title, "Diễm Xưa");
    }

    #[test]
    fn virtual_drive_opens_nothing_until_allowed() {
        let rig = Rig::new(DriveKind::Virtual);
        rig.put("Ca khúc/01 - Khánh Ly - Diễm Xưa.mp3", &tagged("Thẻ 1"));
        rig.put("Ca khúc/CD2/01. Hạ Trắng.mp3", &tagged("Thẻ 2"));
        rig.put("Khác/x.mp3", &tagged("Thẻ 3"));
        rig.put("Ca khúc/cover.jpg", b"x");
        let s = rig.add();
        rig.run(LibraryCmd::Scan);
        assert_eq!(rig.opens(), 0);
        let root = s.library.roots[0].clone();
        assert!(root.no_tags && root.serial.is_none());
        assert_eq!(titles(&s), ["Diễm Xưa", "Hạ Trắng", "x"]);
        assert_eq!(track(&s, "01 - Khánh Ly - Diễm Xưa.mp3").artist, "Khánh Ly");

        // Đọc một album, kể cả CD2 của nó; quét lại không làm mất thẻ đã đọc.
        rig.run(LibraryCmd::ReadAlbum {
            root: root.id,
            folder: "Ca khúc".into(),
        });
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!(rig.opens(), 2);
        assert_eq!(titles(&s), ["Thẻ 1", "Thẻ 2", "x"]);

        // Người dùng tắt "Không đọc thẻ": đọc phần còn lại, và lần quét sau vẫn giữ ý đó.
        let s = rig.run(LibraryCmd::SetNoTags(root.id, false));
        assert_eq!(rig.opens(), 1);
        assert_eq!(titles(&s), ["Thẻ 1", "Thẻ 2", "Thẻ 3"]);
        let s = rig.run(LibraryCmd::Scan);
        assert!(!s.library.roots[0].no_tags);
    }

    #[test]
    fn drive_that_turns_virtual_stops_tag_reading() {
        let rig = Rig::new(DriveKind::Local);
        rig.put("1.mp3", &tagged("Một"));
        let s = rig.add();
        assert_eq!(s.library.roots[0].serial, Some(1));
        rig.opens();
        rig.set_drive(DriveKind::Virtual, false);
        rig.put("2.mp3", &tagged("Hai"));
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!(rig.opens(), 0);
        let root = &s.library.roots[0];
        assert!(root.no_tags && root.serial.is_none());
    }

    #[test]
    fn failed_drive_query_keeps_what_is_known() {
        let rig = Rig::new(DriveKind::Network);
        rig.put("1.mp3", &tagged("Một"));
        rig.add();
        rig.opens();

        // NAS không trả lời câu hỏi về ổ: chưa mở file, nhưng không quên đó là ổ mạng.
        rig.set_drive(DriveKind::Virtual, true);
        rig.put("2.mp3", &tagged("Hai"));
        let s = rig.run(LibraryCmd::Scan);
        let root = s.library.roots[0].clone();
        assert_eq!((root.kind, root.serial), (DriveKind::Network, Some(1)));
        assert!(!root.no_tags);
        assert_eq!(rig.opens(), 0);
        assert!(s.notices[0].contains("chưa xác định được loại ổ"));

        rig.set_drive(DriveKind::Network, false);
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!((titles(&s), rig.opens()), (vec!["Một", "Hai"], 1));
        // Cùng loại nhưng số sê-ri khác: giữ số cũ.
        rig.serial.store(9, Ordering::SeqCst);
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!(s.library.roots[0].serial, Some(1));
    }

    #[test]
    fn drive_recognised_later_keeps_the_users_choice() {
        for no_tags in [true, false] {
            let rig = Rig::new(DriveKind::Virtual);
            rig.put("1.mp3", &tagged("Một"));
            let id = rig.add().library.roots[0].id;
            rig.run(LibraryCmd::SetNoTags(id, no_tags));
            rig.set_drive(DriveKind::Network, false);
            let s = rig.run(LibraryCmd::Scan);
            let root = &s.library.roots[0];
            assert_eq!((root.kind, root.serial), (DriveKind::Network, Some(1)));
            assert_eq!(root.no_tags, no_tags);
        }
    }

    #[test]
    fn reread_replaces_tags_only_when_read_again() {
        let rig = Rig::new(DriveKind::Local);
        for i in 0..20 {
            rig.put(&format!("{i:02}.mp3"), &tagged(&format!("Bài {i}")));
        }
        let old = rig.add();
        rig.opens();
        rig.put("00.mp3", &tagged("Bài mới"));

        // Huỷ giữa chừng: bài nào cũng vẫn có thẻ, cũ hoặc mới.
        rig.slow.store(20, Ordering::SeqCst);
        let n = rig.handle().state().finished;
        rig.handle().send(LibraryCmd::RereadTags);
        let during = rig.wait(|_| rig.opened.load(Ordering::SeqCst) >= 2);
        rig.handle().cancel();
        let s = rig.wait(|s| s.finished > n);
        rig.slow.store(0, Ordering::SeqCst);
        assert!(rig.opens() < 20);
        for s in [&during, &s] {
            assert!(
                titles(s).iter().all(|t| t.starts_with("Bài")),
                "{:?}",
                titles(s)
            );
        }
        assert_eq!(titles(&s)[1..], titles(&old)[1..]);

        let s = rig.run(LibraryCmd::RereadTags);
        assert_eq!((rig.opens(), titles(&s)[0]), (20, "Bài mới"));

        // Thư mục "Không đọc thẻ": không mở gì, thẻ đã có vẫn còn.
        rig.run(LibraryCmd::SetNoTags(s.library.roots[0].id, true));
        let s = rig.run(LibraryCmd::RereadTags);
        assert_eq!((rig.opens(), titles(&s)[1]), (0, "Bài 1"));
    }

    #[test]
    fn missing_files_are_marked_never_removed() {
        let rig = Rig::new(DriveKind::Local);
        let a = rig.put("A/1.mp3", &tagged("Một"));
        rig.put("B/2.mp3", &tagged("Hai"));
        rig.add();
        rig.opens();
        fs::remove_file(&a).expect("xoá");
        let s = rig.run(LibraryCmd::Scan);
        assert!(track(&s, "1.mp3").missing && !track(&s, "2.mp3").missing);

        // Gốc trống trơn, rồi gốc biến mất.
        fs::remove_file(rig.music().join("B/2.mp3")).expect("xoá");
        let empty = rig.run(LibraryCmd::Scan);
        fs::remove_dir_all(rig.music()).expect("xoá");
        let gone = rig.run(LibraryCmd::Scan);
        for s in [&empty, &gone] {
            assert_eq!(s.library.tracks.len(), 2);
            assert!(s.library.tracks.iter().all(|t| t.missing));
            assert!(!s.library.roots[0].online);
            assert!(s.notices[0].contains("Giữ nguyên 2 bài"), "{:?}", s.notices);
        }

        // Trở lại: hết dấu và thẻ còn nguyên.
        rig.put("B/2.mp3", &tagged("Hai"));
        let s = rig.run(LibraryCmd::Scan);
        assert!(s.library.roots[0].online && s.notices.is_empty());
        assert!(!track(&s, "2.mp3").missing);
    }

    #[test]
    fn cancel_keeps_finished_part_and_resumes_later() {
        let rig = Rig::new(DriveKind::Local);
        for i in 0..40 {
            rig.put(&format!("{i}.mp3"), &tagged(&format!("Bài {i}")));
        }
        rig.slow.store(20, Ordering::SeqCst);
        let n = rig.handle().state().finished;
        rig.handle().send(LibraryCmd::AddRoot(rig.music()));
        rig.wait(|_| rig.opened.load(Ordering::SeqCst) >= 3);
        rig.handle().cancel();
        let s = rig.wait(|s| s.finished > n);
        rig.slow.store(0, Ordering::SeqCst);
        let first = rig.opens();
        assert!(first < 40, "{first}");
        assert_eq!(s.library.tracks.len(), 40, "đã có mặt theo tên file");
        let read = |s: &LibraryState| {
            let all = s.library.tracks.iter();
            all.filter(|t| t.state == TagState::Read).count()
        };
        assert_eq!(read(&s), first);
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!((read(&s), rig.opens()), (40, 40 - first));
    }

    #[test]
    fn nested_folders_are_refused_and_removal_keeps_files() {
        let rig = Rig::new(DriveKind::Local);
        let f = rig.put("A/1.mp3", &tagged("Một"));
        let s = rig.add();
        let id = s.library.roots[0].id;
        for p in [rig.music().join("a"), rig.tmp.path().into(), rig.music()] {
            let s = rig.run(LibraryCmd::AddRoot(p));
            assert_eq!(s.library.roots.len(), 1);
            assert!(s.notices[0].contains("lồng"), "{:?}", s.notices);
        }
        let s = rig.run(LibraryCmd::RemoveRoot(id));
        assert!(s.library.roots.is_empty() && s.library.tracks.is_empty());
        assert!(f.is_file());
    }

    #[test]
    fn damaged_database_is_rebuilt_from_saved_folders() {
        let mut rig = Rig::new(DriveKind::Local);
        rig.put("1.mp3", &tagged("Một"));
        rig.add();
        rig.lib = None;
        let t = Instant::now();
        // Luồng cũ tự đóng file sau khi tay cầm bị bỏ; Windows không cho ghi đè khi còn mở.
        while fs::rename(rig.db(), rig.tmp.path().join("cu.db")).is_err() {
            assert!(t.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        fs::write(rig.db(), b"rac ".repeat(2000)).expect("ghi");
        rig.start(vec![LibraryFolder {
            path: rig.music(),
            no_tags: true,
        }]);
        let s = rig.wait(|s| s.finished > 0);
        assert!(s.library.roots[0].no_tags, "giữ lựa chọn của người dùng");
        assert_eq!(titles(&s), ["1"]);
        let kept = fs::read_dir(rig.tmp.path()).expect("thư mục").flatten();
        let kept = kept.filter(|e| e.file_name().to_string_lossy().contains(".hong-"));
        assert_eq!(kept.count(), 1);
    }

    #[test]
    fn unusable_database_only_disables_the_library() {
        let mut rig = Rig::new(DriveKind::Local);
        rig.lib = None;
        let blocked = rig.tmp.path().join("chan");
        fs::write(&blocked, b"x").expect("ghi");
        let lib = LibraryHandle::spawn(blocked.join("library.db"), vec![], Access::real());
        rig.lib = Some(lib);
        let s = rig.wait(|s| s.disabled.is_some());
        assert!(!s.ready && s.library.tracks.is_empty());
    }
}

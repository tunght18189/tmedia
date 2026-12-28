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

use super::covers::{self, Plan, Source};
use super::db::{Change, CoverRow, Db, RootRow, TagState, TrackRow, is_corrupt};
use super::drive::{self, BackgroundMode, DriveInfo, DriveKind, is_cloud_only};
use super::model::Library;
use super::names::{album_folder, split_rel};
use super::tags::{self, READER_VERSION, ReadTags};
use super::walk::{FileMeta, Walked, pictures_in, walk};
use crate::settings::LibraryFolder;

/// Số thay đổi ghi trong một transaction.
const BATCH: usize = 200;
/// Đang quét thì cập nhật giao diện thưa nhất chừng này.
const PUBLISH_EVERY: Duration = Duration::from_secs(2);
/// Một lần quét sẽ gỡ quá chừng này bài VÀ quá nửa thư mục gốc thì phải hỏi.
const ASK_ABOVE: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryCmd {
    AddRoot(PathBuf),
    /// Thêm thư mục này và chuyển các gốc nằm trong nó vào, giữ thẻ đã đọc.
    MergeRoots(PathBuf),
    /// Chỉ gỡ khỏi thư viện, không đụng tới file nhạc.
    RemoveRoot(i64),
    /// Tắt (false) thì quét lại ngay và đọc thẻ: có thể tải nhiều file về.
    SetNoTags(i64, bool),
    Scan,
    /// Quét lại một thư mục gốc đang không truy cập được. Nay đã truy cập được thì thôi.
    Recheck(i64),
    /// App tự quét sau khi mở. Bỏ qua nếu đã quét rồi, và không xoá các báo đang hiện.
    StartupScan,
    /// Quét rồi đọc lại thẻ của mọi bài, trừ thư mục "Không đọc thẻ" và file chưa tải về.
    RereadTags,
    /// Gỡ đích danh các bài người dùng đã đồng ý gỡ. Bài nào nay lại có file thì giữ.
    RemoveMissing(Vec<i64>),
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

/// Thư mục vừa thêm chứa các gốc đã có: chờ người dùng đồng ý gộp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merge {
    /// Đánh số chung với [`Removal::number`].
    pub number: u64,
    pub path: PathBuf,
    pub inside: Vec<PathBuf>,
    /// Gốc mới sẽ bật "Không đọc thẻ" vì một gốc cũ đang bật.
    pub no_tags: bool,
}

/// Lần quét thấy quá nhiều bài biến mất: chờ người dùng quyết.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removal {
    /// Mỗi lần hỏi một số khác nhau.
    pub number: u64,
    pub root: i64,
    pub path: PathBuf,
    pub ids: Vec<i64>,
    /// Tổng số bài của thư mục gốc trước lần quét.
    pub total: usize,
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
    /// Đang tạo ảnh bìa: (đã xong, tổng số). Lệnh khác vẫn chen vào được.
    pub covers: Option<(usize, usize)>,
    pub notices: Arc<Vec<String>>,
    pub removals: Arc<Vec<Removal>>,
    pub merges: Arc<Vec<Merge>>,
    /// Số lệnh đã làm xong (kể cả bị huỷ).
    pub finished: u64,
    /// Số lần [`LibraryCmd::Recheck`] đã làm xong.
    pub rechecks: u64,
}

type ReadFn = dyn Fn(&Path, bool) -> io::Result<ReadTags> + Send;
type CoverFn = dyn Fn(&Source, bool) -> io::Result<Vec<Vec<u8>>> + Send;
type ProbeFn = dyn Fn(&Path) -> DriveInfo + Send;

/// Cách đọc thẻ và hỏi loại ổ; test thay bằng bản giả.
pub struct Access {
    pub read: Box<ReadFn>,
    pub probe: Box<ProbeFn>,
    /// Đọc ảnh từ một nguồn bìa.
    pub cover: Box<CoverFn>,
}

impl Access {
    pub fn real() -> Self {
        Self {
            read: Box::new(tags::read),
            probe: Box::new(drive::probe),
            cover: Box::new(covers::load),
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

    /// Như [`Self::state`], để đưa cho luồng khác.
    pub fn state_reader(&self) -> impl Fn() -> LibraryState + Send + use<> {
        let shared = self.shared.clone();
        move || shared.lock().clone()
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

/// `child` nằm trong `parent` và không phải chính nó.
fn is_inside(child: &Path, parent: &Path) -> bool {
    let depth = |p: &Path| p.components().count();
    depth(child) > depth(parent) && overlaps(child, parent)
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

/// Xử lý một bài không thấy khi duyệt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// File vẫn mở được bằng đường dẫn cũ.
    Present,
    /// Chưa chắc: chỉ đánh dấu không truy cập được.
    Mark,
    /// Chắc chắn không còn.
    Remove,
}

/// `rel` nằm dưới một trong các thư mục `dirs` (`""` là chính thư mục gốc).
fn under_any(rel: &str, dirs: &HashSet<&str>) -> bool {
    let ends = rel.match_indices(std::path::MAIN_SEPARATOR).map(|(i, _)| i);
    dirs.contains("") || ends.into_iter().any(|i| dirs.contains(&rel[..i]))
}

/// Lên danh sách bìa cho một thư mục gốc, hoặc một thư mục album trong đó.
struct CoverRequest {
    root: i64,
    pictures: Vec<FileMeta>,
    folder: Option<String>,
    recall: bool,
}

struct Worker {
    path: PathBuf,
    db: Db,
    access: Access,
    shared: Arc<Shared>,
    published: Instant,
    /// Việc tự thêm, làm trước lệnh mới.
    todo: VecDeque<LibraryCmd>,
    /// Số câu hỏi đã đặt cho người dùng.
    asked: u64,
    /// `covers/`, cạnh file dữ liệu.
    covers_dir: PathBuf,
    /// Các thư mục vừa quét xong, chờ lên danh sách bìa.
    cover_requests: Vec<CoverRequest>,
    /// Bìa chờ tạo: làm khi không có lệnh nào.
    plans: VecDeque<Plan>,
    covers_done: usize,
    /// Đã quét mọi thư mục từ lúc mở app.
    scanned: bool,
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
        let covers_dir = covers::dir_beside(&path);
        let mut w = Self {
            path,
            db: opened.db,
            access,
            shared,
            published: Instant::now(),
            todo: VecDeque::new(),
            asked: 0,
            scanned: false,
            covers_dir,
            cover_requests: Vec::new(),
            plans: VecDeque::new(),
            covers_done: 0,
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
                    let next = if w.plans.is_empty() {
                        rx.recv().map_err(|_| mpsc::TryRecvError::Disconnected)
                    } else {
                        rx.try_recv()
                    };
                    let cmd = match next {
                        Ok(cmd) => cmd,
                        Err(mpsc::TryRecvError::Disconnected) => return,
                        Err(mpsc::TryRecvError::Empty) => {
                            if let Err(e) = w.next_cover()
                                && !w.recover(&e)
                            {
                                return;
                            }
                            continue;
                        }
                    };
                    // Báo của việc tự làm (dựng lại dữ liệu) thì giữ tới khi người dùng ra lệnh.
                    if cmd != LibraryCmd::StartupScan {
                        w.shared.lock().notices = Arc::default();
                    }
                    cmd
                }
            };
            if w.shared.closed.load(Ordering::Relaxed) {
                return;
            }
            w.shared.cancel.store(false, Ordering::Relaxed);
            let recheck = matches!(cmd, LibraryCmd::Recheck(_));
            let result = w.execute(cmd);
            w.shared.lock().progress = None;
            if let Err(e) = result
                && !w.recover(&e)
            {
                return;
            }
            w.publish();
            // Huỷ thì thôi luôn phần bìa: danh sách có thể mới đọc dở.
            let cancelled = w.shared.cancel.swap(false, Ordering::Relaxed);
            if let Err(e) = w.plan_covers(cancelled)
                && !w.recover(&e)
            {
                return;
            }
            let mut s = w.shared.lock();
            s.finished += 1;
            s.rechecks += u64::from(recheck);
        }
    }

    // ---------- báo cho giao diện ----------

    fn publish(&mut self) {
        self.published = Instant::now();
        let read = || Ok((self.db.roots()?, self.db.tracks(None)?, self.db.covers()?));
        let data: rusqlite::Result<_> = read();
        match data {
            Ok((roots, tracks, covers)) => {
                let mut new = Library::build(roots, tracks);
                new.set_covers(&covers);
                let new = Arc::new(new);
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
            LibraryCmd::MergeRoots(path) => self.merge_roots(path),
            LibraryCmd::RemoveRoot(id) => {
                self.forget_removal(id);
                self.db.remove_root(id)
            }
            LibraryCmd::RemoveMissing(ids) => self.remove_missing(&ids),
            LibraryCmd::SetNoTags(id, on) => {
                self.db.set_no_tags(id, on)?;
                self.publish();
                match self.db.root(id)? {
                    Some(root) if !on => self.scan(vec![root], false),
                    _ => Ok(()),
                }
            }
            LibraryCmd::Recheck(id) => {
                let root = self.db.root(id)?.filter(|r| !r.online);
                self.scan(root.into_iter().collect(), false)
            }
            LibraryCmd::StartupScan if self.scanned => Ok(()),
            LibraryCmd::Scan | LibraryCmd::StartupScan | LibraryCmd::RereadTags => {
                self.scanned = true;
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
                self.read_tags(&root, tracks, true)?;
                // Người dùng vừa đồng ý mở file của album này: lấy cả bìa.
                self.cover_requests.push(CoverRequest {
                    root: root.id,
                    pictures: self.album_pictures(&root, &folder)?,
                    folder: Some(folder),
                    recall: true,
                });
                Ok(())
            }
        }
    }

    fn add_root(&mut self, path: PathBuf) -> rusqlite::Result<()> {
        let Some(text) = path.to_str() else {
            self.notice("Đường dẫn có ký tự không đọc được".into());
            return Ok(());
        };
        let roots = self.db.roots()?;
        self.forget_merge(&path);
        let inside: Vec<&RootRow> = roots.iter().filter(|r| is_inside(&r.path, &path)).collect();
        if !inside.is_empty() {
            self.asked += 1;
            let ask = Merge {
                number: self.asked,
                no_tags: inside.iter().any(|r| r.no_tags),
                inside: inside.iter().map(|r| r.path.clone()).collect(),
                path,
            };
            Arc::make_mut(&mut self.shared.lock().merges).push(ask);
            return Ok(());
        }
        if let Some(r) = roots.iter().find(|r| overlaps(&r.path, &path)) {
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

    /// Người dùng đã đồng ý gộp các gốc nằm trong `path`.
    fn merge_roots(&mut self, path: PathBuf) -> rusqlite::Result<()> {
        self.forget_merge(&path);
        let mut roots = self.db.roots()?;
        roots.retain(|r| is_inside(&r.path, &path));
        let (Some(text), false) = (path.to_str(), roots.is_empty()) else {
            return self.add_root(path);
        };
        self.progress(0, None, text);
        let info = (self.access.probe)(&path);
        let id = self.db.merge_roots(text, info.kind, &roots)?;
        for r in &roots {
            self.forget_removal(r.id);
        }
        self.publish();
        self.scan(self.db.root(id)?.into_iter().collect(), false)
    }

    fn forget_merge(&self, path: &Path) {
        let mut s = self.shared.lock();
        if s.merges.iter().any(|m| m.path == path) {
            Arc::make_mut(&mut s.merges).retain(|m| m.path != path);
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
        let mut known = self.db.tracks(Some(root.id))?;

        // Gốc không còn, hoặc còn mà trống trơn: có thể ổ chưa cắm hay chưa đăng nhập. Giữ mọi bài.
        if found.root_error.is_some() || (found.files.is_empty() && !known.is_empty()) {
            self.forget_removal(root.id);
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

        self.match_case(&found, &mut known)?;
        let seen: HashSet<&str> = found.files.iter().map(|f| f.rel.as_str()).collect();
        let gone: Vec<&TrackRow> = known
            .iter()
            .filter(|t| !seen.contains(t.rel.as_str()))
            .collect();
        let serial = root.serial;
        self.check_drive(&mut root, gone.is_empty())?;
        let gone = self.judge_missing(&root, serial, &found, gone, known.len());
        self.record_listing(&root, &found, &known, gone)?;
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
            // "Không đọc thẻ" thì cũng không mở file nào để lấy bìa.
            if !root.no_tags {
                self.cover_requests.push(CoverRequest {
                    root: root.id,
                    pictures: found.pictures,
                    folder: None,
                    recall: false,
                });
            }
        }
        Ok(())
    }

    // ---------- ảnh bìa ----------

    /// Ảnh bìa nằm cạnh các bài của một album.
    fn album_pictures(&self, root: &RootRow, folder: &str) -> rusqlite::Result<Vec<FileMeta>> {
        let mut dirs = HashSet::from([folder.to_string()]);
        for t in self.db.tracks(Some(root.id))? {
            let dir = split_rel(&t.rel).0;
            if album_folder(dir).0 == folder {
                dirs.insert(dir.to_string());
            }
        }
        Ok(dirs
            .iter()
            .flat_map(|d| pictures_in(&root.path, d))
            .collect())
    }

    /// Sau mỗi lệnh: lên danh sách bìa cần tạo và dọn bìa của album không còn.
    fn plan_covers(&mut self, cancelled: bool) -> rusqlite::Result<()> {
        let requests = std::mem::take(&mut self.cover_requests);
        let lib = self.shared.lock().library.clone();
        // Gốc vừa bị gỡ hoặc vừa bật "Không đọc thẻ" thì không mở file ở đó nữa.
        let allowed = |p: &Plan| {
            let root = lib.roots.iter().find(|r| r.id == p.root);
            root.is_some_and(|r| p.recall || !r.no_tags)
        };
        self.plans.retain(|p| !cancelled && allowed(p));
        if !cancelled {
            let mut rows = self.db.covers()?;
            let alive: HashSet<String> = lib.albums.iter().map(|a| a.key()).collect();
            let dead: Vec<&String> = rows.keys().filter(|k| !alive.contains(*k)).collect();
            self.db.remove_covers(&dead)?;
            rows.retain(|k, _| alive.contains(k));
            // File bìa đã mất: quên luôn, để tạo lại, hoặc để hiện lại nút lấy bìa ở thư mục
            // "Không đọc thẻ".
            let gone = |c: &CoverRow| {
                let file = c.file.as_ref();
                file.is_some_and(|f| covers::is_lost(&self.covers_dir, f))
            };
            let lost: HashSet<String> = rows
                .iter()
                .filter(|(_, c)| gone(c))
                .map(|(k, _)| k.clone())
                .collect();
            if !lost.is_empty() {
                self.db.remove_covers(&lost.iter().collect::<Vec<_>>())?;
                rows.retain(|k, _| !lost.contains(k));
                self.publish();
            }
            let keep = rows.values().filter_map(|r| r.file.clone()).collect();
            covers::tidy(&self.covers_dir, &keep);
            let stored = covers::list(&self.covers_dir);
            for r in requests {
                let Some(root) = lib.roots.iter().find(|x| x.id == r.root) else {
                    continue;
                };
                let folder = r.folder.as_deref();
                let new = covers::plan(&lib, root, &r.pictures, folder, r.recall);
                let keys: HashSet<&str> = new.iter().map(|p| p.key.as_str()).collect();
                self.plans.retain(|p| {
                    !keys.contains(p.key.as_str()) && (folder.is_some() || p.root != root.id)
                });
                let fresh = |p: &Plan| {
                    rows.get(&p.key).is_some_and(|c| {
                        let kept = c.file.as_ref().is_some_and(|f| stored.contains(f));
                        // Có nguồn chưa tải về: đừng thay bìa đang có bằng nguồn kém hơn.
                        (kept && (c.sig == p.sig || p.partial))
                            || (c.file.is_none() && c.sig == p.sig)
                    })
                };
                self.plans.extend(new.into_iter().filter(|p| !fresh(p)));
            }
        }
        self.covers_done = 0;
        self.show_covers();
        Ok(())
    }

    fn show_covers(&self) {
        let left = self.plans.len();
        let total = self.covers_done + left;
        self.shared.lock().covers = (left > 0).then_some((self.covers_done, total));
    }

    /// Tạo một bìa. Gọi khi không có lệnh nào đang chờ.
    fn next_cover(&mut self) -> rusqlite::Result<()> {
        if self.shared.cancel.swap(false, Ordering::Relaxed) {
            self.plans.clear();
        }
        if self.shared.closed.load(Ordering::Relaxed) {
            self.plans.clear();
        }
        let Some(plan) = self.plans.pop_front() else {
            self.publish();
            self.show_covers();
            return Ok(());
        };
        let _background = BackgroundMode::enter();
        match self.make_cover(&plan) {
            Ok(jpeg) => {
                let file = jpeg
                    .as_ref()
                    .map(|_| covers::file_name(&plan.key, &plan.sig));
                let stored = match (&file, &jpeg) {
                    (Some(name), Some(jpeg)) => covers::store(&self.covers_dir, name, jpeg),
                    _ => Ok(()),
                };
                match stored {
                    Ok(()) => self.db.set_cover(
                        &plan.key,
                        &CoverRow {
                            sig: plan.sig,
                            file,
                        },
                    )?,
                    Err(e) => {
                        // Hết đĩa hoặc bị cấm ghi: các bìa sau cũng vậy.
                        self.notice(format!("Không lưu được ảnh bìa: {e}"));
                        self.plans.clear();
                    }
                }
            }
            // Đĩa hoặc mạng lỗi: chưa kết luận gì, lần quét sau thử lại. Mất cả ổ thì thôi luôn.
            Err(_) => {
                let lib = self.shared.lock().library.clone();
                let root = lib.roots.iter().find(|r| r.id == plan.root);
                if root.is_none_or(|r| std::fs::read_dir(&r.path).is_err()) {
                    self.plans.retain(|p| p.root != plan.root);
                }
            }
        }
        self.covers_done += 1;
        // Gửi thư viện trước khi báo xong.
        if self.plans.is_empty() || self.published.elapsed() >= PUBLISH_EVERY {
            self.publish();
        }
        self.show_covers();
        Ok(())
    }

    /// Thử lần lượt các nguồn. `Ok(None)`: không nguồn nào có ảnh dùng được.
    fn make_cover(&self, plan: &Plan) -> io::Result<Option<Vec<u8>>> {
        let mut failed = None;
        for source in &plan.sources {
            if !plan.recall && cloud_now(source.path()) {
                continue;
            }
            match (self.access.cover)(source, plan.recall) {
                Ok(all) => {
                    if let Some(jpeg) = all.iter().find_map(|b| covers::thumbnail(b)) {
                        return Ok(Some(jpeg));
                    }
                }
                Err(e) => failed = Some(e),
            }
        }
        failed.map_or(Ok(None), Err)
    }

    /// Tên chỉ đổi chữ hoa/thường là cùng một file: đổi đường dẫn đã lưu, giữ thẻ. Hai dòng đã lỡ
    /// trỏ vào một file thì gộp lại.
    fn match_case(&mut self, found: &Walked, known: &mut Vec<TrackRow>) -> rusqlite::Result<()> {
        let exact: HashMap<&str, usize> = known
            .iter()
            .enumerate()
            .map(|(i, t)| (t.rel.as_str(), i))
            .collect();
        let seen: HashSet<&str> = found.files.iter().map(|f| f.rel.as_str()).collect();
        let key = |rel: &str| rel.to_lowercase();
        // `None`: ổ có phân biệt hoa thường và có hai file như vậy, không đoán.
        let mut by_key: HashMap<String, Option<&FileMeta>> = HashMap::new();
        for f in &found.files {
            by_key
                .entry(key(&f.rel))
                .and_modify(|v| *v = None)
                .or_insert(Some(f));
        }
        let mut taken: HashSet<&str> = HashSet::new();
        let (mut remove, mut rename) = (HashSet::new(), HashMap::new());
        for t in known.iter() {
            if seen.contains(t.rel.as_str()) {
                continue;
            }
            let Some(Some(f)) = by_key.get(&key(&t.rel)) else {
                continue;
            };
            let Some(&twin) = exact.get(f.rel.as_str()) else {
                // Hai dòng cũ cùng chỉ một file mới: dòng đầu nhận tên, dòng sau thừa.
                if taken.insert(&f.rel) {
                    rename.insert(t.id, f.rel.clone());
                } else {
                    remove.insert(t.id);
                }
                continue;
            };
            // Đã có dòng đúng tên. Giữ dòng nào còn thẻ của đúng nội dung này.
            let twin = &known[twin];
            let better = twin.state == TagState::Pending
                && t.state != TagState::Pending
                && (t.size, t.mtime) == (f.size, f.mtime);
            if better && taken.insert(&f.rel) {
                remove.insert(twin.id);
                rename.insert(t.id, f.rel.clone());
            } else {
                remove.insert(t.id);
            }
        }
        if remove.is_empty() && rename.is_empty() {
            return Ok(());
        }
        let mut changes: Vec<Change> = remove.iter().map(|id| Change::Remove(*id)).collect();
        let renames = rename.iter().map(|(id, rel)| Change::Rename {
            id: *id,
            rel: rel.clone(),
        });
        changes.extend(renames);
        // Một transaction: dừng giữa chừng không được mất dòng nào.
        self.db.apply(&changes, 0)?;
        known.retain(|t| !remove.contains(&t.id));
        for t in known {
            if let Some(rel) = rename.remove(&t.id) {
                t.rel = rel;
            }
        }
        Ok(())
    }

    /// Hỏi lại loại ổ: cùng đường dẫn nhưng ổ có thể đã khác. Sửa `root` theo kết quả.
    ///
    /// Số sê-ri đã biết không bao giờ bị thay: ổ khác cắm vào cùng ký tự ổ thì các bài của ổ cũ
    /// chỉ được đánh dấu. Chưa biết số nào thì chỉ nhận khi `all_seen` (mọi bài đang có đều nằm
    /// trên ổ này), để bài từng thuộc ổ khác (vd. ổ ảo) không bị coi là mất trên ổ này.
    fn check_drive(&mut self, root: &mut RootRow, all_seen: bool) -> rusqlite::Result<()> {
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
            (kind, _) => {
                let serial = root.serial.or(serial.filter(|_| all_seen));
                if (kind, serial) != (root.kind, root.serial) {
                    self.db.set_drive(root.id, kind, serial)?;
                    (root.kind, root.serial) = (kind, serial);
                }
            }
        }
        Ok(())
    }

    /// Quyết định từng bài không thấy trong lần duyệt này. Chỉ gỡ khi mọi thứ đều chắc chắn;
    /// còn nghi ngờ gì thì đánh dấu.
    fn judge_missing(
        &mut self,
        root: &RootRow,
        serial: Option<u32>,
        found: &Walked,
        gone: Vec<&TrackRow>,
        total: usize,
    ) -> Vec<(i64, Verdict)> {
        self.forget_removal(root.id);
        if gone.is_empty() {
            return Vec::new();
        }
        let blocked: HashSet<&str> = found.unreadable.iter().map(String::as_str).collect();
        let mut out: Vec<(i64, Verdict)> = Vec::with_capacity(gone.len());
        for t in gone {
            // Đang huỷ hoặc đóng app: không hỏi đĩa thêm nữa.
            let verdict = if self.shared.stopping() || under_any(&t.rel, &blocked) {
                Verdict::Mark
            } else {
                match std::fs::symlink_metadata(root.path.join(&t.rel)) {
                    // Có mà lần duyệt không thấy: thư mục cha nay là junction, hoặc file vừa về.
                    Ok(_) => Verdict::Present,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Verdict::Remove,
                    Err(_) => Verdict::Mark,
                }
            };
            out.push((t.id, verdict));
        }
        let ids = |v: &[(i64, Verdict)]| -> Vec<i64> {
            let gone = v.iter().filter(|x| x.1 == Verdict::Remove);
            gone.map(|x| x.0).collect()
        };
        let sure = ids(&out);
        if sure.is_empty() {
            return out;
        }
        // Hỏi ổ SAU khi đã hỏi từng file: ổ mạng rớt giữa chừng cũng trả "không tìm thấy".
        let shown = root.path.display();
        let same_drive = self.is_same_drive(root, serial);
        let ask = sure.len() > ASK_ABOVE && sure.len() * 2 > total;
        if same_drive && !ask {
            self.notice(format!(
                "{shown}: đã gỡ {} bài không còn trên đĩa khỏi thư viện.",
                sure.len()
            ));
            return out;
        }
        for x in &mut out {
            if x.1 == Verdict::Remove {
                x.1 = Verdict::Mark;
            }
        }
        if same_drive {
            self.asked += 1;
            let removal = Removal {
                number: self.asked,
                root: root.id,
                path: root.path.clone(),
                ids: sure,
                total,
            };
            Arc::make_mut(&mut self.shared.lock().removals).push(removal);
        } else if root.kind != DriveKind::Virtual && serial.is_some() {
            self.notice(format!(
                "{shown}: không chắc đây vẫn là ổ lúc thêm thư mục, nên {} bài không thấy chỉ được \
                 đánh dấu, không gỡ.",
                sure.len()
            ));
        }
        out
    }

    /// Chắc chắn vẫn là ổ đã ghi nhận, và đang đọc được. Ổ ảo thì không bao giờ chắc.
    fn is_same_drive(&self, root: &RootRow, serial: Option<u32>) -> bool {
        if root.kind == DriveKind::Virtual || serial.is_none() || self.shared.stopping() {
            return false;
        }
        let now = (self.access.probe)(&root.path);
        let sure = now.kind != DriveKind::Virtual && !now.uncertain;
        sure && now.trusted_serial() == serial && std::fs::read_dir(&root.path).is_ok()
    }

    fn forget_removal(&self, root: i64) {
        let mut s = self.shared.lock();
        if s.removals.iter().any(|r| r.root == root) {
            Arc::make_mut(&mut s.removals).retain(|r| r.root != root);
        }
    }

    /// Người dùng đã đồng ý gỡ `ids`. Chỉ gỡ bài vẫn đang bị đánh dấu và vẫn không có file.
    fn remove_missing(&mut self, ids: &[i64]) -> rusqlite::Result<()> {
        let ids: HashSet<i64> = ids.iter().copied().collect();
        for root in self.db.roots()? {
            let mut tracks = self.db.tracks(Some(root.id))?;
            tracks.retain(|t| t.missing && ids.contains(&t.id));
            if tracks.is_empty() {
                continue;
            }
            self.forget_removal(root.id);
            // Gốc không tới được thì khỏi hỏi từng file: ổ mạng treo sẽ mất rất lâu.
            let online = std::fs::read_dir(&root.path).is_ok();
            let mut changes = Vec::with_capacity(tracks.len());
            for t in tracks {
                if self.shared.stopping() {
                    break;
                }
                let back = online && std::fs::symlink_metadata(root.path.join(&t.rel)).is_ok();
                changes.push(if back {
                    Change::Flags {
                        id: t.id,
                        cloud: t.cloud,
                        missing: false,
                    }
                } else {
                    Change::Remove(t.id)
                });
            }
            for batch in changes.chunks(BATCH) {
                self.db.apply(batch, 0)?;
            }
        }
        Ok(())
    }

    /// Ghi kết quả duyệt thư mục.
    fn record_listing(
        &mut self,
        root: &RootRow,
        found: &Walked,
        known: &[TrackRow],
        gone: Vec<(i64, Verdict)>,
    ) -> rusqlite::Result<()> {
        let old: HashMap<&str, &TrackRow> = known.iter().map(|t| (t.rel.as_str(), t)).collect();
        let by_id: HashMap<i64, &TrackRow> = known.iter().map(|t| (t.id, t)).collect();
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
        for (id, verdict) in gone {
            let missing = verdict != Verdict::Present;
            if verdict == Verdict::Remove {
                changes.push(Change::Remove(id));
            } else if let Some(t) = by_id.get(&id)
                && t.missing != missing
            {
                changes.push(Change::Flags {
                    id,
                    cloud: t.cloud,
                    missing,
                });
            }
        }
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
    use super::super::covers::testutil::picture;
    use super::super::model::{Cover, Track};
    use super::super::tags::testutil::{dff, dsf, id3, mp3, wav};
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicUsize;

    /// Thư viện thật trên thư mục tạm; đếm số file được mở, loại ổ là giả.
    struct Rig {
        tmp: tempfile::TempDir,
        opened: Arc<AtomicUsize>,
        /// Số lần mở file để lấy bìa.
        cover_reads: Arc<AtomicUsize>,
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
                cover_reads: Arc::default(),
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
            let (reads, wait) = (self.cover_reads.clone(), self.slow.clone());
            let access = Access {
                read: Box::new(move |p, recall| {
                    n.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(slow.load(Ordering::SeqCst) as u64));
                    tags::read(p, recall)
                }),
                cover: Box::new(move |s, recall| {
                    reads.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(wait.load(Ordering::SeqCst) as u64));
                    covers::load(s, recall)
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
        /// Đổi tên trong thư mục nhạc (hoặc đường dẫn đầy đủ). Chờ tạo bìa xong trước: Windows không
        /// cho đổi tên thư mục khi còn file bên trong đang mở.
        fn rename(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) {
            self.covers();
            let m = self.music();
            fs::rename(m.join(from), m.join(to)).expect("đổi tên");
        }
        /// Xoá file hoặc cả thư mục trong thư mục nhạc, sau khi tạo bìa xong.
        fn remove(&self, rel: impl AsRef<Path>) {
            self.covers();
            let p = self.music().join(rel);
            if p.is_dir() {
                fs::remove_dir_all(p).expect("xoá");
            } else {
                fs::remove_file(p).expect("xoá");
            }
        }
        fn add(&self) -> LibraryState {
            self.run(LibraryCmd::AddRoot(self.music()))
        }
        /// Gửi lệnh rồi chờ cả phần ảnh bìa.
        fn run_covers(&self, cmd: LibraryCmd) -> LibraryState {
            self.run(cmd);
            self.covers()
        }
        fn covers(&self) -> LibraryState {
            self.wait(|s| s.covers.is_none())
        }
        fn cover_reads(&self) -> usize {
            self.cover_reads.swap(0, Ordering::SeqCst)
        }
        fn stored(&self) -> HashSet<String> {
            covers::list(&self.tmp.path().join("covers"))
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

    fn names(s: &LibraryState) -> Vec<(String, bool)> {
        let name = |t: &Track| {
            let n = t.path.file_stem().expect("tên");
            (n.to_string_lossy().into_owned(), t.missing)
        };
        s.library.tracks.iter().map(name).collect()
    }
    fn marked(all: &[(&str, bool)]) -> Vec<(String, bool)> {
        all.iter().map(|(n, m)| (n.to_string(), *m)).collect()
    }

    #[test]
    fn deleted_and_renamed_files_leave_when_certain() {
        for kind in [DriveKind::Local, DriveKind::Network] {
            let rig = Rig::new(kind);
            rig.put("A/1.mp3", &tagged("Một"));
            rig.put("A/2.mp3", &tagged("Hai"));
            rig.put("B/3.mp3", &tagged("Ba"));
            rig.put("C/4.mp3", &tagged("Bốn"));
            rig.add();
            rig.remove("A/1.mp3");
            // Cả thư mục album biến mất, và một album đổi tên.
            rig.remove("B");
            rig.rename("C", "D");
            let s = rig.run(LibraryCmd::Scan);
            assert_eq!(names(&s), marked(&[("2", false), ("4", false)]));
            assert!(s.notices[0].contains("đã gỡ 3 bài"), "{:?}", s.notices);
            assert!(rig.music().join("A/2.mp3").is_file());
        }
    }

    #[test]
    fn changing_letter_case_keeps_one_track_and_its_tags() {
        // Ổ ảo cũng vậy: đây không phải là gỡ bài.
        for kind in [DriveKind::Local, DriveKind::Virtual] {
            let rig = Rig::new(kind);
            rig.put("Ca Khuc/01 a.mp3", &tagged("Một"));
            rig.put("Ca Khuc/02 b.mp3", &tagged("Hai"));
            let root = rig.add().library.roots[0].id;
            rig.run(LibraryCmd::SetNoTags(root, false));
            let ids: Vec<i64> = rig
                .handle()
                .state()
                .library
                .tracks
                .iter()
                .map(|t| t.id)
                .collect();
            rig.opens();
            let m = rig.music();
            rig.rename("Ca Khuc", "CA KHUC");
            rig.rename("CA KHUC/01 a.mp3", "CA KHUC/01 A.mp3");
            let s = rig.run(LibraryCmd::Scan);
            assert_eq!((titles(&s), rig.opens()), (vec!["Một", "Hai"], 0));
            let now: Vec<i64> = s.library.tracks.iter().map(|t| t.id).collect();
            assert_eq!(now, ids);
            let paths: Vec<_> = s.library.tracks.iter().map(|t| t.path.clone()).collect();
            assert_eq!(
                paths,
                [m.join("CA KHUC\\01 A.mp3"), m.join("CA KHUC\\02 b.mp3")]
            );
            assert!(s.notices.is_empty() && s.library.missing().is_empty());

            // Đổi tên kèm sửa nội dung: vẫn một bài, đọc lại thẻ.
            rig.rename("CA KHUC/02 b.mp3", "CA KHUC/02 B.mp3");
            fs::write(m.join("CA KHUC/02 B.mp3"), tagged("Hai mới")).expect("ghi");
            let s = rig.run(LibraryCmd::Scan);
            assert_eq!((titles(&s), rig.opens()), (vec!["Một", "Hai mới"], 1));
        }
    }

    #[test]
    fn tracks_already_doubled_by_letter_case_are_merged() {
        let mut rig = Rig::new(DriveKind::Local);
        rig.put("A/1.mp3", &tagged("Một"));
        rig.add();
        rig.lib = None;
        // Dữ liệu do bản cũ để lại: dòng cũ có thẻ, dòng mới (tên đúng) chưa đọc.
        let t = Instant::now();
        let mut db = loop {
            match Db::open(&rig.db()) {
                Ok((db, _)) => break db,
                Err(e) => assert!(t.elapsed() < Duration::from_secs(5), "{e:?}"),
            }
        };
        let row = db.tracks(None).expect("đọc").remove(0);
        let add = |rel: &str| Change::Seen {
            root: row.root_id,
            file: FileMeta {
                rel: rel.into(),
                size: row.size,
                mtime: row.mtime,
                attributes: 0,
            },
            keep: false,
        };
        let rename = Change::Rename {
            id: row.id,
            rel: "a\\1.MP3".into(),
        };
        db.apply(&[rename, add("A\\1.mp3"), add("A\\1.Mp3")], 0)
            .expect("ghi");
        assert_eq!(db.tracks(None).expect("đọc").len(), 3);
        drop(db);
        rig.start(vec![]);
        rig.opens();
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!((titles(&s), rig.opens()), (vec!["Một"], 0));
        assert_eq!(s.library.tracks[0].id, row.id);
        assert!(s.library.tracks[0].path.ends_with("A\\1.mp3"));
    }

    #[test]
    fn recheck_scans_only_the_offline_root() {
        let rig = Rig::new(DriveKind::Local);
        rig.put("1.mp3", &tagged("Một"));
        let id = rig.add().library.roots[0].id;
        let other = rig.tmp.path().join("Khác");
        fs::create_dir(&other).expect("mkdir");
        fs::write(other.join("2.mp3"), tagged("Hai")).expect("ghi");
        rig.run(LibraryCmd::AddRoot(other.clone()));
        let away = rig.tmp.path().join("cất");
        rig.rename(rig.music(), &away);
        assert!(!rig.run(LibraryCmd::Scan).library.roots[0].online);
        // Vẫn chưa có: báo, đếm một lần.
        let s = rig.run(LibraryCmd::Recheck(id));
        assert_eq!((s.rechecks, s.library.missing().len()), (1, 1));
        assert!(s.notices[0].contains("Giữ nguyên 1 bài"));
        // Có lại: chỉ gốc đó được quét.
        rig.rename(&away, rig.music());
        fs::write(other.join("3.mp3"), tagged("Ba")).expect("ghi");
        let s = rig.run(LibraryCmd::Recheck(id));
        assert_eq!((s.rechecks, titles(&s)), (2, vec!["Một", "Hai"]));
        assert!(s.library.missing().is_empty());
        // Đã truy cập được thì không quét nữa.
        rig.put("4.mp3", &tagged("Bốn"));
        let s = rig.run(LibraryCmd::Recheck(id));
        assert_eq!((s.rechecks, s.library.tracks.len()), (3, 2));
    }

    #[test]
    fn missing_or_empty_root_removes_nothing_even_with_one_track() {
        let rig = Rig::new(DriveKind::Local);
        rig.put("A/1.mp3", &tagged("Một"));
        rig.add();
        rig.remove("A/1.mp3");
        let empty = rig.run(LibraryCmd::Scan);
        rig.remove(rig.music());
        let gone = rig.run(LibraryCmd::Scan);
        for s in [&empty, &gone] {
            assert_eq!(names(s), marked(&[("1", true)]));
            assert!(!s.library.roots[0].online);
            assert!(s.notices[0].contains("Giữ nguyên 1 bài"), "{:?}", s.notices);
            assert!(s.notices[0].contains("Nhạc"), "kèm đường dẫn");
        }
        // Trở lại: hết dấu và thẻ còn nguyên.
        rig.put("A/1.mp3", &tagged("Một"));
        let s = rig.run(LibraryCmd::Scan);
        assert!(s.library.roots[0].online && s.notices.is_empty());
        assert_eq!(names(&s), marked(&[("1", false)]));
    }

    #[test]
    fn unknown_or_different_drive_only_marks() {
        // (loại ổ lúc thêm, loại ổ và "không chắc" lúc quét, số sê-ri lúc quét)
        for (then, now, uncertain, serial) in [
            (DriveKind::Virtual, DriveKind::Virtual, false, 1),
            (DriveKind::Virtual, DriveKind::Local, false, 1),
            (DriveKind::Local, DriveKind::Virtual, false, 1),
            (DriveKind::Network, DriveKind::Virtual, true, 1),
            (DriveKind::Local, DriveKind::Local, false, 2),
            (DriveKind::Local, DriveKind::Network, false, 2),
        ] {
            let rig = Rig::new(then);
            rig.put("1.mp3", &tagged("Một"));
            rig.put("2.mp3", &tagged("Hai"));
            rig.add();
            rig.remove("1.mp3");
            rig.set_drive(now, uncertain);
            rig.serial.store(serial, Ordering::SeqCst);
            // Quét nhiều lần: lần đầu không được "học" ổ mới rồi gỡ ở lần sau.
            for i in 0..3 {
                let s = rig.run(LibraryCmd::Scan);
                assert_eq!(
                    names(&s),
                    marked(&[("1", true), ("2", false)]),
                    "{then:?} -> {now:?} {serial}, lần {i}"
                );
                assert!(s.removals.is_empty());
            }
            // Người dùng tự gỡ thì được, kể cả ở ổ ảo.
            let s = rig.handle().state();
            let gone = s.library.missing();
            let s = rig.run(LibraryCmd::RemoveMissing(gone));
            assert_eq!(names(&s), marked(&[("2", false)]));
        }
    }

    #[test]
    fn unreadable_folder_protects_only_its_own_tracks() {
        let dirs = HashSet::from(["A", "X\\Y"]);
        for (rel, want) in [
            ("A\\1.mp3", true),
            ("A\\CD1\\1.mp3", true),
            ("X\\Y\\1.mp3", true),
            ("X\\1.mp3", false),
            ("AB\\1.mp3", false),
            ("1.mp3", false),
        ] {
            assert_eq!(under_any(rel, &dirs), want, "{rel}");
        }
        assert!(under_any("1.mp3", &HashSet::from([""])));
    }

    #[test]
    fn large_removal_asks_first() {
        let rig = Rig::new(DriveKind::Local);
        for i in 0..40 {
            rig.put(&format!("{i:02}.mp3"), &tagged("x"));
        }
        rig.add();
        let delete = |r: std::ops::Range<usize>| {
            for i in r {
                rig.remove(format!("{i:02}.mp3"));
            }
        };
        // 20 bài: đúng mức, chưa cần hỏi. (Nửa thư mục cũng vậy.)
        delete(0..20);
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!((s.library.tracks.len(), s.removals.len()), (20, 0));

        for i in 40..60 {
            rig.put(&format!("{i:02}.mp3"), &tagged("x"));
        }
        assert_eq!(rig.run(LibraryCmd::Scan).library.tracks.len(), 40);
        delete(20..41);
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!((s.library.tracks.len(), s.removals.len()), (40, 1));
        let ask = s.removals[0].clone();
        assert_eq!((ask.ids.len(), ask.total), (21, 40));
        assert_eq!(s.library.missing().len(), 21);

        // Quét lại thì hỏi lại, không cộng dồn câu hỏi và không tự gỡ.
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!((s.library.tracks.len(), s.removals.len()), (40, 1));
        assert_ne!(s.removals[0].number, ask.number);

        // Đồng ý: file vừa trở lại thì giữ.
        rig.put("20.mp3", &tagged("x"));
        let s = rig.run(LibraryCmd::RemoveMissing(ask.ids));
        assert_eq!((s.library.tracks.len(), s.removals.len()), (20, 0));
        assert!(s.library.missing().is_empty());
    }

    #[test]
    fn many_tracks_but_under_half_of_the_folder_need_no_question() {
        let rig = Rig::new(DriveKind::Local);
        for i in 0..60 {
            rig.put(&format!("{i:02}.mp3"), &tagged("x"));
        }
        rig.add();
        for i in 0..30 {
            rig.remove(format!("{i:02}.mp3"));
        }
        let s = rig.run(LibraryCmd::Scan);
        assert_eq!((s.library.tracks.len(), s.removals.len()), (30, 0));
    }

    #[test]
    fn removing_missing_takes_only_the_given_marked_tracks() {
        let rig = Rig::new(DriveKind::Virtual);
        for i in 1..=4 {
            rig.put(&format!("{i}.mp3"), &tagged("x"));
        }
        rig.add();
        for i in [1, 2] {
            rig.remove(format!("{i}.mp3"));
        }
        let s = rig.run(LibraryCmd::Scan);
        let id = |n: &str| track(&s, n).id;
        // Bài 3 vẫn còn: có gửi nhầm cũng không bị gỡ. Bài 2 không được chọn thì để yên.
        let s = rig.run(LibraryCmd::RemoveMissing(vec![id("1.mp3"), id("3.mp3")]));
        assert_eq!(
            names(&s),
            marked(&[("2", true), ("3", false), ("4", false)])
        );
        // Gốc không tới được: gỡ được mọi bài đang bị đánh dấu.
        rig.remove(rig.music());
        let s = rig.run(LibraryCmd::Scan);
        let s = rig.run(LibraryCmd::RemoveMissing(s.library.missing()));
        assert!(s.library.tracks.is_empty() && s.library.roots.len() == 1);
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
        for p in [rig.music().join("a"), rig.music()] {
            let s = rig.run(LibraryCmd::AddRoot(p));
            assert_eq!(s.library.roots.len(), 1);
            assert!(s.notices[0].contains("lồng"), "{:?}", s.notices);
        }
        let s = rig.run(LibraryCmd::RemoveRoot(id));
        assert!(s.library.roots.is_empty() && s.library.tracks.is_empty());
        assert!(f.is_file());
    }

    #[test]
    fn adding_the_parent_folder_merges_after_asking() {
        for no_tags in [false, true] {
            let rig = Rig::new(DriveKind::Local);
            let album = |name| mp3(&id3(&[("TIT2", name), ("TALB", "Tuyển tập")]), 20);
            rig.put("CD01/01.mp3", &album("Một"));
            rig.put("CD02/01.mp3", &album("Hai"));
            rig.put("Khác/1.mp3", &tagged("Ba"));
            for cd in ["CD01", "CD02"] {
                rig.run(LibraryCmd::AddRoot(rig.music().join(cd)));
            }
            let s = rig.handle().state();
            assert_eq!((s.library.roots.len(), s.library.albums.len()), (2, 2));
            let mut ids: Vec<i64> = s.library.tracks.iter().map(|t| t.id).collect();
            rig.run(LibraryCmd::SetNoTags(s.library.roots[1].id, no_tags));
            rig.opens();

            // Chỉ hỏi, chưa đổi gì; hỏi lại không cộng dồn.
            rig.add();
            let s = rig.add();
            assert_eq!((s.library.roots.len(), s.merges.len()), (2, 1));
            assert_eq!(s.merges[0].inside.len(), 2);
            assert_eq!(s.merges[0].no_tags, no_tags);

            let s = rig.run(LibraryCmd::MergeRoots(rig.music()));
            assert!(s.merges.is_empty());
            let root = &s.library.roots[0];
            assert_eq!((s.library.roots.len(), &root.path), (1, &rig.music()));
            assert_eq!((root.no_tags, root.serial), (no_tags, Some(1)));
            // Thẻ cũ giữ nguyên, chỉ file chưa từng thấy mới được đọc.
            assert_eq!(rig.opens(), usize::from(!no_tags));
            let third = if no_tags { "1" } else { "Ba" };
            assert_eq!(titles(&s), ["Một", "Hai", third]);
            let mut now: Vec<i64> = s.library.tracks.iter().map(|t| t.id).collect();
            now.truncate(2);
            ids.sort_unstable();
            assert_eq!(now, ids);
            let disc = s.library.albums.iter().find(|a| a.title == "Tuyển tập");
            assert!(disc.is_some_and(|a| a.multi_disc && a.tracks.len() == 2));
            assert!(s.library.missing().is_empty());
            // Quét lại không sinh bài trùng.
            assert_eq!(rig.run(LibraryCmd::Scan).library.tracks.len(), 3);
        }
    }

    /// Màu của bìa album ở thư mục này: 'đ'ỏ, 'l'ục, 'x'anh; '-' là không có, '?' là chưa tìm.
    fn cover_color(rig: &Rig, s: &LibraryState, folder: &str) -> char {
        let want = rig.music().join(folder);
        let a = s.library.albums.iter().find(|a| a.folder == want);
        match &a.expect("có album").cover {
            Cover::Unknown => '?',
            Cover::None => '-',
            Cover::File(name) => {
                let bytes = fs::read(rig.tmp.path().join("covers").join(name)).expect("bìa");
                let img = image::load_from_memory(&bytes).expect("jpeg").to_rgb8();
                let p = img.get_pixel(5, 5).0;
                let max = p.iter().max().expect("3 màu");
                ['đ', 'l', 'x'][p.iter().position(|v| v == max).expect("có")]
            }
        }
    }
    const RED: [u8; 3] = [220, 10, 10];
    const GREEN: [u8; 3] = [10, 220, 10];
    const BLUE: [u8; 3] = [10, 10, 220];
    fn png(color: [u8; 3]) -> Vec<u8> {
        picture(image::ImageFormat::Png, 400, 400, color)
    }
    fn with_art(title: &str, art: &[(u8, Vec<u8>)]) -> Vec<u8> {
        mp3(&art_tag(title, art), 20)
    }
    /// Thẻ ID3v2.3 có tên bài và các ảnh (loại ảnh, dữ liệu).
    fn art_tag(title: &str, art: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut frames = Vec::new();
        let mut frame = |id: &[u8], body: Vec<u8>| {
            frames.extend(id);
            frames.extend((body.len() as u32).to_be_bytes());
            frames.extend([0, 0]);
            frames.extend(body);
        };
        frame(b"TIT2", [b"\x00", title.as_bytes()].concat());
        for (kind, data) in art {
            frame(
                b"APIC",
                [&b"\x00image/png\x00"[..], &[*kind, 0], data].concat(),
            );
        }
        let n = frames.len() as u32;
        let size = [21, 14, 7, 0].map(|s| (n >> s & 0x7F) as u8);
        [&b"ID3\x03\x00\x00"[..], &size, &frames].concat()
    }

    #[test]
    fn covers_follow_the_order_and_skip_broken_pictures() {
        let rig = Rig::new(DriveKind::Local);
        let plain = tagged("x");
        // Bìa trước của ảnh nhúng thắng mọi file, kể cả khi đứng sau ảnh khác.
        rig.put(
            "nhung/1.mp3",
            &with_art("x", &[(4, png(BLUE)), (3, png(RED))]),
        );
        rig.put("nhung/cover.jpg", &png(GREEN));
        // Ảnh nhúng hỏng: tới cover (hỏng nốt), rồi folder.
        rig.put("hong/1.mp3", &with_art("x", &[(3, b"rac".to_vec())]));
        rig.put("hong/Cover.JPG", b"rac");
        rig.put("hong/FOLDER.png", &png(GREEN));
        rig.put("hong/front.png", &png(RED));
        rig.put("front/1.mp3", &plain);
        rig.put("front/Front.jpeg", &png(BLUE));
        // Ảnh nằm ở thư mục đĩa.
        rig.put("bo/CD1/1.mp3", &plain);
        rig.put("bo/CD2/1.mp3", &plain);
        rig.put("bo/CD2/folder.jpg", &png(RED));
        rig.put("khong/1.mp3", &plain);
        rig.put("khong/back.jpg", &png(RED));
        rig.add();
        let s = rig.covers();
        let got = |s: &LibraryState| -> String {
            let dirs = ["nhung", "hong", "front", "bo", "khong"];
            dirs.map(|d| cover_color(&rig, s, d)).iter().collect()
        };
        assert_eq!(got(&s), "đlxđ-");
        assert!(s.notices.is_empty());
        rig.cover_reads();

        // Quét lại: không mở gì. Đổi file bìa hoặc xoá ảnh đã lưu: chỉ làm lại album đó.
        rig.run_covers(LibraryCmd::Scan);
        assert_eq!(rig.cover_reads(), 0);
        let before = rig.stored();
        rig.put(
            "front/Front.jpeg",
            &picture(image::ImageFormat::Png, 500, 500, GREEN),
        );
        let s = rig.run_covers(LibraryCmd::Scan);
        assert_eq!((got(&s).as_str(), rig.cover_reads()), ("đllđ-", 2));
        assert_ne!(rig.stored(), before, "tên mới, để không hiện nhầm ảnh cũ");
    }

    #[test]
    fn covers_come_from_dsf_and_dff_tags() {
        let rig = Rig::new(DriveKind::Local);
        // Bìa trước (loại 3) đứng sau một ảnh khác, và thắng cover.jpg cạnh nhạc.
        let tag = |c| art_tag("Có bìa", &[(4, png(BLUE)), (3, png(c))]);
        rig.put("dsf/1.dsf", &dsf(&tag(RED)));
        rig.put("dsf/cover.jpg", &png(BLUE));
        rig.put("dff/1.dff", &dff(&tag(GREEN)));
        rig.put("dff/cover.jpg", &png(BLUE));
        // Ảnh nhúng hỏng: dùng file cạnh nhạc.
        let bad = art_tag("Hỏng", &[(3, b"rac".to_vec())]);
        rig.put("hong-dsf/1.dsf", &dsf(&bad));
        rig.put("hong-dsf/cover.jpg", &png(GREEN));
        rig.put("hong-dff/1.dff", &dff(&bad));
        rig.put("hong-dff/cover.jpg", &png(RED));
        rig.add();
        let s = rig.covers();
        let got = ["dsf", "dff", "hong-dsf", "hong-dff"].map(|d| cover_color(&rig, &s, d));
        assert_eq!(got, ['đ', 'l', 'l', 'đ']);
        assert!(s.library.tracks.iter().all(|t| t.state == TagState::Read));
    }

    #[test]
    fn lost_cover_files_are_made_again() {
        let rig = Rig::new(DriveKind::Local);
        for d in ["A", "B"] {
            rig.put(&format!("{d}/1.mp3"), &tagged("x"));
            rig.put(&format!("{d}/cover.png"), &png(RED));
        }
        rig.add();
        let s = rig.covers();
        let name = |s: &LibraryState, i: usize| s.library.albums[i].cover.clone();
        let before = (s.version, name(&s, 0), rig.stored());
        let Cover::File(lost) = name(&s, 0) else {
            panic!("chưa có bìa")
        };
        fs::remove_file(rig.tmp.path().join("covers").join(&lost)).expect("xoá");
        rig.cover_reads();
        let s = rig.run_covers(LibraryCmd::Scan);
        // Tên cũ, nên giao diện nhận ra nhờ phiên bản mới. Album kia không phải làm lại.
        assert_eq!((name(&s, 0), rig.stored()), (before.1, before.2));
        assert!(s.version > before.0);
        assert_eq!(rig.cover_reads(), 2);

        // Mất cả thư mục covers.
        fs::remove_dir_all(rig.tmp.path().join("covers")).expect("xoá");
        rig.run_covers(LibraryCmd::Scan);
        assert_eq!(rig.stored().len(), 2);

        // "Không đọc thẻ": không mở file để làm lại, mà để người dùng bấm lấy bìa.
        let root = s.library.roots[0].id;
        rig.run_covers(LibraryCmd::SetNoTags(root, true));
        fs::remove_file(rig.tmp.path().join("covers").join(&lost)).expect("xoá");
        rig.cover_reads();
        let s = rig.run_covers(LibraryCmd::Scan);
        assert_eq!((name(&s, 0), rig.cover_reads()), (Cover::Unknown, 0));
        assert!(matches!(name(&s, 1), Cover::File(_)));
        let folder = s.library.tracks[s.library.albums[0].tracks[0]]
            .folder
            .clone();
        let s = rig.run_covers(LibraryCmd::ReadAlbum { root, folder });
        assert_eq!(name(&s, 0), Cover::File(lost));
    }

    #[test]
    fn covers_never_open_cloud_or_no_tag_folders_until_asked() {
        let rig = Rig::new(DriveKind::Virtual);
        rig.put("A/1.mp3", &with_art("x", &[(3, png(RED))]));
        rig.put("B/1.mp3", &tagged("x"));
        rig.put("B/cover.jpg", &png(GREEN));
        let s = rig.add();
        rig.run_covers(LibraryCmd::Scan);
        assert_eq!((rig.cover_reads(), rig.opens()), (0, 0));
        let read = |f: &str| LibraryCmd::ReadAlbum {
            root: s.library.roots[0].id,
            folder: f.into(),
        };
        let s = rig.run_covers(read("B"));
        assert_eq!(cover_color(&rig, &s, "B"), 'l');
        assert_eq!(cover_color(&rig, &s, "A"), '?');
        // Quét lại vẫn giữ bìa đã lấy và không mở thêm gì.
        rig.cover_reads();
        let s = rig.run_covers(LibraryCmd::Scan);
        assert_eq!((cover_color(&rig, &s, "B"), rig.cover_reads()), ('l', 0));
        let s = rig.run_covers(read("A"));
        assert_eq!(cover_color(&rig, &s, "A"), 'đ');
    }

    #[test]
    fn covers_yield_to_commands_and_can_be_cancelled() {
        let rig = Rig::new(DriveKind::Local);
        for i in 0..30 {
            rig.put(&format!("{i:02}/1.mp3"), &tagged("x"));
            rig.put(&format!("{i:02}/cover.png"), &png(RED));
        }
        rig.slow.store(15, Ordering::SeqCst);
        rig.add();
        // Danh sách đã đủ bài trước khi có bìa.
        let s = rig.wait(|s| s.covers.is_some_and(|(done, _)| done >= 2));
        assert_eq!((s.library.albums.len(), s.progress.is_none()), (30, true));
        // Lệnh khác chen vào ngay, rồi phần bìa làm tiếp.
        let id = s.library.roots[0].id;
        rig.run(LibraryCmd::Recheck(id));
        let s = rig.wait(|s| s.covers.is_some());
        assert!(s.covers.is_some_and(|(_, total)| total < 30));
        rig.handle().cancel();
        rig.covers();
        let made = rig.stored().len();
        assert!(made < 30, "{made}");
        // Lần quét sau làm nốt phần còn lại.
        rig.slow.store(0, Ordering::SeqCst);
        rig.cover_reads();
        rig.run_covers(LibraryCmd::Scan);
        assert_eq!(rig.stored().len(), 30);
        assert!(rig.cover_reads() <= 2 * (30 - made));
    }

    /// Đánh dấu file như chưa tải về (Windows cho đặt thuộc tính OFFLINE trên file thường).
    #[cfg(windows)]
    fn set_cloud(rig: &Rig, rel: &str, on: bool) {
        let done = std::process::Command::new("attrib")
            .arg(if on { "+O" } else { "-O" })
            .arg(rig.music().join(rel))
            .status()
            .expect("chạy attrib");
        assert!(done.success());
        assert_eq!(cloud_now(&rig.music().join(rel)), on);
    }

    #[cfg(windows)]
    #[test]
    fn cloud_pictures_are_not_opened_and_do_not_lose_the_cover() {
        let rig = Rig::new(DriveKind::Local);
        // Nhạc đã tải, chỉ ảnh bìa chưa tải.
        rig.put("A/1.mp3", &tagged("x"));
        rig.put("A/cover.png", &png(RED));
        rig.put("A/folder.png", &png(GREEN));
        set_cloud(&rig, "A/cover.png", true);
        rig.add();
        let s = rig.covers();
        // File nhạc và folder.png được mở, cover.png thì không.
        assert_eq!((cover_color(&rig, &s, "A"), rig.cover_reads()), ('l', 2));
        // Tải về rồi thì dùng ảnh ưu tiên hơn.
        set_cloud(&rig, "A/cover.png", false);
        let s = rig.run_covers(LibraryCmd::Scan);
        assert_eq!(cover_color(&rig, &s, "A"), 'đ');
        // Windows giải phóng chỗ: không mở lại, vẫn giữ bìa đã có.
        set_cloud(&rig, "A/cover.png", true);
        set_cloud(&rig, "A/1.mp3", true);
        rig.cover_reads();
        let s = rig.run_covers(LibraryCmd::Scan);
        assert_eq!((cover_color(&rig, &s, "A"), rig.cover_reads()), ('đ', 0));
    }

    #[test]
    fn turning_tag_reading_off_drops_waiting_covers() {
        let rig = Rig::new(DriveKind::Local);
        for i in 0..20 {
            rig.put(&format!("{i:02}/1.mp3"), &tagged("x"));
            rig.put(&format!("{i:02}/cover.png"), &png(RED));
        }
        rig.slow.store(15, Ordering::SeqCst);
        rig.add();
        let s = rig.wait(|s| s.covers.is_some_and(|(done, _)| done >= 1));
        rig.run(LibraryCmd::SetNoTags(s.library.roots[0].id, true));
        rig.covers();
        rig.cover_reads();
        thread::sleep(Duration::from_millis(60));
        assert_eq!(rig.cover_reads(), 0);
        assert!(rig.stored().len() < 20);
    }

    #[test]
    fn covers_of_removed_albums_are_cleaned_up() {
        let rig = Rig::new(DriveKind::Local);
        for d in ["A", "B", "C"] {
            rig.put(&format!("{d}/1.mp3"), &tagged("x"));
            rig.put(&format!("{d}/cover.png"), &png(RED));
        }
        let id = rig.add().library.roots[0].id;
        rig.covers();
        assert_eq!(rig.stored().len(), 3);
        rig.remove("A");
        rig.run_covers(LibraryCmd::Scan);
        assert_eq!(rig.stored().len(), 2);
        // Ổ rút: album chỉ mờ đi, bìa còn nguyên.
        let away = rig.tmp.path().join("cất");
        rig.rename(rig.music(), &away);
        let s = rig.run_covers(LibraryCmd::Scan);
        assert!(s.library.albums.iter().all(|a| a.gone));
        assert_eq!(rig.stored().len(), 2);
        rig.run_covers(LibraryCmd::RemoveRoot(id));
        assert_eq!(rig.stored().len(), 0);
        assert!(
            away.join("B/cover.png").is_file(),
            "ảnh của người dùng còn nguyên"
        );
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
    fn startup_scan_reads_only_changes_and_runs_once() {
        let mut rig = Rig::new(DriveKind::Local);
        rig.put("1.mp3", &tagged("Một"));
        rig.put("2.mp3", &tagged("Hai"));
        rig.add();
        rig.opens();
        rig.remove("1.mp3");
        rig.lib = None;
        rig.put("3.mp3", &tagged("Ba"));
        rig.start(vec![]);
        // Chưa có lệnh thì hiện ngay dữ liệu đã lưu, chưa quét gì.
        assert_eq!(titles(&rig.handle().state()), ["Một", "Hai"]);
        assert_eq!(rig.opens(), 0);
        let s = rig.run(LibraryCmd::StartupScan);
        assert_eq!((titles(&s), rig.opens()), (vec!["Hai", "Ba"], 1));
        // Đã quét rồi thì thôi, và báo của lần quét trước còn nguyên.
        rig.put("4.mp3", &tagged("Bốn"));
        let again = rig.run(LibraryCmd::StartupScan);
        assert_eq!(titles(&again), ["Hai", "Ba"]);
        assert!(!s.notices.is_empty() && again.notices == s.notices);
        assert_eq!(rig.run(LibraryCmd::Scan).library.tracks.len(), 3);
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

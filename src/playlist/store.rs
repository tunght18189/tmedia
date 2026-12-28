//! Playlist trên đĩa, ở luồng riêng. Mỗi playlist một file, tách hẳn khỏi `library.db`.
//!
//! ```text
//! playlists/pl-7.json                    playlist số 7
//! playlists/backup/pl-7.v3.json          bản của những lần chạy trước, giữ 3 bản mới nhất
//! playlists/backup/pl-7.deleted-12.json  playlist đã xoá, giữ 20 bản mới nhất của mọi playlist
//! ```
//!
//! Ghi lỗi thì việc đó còn nằm trong hàng chờ và được thử lại; [`Store::is_saved`] chỉ đúng khi mọi
//! thay đổi đã nằm trên đĩa.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::model::{Change, Playlist, PlaylistId, Song};
use crate::store::{self, SavedPath, with_suffix};

const VERSION: u32 = 1;
const KEEP_VERSIONS: usize = 3;
const KEEP_DELETED: usize = 20;
const RETRY: Duration = Duration::from_secs(5);
/// Lúc đóng app, chờ ghi nốt tối đa chừng này.
pub const LAST_WRITE: Duration = Duration::from_secs(5);

// ---------- nội dung ----------

#[derive(Serialize, Deserialize)]
struct ListJson {
    version: u32,
    name: String,
    songs: Vec<SongJson>,
}

/// Chỉ để biết file do bản nào tạo khi không đọc được phần còn lại.
#[derive(Deserialize)]
struct Head {
    version: u32,
}

#[derive(Serialize, Deserialize)]
struct SongJson {
    path: SavedPath,
    title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    artist: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    album: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ms: Option<u64>,
}

fn to_json(p: &Playlist) -> io::Result<Vec<u8>> {
    let songs = p.entries.iter().map(|e| SongJson {
        path: SavedPath::from(&*e.song.path),
        title: e.song.title.to_string(),
        artist: e.song.artist.to_string(),
        album: e.song.album.to_string(),
        ms: e.song.ms,
    });
    let json = ListJson {
        version: VERSION,
        name: p.name.clone(),
        songs: songs.collect(),
    };
    Ok(serde_json::to_vec(&json)?)
}

type Content = (String, Vec<Song>);

enum Bad {
    Newer,
    Broken,
}

fn parse(bytes: &[u8]) -> Result<Content, Bad> {
    match serde_json::from_slice::<ListJson>(bytes) {
        Ok(json) if json.version <= VERSION => {
            let songs = json.songs.into_iter().map(|s| Song {
                path: PathBuf::from(s.path).into(),
                title: s.title.into(),
                artist: s.artist.into(),
                album: s.album.into(),
                ms: s.ms,
            });
            Ok((json.name, songs.collect()))
        }
        _ if serde_json::from_slice::<Head>(bytes).is_ok_and(|h| h.version > VERSION) => {
            Err(Bad::Newer)
        }
        _ => Err(Bad::Broken),
    }
}

// ---------- tên file ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Name {
    Live(u64),
    Version { list: u64, no: u64 },
    Deleted { list: u64, no: u64 },
}

impl Name {
    fn file(self) -> String {
        match self {
            Self::Live(list) => format!("pl-{list}.json"),
            Self::Version { list, no } => format!("pl-{list}.v{no}.json"),
            Self::Deleted { list, no } => format!("pl-{list}.deleted-{no}.json"),
        }
    }

    /// Chỉ nhận đúng tên do TMedia đặt, từng ký tự: tên na ná là file của người khác.
    fn parse(name: &str) -> Option<Self> {
        let rest = name.strip_prefix("pl-")?.strip_suffix(".json")?;
        let parsed = match rest.split_once('.') {
            None => Self::Live(rest.parse().ok()?),
            Some((list, kind)) => {
                let list = list.parse().ok()?;
                if let Some(no) = kind.strip_prefix("deleted-") {
                    let no = no.parse().ok()?;
                    Self::Deleted { list, no }
                } else {
                    let no = kind.strip_prefix('v')?.parse().ok()?;
                    Self::Version { list, no }
                }
            }
        };
        (parsed.file() == name).then_some(parsed)
    }

    fn list(self) -> u64 {
        match self {
            Self::Live(list) | Self::Version { list, .. } | Self::Deleted { list, .. } => list,
        }
    }
}

/// Các file do TMedia đặt tên, nằm ngay trong `dir`. Chưa có thư mục thì trống.
fn names_in(dir: &Path) -> io::Result<Vec<Name>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(name) = entry.file_name().to_str().and_then(Name::parse)
        {
            names.push(name);
        }
    }
    Ok(names)
}

// ---------- đọc và ghi ----------

/// Mọi playlist đọc được lúc mở app.
#[derive(Debug, Default)]
pub struct Loaded {
    pub lists: Vec<(PlaylistId, String, Vec<Song>)>,
    /// Lớn hơn mọi số đã dùng.
    pub next: u64,
    /// Báo cho người dùng về từng file có vấn đề.
    pub notices: Vec<String>,
    /// Không được ghi gì, vì không biết đang có những playlist nào.
    pub blocked: Option<String>,
}

struct Disk {
    dir: PathBuf,
    backup: PathBuf,
    /// Các playlist không cần sao lưu nữa trong lần chạy này.
    backed_up: HashSet<u64>,
    /// Phiên bản đang nằm trên đĩa.
    on_disk: HashMap<u64, u64>,
}

impl Disk {
    fn new(dir: PathBuf) -> Self {
        Self {
            backup: dir.join("backup"),
            dir,
            backed_up: HashSet::new(),
            on_disk: HashMap::new(),
        }
    }

    fn live(&self, list: u64) -> PathBuf {
        self.dir.join(Name::Live(list).file())
    }

    /// `read_only`: không sửa gì trên đĩa, kể cả file hỏng.
    fn load(&self, read_only: bool) -> Loaded {
        let mut out = Loaded::default();
        let (live, backups) = match (names_in(&self.dir), names_in(&self.backup)) {
            (Ok(live), Ok(backups)) => (live, backups),
            (Err(e), _) | (_, Err(e)) => {
                let why =
                    format!("Không đọc được thư mục playlist ({e}): không sửa được playlist.");
                out.blocked = Some(why);
                return out;
            }
        };
        out.next = live
            .iter()
            .chain(&backups)
            .map(|n| n.list() + 1)
            .max()
            .unwrap_or(1);
        let mut lists: Vec<u64> = live
            .into_iter()
            .filter(|n| matches!(n, Name::Live(_)))
            .map(Name::list)
            .collect();
        lists.sort_unstable();
        for list in lists {
            let file = Name::Live(list).file();
            let content = match store::read(&self.live(list)) {
                Ok(Some(bytes)) => match parse(&bytes) {
                    Ok(content) => Some(content),
                    Err(Bad::Newer) => {
                        out.notices.push(format!(
                            "{file} do bản TMedia mới hơn lưu: không mở và không đụng tới."
                        ));
                        None
                    }
                    Err(Bad::Broken) => {
                        self.recover(list, &bytes, &backups, read_only, &mut out.notices)
                    }
                },
                Ok(None) => None,
                Err(e) => {
                    out.notices
                        .push(format!("Không đọc được playlist {file}: {e}"));
                    None
                }
            };
            if let Some((name, songs)) = content {
                out.lists.push((PlaylistId(list), name, songs));
            }
        }
        out
    }

    /// File hỏng: giữ lại thành `.bak`, dùng bản sao lưu mới nhất còn đọc được. Bản hỏng chỉ bị
    /// thay khi `.bak` đã nằm trên đĩa.
    fn recover(
        &self,
        list: u64,
        broken: &[u8],
        backups: &[Name],
        read_only: bool,
        notices: &mut Vec<String>,
    ) -> Option<Content> {
        let live = self.live(list);
        let file = Name::Live(list).file();
        let good = versions_of(backups, list).into_iter().rev().find_map(|no| {
            let path = self.backup.join(Name::Version { list, no }.file());
            let bytes = store::read(&path).ok()??;
            Some((parse(&bytes).ok()?, bytes))
        });
        let bak = with_suffix(&live, ".bak");
        let Some((content, bytes)) = good else {
            if !read_only {
                let _ = fs::rename(&live, bak);
            }
            notices.push(format!(
                "Playlist {file} bị hỏng và không có bản sao lưu; đã giữ lại thành {file}.bak."
            ));
            return None;
        };
        if !read_only && store::write_atomic(&bak, broken).is_ok() {
            let _ = store::write_atomic(&live, &bytes);
        }
        notices.push(format!(
            "Playlist \"{}\" bị hỏng: đang dùng bản sao lưu gần nhất, có thể thiếu các thay đổi mới. \
             File hỏng được giữ lại thành {file}.bak.",
            content.0
        ));
        Some(content)
    }

    fn apply(&mut self, change: &Change) -> io::Result<()> {
        let p = change.playlist();
        self.save(p)?;
        if let Change::Delete(_) = change {
            match self.delete(p.id.0) {
                // File đã bị xoá từ bên ngoài: vẫn để lại một bản trong `backup/`.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.on_disk.remove(&p.id.0);
                    self.save(p)?;
                    self.delete(p.id.0)?;
                }
                done => done?,
            }
        }
        Ok(())
    }

    fn save(&mut self, p: &Playlist) -> io::Result<()> {
        let list = p.id.0;
        if self.on_disk.get(&list) == Some(&p.version) {
            return Ok(());
        }
        let path = self.live(list);
        let bytes = to_json(p)?;
        fs::create_dir_all(&self.dir)?;
        match store::read(&path)? {
            // Playlist mới, hoặc vừa được lấy lại: không có gì của lần chạy trước để mất.
            None => {}
            Some(old) if old == bytes => {
                self.on_disk.insert(list, p.version);
                return Ok(());
            }
            // Không sao lưu được thì không ghi đè.
            Some(old) if !self.backed_up.contains(&list) => self.back_up(list, &old)?,
            Some(_) => {}
        }
        store::write_atomic(&path, &bytes)?;
        self.backed_up.insert(list);
        self.on_disk.insert(list, p.version);
        Ok(())
    }

    fn back_up(&mut self, list: u64, old: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.backup)?;
        let mut versions = versions_of(&names_in(&self.backup)?, list);
        let path = |no| self.backup.join(Name::Version { list, no }.file());
        let last = versions.last().copied();
        let same = last.is_some_and(|no| matches!(store::read(&path(no)), Ok(Some(b)) if b == old));
        if !same {
            let no = last.map_or(1, |n| n + 1);
            store::write_atomic(&path(no), old)?;
            versions.push(no);
        }
        // Dọn không được thì thừa vài bản cũ, không phải lỗi.
        let extra = versions.len().saturating_sub(KEEP_VERSIONS);
        for &no in &versions[..extra] {
            let _ = fs::remove_file(path(no));
        }
        self.backed_up.insert(list);
        Ok(())
    }

    /// Chuyển file vào `backup/`, rồi dọn các playlist đã xoá từ lâu.
    fn delete(&mut self, list: u64) -> io::Result<()> {
        fs::create_dir_all(&self.backup)?;
        let names = names_in(&self.backup)?;
        let mut deleted: Vec<(u64, u64)> = names
            .iter()
            .filter_map(|n| match *n {
                Name::Deleted { list, no } => Some((no, list)),
                _ => None,
            })
            .collect();
        deleted.sort_unstable();
        let no = deleted.last().map_or(1, |(n, _)| n + 1);
        fs::rename(
            self.live(list),
            self.backup.join(Name::Deleted { list, no }.file()),
        )?;
        self.on_disk.remove(&list);
        deleted.push((no, list));
        let extra = deleted.len().saturating_sub(KEEP_DELETED);
        for &(no, list) in &deleted[..extra] {
            let _ = fs::remove_file(self.backup.join(Name::Deleted { list, no }.file()));
            // Các bản cũ của playlist đó cũng hết người dùng, trừ khi nó đã được lấy lại.
            let again = deleted[extra..].iter().any(|(_, l)| *l == list);
            if !again && matches!(self.live(list).try_exists(), Ok(false)) {
                for no in versions_of(&names, list) {
                    let _ = fs::remove_file(self.backup.join(Name::Version { list, no }.file()));
                }
            }
        }
        Ok(())
    }
}

/// Số của các bản sao lưu của một playlist, cũ trước.
fn versions_of(names: &[Name], of: u64) -> Vec<u64> {
    let mut all: Vec<u64> = names
        .iter()
        .filter_map(|n| match *n {
            Name::Version { list, no } if list == of => Some(no),
            _ => None,
        })
        .collect();
    all.sort_unstable();
    all
}

// ---------- luồng ghi ----------

enum Msg {
    Change(Change),
    Retry,
}

#[derive(Default)]
struct State {
    loaded: Option<Loaded>,
    /// Số thay đổi đã nhận tính tới lúc mọi thứ đều nằm trên đĩa.
    saved: u64,
    error: Option<String>,
    /// Luồng ghi đã kết thúc.
    ended: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.lock());
        self.changed.notify_all();
    }
}

/// Báo luồng ghi đã kết thúc, kể cả khi nó panic.
struct Ended(Arc<Shared>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.update(|s| s.ended = true);
    }
}

pub struct Store {
    tx: Option<mpsc::Sender<Msg>>,
    shared: Arc<Shared>,
    /// Số thay đổi đã gửi.
    sent: u64,
    /// [`LAST_WRITE`]; test đặt dài hơn để không phụ thuộc tốc độ máy.
    pub last_write: Duration,
}

impl Store {
    pub fn spawn(dir: PathBuf, read_only: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let ended = Ended(shared.clone());
        let spawned = thread::Builder::new()
            .name("tmedia-playlist".into())
            .spawn(move || run(Disk::new(dir), read_only, rx, &ended.0));
        if let Err(e) = spawned {
            shared.lock().error = Some(e.to_string());
        }
        Self {
            tx: Some(tx),
            shared,
            sent: 0,
            last_write: LAST_WRITE,
        }
    }

    /// Kết quả đọc lúc mở app, một lần.
    pub fn take_loaded(&self) -> Option<Loaded> {
        let mut s = self.shared.lock();
        let died = || Loaded {
            blocked: Some("Luồng đọc playlist đã dừng: không sửa được playlist.".into()),
            ..Default::default()
        };
        s.loaded.take().or_else(|| s.ended.then(died))
    }

    pub fn send(&mut self, change: Change) {
        self.sent += 1;
        // Luồng đã chết thì `is_saved` mãi sai và `error` nói lý do.
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Change(change));
        }
    }

    /// Thử ghi lại ngay những gì đang lỗi.
    pub fn retry(&self) {
        // Lỗi cũ hết hiệu lực, để `wait_saved` chờ kết quả của lần thử này.
        self.shared.lock().error = None;
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Retry);
        }
    }

    pub fn is_saved(&self) -> bool {
        self.shared.lock().saved == self.sent
    }

    /// Vì sao còn thay đổi chưa ghi được.
    pub fn error(&self) -> Option<String> {
        let s = self.shared.lock();
        let died = || "luồng ghi playlist đã dừng bất ngờ".to_string();
        let lost = s.ended && s.saved != self.sent;
        s.error.clone().or_else(|| lost.then(died))
    }

    /// Chờ mọi thay đổi xuống đĩa, tối đa `limit`. Có lỗi thì thôi chờ. Trả [`Self::is_saved`].
    pub fn wait_saved(&self, limit: Duration) -> bool {
        let waiting = |s: &mut State| s.saved != self.sent && s.error.is_none() && !s.ended;
        let guard = self.shared.lock();
        let done = self
            .shared
            .changed
            .wait_timeout_while(guard, limit, waiting);
        done.unwrap_or_else(|e| e.into_inner()).0.saved == self.sent
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.finish();
    }
}

impl Store {
    /// Ghi nốt những gì chưa ghi rồi thôi hẳn. Đĩa treo thì thôi, không giữ app lại mãi.
    pub fn finish(&mut self) {
        self.tx = None;
        let guard = self.shared.lock();
        let waiting = |s: &mut State| !s.ended && s.saved != self.sent;
        let _ = self
            .shared
            .changed
            .wait_timeout_while(guard, self.last_write, waiting);
    }
}

fn run(mut disk: Disk, read_only: bool, rx: mpsc::Receiver<Msg>, shared: &Shared) {
    let loaded = disk.load(read_only);
    let read_only = read_only || loaded.blocked.is_some();
    shared.update(|s| s.loaded = Some(loaded));
    let mut received = 0;
    // Chỉ thay đổi mới nhất của mỗi playlist.
    let mut pending: BTreeMap<PlaylistId, Change> = BTreeMap::new();
    let mut closing = false;
    while !closing {
        let mut next = if pending.is_empty() {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(RETRY)
        };
        loop {
            match next {
                Ok(Msg::Change(c)) => {
                    received += 1;
                    if !read_only {
                        pending.insert(c.playlist().id, c);
                    }
                }
                Ok(Msg::Retry) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    closing = true;
                    break;
                }
            }
            next = rx.try_recv().map_err(|e| match e {
                mpsc::TryRecvError::Empty => RecvTimeoutError::Timeout,
                mpsc::TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
            });
        }
        let mut error = None;
        pending.retain(|_, change| match disk.apply(change) {
            Ok(()) => false,
            Err(e) => {
                let name = &change.playlist().name;
                error.get_or_insert(format!("Chưa lưu được playlist \"{name}\": {e}"));
                true
            }
        });
        shared.update(|s| {
            if pending.is_empty() {
                s.saved = received;
            }
            s.error = error;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::{PlaylistCmd, Playlists};
    use super::*;
    use crate::library::model::Library;
    use std::time::Instant;

    struct Desk {
        temp: tempfile::TempDir,
        lists: Playlists,
        store: Store,
        notices: Vec<String>,
    }

    fn open(temp: tempfile::TempDir) -> Desk {
        let mut store = Store::spawn(temp.path().join("playlists"), false);
        assert_eq!(store.last_write, Duration::from_secs(5), "app thật");
        store.last_write = Duration::from_secs(60);
        let loaded = wait_loaded(&store);
        assert_eq!(loaded.blocked, None);
        Desk {
            temp,
            lists: Playlists::new(loaded.lists, loaded.next),
            store,
            notices: loaded.notices,
        }
    }

    fn wait_loaded(store: &Store) -> Loaded {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(l) = store.take_loaded() {
                return l;
            }
            assert!(Instant::now() < end, "quá lâu");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn songs(names: &str) -> Vec<Song> {
        let lib = Library::default();
        let one = |n: &str| Song::find(&lib, Path::new(&format!("D:\\Nhạc\\{n}.flac")));
        names.split_whitespace().map(one).collect()
    }

    impl Desk {
        fn new() -> Self {
            open(tempfile::tempdir().expect("tempdir"))
        }
        fn dir(&self) -> PathBuf {
            self.temp.path().join("playlists")
        }
        /// Sửa mà không chờ ghi.
        fn send(&mut self, cmd: PlaylistCmd) -> PlaylistId {
            let id = self.lists.apply(cmd).expect("có đổi");
            for c in self.lists.take_changes() {
                self.store.send(c);
            }
            id
        }
        fn edit(&mut self, cmd: PlaylistCmd) -> PlaylistId {
            let id = self.send(cmd);
            assert!(
                self.store.wait_saved(Duration::from_secs(20)),
                "{:?}",
                self.store.error()
            );
            id
        }
        fn create(&mut self, name: &str, list: &str) -> PlaylistId {
            self.edit(PlaylistCmd::Create {
                name: name.into(),
                songs: songs(list),
            })
        }
        /// Đóng app rồi mở lại.
        fn restart(self) -> Self {
            let Self { temp, store, .. } = self;
            drop(store);
            open(temp)
        }
        fn look(&self) -> Vec<(String, String)> {
            let titles = |p: &Playlist| {
                let t: Vec<&str> = p.entries.iter().map(|e| &*e.song.title).collect();
                t.join(" ")
            };
            let all = self.lists.lists().iter();
            all.map(|p| (p.name.clone(), titles(p))).collect()
        }
        fn backups(&self) -> Vec<String> {
            let Ok(dir) = fs::read_dir(self.dir().join("backup")) else {
                return Vec::new();
            };
            let mut names: Vec<String> = dir
                .map(|e| e.expect("mục").file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    #[test]
    fn lists_survive_a_restart_with_repeats_and_order() {
        let mut d = Desk::new();
        let a = d.create("Nhạc Trịnh", "x y x z");
        d.create("Trống", "");
        let mut song = songs("k").remove(0);
        song.artist = "Khánh Ly".into();
        song.album = "Sơn Ca 7".into();
        song.ms = Some(252_000);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let odd = std::ffi::OsString::from_wide(&[0x44, 0x3A, 0x5C, 0xD83D, 0x2E]);
            song.path = PathBuf::from(odd).into();
        }
        d.edit(PlaylistCmd::Add(a, vec![song.clone()]));
        let d = d.restart();
        assert_eq!(
            d.look(),
            [pair("Nhạc Trịnh", "x y x z k"), pair("Trống", "")]
        );
        assert_eq!(d.lists.get(a).expect("có").entries[4].song, song);
        assert!(d.notices.is_empty());
    }

    /// File của bản đã phát hành phải đọc được mãi: đừng sửa chuỗi này, thêm chuỗi mới.
    #[test]
    fn files_of_version_1_are_still_read() {
        let json = r#"{"version":1,"name":"Nhạc Trịnh","songs":[{"path":"D:\\Nhạc\\a.dsf","title":"Diễm xưa","artist":"Khánh Ly","album":"Sơn Ca 7","ms":252000},{"path":"b.flac","title":"b"}]}"#;
        let Ok((name, songs)) = parse(json.as_bytes()) else {
            panic!("không đọc được");
        };
        let mut lists = Playlists::default();
        let id = lists
            .apply(PlaylistCmd::Create { name, songs })
            .expect("tạo");
        let again = to_json(lists.get(id).expect("có")).expect("ghi");
        assert_eq!(String::from_utf8(again).expect("utf-8"), json);
    }

    #[test]
    fn closing_right_after_an_edit_keeps_it() {
        let mut d = Desk::new();
        let a = d.create("A", "x");
        for n in 0..50 {
            d.send(PlaylistCmd::Add(a, songs(&format!("b{n}"))));
        }
        d.send(PlaylistCmd::Rename(a, "B".into()));
        let want = d.look();
        // `restart` bỏ `Store` ngay, không chờ trước.
        assert_eq!(d.restart().look(), want);
    }

    #[test]
    fn backs_up_once_per_run_and_keeps_three() {
        let mut d = Desk::new();
        let a = d.create("A", "x");
        d.edit(PlaylistCmd::Add(a, songs("y")));
        assert!(d.backups().is_empty(), "chưa có gì của lần chạy trước");
        for run in 1..=5 {
            d = d.restart();
            let before = fs::read(d.dir().join("pl-1.json")).expect("đọc");
            for _ in 0..3 {
                d.edit(PlaylistCmd::Add(a, songs("z")));
            }
            let newest = d.dir().join("backup").join(format!("pl-1.v{run}.json"));
            assert_eq!(fs::read(newest).expect("đọc"), before, "lần chạy {run}");
        }
        assert_eq!(
            d.backups(),
            ["pl-1.v3.json", "pl-1.v4.json", "pl-1.v5.json"]
        );
        // Mở app mà không sửa thì không sao lưu.
        assert_eq!(d.restart().backups().len(), 3);
    }

    #[test]
    fn deleted_lists_are_kept_and_only_our_files_are_cleaned() {
        let mut d = Desk::new();
        let ids: Vec<PlaylistId> = (0..KEEP_DELETED + 2)
            .map(|n| d.create(&format!("L{n}"), "x"))
            .collect();
        d = d.restart();
        d.edit(PlaylistCmd::Add(ids[0], songs("y")));
        let backup = d.dir().join("backup");
        // Tên na ná, thư mục, và file trong thư mục con: không bao giờ bị xoá.
        let foreign = [
            "pl-1.deleted-0x.json",
            "pl-01.deleted-0.json",
            "ghi chú.json",
            "PL-1.deleted-0.json",
        ];
        for name in foreign {
            fs::write(backup.join(name), "của tôi").expect("ghi");
        }
        fs::create_dir(backup.join("pl-9.deleted-0.json")).expect("mkdir");
        for &id in &ids {
            d.edit(PlaylistCmd::Delete(id));
        }
        let names = d.backups();
        let ours = |n: &&String| matches!(Name::parse(n), Some(Name::Deleted { no, .. }) if no > 0);
        assert_eq!(names.iter().filter(ours).count(), KEEP_DELETED);
        assert!(
            !names.iter().any(|n| n.starts_with("pl-1.v")),
            "bản cũ đi theo: {names:?}"
        );
        for name in foreign {
            assert!(names.iter().any(|n| n == name), "{name}");
        }
        assert!(backup.join("pl-9.deleted-0.json").is_dir());
        let left: Vec<_> = names_in(&d.dir()).expect("liệt kê");
        assert!(left.is_empty(), "{left:?}");
        // Playlist mới không dùng lại số cũ.
        let mut d = d.restart();
        assert!(d.create("mới", "") > ids[ids.len() - 1]);
    }

    #[test]
    fn undoing_a_delete_puts_the_file_back() {
        let mut d = Desk::new();
        let a = d.create("A", "x y x");
        let b = d.create("B", "p");
        d.send(PlaylistCmd::Remove(
            a,
            vec![d.lists.get(a).expect("có").entries[1].id],
        ));
        d.edit(PlaylistCmd::Delete(a));
        assert_eq!(d.look(), [pair("B", "p")]);
        d.edit(PlaylistCmd::Add(b, songs("q")));
        d.edit(PlaylistCmd::Undo(a));
        d.edit(PlaylistCmd::Undo(a));
        // File bị xoá từ bên ngoài thì xoá playlist vẫn xong, và vẫn lấy lại được.
        fs::remove_file(d.dir().join("pl-1.json")).expect("xoá");
        d.edit(PlaylistCmd::Delete(a));
        assert_eq!(d.backups(), ["pl-1.deleted-1.json", "pl-1.deleted-2.json"]);
        d.edit(PlaylistCmd::Undo(a));
        assert_eq!(d.restart().look(), [pair("A", "x y x"), pair("B", "p q")]);
    }

    #[test]
    fn a_broken_file_falls_back_to_its_backup_and_spares_the_others() {
        let mut d = Desk::new();
        let a = d.create("A", "x");
        d.create("B", "b");
        d.create("C", "c");
        d = d.restart();
        d.edit(PlaylistCmd::Add(a, songs("y")));
        d = d.restart();
        d.edit(PlaylistCmd::Add(a, songs("z")));
        let dir = d.dir();
        fs::write(dir.join("pl-1.json"), "{\"version\":1,\"na").expect("ghi");
        fs::write(dir.join("pl-2.json"), [0; 40]).expect("ghi");
        // Bản sao lưu mới nhất cũng hỏng: dùng bản trước đó.
        fs::write(dir.join("backup").join("pl-1.v2.json"), "").expect("ghi");
        let d = d.restart();
        assert_eq!(d.look(), [pair("A", "x"), pair("C", "c")]);
        assert_eq!(d.notices.len(), 2, "{:?}", d.notices);
        assert!(dir.join("pl-1.json.bak").exists() && dir.join("pl-2.json.bak").exists());
        let d = d.restart();
        assert_eq!(d.look(), [pair("A", "x"), pair("C", "c")]);
        assert!(d.notices.is_empty(), "chỉ báo một lần");
    }

    #[test]
    fn a_newer_or_unreadable_file_is_left_alone() {
        let mut d = Desk::new();
        d.create("A", "x");
        let dir = d.dir();
        let newer = "{\"version\":2,\"bai\":[]}";
        fs::write(dir.join("pl-7.json"), newer).expect("ghi");
        let mut d = d.restart();
        assert_eq!(d.look(), [pair("A", "x")]);
        assert!(d.notices[0].contains("mới hơn"));
        assert_eq!(d.create("B", "y"), PlaylistId(8), "không đè lên số 7");
        assert_eq!(
            fs::read_to_string(dir.join("pl-7.json")).expect("đọc"),
            newer
        );
    }

    #[test]
    fn read_only_changes_nothing_on_disk() {
        let mut d = Desk::new();
        let a = d.create("A", "x");
        d.create("B", "y");
        let dir = d.dir();
        fs::write(dir.join("pl-2.json"), "hỏng").expect("ghi");
        let list = |dir: &Path| {
            let mut v: Vec<_> = fs::read_dir(dir)
                .expect("liệt kê")
                .map(|e| e.expect("mục").path())
                .map(|p| (p.clone(), fs::read(p).ok()))
                .collect();
            v.sort();
            v
        };
        let before = list(&dir);
        let mut second = Store::spawn(dir.clone(), true);
        assert_eq!(wait_loaded(&second).lists.len(), 1);
        d.lists.apply(PlaylistCmd::Delete(a));
        for c in d.lists.take_changes() {
            second.send(c);
        }
        drop(second);
        assert_eq!(list(&dir), before);
    }

    #[test]
    fn a_failed_write_is_reported_kept_and_retried() {
        let mut d = Desk::new();
        let a = d.create("A", "x");
        let b = d.create("B", "y");
        // Thư mục trùng tên file tạm: không ghi được playlist A.
        let blocker = d.dir().join("pl-1.json.tmp");
        fs::create_dir(&blocker).expect("mkdir");
        d.send(PlaylistCmd::Add(a, songs("z")));
        assert!(!d.store.wait_saved(Duration::from_secs(20)));
        let e = d.store.error().expect("có báo");
        assert!(e.contains("\"A\""), "{e}");
        // Playlist khác vẫn được ghi trong lúc đó.
        d.send(PlaylistCmd::Add(b, songs("w")));
        d.store.wait_saved(Duration::from_millis(200));
        assert!(!d.store.is_saved());
        fs::remove_dir(&blocker).expect("rmdir");
        d.store.retry();
        let end = Instant::now() + Duration::from_secs(20);
        while !d.store.is_saved() {
            assert!(Instant::now() < end, "quá lâu");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(d.store.error(), None);
        assert_eq!(d.restart().look(), [pair("A", "x z"), pair("B", "y w")]);
    }

    #[test]
    fn no_backup_means_no_overwrite() {
        let mut d = Desk::new();
        let a = d.create("A", "x");
        d = d.restart();
        let file = d.dir().join("pl-1.json");
        let before = fs::read(&file).expect("đọc");
        fs::write(d.dir().join("backup"), "chắn chỗ").expect("ghi");
        d.send(PlaylistCmd::Add(a, songs("y")));
        assert!(!d.store.wait_saved(Duration::from_secs(20)));
        assert_eq!(fs::read(&file).expect("đọc"), before);
        fs::remove_file(d.dir().join("backup")).expect("xoá");
        assert_eq!(
            d.restart().look(),
            [pair("A", "x y")],
            "đóng app thì thử lần cuối"
        );
    }

    #[test]
    fn an_unreadable_folder_blocks_editing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("playlists");
        fs::write(&dir, "không phải thư mục").expect("ghi");
        let store = Store::spawn(dir.clone(), false);
        assert!(wait_loaded(&store).blocked.is_some());
        drop(store);
        assert!(dir.is_file());
    }

    #[test]
    fn names_round_trip_and_nothing_else_is_ours() {
        for n in [
            Name::Live(0),
            Name::Version { list: 3, no: 12 },
            Name::Deleted { list: 3, no: 1 },
        ] {
            assert_eq!(Name::parse(&n.file()), Some(n));
        }
        for s in [
            "pl-.json",
            "pl-+1.json",
            "pl-1.json.bak",
            "pl-1.v.json",
            "pl-1.v1.x.json",
            "a.json",
            "pl-1.v01.json",
        ] {
            assert_eq!(Name::parse(s), None, "{s}");
        }
    }
}

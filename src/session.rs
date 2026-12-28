//! Nhớ phiên: danh sách đang phát, bài và chỗ đang nghe qua các lần mở app.
//!
//! `session.json` giữ cả phiên và chỉ được ghi khi danh sách đổi: 10.000 bài nặng khoảng 1 MB.
//! `session-pos.json` chỉ giữ bài và vị trí, ghi khi đang phát. Hai file mang chung một số danh
//! sách; số không khớp thì vị trí đó thuộc về danh sách khác, bỏ qua.
//!
//! Ghi ở luồng riêng, không ở `ui()`: eframe không vẽ khi cửa sổ thu nhỏ, mà nghe nhạc thường thu
//! nhỏ. [`Keeper`] quyết định ghi gì và lúc nào; nó không đụng đĩa hay đồng hồ.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::engine::player::{
    Cursor, PlayState, PlayerStatus, Repeat, SavedList, SavedQueue, Session, Spot,
};
use crate::store::{self, SavedPath, with_suffix};

/// Phiên bản định dạng của `session.json`.
const VERSION: u32 = 1;

const TICK: Duration = Duration::from_secs(1);
/// Danh sách đổi thì chờ chừng này rồi mới ghi, để một loạt sửa liên tiếp chỉ ghi một lần.
const LIST_DELAY: Duration = Duration::from_secs(2);
/// Đang phát đều thì ghi vị trí thưa như vậy.
const PLACE_EVERY: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(10);
/// Vị trí lệch quá chừng này giây so với đồng hồ là đã tua.
const JUMP_SECS: f64 = 2.0;
/// Đóng app thì chờ lần ghi cuối không quá chừng này.
pub const LAST_WRITE: Duration = Duration::from_secs(2);

// ---------- file ----------

/// Nơi lưu phiên.
#[derive(Clone, Debug)]
pub struct Files {
    pub session: PathBuf,
    pub place: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct SessionJson {
    version: u32,
    list: u64,
    #[serde(with = "RepeatJson")]
    repeat: Repeat,
    queue: ListJson,
    previous: Option<ListJson>,
    spot: Option<SpotValue>,
}

/// Chỉ để biết file do bản nào tạo khi không đọc được phần còn lại.
#[derive(Deserialize)]
struct Head {
    version: u32,
}

#[derive(Serialize, Deserialize)]
struct PlaceJson {
    list: u64,
    #[serde(with = "CursorJson")]
    cursor: Cursor,
    spot: Option<SpotValue>,
}

#[derive(Serialize, Deserialize)]
struct ListJson {
    paths: Vec<SavedPath>,
    order: Option<Vec<usize>>,
    #[serde(with = "CursorJson")]
    cursor: Cursor,
}

// Khai lại ở đây để đổi tên trong engine không lặng lẽ đổi định dạng file: lệch thì không biên dịch.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Repeat", rename_all = "snake_case")]
enum RepeatJson {
    Off,
    One,
    All,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Cursor", rename_all = "snake_case")]
enum CursorJson {
    At(usize),
    Gap(usize),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Spot")]
struct SpotJson {
    frame: u64,
    rate: u32,
    total: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct SpotValue(#[serde(with = "SpotJson")] Spot);

impl From<&SavedList> for ListJson {
    fn from(l: &SavedList) -> Self {
        Self {
            paths: l.paths.iter().map(|p| SavedPath::from(&**p)).collect(),
            order: l.order.clone(),
            cursor: l.cursor,
        }
    }
}

impl From<ListJson> for SavedList {
    fn from(l: ListJson) -> Self {
        let paths = l.paths.into_iter().map(|p| PathBuf::from(p).into());
        Self {
            paths: paths.collect(),
            order: l.order,
            cursor: l.cursor,
        }
    }
}

/// Phiên đọc được lúc mở app.
#[derive(Debug, Default)]
pub struct Loaded {
    pub session: Session,
    /// Báo nhẹ cho người dùng.
    pub notice: Option<String>,
    /// `None`: lần chạy này không được ghi phiên, vì sẽ đè mất một phiên còn dùng được.
    list: Option<ListNo>,
}

/// Các số danh sách đọc được lúc mở app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ListNo {
    /// Số lớn nhất ở hai file: số mới phải lớn hơn.
    last: u64,
    /// Số trong `session.json`. `None`: không có file dùng được.
    on_disk: Option<u64>,
}

pub fn load(files: &Files) -> Loaded {
    let place = store::read(&files.place).ok().flatten();
    let place: Option<PlaceJson> = place.and_then(|b| serde_json::from_slice(&b).ok());
    // Số mới phải khác cả số trong file vị trí còn sót lại.
    let last = place.as_ref().map_or(0, |p| p.list);
    let no_file = ListNo {
        last,
        on_disk: None,
    };
    let untouched = |why: String| Loaded {
        notice: Some(format!("{why} Lần chạy này không lưu phiên.")),
        ..Default::default()
    };
    let bytes = match store::read(&files.session) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Loaded {
                list: Some(no_file),
                ..Default::default()
            };
        }
        Err(e) => return untouched(format!("Không đọc được phiên trước ({e}).")),
    };
    let json = match serde_json::from_slice::<SessionJson>(&bytes) {
        Ok(json) if json.version <= VERSION => json,
        _ if serde_json::from_slice::<Head>(&bytes).is_ok_and(|h| h.version > VERSION) => {
            return untouched("Phiên trước do bản TMedia mới hơn lưu.".into());
        }
        _ => {
            let _ = fs::rename(&files.session, with_suffix(&files.session, ".bak"));
            return Loaded {
                notice: Some(
                    "File phiên trước bị hỏng nên không khôi phục được; đã giữ lại thành \
                     session.json.bak."
                        .into(),
                ),
                list: Some(no_file),
                ..Default::default()
            };
        }
    };
    let list = json.list;
    let mut session = Session {
        queue: SavedQueue {
            list: json.queue.into(),
            previous: json.previous.map(Into::into),
            repeat: json.repeat,
        },
        spot: json.spot.map(|s| s.0),
    };
    if let Some(p) = place.filter(|p| p.list == list) {
        session.queue.list.cursor = p.cursor;
        session.spot = p.spot.map(|s| s.0);
    }
    Loaded {
        session,
        notice: None,
        list: Some(ListNo {
            last: last.max(list),
            on_disk: Some(list),
        }),
    }
}

/// Một lần ghi.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Change {
    /// Danh sách đổi: ghi lại cả phiên.
    Session { list: u64, session: Session },
    /// Chỉ bài hoặc vị trí đổi.
    Place {
        list: u64,
        cursor: Cursor,
        spot: Option<Spot>,
    },
}

impl Files {
    fn write(&self, change: &Change) -> io::Result<()> {
        let (path, json) = match change {
            Change::Session { list, session } => {
                let q = &session.queue;
                let json = SessionJson {
                    version: VERSION,
                    list: *list,
                    repeat: q.repeat,
                    queue: (&q.list).into(),
                    previous: q.previous.as_ref().map(Into::into),
                    spot: session.spot.map(SpotValue),
                };
                (&self.session, serde_json::to_vec(&json)?)
            }
            Change::Place { list, cursor, spot } => {
                let json = PlaceJson {
                    list: *list,
                    cursor: *cursor,
                    spot: spot.map(SpotValue),
                };
                (&self.place, serde_json::to_vec(&json)?)
            }
        };
        store::write_atomic(path, &json)
    }
}

// ---------- ghi gì, lúc nào ----------

struct Keeper {
    /// Những gì đang có trên đĩa.
    saved: Session,
    list: ListNo,
    /// Bản của hàng đợi đã so với đĩa.
    version: Option<u64>,
    /// Danh sách khác với trên đĩa từ lúc nào.
    changed: Option<Instant>,
    /// Bài và vị trí ở nhịp trước.
    last: Option<(Instant, Cursor, Option<Spot>)>,
    /// Lần ghi được gần nhất.
    wrote: Option<Instant>,
    /// Lần ghi vừa rồi lỗi: lúc nào thử lại và câu báo cho người dùng.
    failed: Option<(Instant, String)>,
}

/// Hai hàng đợi như nhau, không kể đang đứng ở bài nào.
fn same_list(a: &SavedQueue, b: &SavedQueue) -> bool {
    a.repeat == b.repeat
        && a.list.order == b.list.order
        && a.list.paths == b.list.paths
        && a.previous == b.previous
}

impl Keeper {
    /// `saved` vừa đọc từ đĩa nên coi như đã ghi: mở rồi đóng app thì không ghi gì.
    fn new(saved: Session, list: ListNo) -> Self {
        Self {
            saved,
            list,
            version: None,
            changed: None,
            last: None,
            wrote: None,
            failed: None,
        }
    }

    /// Gọi mỗi nhịp, trả việc phải ghi ngay. `closing`: app đang đóng, không chờ thêm.
    fn next(&mut self, now: Instant, s: &PlayerStatus, closing: bool) -> Option<Change> {
        // Chưa dựng lại phiên cũ thì hàng đợi trống không phải do người dùng xoá.
        if !s.restored {
            return None;
        }
        let q = &s.queue;
        if self.version.replace(q.version) != Some(q.version) {
            if same_list(&q.to_saved(), &self.saved.queue) {
                self.changed = None;
            } else {
                self.changed.get_or_insert(now);
            }
        }
        // Bài đang nghe đã bị xoá khỏi danh sách thì vị trí của nó không thuộc về bài nào.
        let spot = q.current.and(s.spot()).filter(|p| *p != Spot::START);
        let steady = self.steady(now, s.state, q.cursor, spot);
        if self.changed.is_none() && (q.cursor, spot) == self.saved_place() {
            self.failed = None;
            return None;
        }
        let since = |t: Instant| now.duration_since(t);
        let due = match (&self.failed, self.changed) {
            (Some((again, _)), _) => now >= *again,
            (None, Some(t)) => since(t) >= LIST_DELAY,
            (None, None) => !steady || self.wrote.is_none_or(|t| since(t) >= PLACE_EVERY),
        };
        if !due && !closing {
            return None;
        }
        // Vị trí phải mang đúng số đang nằm trong `session.json`, nếu không lần mở sau sẽ bỏ qua
        // nó. File vị trí còn sót lại mang số lớn hơn thì phải ghi lại cả phiên với số mới trước.
        Some(match self.list.on_disk {
            Some(list) if self.changed.is_none() && list == self.list.last => Change::Place {
                list,
                cursor: q.cursor,
                spot,
            },
            _ => Change::Session {
                list: self.list.last.wrapping_add(1),
                session: Session {
                    queue: q.to_saved(),
                    spot,
                },
            },
        })
    }

    fn saved_place(&self) -> (Cursor, Option<Spot>) {
        (self.saved.queue.list.cursor, self.saved.spot)
    }

    /// Vẫn đang phát đều từ nhịp trước: không đổi bài, không tua, không tạm dừng.
    fn steady(
        &mut self,
        now: Instant,
        state: PlayState,
        cursor: Cursor,
        spot: Option<Spot>,
    ) -> bool {
        let Some((then, old_cursor, old)) = self.last.replace((now, cursor, spot)) else {
            return false;
        };
        let jumped = match (old, spot) {
            (Some(a), Some(b)) => {
                let expected = now.duration_since(then).as_secs_f64();
                (b.secs() - a.secs() - expected).abs() > JUMP_SECS
            }
            _ => false,
        };
        state == PlayState::Playing && cursor == old_cursor && !jumped
    }

    /// Kết quả của việc vừa nhận từ [`Self::next`].
    fn done(&mut self, now: Instant, change: Change, result: io::Result<()>) {
        if let Err(e) = result {
            self.failed = Some((now + RETRY, format!("Chưa lưu được phiên: {e}")));
            return;
        }
        self.failed = None;
        self.wrote = Some(now);
        match change {
            Change::Session { list, session } => {
                self.list = ListNo {
                    last: list,
                    on_disk: Some(list),
                };
                self.saved = session;
                self.changed = None;
            }
            Change::Place { cursor, spot, .. } => {
                self.saved.queue.list.cursor = cursor;
                self.saved.spot = spot;
            }
        }
    }
}

// ---------- luồng ghi ----------

/// Luồng lưu phiên. Bỏ đi thì ghi lần cuối như [`Self::finish`].
pub struct Saver {
    stop: Option<mpsc::Sender<()>>,
    finished: mpsc::Receiver<()>,
    error: Arc<Mutex<Option<String>>>,
    /// [`LAST_WRITE`]; test đặt dài hơn để không phụ thuộc tốc độ máy.
    pub last_write: Duration,
}

fn lock(error: &Mutex<Option<String>>) -> MutexGuard<'_, Option<String>> {
    error.lock().unwrap_or_else(|e| e.into_inner())
}

impl Saver {
    /// `None`: lần chạy này không được ghi phiên. `status` được gọi mỗi giây một lần.
    pub fn spawn(
        files: Files,
        loaded: &Loaded,
        status: impl Fn() -> PlayerStatus + Send + 'static,
    ) -> Option<Self> {
        let mut keeper = Keeper::new(loaded.session.clone(), loaded.list?);
        let (stop, stopped) = mpsc::channel();
        let (finish, finished) = mpsc::channel();
        let error = Arc::new(Mutex::new(None));
        let shown = error.clone();
        let spawned = thread::Builder::new()
            .name("tmedia-session".into())
            .spawn(move || {
                loop {
                    let closing = stopped.recv_timeout(TICK) != Err(RecvTimeoutError::Timeout);
                    if let Some(change) = keeper.next(Instant::now(), &status(), closing) {
                        let result = files.write(&change);
                        keeper.done(Instant::now(), change, result);
                    }
                    *lock(&shown) = keeper.failed.as_ref().map(|(_, e)| e.clone());
                    if closing {
                        break;
                    }
                }
                let _ = finish.send(());
            });
        if let Err(e) = spawned {
            *lock(&error) = Some(format!("Không lưu được phiên: {e}"));
        }
        Some(Self {
            stop: Some(stop),
            finished,
            error,
            last_write: LAST_WRITE,
        })
    }

    /// Lần ghi vừa rồi lỗi: câu báo cho người dùng.
    pub fn error(&self) -> Option<String> {
        lock(&self.error).clone()
    }

    /// Ghi nốt những gì chưa ghi. Đĩa treo thì thôi, không giữ cửa sổ lại.
    pub fn finish(&mut self) {
        if self.stop.take().is_some() {
            let _ = self.finished.recv_timeout(self.last_write);
        }
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::player::testing::{Rng, random_seed};
    use crate::engine::player::{ItemId, Queue};
    use std::ffi::OsStr;
    use std::path::Path;

    const RATE: u32 = 44_100;

    fn files(dir: &tempfile::TempDir) -> Files {
        Files {
            session: dir.path().join("session.json"),
            place: dir.path().join("session-pos.json"),
        }
    }

    fn list(names: &[&str], order: Option<&[usize]>, cursor: Cursor) -> SavedList {
        SavedList {
            paths: names.iter().map(|n| Path::new(n).into()).collect(),
            order: order.map(<[usize]>::to_vec),
            cursor,
        }
    }

    fn at(secs: u64) -> Option<Spot> {
        Some(Spot {
            frame: secs * u64::from(RATE) + 7,
            rate: RATE,
            total: Some(300 * u64::from(RATE)),
        })
    }

    /// Đang nghe dở bài thứ ba, trộn bài, có bài trùng và có danh sách trước.
    fn sample() -> Session {
        Session {
            queue: SavedQueue {
                list: list(
                    &[r"D:\Nhạc\Diễm xưa.dsf", "b.flac", "c.dff", "b.flac"],
                    Some(&[2, 0, 3, 1]),
                    Cursor::At(2),
                ),
                previous: Some(list(&["cu-1.wav", "cu-2.wav"], None, Cursor::At(1))),
                repeat: Repeat::All,
            },
            spot: at(83),
        }
    }

    /// App giả: hàng đợi thật, còn trạng thái phát và đồng hồ do test đặt.
    struct App {
        queue: Queue,
        state: PlayState,
        spot: Option<Spot>,
        restored: bool,
        now: Instant,
        keeper: Keeper,
    }

    impl App {
        /// Mở app khi trên đĩa đang có `s`, và dựng lại phiên như player làm.
        fn launch(s: &Session, list: u64) -> Self {
            Self::launch_from(
                s,
                ListNo {
                    last: list,
                    on_disk: Some(list),
                },
            )
        }

        fn launch_from(s: &Session, list: ListNo) -> Self {
            let mut queue = Queue::new(1);
            queue.load(s.queue.clone());
            Self {
                spot: queue.current().map(|_| s.spot.unwrap_or(Spot::START)),
                queue,
                state: PlayState::Paused,
                restored: true,
                now: Instant::now(),
                keeper: Keeper::new(s.clone(), list),
            }
        }

        fn status(&self) -> PlayerStatus {
            PlayerStatus {
                queue: Arc::new(self.queue.snapshot()),
                state: self.state,
                resume: self.spot,
                restored: self.restored,
                ..Default::default()
            }
        }

        /// Phiên phải được lưu nếu app đóng lúc này.
        fn session(&self) -> Session {
            let current = self.queue.current();
            Session {
                queue: self.queue.snapshot().to_saved(),
                spot: current.and(self.spot).filter(|s| *s != Spot::START),
            }
        }

        /// Một giây trôi qua, trả việc `Keeper` đòi ghi.
        fn ask(&mut self) -> Option<Change> {
            self.now += TICK;
            if self.state == PlayState::Playing
                && let Some(s) = &mut self.spot
            {
                s.frame += u64::from(s.rate);
            }
            self.keeper.next(self.now, &self.status(), false)
        }

        /// Như [`Self::ask`], và ghi được ngay.
        fn tick(&mut self) -> Option<Change> {
            let change = self.ask()?;
            self.keeper.done(self.now, change.clone(), Ok(()));
            Some(change)
        }

        fn close(&mut self) -> Option<Change> {
            self.keeper.next(self.now, &self.status(), true)
        }

        fn ids(&self) -> Vec<ItemId> {
            self.queue.snapshot().items.iter().map(|x| x.id).collect()
        }

        fn add(&mut self, name: &str) {
            self.queue.append(vec![name.into()]);
        }
    }

    fn is_place(c: &Option<Change>) -> bool {
        matches!(c, Some(Change::Place { .. }))
    }

    fn is_session(c: &Option<Change>) -> bool {
        matches!(c, Some(Change::Session { .. }))
    }

    // ---------- file ----------

    #[test]
    fn session_survives_the_disk() {
        let mut odd = sample();
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let name = std::ffi::OsString::from_wide(&[0x61, 0xD83D, 0x2E, 0x66]);
            odd.queue.list.paths[1] = Path::new(&name).into();
        }
        odd.queue.list.cursor = Cursor::Gap(4);
        odd.spot = None;
        odd.queue.repeat = Repeat::One;
        let bare = Session {
            queue: SavedQueue {
                list: list(&["a.wav"], None, Cursor::At(0)),
                ..Default::default()
            },
            spot: Some(Spot {
                frame: u64::MAX,
                rate: 352_800,
                total: None,
            }),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        for (n, session) in [sample(), odd, bare, Session::default()]
            .into_iter()
            .enumerate()
        {
            let change = Change::Session {
                list: n as u64,
                session: session.clone(),
            };
            files.write(&change).expect("ghi");
            let back = load(&files);
            assert_eq!(back.session, session);
            let list = back.list.expect("được ghi");
            assert_eq!((back.notice, list.on_disk), (None, Some(n as u64)));
        }
    }

    /// File của bản đã phát hành phải đọc được mãi: đừng sửa hai chuỗi này, thêm chuỗi mới.
    #[test]
    fn files_of_version_1_are_still_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let json = r#"{"version":1,"list":41,"repeat":"all","queue":{"paths":["D:\\Nhạc\\Diễm xưa.dsf","b.flac","c.dff","b.flac"],"order":[2,0,3,1],"cursor":{"at":2}},"previous":{"paths":["cu-1.wav","cu-2.wav"],"order":null,"cursor":{"at":1}},"spot":{"frame":3660307,"rate":44100,"total":13230000}}"#;
        fs::write(&files.session, json).expect("ghi");
        assert_eq!(load(&files).session, sample());
        fs::write(
            &files.place,
            r#"{"list":41,"cursor":{"gap":4},"spot":null}"#,
        )
        .expect("ghi");
        let s = load(&files).session;
        assert_eq!((s.queue.list.cursor, s.spot), (Cursor::Gap(4), None));
        // Ghi lại ra đúng từng byte.
        let change = Change::Session {
            list: 41,
            session: sample(),
        };
        files.write(&change).expect("ghi");
        let again = fs::read_to_string(&files.session).expect("đọc");
        assert_eq!(again, json);
    }

    #[test]
    fn place_file_is_used_only_for_its_own_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let first = load(&files).list.expect("được ghi");
        assert_eq!((first.last, first.on_disk), (0, None), "lần đầu mở app");
        let place = |list, secs| Change::Place {
            list,
            cursor: Cursor::At(0),
            spot: at(secs),
        };
        files.write(&place(9, 10)).expect("ghi");
        assert_eq!(load(&files).session, Session::default());
        for (session_list, place_list, used) in [(3, 3, true), (3, 2, false), (3, 9, false)] {
            let change = Change::Session {
                list: session_list,
                session: sample(),
            };
            files.write(&change).expect("ghi");
            files.write(&place(place_list, 10)).expect("ghi");
            let l = load(&files);
            let mut want = sample();
            if used {
                want.queue.list.cursor = Cursor::At(0);
                want.spot = at(10);
            }
            assert_eq!(l.session, want, "{session_list} {place_list}");
            assert!(
                l.list
                    .is_some_and(|n| n.last >= place_list.max(session_list)),
                "số kế tiếp không được trùng file vị trí còn sót"
            );
        }
        // File vị trí hỏng: dùng chỗ ghi kèm danh sách.
        fs::write(&files.place, "{\"list\":3,").expect("ghi");
        assert_eq!(load(&files).session, sample());
    }

    /// File vị trí còn sót mang số lớn hơn `session.json`: vị trí ghi trong lần chạy này vẫn phải
    /// đọc lại được, dù app bị tắt ngang sau bất cứ lần ghi nào.
    #[test]
    fn a_place_file_ahead_of_the_session_does_not_swallow_later_places() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let old = Change::Session {
            list: 3,
            session: sample(),
        };
        files.write(&old).expect("ghi");
        let stray = Change::Place {
            list: 9,
            cursor: Cursor::At(0),
            spot: at(10),
        };
        files.write(&stray).expect("ghi");
        let before = fs::read(&files.session).expect("đọc");

        let loaded = load(&files);
        assert_eq!(loaded.session, sample());
        let mut app = App::launch_from(&loaded.session, loaded.list.expect("được ghi"));
        for _ in 0..20 {
            assert_eq!(app.tick(), None, "chưa bấm gì thì chưa ghi");
        }
        assert_eq!(app.close(), None);
        assert_eq!(fs::read(&files.session).expect("đọc"), before);

        app.state = PlayState::Playing;
        let mut writes = Vec::new();
        for _ in 0..40 {
            if let Some(change) = app.tick() {
                files.write(&change).expect("ghi");
                assert_eq!(load(&files).session, app.session(), "{change:?}");
                writes.push(Some(change));
            }
        }
        assert!(
            matches!(&writes[0], Some(Change::Session { list: 10, session }) if session.spot.is_some()),
            "{:?}",
            writes[0]
        );
        assert!(writes.len() > 2 && writes[1..].iter().all(is_place));
    }

    #[test]
    fn broken_session_is_kept_aside_and_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let change = Change::Session {
            list: 1,
            session: sample(),
        };
        files.write(&change).expect("ghi");
        let good = fs::read(&files.session).expect("đọc");
        let backup = dir.path().join("session.json.bak");
        // App bị tắt giữa lúc ghi không gây ra được file cắt cụt, nhưng đĩa hỏng thì có.
        let cut = (0..good.len()).step_by(9).map(|n| good[..n].to_vec());
        let zeros = vec![0; good.len()];
        for bytes in cut.chain([zeros, b"[]".to_vec(), b"{\"version\":1}".to_vec()]) {
            fs::write(&files.session, &bytes).expect("ghi");
            let l = load(&files);
            assert_eq!(l.session, Session::default());
            assert!(l.notice.is_some_and(|t| t.contains("session.json.bak")));
            assert!(l.list.is_some(), "phiên mới vẫn được lưu");
            assert!(!files.session.exists());
            assert_eq!(fs::read(&backup).expect("đọc"), bytes);
        }
    }

    #[test]
    fn session_of_a_newer_version_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let mut same_shape: serde_json::Value = {
            let change = Change::Session {
                list: 1,
                session: sample(),
            };
            files.write(&change).expect("ghi");
            serde_json::from_slice(&fs::read(&files.session).expect("đọc")).expect("json")
        };
        same_shape["version"] = 2.into();
        for text in [
            r#"{"version":2,"danh_sach":[]}"#.to_string(),
            same_shape.to_string(),
        ] {
            fs::write(&files.session, &text).expect("ghi");
            let l = load(&files);
            assert_eq!(l.session, Session::default());
            assert!(l.notice.as_ref().is_some_and(|t| t.contains("mới hơn")));
            assert!(
                Saver::spawn(files.clone(), &l, PlayerStatus::default).is_none(),
                "không được ghi đè"
            );
            assert_eq!(fs::read_to_string(&files.session).expect("đọc"), text);
        }
        assert_eq!(fs::read_dir(dir.path()).expect("liệt kê").count(), 1);
    }

    #[test]
    fn unreadable_session_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        // Thư mục trùng tên: có đó mà không đọc được.
        fs::create_dir(&files.session).expect("mkdir");
        let l = load(&files);
        assert!(l.notice.is_some());
        assert!(Saver::spawn(files, &l, PlayerStatus::default).is_none());
    }

    // ---------- lúc nào ghi ----------

    /// Mở rồi đóng mà không bấm gì: không ghi, nên phiên trên đĩa còn nguyên từng byte.
    #[test]
    fn opening_and_closing_writes_nothing() {
        let mut stopped = sample();
        stopped.queue.list.cursor = Cursor::Gap(1);
        stopped.spot = None;
        let mut from_start = sample();
        from_start.spot = None;
        for s in [sample(), stopped, from_start, Session::default()] {
            let mut app = App::launch(&s, 1);
            assert_eq!(app.session(), s);
            for _ in 0..100 {
                assert_eq!(app.tick(), None);
            }
            assert_eq!(app.close(), None);
        }
    }

    #[test]
    fn nothing_is_written_before_the_session_is_back() {
        let mut app = App::launch(&sample(), 1);
        app.queue = Queue::new(1);
        app.spot = None;
        app.restored = false;
        assert_eq!(app.tick(), None);
        assert_eq!(app.close(), None, "đóng ngay khi vừa mở");
        app.restored = true;
        assert!(
            is_session(&app.close()),
            "còn sau đó thì trống là do người dùng"
        );
    }

    #[test]
    fn a_burst_of_edits_is_written_once() {
        let mut app = App::launch(&sample(), 5);
        app.tick();
        let mut writes = Vec::new();
        for n in 0..3 {
            app.add(&format!("moi-{n}"));
            writes.extend(app.tick());
        }
        for _ in 0..30 {
            writes.extend(app.tick());
        }
        let want = Change::Session {
            list: 6,
            session: app.session(),
        };
        assert_eq!(writes, [want], "một lần ghi gồm cả ba lần sửa");

        // Sửa không ngừng cũng không được hoãn mãi.
        let mut writes = 0;
        for n in 0..30 {
            app.add(&format!("nua-{n}"));
            writes += usize::from(app.tick().is_some());
        }
        assert!((8..=15).contains(&writes), "{writes}");
    }

    #[test]
    fn undoing_a_change_in_time_writes_nothing() {
        let mut s = sample();
        s.queue.list.order = None;
        let mut app = App::launch(&s, 1);
        app.queue.set_repeat(Repeat::One);
        app.queue.set_shuffle(true);
        assert_eq!(app.tick(), None);
        app.queue.set_repeat(Repeat::All);
        app.queue.set_shuffle(false);
        for _ in 0..10 {
            assert_eq!(app.tick(), None);
        }
        assert_eq!(app.close(), None);
    }

    #[test]
    fn every_kind_of_list_change_is_saved() {
        type Edit = fn(&mut App);
        let edits: [(&str, Edit); 8] = [
            ("thêm bài", |a| a.add("moi")),
            ("xoá bài", |a| a.queue.remove(&a.ids()[..1])),
            ("dời bài", |a| {
                let ids = a.ids();
                a.queue.move_before(&ids[..1], None);
            }),
            ("đổi lặp", |a| a.queue.set_repeat(Repeat::Off)),
            ("tắt trộn", |a| a.queue.set_shuffle(false)),
            ("thay danh sách", |a| {
                a.queue.replace(vec!["x".into()], Some(0));
            }),
            ("lấy lại danh sách trước", |a| {
                assert!(a.queue.restore());
            }),
            ("xoá hết", |a| a.queue.clear()),
        ];
        for (name, edit) in edits {
            let mut app = App::launch(&sample(), 1);
            edit(&mut app);
            app.spot = None;
            let writes: Vec<Change> = (0..10).filter_map(|_| app.tick()).collect();
            let want = Change::Session {
                list: 2,
                session: app.session(),
            };
            assert_eq!(writes, [want], "{name}");
        }
    }

    #[test]
    fn playing_writes_the_place_every_ten_seconds_and_pausing_once() {
        let mut app = App::launch(&sample(), 4);
        app.state = PlayState::Playing;
        let writes: Vec<bool> = (0..60).map(|_| is_place(&app.tick())).collect();
        assert!(writes[0], "bắt đầu phát");
        let count = writes.iter().filter(|w| **w).count();
        assert_eq!(count, 6, "mỗi 10 giây một lần: {writes:?}");

        app.state = PlayState::Paused;
        let paused = app.tick();
        assert_eq!(
            paused,
            Some(Change::Place {
                list: 4,
                cursor: Cursor::At(2),
                spot: app.spot
            })
        );
        for _ in 0..100 {
            assert_eq!(app.tick(), None, "không đổi gì thì không ghi");
        }
        assert_eq!(app.close(), None);
    }

    #[test]
    fn seeking_or_changing_track_is_saved_at_the_next_tick() {
        type Act = fn(&mut App);
        let acts: [(&str, Act); 5] = [
            ("tua tới", |a| a.spot = at(200)),
            ("tua về", |a| a.spot = at(0)),
            ("bài kế", |a| {
                assert!(a.queue.advance(false));
                a.spot = at(0);
            }),
            ("bài kế đang mở", |a| {
                assert!(a.queue.advance(false));
                a.spot = None;
            }),
            ("bài trước", |a| {
                assert!(a.queue.back());
                a.spot = at(0);
            }),
        ];
        for (name, act) in acts {
            let mut app = App::launch(&sample(), 1);
            app.state = PlayState::Playing;
            assert!(is_place(&app.tick()));
            assert_eq!(app.tick(), None);
            act(&mut app);
            assert!(is_place(&app.tick()), "{name}");
            assert_eq!(app.tick(), None, "{name}: chỉ một lần");
        }
    }

    /// Bài đang phát bị xoá khỏi danh sách vẫn phát nốt, nhưng vị trí của nó không được gán cho
    /// bài nào khác.
    #[test]
    fn a_removed_track_does_not_leave_its_place_behind() {
        let mut app = App::launch(&sample(), 1);
        app.state = PlayState::Playing;
        app.tick();
        let current = app.queue.current().expect("đang có bài");
        app.queue.remove(&[current]);
        for _ in 0..5 {
            if let Some(Change::Session { session, .. }) = app.tick() {
                assert_eq!(session.spot, None);
                assert_eq!(session.queue.list.cursor, Cursor::Gap(2));
            }
        }
        for _ in 0..30 {
            assert_eq!(app.tick(), None, "vị trí vẫn chạy nhưng không có gì để lưu");
        }
    }

    #[test]
    fn a_failed_write_is_reported_and_retried_later() {
        let mut app = App::launch(&sample(), 1);
        app.add("moi");
        let full = || io::Error::other("đầy đĩa");
        let mut asked = Vec::new();
        for n in 0..25 {
            if let Some(change) = app.ask() {
                app.keeper.done(app.now, change, Err(full()));
                asked.push(n);
            }
        }
        assert_eq!(asked, [2, 12, 22], "không thử dồn dập");
        let (_, shown) = app.keeper.failed.as_ref().expect("có báo");
        assert!(shown.contains("đầy đĩa"), "{shown}");
        assert!(
            is_session(&app.close()),
            "đóng app thì thử ngay lần cuối, không chờ"
        );
        for _ in 0..10 {
            app.tick();
        }
        assert!(app.keeper.failed.is_none(), "ghi được thì thôi báo");
        assert_eq!(app.close(), None);

        // Không còn gì để ghi thì cũng thôi báo.
        app.queue.set_repeat(Repeat::One);
        while app.keeper.failed.is_none() {
            if let Some(change) = app.ask() {
                app.keeper.done(app.now, change, Err(full()));
            }
        }
        app.queue.set_repeat(Repeat::All);
        assert_eq!(app.tick(), None);
        assert!(app.keeper.failed.is_none());
    }

    /// File phiên bị sửa tay: hàng đợi tự chữa, rồi bản đã chữa được ghi lại và đứng yên.
    #[test]
    fn nonsense_in_the_file_is_repaired_once() {
        let mut s = sample();
        s.queue.list.order = Some(vec![0, 0, 9, 1]);
        s.queue.list.cursor = Cursor::At(usize::MAX);
        let mut app = App::launch(&s, 1);
        let writes: Vec<Change> = (0..10).filter_map(|_| app.tick()).collect();
        assert_eq!(writes.len(), 1);
        let fixed = app.session();
        assert_eq!(fixed.queue.list.paths, s.queue.list.paths, "không mất bài");
        let mut app = App::launch(&fixed, 2);
        assert_eq!(app.close(), None);
    }

    /// Dùng app lung tung, đĩa lúc được lúc lỗi, app bị tắt ngang bất cứ lúc nào: phiên đọc lại
    /// luôn là phiên của lần ghi được gần nhất; đóng đàng hoàng thì y như lúc đóng.
    #[test]
    fn random_use_never_leaves_a_wrong_session() {
        let mut rng = Rng::new(random_seed());
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let mut names = 0;
        for _ in 0..25 {
            let loaded = load(&files);
            assert_eq!(loaded.notice, None);
            let list = loaded.list.expect("được ghi");
            let mut on_disk = loaded.session;
            let mut app = App::launch_from(&on_disk, list);
            assert_eq!(app.close(), None, "vừa mở đã đóng");
            for _ in 0..60 {
                let ids = app.ids();
                let pick = |rng: &mut Rng| ids.get(rng.below(ids.len())).copied();
                match rng.below(18) {
                    0 => app.queue.append(
                        (0..rng.below(4))
                            .map(|_| {
                                names += 1;
                                format!("bai-{}", names % 40).into()
                            })
                            .collect(),
                    ),
                    1 => {
                        names += 1;
                        let paths = vec![format!("a-{names}").into(), "b".into(), "b".into()];
                        app.queue.replace(paths, Some(rng.below(4)));
                        app.spot = None;
                    }
                    2 => app.queue.remove(&Vec::from_iter(pick(&mut rng))),
                    3 => {
                        let ids = Vec::from_iter(pick(&mut rng));
                        app.queue.move_before(&ids, pick(&mut rng));
                    }
                    4 => {
                        app.queue.restore();
                    }
                    5 => app.queue.set_shuffle(rng.below(2) == 0),
                    6 => app
                        .queue
                        .set_repeat([Repeat::Off, Repeat::One, Repeat::All][rng.below(3)]),
                    7 if rng.below(4) == 0 => app.queue.clear(),
                    8 => {
                        app.queue.advance(false);
                        app.spot = Some(Spot::START);
                    }
                    9 => {
                        app.queue.back();
                        app.spot = None;
                    }
                    10 => app.spot = at(rng.below(300) as u64),
                    11 => app.state = PlayState::Playing,
                    12 => app.state = PlayState::Paused,
                    13 => app.now += TICK * rng.below(20) as u32,
                    _ => {}
                }
                if let Some(change) = app.ask() {
                    let ok = rng.below(6) != 0;
                    let result = if ok {
                        files.write(&change)
                    } else {
                        Err(io::Error::other("đầy đĩa"))
                    };
                    app.keeper.done(app.now, change, result);
                    if ok {
                        on_disk = app.session();
                    }
                    assert_eq!(load(&files).session, on_disk);
                }
            }
            if rng.below(3) > 0 {
                if let Some(change) = app.close() {
                    files.write(&change).expect("ghi");
                }
                on_disk = app.session();
            }
            assert_eq!(load(&files).session, on_disk);
        }
    }

    // ---------- luồng ghi ----------

    fn shared(app: &App) -> (Arc<Mutex<PlayerStatus>>, impl Fn() -> PlayerStatus + use<>) {
        let status = Arc::new(Mutex::new(app.status()));
        let reader = status.clone();
        (status, move || reader.lock().expect("khoá").clone())
    }

    #[test]
    fn last_write_happens_before_finish_returns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let loaded = load(&files);
        let mut app = App::launch(&loaded.session, 0);
        let (status, reader) = shared(&app);
        let mut saver = Saver::spawn(files.clone(), &loaded, reader).expect("được ghi");
        assert_eq!(saver.last_write, Duration::from_secs(2), "app thật");
        saver.last_write = Duration::from_secs(60);
        app.add("moi");
        *status.lock().expect("khoá") = app.status();
        saver.finish();
        assert_eq!(load(&files).session, app.session());
        assert_eq!(saver.error(), None);
        saver.finish();
    }

    /// App bị tắt ngang thì không có lần ghi cuối: luồng phải tự ghi trong lúc chạy.
    #[test]
    fn the_thread_saves_without_waiting_for_the_app_to_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let loaded = load(&files);
        let mut app = App::launch(&loaded.session, 0);
        app.add("moi");
        let (_status, reader) = shared(&app);
        let saver = Saver::spawn(files.clone(), &loaded, reader).expect("được ghi");
        let deadline = Instant::now() + Duration::from_secs(30);
        while load(&files).session != app.session() {
            assert!(Instant::now() < deadline, "quá lâu");
            thread::sleep(Duration::from_millis(50));
        }
        let names = fs::read_dir(dir.path()).expect("liệt kê");
        let names: Vec<_> = names.map(|e| e.expect("mục").file_name()).collect();
        assert_eq!(names, [OsStr::new("session.json")], "không còn file tạm");
        drop(saver);
    }

    #[test]
    fn write_errors_reach_the_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = files(&dir);
        let loaded = load(&files);
        let mut app = App::launch(&loaded.session, 0);
        app.add("moi");
        let (_status, reader) = shared(&app);
        fs::create_dir(dir.path().join("session.json.tmp")).expect("mkdir");
        let mut saver = Saver::spawn(files, &loaded, reader).expect("được ghi");
        saver.last_write = Duration::from_secs(60);
        saver.finish();
        assert!(saver.error().is_some_and(|e| e.starts_with("Chưa lưu")));
    }
}

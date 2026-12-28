//! Bảng điều khiển nhạc của Windows (System Media Transport Controls) và phím media.
//!
//! Một luồng riêng chép trạng thái player sang bảng; nút bấm và lệnh tua đi thẳng vào hàng lệnh của
//! player qua [`Remote`]. Không qua `ui()`: eframe không gọi nó khi cửa sổ thu nhỏ. Không mở file
//! nhạc nào: tên lấy từ thư viện hoặc tên file, bìa lấy từ `covers/`. Lỗi ở đây chỉ làm mất bảng này,
//! app vẫn phát bình thường.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::engine::player::{ItemId, PlayState, PlayerStatus, Remote};
use crate::library::model::{Cover, Library};
use crate::library::worker::LibraryState;
use crate::playlist::model::Song;

const TICK: Duration = Duration::from_millis(250);
/// Đang phát đều thì báo vị trí thưa như Microsoft khuyên; ở giữa Windows tự tính.
const PLACE_EVERY: Duration = Duration::from_secs(5);
/// Vị trí lệch quá chừng này giây so với lần báo trước là đã tua.
const JUMP_SECS: f64 = 1.0;
/// Đóng app thì chờ gỡ khỏi bảng không quá chừng này.
const LAST_CALL: Duration = Duration::from_secs(1);
/// Ảnh trong `covers/` chỉ vài chục KB; to hơn hẳn thì không phải do TMedia tạo.
const MAX_COVER: u64 = 2 * 1024 * 1024;

/// Những gì bảng đang hiện, trừ vị trí.
#[derive(Clone, Debug, PartialEq)]
struct Panel {
    state: PlayState,
    /// Bài mà lệnh tua sẽ áp vào. `None`: bài đang nghe đã bị xoá khỏi danh sách.
    item: Option<ItemId>,
    path: PathBuf,
    title: String,
    artist: String,
    album: String,
    /// Tên file trong `covers/`.
    cover: Option<String>,
    /// Độ dài tính bằng giây. `None`: chưa biết, hoặc không có `item`; bảng không hiện thanh tua.
    length: Option<f64>,
    can_next: bool,
}

impl Panel {
    /// `None`: chưa có bài nào thì không hiện trong bảng.
    fn of(s: &PlayerStatus, library: &Library) -> Option<Self> {
        let path = s.path.clone()?;
        let song = Song::find(library, &path);
        Some(Self {
            state: s.state,
            item: s.queue.current,
            title: song.title.to_string(),
            artist: song.artist.to_string(),
            album: song.album.to_string(),
            cover: match library.cover_at(&path) {
                Some(Cover::File(name)) => Some(name.clone()),
                _ => None,
            },
            length: s
                .duration_secs()
                .filter(|d| *d > 0.0 && s.queue.current.is_some()),
            can_next: !s.queue.items.is_empty(),
            path,
        })
    }

    /// Cùng một bài với cùng thông tin: không cần gửi lại tên và bìa.
    fn same_track(&self, other: &Self) -> bool {
        let text = |p: &Self| (p.title.clone(), p.artist.clone(), p.album.clone());
        self.path == other.path && text(self) == text(other) && self.cover == other.cover
    }
}

/// Lần báo vị trí gần nhất.
#[derive(Clone, Copy, Debug)]
struct Place {
    at: Instant,
    secs: f64,
}

impl Place {
    /// Có phải báo lại không, khi mọi thứ khác không đổi.
    fn is_due(&self, now: Instant, secs: f64, playing: bool) -> bool {
        let passed = now.duration_since(self.at);
        let expected = self.secs + if playing { passed.as_secs_f64() } else { 0.0 };
        (playing && passed >= PLACE_EVERY) || (secs - expected).abs() > JUMP_SECS
    }
}

/// Phía Windows, thay được bằng bản giả.
trait Board {
    /// `None`: gỡ khỏi bảng.
    fn show(&mut self, panel: Option<&Panel>, cover: Option<Vec<u8>>, new_track: bool);
    fn place(&mut self, secs: f64, length: Option<f64>);
}

/// Chỉ gửi cho Windows những gì đã đổi.
#[derive(Default)]
struct Mirror {
    shown: Option<Panel>,
    place: Option<Place>,
    refusals: u64,
}

impl Mirror {
    /// Trả true khi vừa có lệnh Phát bị từ chối: phải gọi app dậy, vì nó có thể đang thu nhỏ.
    fn update(
        &mut self,
        now: Instant,
        s: &PlayerStatus,
        library: &Library,
        covers: &Path,
        board: &mut impl Board,
    ) -> bool {
        let panel = Panel::of(s, library);
        let secs = s.position_secs();
        let changed = panel != self.shown;
        if changed {
            let same = match (&panel, &self.shown) {
                (Some(new), Some(old)) => new.same_track(old),
                _ => false,
            };
            let name = panel.as_ref().and_then(|p| p.cover.as_deref());
            let cover = name.filter(|_| !same).and_then(|n| read_cover(covers, n));
            board.show(panel.as_ref(), cover, !same);
            self.shown = panel;
        }
        if let Some(p) = &self.shown {
            let playing = p.state == PlayState::Playing && !s.opening;
            let due = |last: Place| last.is_due(now, secs, playing);
            if changed || self.place.is_none_or(due) {
                board.place(secs, p.length);
                self.place = Some(Place { at: now, secs });
            }
        }
        std::mem::replace(&mut self.refusals, s.refusals) != s.refusals
    }
}

fn read_cover(dir: &Path, name: &str) -> Option<Vec<u8>> {
    let path = dir.join(name);
    let small = std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX_COVER);
    small.then(|| std::fs::read(path).ok()).flatten()
}

/// Những gì luồng SMTC cần từ app.
pub struct Links<S, L, W> {
    pub status: S,
    pub library: L,
    /// Thư mục `covers/`.
    pub covers: PathBuf,
    pub remote: Remote,
    /// Gọi `logic()` của app, kể cả khi cửa sổ thu nhỏ.
    pub wake: W,
}

/// Bỏ đi thì gỡ TMedia khỏi bảng. Phải bỏ trước khi cửa sổ bị huỷ.
pub struct Smtc {
    stop: Option<mpsc::Sender<()>>,
    finished: mpsc::Receiver<()>,
}

impl Smtc {
    /// `window`: HWND của cửa sổ chính.
    pub fn spawn<S, L, W>(window: isize, links: Links<S, L, W>) -> Option<Self>
    where
        S: Fn() -> PlayerStatus + Send + 'static,
        L: Fn() -> LibraryState + Send + 'static,
        W: Fn() + Send + 'static,
    {
        let (stop, stopped) = mpsc::channel();
        let (finish, finished) = mpsc::channel();
        let run = move || {
            sys::with_board(window, &links.remote, |board| {
                let mut mirror = Mirror::default();
                while stopped.recv_timeout(TICK) == Err(RecvTimeoutError::Timeout) {
                    let (status, library) = ((links.status)(), (links.library)().library);
                    let now = Instant::now();
                    if mirror.update(now, &status, &library, &links.covers, board) {
                        (links.wake)();
                    }
                }
            });
            let _ = finish.send(());
        };
        let thread = thread::Builder::new().name("tmedia-smtc".into());
        thread.spawn(run).ok()?;
        Some(Self {
            stop: Some(stop),
            finished,
        })
    }
}

impl Drop for Smtc {
    fn drop(&mut self) {
        self.stop = None;
        let _ = self.finished.recv_timeout(LAST_CALL);
    }
}

#[cfg(windows)]
mod sys {
    use std::sync::{Arc, Mutex, PoisonError};

    use windows::Foundation::{TimeSpan, TypedEventHandler};
    use windows::Media::{
        MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
        SystemMediaTransportControls, SystemMediaTransportControlsButton as Button,
        SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsTimelineProperties,
    };
    use windows::Storage::Streams::{
        DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference,
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::{
        ISystemMediaTransportControlsInterop, RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
    };
    use windows::core::{HSTRING, Result, factory};

    use super::{Board, Panel};
    use crate::engine::player::{ItemId, PlayState, Remote, RemoteCmd};

    /// Đơn vị thời gian của WinRT: 100 ns.
    const TICKS: f64 = 1e7;

    fn span(secs: f64) -> TimeSpan {
        TimeSpan {
            Duration: (secs * TICKS) as i64,
        }
    }

    /// Bài mà bảng đang hiện, để lệnh tua áp đúng bài.
    type Shown = Arc<Mutex<Option<ItemId>>>;

    pub(super) struct Controls {
        smtc: SystemMediaTransportControls,
        shown: Shown,
        button: i64,
        seek: i64,
    }

    /// Chạy `f` với bảng của Windows; không có bảng thì thôi, `f` không chạy.
    pub(super) fn with_board(window: isize, remote: &Remote, f: impl FnOnce(&mut Controls)) {
        // SAFETY: gọi một lần ở đầu luồng này, có `RoUninitialize` đi kèm khi thành công.
        if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
            return;
        }
        if let Ok(mut c) = Controls::new(window, remote) {
            f(&mut c);
        }
        // SAFETY: mọi đối tượng WinRT của luồng này đã được thả ở trên.
        unsafe { RoUninitialize() };
    }

    impl Controls {
        fn new(window: isize, remote: &Remote) -> Result<Self> {
            let interop =
                factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
            // SAFETY: `window` là cửa sổ chính của tiến trình này; sai thì hàm trả lỗi.
            let smtc: SystemMediaTransportControls =
                unsafe { interop.GetForWindow(HWND(window as *mut _)) }?;
            smtc.SetIsEnabled(false)?;
            smtc.SetIsPlayEnabled(true)?;
            smtc.SetIsPauseEnabled(true)?;
            smtc.SetIsStopEnabled(true)?;
            smtc.SetIsPreviousEnabled(true)?;

            let far = remote.clone();
            let button = smtc.ButtonPressed(&TypedEventHandler::<
                _,
                SystemMediaTransportControlsButtonPressedEventArgs,
            >::new(move |_, args| {
                let Some(args) = &*args else { return Ok(()) };
                let cmd = match args.Button()? {
                    Button::Play => RemoteCmd::Play,
                    Button::Pause => RemoteCmd::Pause,
                    Button::Stop => RemoteCmd::Stop,
                    Button::Next => RemoteCmd::Next,
                    Button::Previous => RemoteCmd::Previous,
                    _ => return Ok(()),
                };
                far.send(cmd);
                Ok(())
            }))?;

            let shown = Shown::default();
            let (far, at) = (remote.clone(), shown.clone());
            let seek =
                smtc.PlaybackPositionChangeRequested(&TypedEventHandler::<
                    _,
                    PlaybackPositionChangeRequestedEventArgs,
                >::new(move |_, args| {
                    let Some(args) = &*args else { return Ok(()) };
                    let secs = args.RequestedPlaybackPosition()?.Duration as f64 / TICKS;
                    let item = *at.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(item) = item {
                        far.send(RemoteCmd::Seek { item, secs });
                    }
                    Ok(())
                }))?;
            Ok(Self {
                smtc,
                shown,
                button,
                seek,
            })
        }

        fn try_show(&self, p: &Panel, cover: Option<Vec<u8>>, new_track: bool) -> Result<()> {
            self.smtc.SetIsNextEnabled(p.can_next)?;
            if new_track {
                let d = self.smtc.DisplayUpdater()?;
                d.ClearAll()?;
                d.SetType(MediaPlaybackType::Music)?;
                let m = d.MusicProperties()?;
                m.SetTitle(&HSTRING::from(&p.title))?;
                m.SetArtist(&HSTRING::from(&p.artist))?;
                m.SetAlbumTitle(&HSTRING::from(&p.album))?;
                // Bìa hỏng thì vẫn hiện tên bài.
                if let Some(image) = cover.and_then(|c| in_memory(&c).ok()) {
                    d.SetThumbnail(&image)?;
                }
                d.Update()?;
            }
            self.smtc.SetPlaybackStatus(match p.state {
                PlayState::Playing => MediaPlaybackStatus::Playing,
                PlayState::Paused => MediaPlaybackStatus::Paused,
                PlayState::Stopped => MediaPlaybackStatus::Stopped,
            })?;
            self.smtc.SetIsEnabled(true)
        }

        fn try_place(&self, secs: f64, length: Option<f64>) -> Result<()> {
            // Không biết độ dài thì mọi mốc là 0: Windows không hiện thanh tua.
            let end = length.unwrap_or(0.0);
            let t = SystemMediaTransportControlsTimelineProperties::new()?;
            t.SetStartTime(span(0.0))?;
            t.SetMinSeekTime(span(0.0))?;
            t.SetPosition(span(secs.clamp(0.0, end)))?;
            t.SetMaxSeekTime(span(end))?;
            t.SetEndTime(span(end))?;
            self.smtc.UpdateTimelineProperties(&t)
        }
    }

    /// Bảng nằm ở tiến trình khác nên đọc ảnh sau: đưa bản sao trong bộ nhớ, không giữ file bìa.
    fn in_memory(bytes: &[u8]) -> Result<RandomAccessStreamReference> {
        let stream = InMemoryRandomAccessStream::new()?;
        let w = DataWriter::CreateDataWriter(&stream)?;
        w.WriteBytes(bytes)?;
        w.StoreAsync()?.join()?;
        w.DetachStream()?;
        stream.Seek(0)?;
        RandomAccessStreamReference::CreateFromStream(&stream)
    }

    /// Lỗi lẻ của Windows ở đây được bỏ qua: lần đổi kế tiếp gửi lại, và nhạc không liên quan.
    impl Board for Controls {
        fn show(&mut self, panel: Option<&Panel>, cover: Option<Vec<u8>>, new_track: bool) {
            let item = panel.and_then(|p| p.item);
            *self.shown.lock().unwrap_or_else(PoisonError::into_inner) = item;
            let _ = match panel {
                Some(p) => self.try_show(p, cover, new_track),
                None => self.smtc.SetIsEnabled(false),
            };
        }

        fn place(&mut self, secs: f64, length: Option<f64>) {
            let _ = self.try_place(secs, length);
        }
    }

    impl Drop for Controls {
        fn drop(&mut self) {
            let _ = self.smtc.RemoveButtonPressed(self.button);
            let _ = self.smtc.RemovePlaybackPositionChangeRequested(self.seek);
            let _ = self.smtc.DisplayUpdater().and_then(|d| d.ClearAll());
            let _ = self.smtc.SetIsEnabled(false);
        }
    }
}

#[cfg(not(windows))]
mod sys {
    use super::{Board, Panel};
    use crate::engine::player::Remote;

    pub(super) struct Controls;

    pub(super) fn with_board(_: isize, _: &Remote, _: impl FnOnce(&mut Controls)) {}

    impl Board for Controls {
        fn show(&mut self, _: Option<&Panel>, _: Option<Vec<u8>>, _: bool) {}
        fn place(&mut self, _: f64, _: Option<f64>) {}
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::engine::player::{Queue, Spot};
    use crate::library::db::{CoverRow, RootRow, TrackRow};

    /// Ghi lại những gì gửi cho Windows.
    #[derive(Default)]
    struct Log {
        shown: Vec<Option<Panel>>,
        /// (kích thước bìa, có phải bài mới)
        covers: Vec<(Option<usize>, bool)>,
        places: Vec<(f64, Option<f64>)>,
    }

    impl Board for Log {
        fn show(&mut self, panel: Option<&Panel>, cover: Option<Vec<u8>>, new_track: bool) {
            self.shown.push(panel.cloned());
            self.covers.push((cover.map(|c| c.len()), new_track));
        }
        fn place(&mut self, secs: f64, length: Option<f64>) {
            self.places.push((secs, length));
        }
    }

    fn at(secs: u64, total: Option<u64>) -> Option<Spot> {
        Some(Spot {
            frame: secs * 100,
            rate: 100,
            total: total.map(|t| t * 100),
        })
    }

    /// Đang đứng ở bài đầu của một danh sách hai bài.
    fn status(state: PlayState) -> PlayerStatus {
        let mut queue = Queue::new(1);
        queue.append(vec![r"D:\nhac\A\1.flac".into(), r"D:\nhac\B\2.flac".into()]);
        queue.advance(false);
        PlayerStatus {
            state,
            path: Some(r"D:\nhac\A\1.flac".into()),
            queue: Arc::new(queue.snapshot()),
            resume: at(10, Some(200)),
            ..Default::default()
        }
    }

    fn library() -> Library {
        let root = RootRow {
            id: 1,
            path: r"D:\nhac".into(),
            ..Default::default()
        };
        let mut track = TrackRow {
            id: 1,
            root_id: 1,
            rel: r"A\1.flac".into(),
            ..Default::default()
        };
        track.tags.title = Some("Diễm xưa".into());
        track.tags.artists = vec!["Khánh Ly".into()];
        track.tags.album = Some("Sơn Ca 7".into());
        Library::build(vec![root], vec![track])
    }

    fn with_cover(file: &str) -> Library {
        let mut lib = library();
        let row = CoverRow {
            file: Some(file.into()),
            ..Default::default()
        };
        lib.set_covers(&[(lib.albums[0].key(), row)].into());
        lib
    }

    #[test]
    fn panel_uses_library_tags_or_the_file_name() {
        let mut s = status(PlayState::Playing);
        let p = Panel::of(&s, &library()).expect("có bài");
        let text = (p.title.as_str(), p.artist.as_str(), p.album.as_str());
        assert_eq!(text, ("Diễm xưa", "Khánh Ly", "Sơn Ca 7"));
        assert_eq!((p.cover, p.length, p.can_next), (None, Some(200.0), true));
        assert_eq!(p.item, s.queue.current);

        // Không có trong thư viện, chưa biết độ dài.
        s.path = Some(r"D:\khác\Hạ trắng.dsf".into());
        s.resume = at(0, None);
        let p = Panel::of(&s, &library()).expect("có bài");
        assert_eq!((p.title.as_str(), p.artist.as_str()), ("Hạ trắng", ""));
        assert_eq!((p.cover, p.length), (None, None));

        // Bài đang nghe đã bị xoá khỏi danh sách: không tua từ ngoài được.
        let mut s = status(PlayState::Playing);
        s.queue = Arc::default();
        let p = Panel::of(&s, &library()).expect("có bài");
        assert_eq!((p.item, p.length, p.can_next), (None, None, false));
        assert_eq!(Panel::of(&PlayerStatus::default(), &library()), None);
    }

    #[test]
    fn windows_is_told_only_what_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("b.jpg"), [7; 300]).expect("ghi");
        let (mut m, mut log) = (Mirror::default(), Log::default());
        let t = Instant::now();
        let mut s = PlayerStatus::default();
        let go = |m: &mut Mirror, log: &mut Log, ms, s: &PlayerStatus, lib: &Library| {
            m.update(t + Duration::from_millis(ms), s, lib, dir.path(), log)
        };
        assert!(!go(&mut m, &mut log, 0, &s, &library()));
        assert!(log.shown.is_empty() && log.places.is_empty(), "chưa có bài");

        // Phát đều 12 giây: một lần báo bài, vị trí mỗi 5 giây.
        for i in 0..=48u64 {
            s = status(PlayState::Playing);
            s.resume = Some(Spot {
                frame: 1000 + i * 25,
                rate: 100,
                total: Some(20_000),
            });
            go(&mut m, &mut log, i * 250, &s, &library());
        }
        assert_eq!(log.shown.len(), 1);
        let secs = |l: &Log| l.places.iter().map(|p| p.0).collect::<Vec<_>>();
        assert_eq!(secs(&log), [10.0, 15.0, 20.0]);

        // Tua: báo ngay. Tạm dừng: báo trạng thái, không gửi lại tên và bìa, rồi im.
        s.resume = at(100, Some(200));
        go(&mut m, &mut log, 12_250, &s, &library());
        assert_eq!(secs(&log)[3..], [100.0]);
        s.state = PlayState::Paused;
        for ms in [12_500, 20_000, 60_000] {
            go(&mut m, &mut log, ms, &s, &library());
        }
        assert_eq!((log.shown.len(), log.places.len()), (2, 5));
        assert_eq!(log.covers, [(None, true), (None, false)]);

        // Thư viện vừa làm xong bìa: gửi bìa. File bìa mất, hay quá to thì chỉ thiếu bìa.
        go(&mut m, &mut log, 61_000, &s, &with_cover("b.jpg"));
        assert_eq!(log.covers[2..], [(Some(300), true)]);
        go(&mut m, &mut log, 62_000, &s, &with_cover("mất.jpg"));
        let huge = std::fs::File::create(dir.path().join("to.jpg")).expect("tạo");
        huge.set_len(MAX_COVER + 1).expect("nới");
        go(&mut m, &mut log, 63_000, &s, &with_cover("to.jpg"));
        assert_eq!(log.covers[3..], [(None, true), (None, true)]);

        // Hết bài để hiện: gỡ khỏi bảng một lần.
        for ms in [64_000, 65_000] {
            go(&mut m, &mut log, ms, &PlayerStatus::default(), &library());
        }
        assert_eq!(log.shown.len(), 6);
        assert_eq!(log.shown[5], None);
    }

    #[test]
    fn a_refused_play_wakes_the_app_once() {
        let (mut m, mut log) = (Mirror::default(), Log::default());
        let mut s = status(PlayState::Paused);
        let mut go = |s: &PlayerStatus| {
            let now = Instant::now();
            m.update(now, s, &library(), Path::new(""), &mut log)
        };
        assert!(!go(&s));
        s.refusals = 1;
        assert!(go(&s));
        assert!(!go(&s));
        s.refusals = 3;
        assert!(go(&s) && !go(&s));
    }

    /// Cửa sổ không có thật: Windows từ chối, app không hề hấn gì.
    #[test]
    fn no_panel_is_not_an_error() {
        use crate::engine::player::{Backends, OutputConfig, Player};
        let p = Player::new(Backends::real(), 0.0, None, OutputConfig::default());
        let smtc = Smtc::spawn(
            0,
            Links {
                status: p.status_reader(),
                library: LibraryState::default,
                covers: PathBuf::new(),
                remote: p.remote(),
                wake: || {},
            },
        );
        let start = Instant::now();
        drop(smtc.expect("có luồng"));
        assert!(start.elapsed() < Duration::from_secs(20));
        assert_eq!(p.status().state, PlayState::Stopped);
    }
}

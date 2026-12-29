//! Player: UI gửi [`Command`] qua hàng đợi, luồng decode thực thi và ghi [`PlayerStatus`].
//!
//! Ba luồng: UI -> (mpsc) -> decode -> (rtrb) -> output. Chỉ decode, UI và luồng lưu phiên khoá
//! `status`, mỗi lần chỉ để chép; luồng output không bao giờ khoá. Mở nguồn và mở output đi qua
//! [`Backends`] để test bằng bản giả.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::engine::decode::{self, DecodeError, Source, StreamInfo};
use crate::engine::output::{
    self, NegotiatedFormat, Output, OutputError, OutputRequest, OutputShared, ShareMode, WireFormat,
};

mod core;
pub mod position;
mod preload;
mod queue;
#[cfg(test)]
mod remote_tests;
mod timeline;
mod worker;

pub use self::core::{Effect, Event, PlayState, PlayerCore, PlayerError};
pub use self::position::Spot;
pub use self::queue::{
    Cursor, ItemId, Queue, QueueItem, QueueSnapshot, Repeat, SavedList, SavedQueue,
};

pub type OpenSourceFn = dyn Fn(&Path) -> Result<Box<dyn Source>, DecodeError> + Send + Sync;
pub type OpenOutputFn = dyn Fn(
        OutputRequest,
        rtrb::Consumer<f32>,
        Arc<OutputShared>,
    ) -> Result<Box<dyn Output>, OutputError>
    + Send;

/// Cách mở nguồn và output. Bản thật: [`Backends::real`].
pub struct Backends {
    /// Gọi được từ nhiều luồng: bài kế được mở sẵn ở luồng phụ.
    pub open_source: Arc<OpenSourceFn>,
    /// Mở file DSD để phát qua DoP.
    pub open_dop_source: Arc<OpenSourceFn>,
    pub open_output: Box<OpenOutputFn>,
}

impl Backends {
    pub fn real() -> Self {
        Self {
            open_source: Arc::new(decode::open_joinable),
            open_dop_source: Arc::new(decode::open_dop),
            open_output: Box::new(output::open),
        }
    }
}

/// Cấu hình đầu ra của một thiết bị.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputConfig {
    /// Dùng WASAPI Exclusive. Chỉ có tác dụng khi chọn đích danh thiết bị: "mặc định của Windows"
    /// có thể đổi bất cứ lúc nào nên luôn là Shared.
    pub exclusive: bool,
    /// Mức DSD cao nhất gửi qua DoP (64, 128, 256...); `None`: tắt DoP, đổi DSD sang PCM.
    /// Chỉ có tác dụng khi `exclusive` bật.
    pub dop_max: Option<u32>,
}

impl OutputConfig {
    /// DoP bật: app không chỉnh âm lượng trên thiết bị này cho bất kỳ bài nào, để đổi qua lại
    /// giữa PCM và DoP không làm âm lượng nhảy vọt.
    pub fn locks_gain(&self) -> bool {
        self.dop_max.is_some()
    }

    /// Bỏ những gì không có hiệu lực: "mặc định của Windows" luôn là Shared, DoP cần Exclusive.
    pub fn effective(self, device_id: Option<&str>) -> Self {
        if device_id.is_none() || !self.exclusive {
            Self::default()
        } else {
            self
        }
    }
}

/// "Bài trước" khi đã phát quá chừng này giây thì về đầu bài.
pub const RESTART_SECS: f64 = 3.0;

/// Những gì của lần chạy trước cần dựng lại.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Session {
    pub queue: SavedQueue,
    /// Chỗ đang nghe trong bài đang chọn. `None`: đầu bài.
    pub spot: Option<Spot>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Thay hàng đợi rồi nạp bài `start`, kể cả khi shuffle; `None`: bài đầu (shuffle: một bài
    /// ngẫu nhiên). Hàng đợi cũ lấy lại được bằng [`Command::RestoreQueue`].
    Open {
        paths: Vec<PathBuf>,
        start: Option<usize>,
        autoplay: bool,
    },
    /// Như [`Command::Open`] từ bài đầu, cho file mở từ ngoài cửa sổ (Explorer, dòng lệnh). Máy vừa
    /// ngủ hoặc vừa mất thiết bị mà chưa ai cho phát trong app thì chỉ nạp, không phát.
    OpenOutside {
        paths: Vec<PathBuf>,
        autoplay: bool,
        /// Máy đã ngủ trong lúc file đang được chuyển tới.
        slept: bool,
    },
    /// File tới muộn của lần [`Command::OpenOutside`] vừa rồi. Không đổi trạng thái phát.
    JoinOutside(Vec<PathBuf>),
    /// Nối vào cuối hàng đợi. Hàng đợi đang trống và không có bài nào đang phát hay tạm dừng
    /// thì nạp luôn bài đầu, và phát nếu `autoplay`.
    Enqueue {
        paths: Vec<PathBuf>,
        autoplay: bool,
    },
    /// Xoá khỏi hàng đợi. Bài đang phát bị xoá thì vẫn phát nốt.
    Remove(Vec<ItemId>),
    /// Chuyển các bài tới ngay trước `before`; `None` là cuối danh sách.
    MoveBefore {
        ids: Vec<ItemId>,
        before: Option<ItemId>,
    },
    ClearQueue,
    /// Lấy lại hàng đợi vừa bị thay. Bài đang phát vẫn phát nốt, không đụng tới output.
    RestoreQueue,
    /// Dựng lại phiên trước lúc mở app, rồi chờ [`Command::Play`]: không mở file hay thiết bị nào.
    /// Bỏ qua nếu đã có danh sách hay đang có bài.
    RestoreSession(Box<Session>),
    /// Chọn đích danh một bài.
    Jump {
        id: ItemId,
        autoplay: bool,
    },
    /// Sang bài kế, giữ trạng thái phát/tạm dừng/dừng.
    Next,
    /// Về bài trước; đã phát quá [`RESTART_SECS`] giây thì về đầu bài.
    Previous,
    SetRepeat(Repeat),
    SetShuffle(bool),
    Play,
    Pause,
    TogglePause,
    Stop,
    /// Seek tới giây thứ `secs` (kẹp trong độ dài bài).
    Seek(f64),
    /// Âm lượng tuyến tính 0..=1. Khi DoP bật thì chỉ được nhớ, chưa áp dụng.
    SetVolume(f32),
    /// Đổi thiết bị và cấu hình của nó cùng lúc, để cấu hình cũ không áp lên thiết bị mới.
    /// Cấu hình đổi, hoặc thiết bị mới bật DoP: dừng tại chỗ và chờ [`Command::Play`].
    SetOutput {
        /// `None`: thiết bị mặc định của Windows.
        device_id: Option<String>,
        config: OutputConfig,
    },
    /// Lệnh từ ngoài cửa sổ app, xem [`Remote`].
    Remote(RemoteCmd),
    /// Lệnh Phát từ ngoài có đang bị chặn không. Bật từ lúc tạo player: app chỉ tắt khi đã biết
    /// thiết bị. Lệnh Phát trong app không bị ảnh hưởng.
    HoldRemote(bool),
    /// Máy sắp ngủ, hoặc vừa thức mà trước đó không báo; xem [`SleepBell`]. Đang phát hay tạm dừng
    /// thì trả thiết bị và đứng ở Tạm dừng tới khi người dùng cho phát trong app.
    Slept(Option<Ack>),
    Shutdown,
}

/// Lệnh từ phím media và bảng điều khiển nhạc của Windows: người bấm có thể không nhìn thấy cửa sổ
/// app, nên không thấy lời nhắc vặn nhỏ âm lượng.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RemoteCmd {
    /// Bị từ chối khi người dùng cần bấm Phát trong app trước ([`PlayerStatus::remote_refused`]).
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    /// Tua trong đúng bài `item`; đã sang bài khác thì bỏ.
    Seek {
        item: ItemId,
        secs: f64,
    },
}

/// Tay cầm cho mọi thứ điều khiển từ ngoài cửa sổ: chỉ gửi được [`RemoteCmd`], không mở file,
/// không đổi âm lượng hay thiết bị được.
#[derive(Clone)]
pub struct Remote(mpsc::Sender<Command>);

impl Remote {
    pub fn send(&self, cmd: RemoteCmd) {
        let _ = self.0.send(Command::Remote(cmd));
    }
}

/// Lúc máy sắp ngủ, chờ player trả thiết bị không quá chừng này.
const SLEEP_WAIT: Duration = Duration::from_millis(500);

/// Báo lại là lệnh đã làm xong. Lệnh bị bỏ (player đóng) thì bên chờ cũng biết ngay.
#[derive(Clone, Debug)]
pub struct Ack(mpsc::SyncSender<()>);

impl Ack {
    fn done(self) {
        let _ = self.0.try_send(());
    }
}

/// Mỗi lần báo là của riêng một lệnh.
impl PartialEq for Ack {
    fn eq(&self, _: &Self) -> bool {
        false
    }
}

/// Tay cầm cho tín hiệu ngủ/thức của Windows: chỉ gửi được [`Command::Slept`].
pub struct SleepBell {
    tx: mpsc::Sender<Command>,
    sleeps: Arc<AtomicU64>,
    /// Đã báo player về lần ngủ này.
    told: AtomicBool,
}

impl SleepBell {
    /// Máy sắp ngủ. Chờ player trả thiết bị, để không còn mẫu nào nằm trong bộ đệm mà phát ra lúc
    /// thức. Chỉ chờ luồng decode, nó không chờ ngược lại luồng nào của app.
    pub fn sleeping(&self) {
        self.told.store(true, Ordering::SeqCst);
        let (tx, rx) = mpsc::sync_channel(1);
        self.tell(Some(Ack(tx)));
        let _ = rx.recv_timeout(SLEEP_WAIT);
    }

    /// Máy vừa thức. Đã báo lúc sắp ngủ thì thôi: người dùng có thể đã bấm Phát rồi.
    pub fn woke(&self) {
        if !self.told.swap(false, Ordering::SeqCst) {
            self.tell(None);
        }
    }

    fn tell(&self, ack: Option<Ack>) {
        self.sleeps.fetch_add(1, Ordering::SeqCst);
        let _ = self.tx.send(Command::Slept(ack));
    }
}

impl Command {
    /// Lệnh có thể đổi sang bài khác: seek trước và sau nó không thuộc cùng một bài.
    fn may_change_track(&self) -> bool {
        matches!(
            self,
            Command::Open { .. }
                | Command::OpenOutside { .. }
                | Command::JoinOutside(_)
                | Command::RestoreSession(_)
                | Command::Enqueue { .. }
                | Command::Jump { .. }
                | Command::Next
                | Command::Previous
                | Command::Remote(RemoteCmd::Next | RemoteCmd::Previous)
        )
    }
}

/// Nhiều lệnh Seek dồn trong một lô: với mỗi bài chỉ giữ lệnh cuối, ở đúng vị trí của nó. Lệnh tua
/// từ ngoài có thể sẽ bị bỏ vì nhầm bài, nên nó chỉ thay những lệnh tua từ ngoài cho cùng bài đó.
pub fn coalesce_seeks(batch: Vec<Command>) -> Vec<Command> {
    let mut later_seek = false;
    let mut later_remote = None;
    let mut out: Vec<Command> = batch
        .into_iter()
        .rev()
        .filter(|c| {
            if matches!(c, Command::Seek(_)) {
                return !std::mem::replace(&mut later_seek, true);
            }
            if let Command::Remote(RemoteCmd::Seek { item, .. }) = c {
                return !later_seek && later_remote.replace(*item) != Some(*item);
            }
            if c.may_change_track() {
                (later_seek, later_remote) = (false, None);
            }
            true
        })
        .collect();
    out.reverse();
    out
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayerStatus {
    pub state: PlayState,
    pub path: Option<PathBuf>,
    pub info: Option<StreamInfo>,
    /// Vị trí hiện tại (frame của nguồn).
    pub position_frames: u64,
    pub negotiated: Option<NegotiatedFormat>,
    /// Thiết bị người dùng chọn (`None` = mặc định Windows).
    pub device_id: Option<String>,
    pub config: OutputConfig,
    /// Đang phát khác cấu hình người dùng chọn (Shared thay Exclusive, PCM thay DoP) và lý do.
    pub fallback: Option<String>,
    pub error: Option<PlayerError>,
    /// Báo nhẹ về file lỗi đã bỏ qua.
    pub notice: Option<String>,
    /// Hàng đợi. Chỉ thay `Arc` khi có thay đổi, nên chép trạng thái mỗi khung hình là rẻ.
    pub queue: Arc<QueueSnapshot>,
    /// Tổng underrun của bài hiện tại (cộng qua các lần mở lại output).
    pub underruns: u64,
    /// Tổng số lần luồng output Exclusive thức dậy trễ, cộng như `underruns`.
    pub late_wakes: u64,
    /// Hệ số khuếch đại đang áp dụng (1.0 khi DoP bật cho thiết bị).
    pub volume: f32,
    /// Đang chờ người dùng bấm Phát sau khi đổi cấu hình đầu ra: mở bài mới cũng không tự phát.
    pub awaiting_play: bool,
    /// Bài được chọn đang mở (ổ chậm). `path` là bài đó, `info` có thể chưa có.
    pub opening: bool,
    /// Bài của phiên trước (`path`) chưa được mở file: chỗ sẽ phát tiếp khi người dùng bấm Phát.
    pub resume: Option<Spot>,
    /// Đã nhận [`Command::RestoreSession`]. Trước đó hàng đợi trống không có nghĩa là người dùng
    /// không có danh sách nào: đừng lưu nó đè lên phiên cũ.
    pub restored: bool,
    /// Lệnh Phát từ ngoài vừa bị từ chối, và từ đó tới giờ chưa ai cho phát trong app.
    pub remote_refused: bool,
    /// Máy vừa ngủ làm player tạm dừng, và từ đó tới giờ chưa phát lại.
    pub slept: bool,
    /// Danh sách mở từ ngoài đã nạp mà không tự phát, vì máy vừa ngủ hoặc vừa mất thiết bị.
    pub open_held: bool,
    /// Tăng mỗi lần từ chối một lệnh Phát từ ngoài.
    pub refusals: u64,
}

/// Mẫu của nguồn tới thiết bị đúng từng bit (ngoài các đoạn ramp 5 ms khi mở, seek, pause).
/// Nguồn trên 24 bit không tính: đường f32 chỉ chính xác tới 24 bit.
pub fn is_bit_perfect(info: &StreamInfo, out: &NegotiatedFormat, volume: f32) -> bool {
    let same_channels = out.channels == info.channels || (info.channels == 1 && out.channels == 2);
    out.mode == ShareMode::Exclusive
        && out.wire == WireFormat::Pcm
        && info.dsd_rate.is_none()
        && out.sample_rate == info.sample_rate
        && same_channels
        && volume == 1.0
        && info
            .bits_per_sample
            .is_some_and(|b| b <= 24 && b <= out.layout.valid_bits())
}

impl PlayerStatus {
    pub fn bit_perfect(&self) -> bool {
        match (&self.info, &self.negotiated) {
            (Some(i), Some(n)) => is_bit_perfect(i, n, self.volume),
            _ => false,
        }
    }
    /// Đang đứng ở đâu trong bài, kể cả khi bài của phiên trước chưa được mở.
    pub fn spot(&self) -> Option<Spot> {
        match &self.info {
            Some(i) => Some(Spot {
                frame: self.position_frames,
                rate: i.sample_rate,
                total: i.total_frames,
            }),
            None => self.resume,
        }
    }
    pub fn position_secs(&self) -> f64 {
        self.spot().map_or(0.0, |s| s.secs())
    }
    pub fn duration_secs(&self) -> Option<f64> {
        self.spot()?.total_secs()
    }
}

pub(crate) fn lock(status: &Mutex<PlayerStatus>) -> MutexGuard<'_, PlayerStatus> {
    status.lock().unwrap_or_else(|e| e.into_inner())
}

/// Handle cho UI. Thả ra thì luồng decode và output kết thúc.
pub struct Player {
    tx: mpsc::Sender<Command>,
    status: Arc<Mutex<PlayerStatus>>,
    sleeps: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    /// `config` là cấu hình đã lưu của `device_id`. DoP đang bật thì bài đầu tiên không tự phát.
    pub fn new(
        backends: Backends,
        volume: f32,
        device_id: Option<String>,
        config: OutputConfig,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(PlayerStatus {
            volume,
            device_id: device_id.clone(),
            ..Default::default()
        }));
        let st = status.clone();
        let thread = thread::Builder::new()
            .name("tmedia-decode".into())
            .spawn(move || worker::Worker::new(backends, rx, st, volume, device_id, config).run())
            .ok();
        if thread.is_none() {
            lock(&status).error = Some(PlayerError::OutputFailed(
                "không tạo được luồng decode".into(),
            ));
        }
        Self {
            tx,
            status,
            sleeps: Arc::default(),
            thread,
        }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    pub fn remote(&self) -> Remote {
        Remote(self.tx.clone())
    }

    pub fn sleep_bell(&self) -> SleepBell {
        SleepBell {
            tx: self.tx.clone(),
            sleeps: self.sleeps.clone(),
            told: AtomicBool::new(false),
        }
    }

    /// Số lần máy đã ngủ. Đổi giữa lúc người dùng yêu cầu và lúc làm được thì không tự phát nữa.
    pub fn sleeps(&self) -> u64 {
        self.sleeps.load(Ordering::SeqCst)
    }

    /// Như [`Self::sleeps`], để đưa cho luồng khác.
    pub fn sleeps_reader(&self) -> impl Fn() -> u64 + Send + Sync + use<> {
        let sleeps = self.sleeps.clone();
        move || sleeps.load(Ordering::SeqCst)
    }

    pub fn status(&self) -> PlayerStatus {
        lock(&self.status).clone()
    }

    /// Như [`Self::status`], để đưa cho luồng khác.
    pub fn status_reader(&self) -> impl Fn() -> PlayerStatus + Send + use<> {
        let status = self.status.clone();
        move || lock(&status).clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod fakes;
#[cfg(test)]
mod gapless_tests;
#[cfg(test)]
mod opening_tests;
#[cfg(test)]
mod outside_tests;
#[cfg(test)]
mod session_tests;
#[cfg(all(test, windows))]
mod sleep_tests;
#[cfg(test)]
mod tests;

/// Số ngẫu nhiên có seed, cho test của các module khác.
#[cfg(test)]
pub(crate) mod testing {
    pub(crate) use super::queue::Rng;
    pub(crate) use super::tests::random_seed;
}

#[cfg(test)]
mod coalesce_tests {
    use super::*;

    #[test]
    fn keeps_only_last_seek_in_place() {
        let b = vec![
            Command::Seek(1.0),
            Command::Pause,
            Command::Seek(2.0),
            Command::SetVolume(0.5),
            Command::Seek(3.0),
            Command::Play,
        ];
        assert_eq!(
            coalesce_seeks(b),
            vec![
                Command::Pause,
                Command::SetVolume(0.5),
                Command::Seek(3.0),
                Command::Play
            ]
        );
        assert_eq!(
            coalesce_seeks(vec![Command::Play, Command::Stop]),
            vec![Command::Play, Command::Stop]
        );
        assert!(coalesce_seeks(vec![]).is_empty());
        // Seek của bài trước không bị gộp vào seek của bài sau.
        let b = vec![
            Command::Seek(1.0),
            Command::Seek(9.0),
            Command::Previous,
            Command::Seek(2.0),
            Command::Seek(3.0),
        ];
        assert_eq!(
            coalesce_seeks(b),
            vec![Command::Seek(9.0), Command::Previous, Command::Seek(3.0)]
        );
    }

    #[test]
    fn a_seek_from_outside_never_swallows_one_for_another_track() {
        let mut queue = Queue::new(1);
        queue.append(vec!["a".into(), "b".into()]);
        let items = queue.snapshot().items;
        let far = |i: usize, secs| {
            let item = items[i].id;
            Command::Remote(RemoteCmd::Seek { item, secs })
        };
        let b = vec![far(0, 1.0), far(0, 2.0), far(1, 3.0)];
        assert_eq!(coalesce_seeks(b), vec![far(0, 2.0), far(1, 3.0)]);
        // Lệnh trong app thì chắc chắn có hiệu lực nên thay được cả hai loại.
        let b = vec![Command::Seek(1.0), far(0, 2.0)];
        assert_eq!(coalesce_seeks(b.clone()), b);
        let b = vec![far(0, 2.0), Command::Seek(1.0)];
        assert_eq!(coalesce_seeks(b), vec![Command::Seek(1.0)]);
        let next = Command::Remote(RemoteCmd::Next);
        let b = vec![far(0, 1.0), next, far(0, 2.0)];
        assert_eq!(coalesce_seeks(b.clone()), b);
    }
}

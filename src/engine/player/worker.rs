//! Luồng decode: nhận lệnh, đọc nguồn, đẩy mẫu vào ring, theo dõi output.
//!
//! Không bao giờ chặn lâu: ring đầy, đang pause hay đang chờ ack flush thì vẫn nhận lệnh
//! (chờ lệnh có timeout ngắn).

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::core::{Effect, Event, PlayState, PlayerCore};
use super::preload::{FormatKey, Job, Loaded, Preload};
use super::timeline::{Cut, MAX_AHEAD, Timeline};
use super::{
    Backends, Command, ItemId, OutputConfig, PlayerStatus, Queue, RESTART_SECS, RemoteCmd, Spot,
    coalesce_seeks, lock, position,
};
use crate::engine::decode::{
    Block, DecodeError, DsdTail, ReadStatus, Source, StreamKind, dsd_multiple,
};
use crate::engine::output::{
    NegotiatedFormat, Output, OutputError, OutputRequest, OutputShared, ShareMode, WireFormat,
    new_ring, push_frames,
};

/// Dung lượng ring giữa decode và output.
pub(super) const RING_MS: u32 = 2000;
/// Chờ output ack flush tối đa; quá thì bỏ output và mở lại.
pub(super) const ACK_TIMEOUT: Duration = Duration::from_millis(500);
/// Chờ lệnh khi không có việc (ring đầy, pause, chờ ack...).
const IDLE_WAIT: Duration = Duration::from_millis(10);
/// Số lần đọc/đẩy tối đa mỗi vòng, để lệnh không phải chờ lâu.
const PUSH_BUDGET: usize = 32;
/// Mở sẵn bài kế khi bài đang đọc còn chừng này giây.
const PRELOAD_SECS: u64 = 15;
/// Bài kế chưa mở xong mà ring chỉ còn chừng này: thôi chờ, chấp nhận hở ở chỗ nối.
const LAST_CALL_MS: u64 = 200;
/// Nhưng luôn chờ ít nhất chừng này, để các bài rất ngắn vẫn nối được.
const JOIN_WAIT: Duration = Duration::from_millis(50);
/// Như [`JOIN_WAIT`] khi output chưa phát frame nào.
const START_WAIT: Duration = Duration::from_millis(500);

/// Chờ tại chỗ chừng này khi mở file, để file ở ổ nhanh không phải đi vòng qua "Đang mở…".
const OPEN_GRACE: Duration = Duration::from_millis(30);

struct OutputSlot {
    out: Box<dyn Output>,
    tx: rtrb::Producer<f32>,
    shared: Arc<OutputShared>,
    /// Tần số và số kênh của dữ liệu trong ring (thiết bị có thể nhân đôi kênh mono).
    sample_rate: u32,
    channels: u16,
    /// Bộ đếm của output lúc bài hiện tại bắt đầu (output có thể được giữ qua nhiều bài).
    underruns_mark: u64,
    late_mark: u64,
}

impl OutputSlot {
    fn dead(&self) -> bool {
        self.shared.finished() || self.shared.device_lost() || self.shared.failed()
    }
    /// Số frame còn đẩy được vào ring.
    fn room(&self) -> usize {
        self.tx.slots() / usize::from(self.channels.max(1))
    }
    /// Ring còn dưới [`LAST_CALL_MS`].
    fn running_low(&self) -> bool {
        let used = self.tx.buffer().capacity() - self.tx.slots();
        let frames = used as u64 / u64::from(self.channels.max(1));
        frames < u64::from(self.sample_rate) * LAST_CALL_MS / 1000
    }
    fn mark_counters(&mut self) {
        self.underruns_mark = self.shared.underruns();
        self.late_mark = self.shared.late_wakes();
    }
    /// (underrun, lần trễ) của bài hiện tại trên output này.
    fn counters(&self) -> (u64, u64) {
        (
            self.shared.underruns().saturating_sub(self.underruns_mark),
            self.shared.late_wakes().saturating_sub(self.late_mark),
        )
    }
}

struct PendingFlush {
    epoch: u32,
    deadline: Instant,
    target: u64,
}

/// Bài đã nối vào ring sau bài đang nghe.
struct Track {
    id: ItemId,
    path: PathBuf,
    format: FormatKey,
    source: Box<dyn Source>,
    /// Các bài lỗi đã bỏ qua ngay trước bài này. Chỉ báo khi tới lượt.
    skipped: Vec<(ItemId, String)>,
    /// Hỏng giữa chừng: báo khi bài này thành bài đang nghe.
    failed: Option<String>,
}

/// Kết quả thử nối bài kế vào ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Join {
    Joined,
    /// Chưa mở xong, còn đủ dữ liệu để chờ.
    Wait,
    /// Không nối được: phát hết rồi mới sang bài.
    End,
}

const NO_SAMPLES: &str = "không có mẫu âm thanh nào";

/// Hướng đi tiếp khi gặp file lỗi.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    Forward,
    Back,
}

/// Đang bỏ qua file lỗi: mỗi vòng lặp chỉ thử một file, để lệnh (vd. Dừng) không phải chờ.
struct Skip {
    dir: Dir,
    /// Trạng thái sẽ vào khi mở được bài.
    state: PlayState,
}

/// Bài được chọn đang mở ở luồng phụ (kết quả nằm ở `Worker::preload`).
struct Opening {
    id: ItemId,
    path: Arc<Path>,
    dir: Dir,
    /// Trạng thái sẽ vào khi mở xong.
    state: PlayState,
}

/// Bài của phiên trước, luôn là bài hiện tại của hàng đợi. File chỉ được mở khi người dùng bấm Phát:
/// mở sớm hơn thì bài trên đám mây bị tải về, ổ mạng chưa nối thì treo.
struct Resume {
    id: ItemId,
    spot: Spot,
    /// `Paused`, hoặc `Stopped` sau khi người dùng bấm Dừng.
    state: PlayState,
}

/// Bài hiện tại đang được mở lại ở dạng DoP hoặc PCM, để mở output.
struct Switch {
    job: Job<Box<dyn Source>>,
    dop: bool,
    /// Vì sao không phát qua DoP, nếu vừa thử.
    no_dop: Option<String>,
}

fn file_name(path: &Path) -> Cow<'_, str> {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy()
}

/// Dạng dữ liệu của output phải khớp với loại nguồn: từ DoP lọt vào đường PCM là tiếng ồn cực lớn.
fn wire_for(kind: StreamKind) -> Option<WireFormat> {
    match kind {
        StreamKind::Pcm => Some(WireFormat::Pcm),
        StreamKind::Dop => Some(WireFormat::Dop),
        StreamKind::Dsd => None,
    }
}

pub(super) struct Worker {
    backends: Backends,
    rx: mpsc::Receiver<Command>,
    status: Arc<Mutex<PlayerStatus>>,
    core: PlayerCore,
    queue: Queue,
    skip: Option<Skip>,
    /// Không bao giờ có cùng lúc với `skip`. Trong lúc chờ thì `source` là `None`.
    opening: Option<Opening>,
    /// Bài đang chờ bấm Phát. Có nó thì không có `source`, `skip` hay output, và `core` là
    /// `Stopped`. Bấm Phát rồi vẫn giữ tới khi mở được file, để mở hỏng hay bấm Dừng không làm
    /// mất chỗ đang nghe.
    resume: Option<Resume>,
    /// Đã nhận phiên trước.
    restored: bool,
    /// Chỉ có khi chưa có output; bỏ output hay đổi bài thì bỏ luôn.
    switching: Option<Switch>,
    /// Số bài lỗi liên tiếp mà chưa phát được frame nào.
    failures: usize,
    notice: Option<String>,

    source: Option<Box<dyn Source>>,
    path: Option<PathBuf>,
    block: Block,
    /// Vị trí (mẫu) trong `block` chưa đẩy vào ring.
    block_off: usize,
    /// Bài đang đọc đã đọc hết (đang đọc có thể là một bài trong `timeline`, xem [`Track`]).
    source_eof: bool,
    /// Lúc bài đang đọc hết.
    ended_at: Option<Instant>,
    /// Đã báo eof cho output. Không gỡ được nếu chưa flush: output có thể ghi `drained` muộn.
    eof_sent: bool,
    /// Phần cuối của bài DSD vừa đọc hết, chờ dữ liệu của bài kế.
    tail: Option<DsdTail>,
    /// Bài đang nghe là `source`; các bài sau nó đã vào ring nằm trong đây.
    timeline: Timeline<Track>,
    /// `frames_played` đọc ở lần [`Self::settle`] gần nhất.
    played: u64,
    /// Danh sách bị sửa khi bài cũ đã vào ring: output đang được giữ ở một vạch.
    cut: Option<Cut<Track>>,
    preload: Preload,
    /// Bài lỗi đã bỏ qua khi tìm bài kế để nối.
    skipped: Vec<(ItemId, String)>,
    /// Nguồn vừa mở, chưa đọc gì: đang ở frame 0, khỏi seek.
    fresh: bool,
    /// Khoá định dạng của bài hiện tại, `dop_rate` là tốc độ DSD gốc (chưa xét cấu hình).
    track_format: Option<FormatKey>,
    /// Bài hiện tại đã có tiếng ra, hoặc người dùng đã seek trong bài.
    heard: bool,
    decode_failed: Option<String>,

    out: Option<OutputSlot>,
    /// Khoá của bài mà `out` được mở cho.
    out_key: Option<FormatKey>,
    negotiated: Option<NegotiatedFormat>,
    pending: Option<PendingFlush>,
    /// Vị trí chốt khi không có output.
    latched: u64,
    /// Nguồn đã đọc vượt `latched`: phải seek lại trước khi đẩy vào output mới.
    need_resync: bool,
    /// Underrun của các output trước trong cùng bài.
    underruns_before: u64,
    late_before: u64,
    /// Output hiện tại khác cấu hình người dùng chọn: đang dùng gì và vì sao.
    fallback: Option<String>,

    /// Âm lượng người dùng chọn. Chỉ dùng qua [`Self::gain`].
    volume: f32,
    device_id: Option<String>,
    /// Luôn là cấu hình có hiệu lực ([`OutputConfig::effective`]) của `device_id`.
    config: OutputConfig,
    /// Chưa được tự phát: chờ người dùng bấm Phát.
    awaiting_play: bool,
    /// App chưa cho lệnh Phát từ ngoài: chưa biết thiết bị, thiết bị đã lưu chưa cắm, đang thử DoP.
    remote_held: bool,
    /// Thiết bị đã mất, hoặc máy đã ngủ, và từ đó chưa ai cho phát trong app: âm lượng của DAC có
    /// thể đã khác. Chỉ chặn lệnh Phát từ ngoài.
    lost: bool,
    /// Đã tạm dừng vì máy ngủ.
    slept: bool,
    open_held: bool,
    remote_refused: bool,
    refusals: u64,
}

impl Worker {
    pub(super) fn new(
        backends: Backends,
        rx: mpsc::Receiver<Command>,
        status: Arc<Mutex<PlayerStatus>>,
        volume: f32,
        device_id: Option<String>,
        config: OutputConfig,
    ) -> Self {
        let config = config.effective(device_id.as_deref());
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        Self {
            queue: Queue::new(seed),
            skip: None,
            opening: None,
            resume: None,
            restored: false,
            switching: None,
            failures: 0,
            notice: None,
            fresh: false,
            track_format: None,
            heard: false,
            decode_failed: None,
            out_key: None,
            ended_at: None,
            eof_sent: false,
            tail: None,
            timeline: Timeline::default(),
            played: 0,
            cut: None,
            preload: Preload::new(&backends),
            skipped: Vec::new(),
            backends,
            rx,
            status,
            core: PlayerCore::default(),
            source: None,
            path: None,
            block: Block::default(),
            block_off: 0,
            source_eof: false,
            out: None,
            negotiated: None,
            pending: None,
            latched: 0,
            need_resync: false,
            underruns_before: 0,
            late_before: 0,
            fallback: None,
            volume: volume.clamp(0.0, 1.0),
            device_id,
            config,
            awaiting_play: config.locks_gain(),
            remote_held: true,
            lost: false,
            slept: false,
            open_held: false,
            remote_refused: false,
            refusals: 0,
        }
    }

    pub(super) fn run(mut self) {
        let mut busy = false;
        loop {
            let mut batch = Vec::new();
            let first = if busy {
                self.rx.try_recv().map_err(|e| match e {
                    mpsc::TryRecvError::Empty => RecvTimeoutError::Timeout,
                    mpsc::TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                })
            } else {
                self.rx.recv_timeout(IDLE_WAIT)
            };
            match first {
                Ok(c) => batch.push(c),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let mut disconnected = false;
            loop {
                match self.rx.try_recv() {
                    Ok(c) => batch.push(c),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            for cmd in coalesce_seeks(batch) {
                if cmd == Command::Shutdown {
                    self.shutdown();
                    return;
                }
                self.settle();
                self.command(cmd);
                self.follow_resume();
                self.follow_queue();
            }
            if disconnected {
                break;
            }
            self.check_flush();
            self.monitor_output();
            self.continue_skip();
            self.continue_opening();
            self.continue_switch();
            self.follow_queue();
            self.preload_next();
            busy = self.push() || self.skip.is_some();
            self.publish();
        }
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(slot) = self.out.take() {
            slot.out.stop();
        }
        self.pending = None;
    }

    // ---------- lệnh và hiệu ứng ----------

    fn command(&mut self, cmd: Command) {
        match cmd {
            Command::Open {
                paths,
                start,
                autoplay,
            } => {
                if !paths.is_empty() {
                    self.queue.replace(paths, start);
                    let state = self.start_state(autoplay);
                    self.load(Dir::Forward, state);
                }
            }
            Command::OpenOutside {
                paths,
                autoplay,
                slept,
            } => {
                if !paths.is_empty() {
                    self.queue.replace_from_outside(paths);
                    // Người mở có thể chưa nhìn thấy cửa sổ app. Quyết định ở đây chứ không ở bên
                    // gửi, để không có khe hở giữa lúc kiểm tra và lúc phát.
                    self.lost |= slept;
                    let held = self.lost;
                    let state = self.start_state(autoplay && !held);
                    self.load(Dir::Forward, state);
                    self.open_held = held;
                }
            }
            Command::JoinOutside(paths) => {
                let idle = self.queue.is_empty() && self.state() == PlayState::Stopped;
                self.queue.join_from_outside(paths);
                if idle && self.queue.advance(false) {
                    self.load(Dir::Forward, PlayState::Stopped);
                }
            }
            Command::Enqueue { paths, autoplay } => {
                // Bài đã xoá khỏi hàng đợi có thể còn đang phát nốt: không ngắt nó.
                let idle = self.queue.is_empty() && self.state() == PlayState::Stopped;
                self.queue.append(paths);
                if idle && self.queue.advance(false) {
                    let state = self.start_state(autoplay);
                    self.load(Dir::Forward, state);
                }
            }
            Command::Remove(ids) => self.queue.remove(&ids),
            Command::MoveBefore { ids, before } => self.queue.move_before(&ids, before),
            Command::ClearQueue => self.queue.clear(),
            Command::RestoreQueue => {
                self.queue.restore();
            }
            Command::RestoreSession(session) => {
                self.restored = true;
                let idle = self.source.is_none() && self.waiting_state().is_none();
                if idle && self.queue.is_empty() {
                    self.queue.load(session.queue);
                    self.rest(session.spot.unwrap_or(Spot::START), PlayState::Paused);
                }
            }
            Command::Jump { id, autoplay } => {
                if self.queue.jump(id) {
                    let state = self.start_state(autoplay);
                    self.load(Dir::Forward, state);
                }
            }
            Command::Next => {
                if self.queue.advance(false) {
                    self.go(Dir::Forward);
                }
            }
            Command::Previous => self.previous(),
            Command::SetRepeat(r) => self.queue.set_repeat(r),
            Command::SetShuffle(on) => self.queue.set_shuffle(on),
            Command::Play => self.play_pressed(false),
            Command::TogglePause => self.play_pressed(true),
            Command::Pause => {
                self.hold_waiting();
                self.apply(Event::Pause);
            }
            Command::Stop => {
                self.skip = None;
                // Đang mở file cho bài của phiên trước thì chỉ bỏ lần mở, vị trí còn nguyên.
                if self.opening.is_none()
                    && let Some(r) = &mut self.resume
                {
                    r.spot.frame = 0;
                    r.state = PlayState::Stopped;
                }
                self.cancel_opening();
                self.apply(Event::Stop);
            }
            Command::Seek(secs) => {
                if let Some(Resume { spot, .. }) = &mut self.resume {
                    // Chưa biết độ dài thì chưa tua được.
                    if spot.total.is_some() {
                        spot.frame = position::secs_to_frames(secs, spot.rate, spot.total);
                    }
                } else if let Some(info) = self.source.as_ref().map(|s| s.info().clone()) {
                    let f = position::secs_to_frames(secs, info.sample_rate, info.total_frames);
                    self.heard = true;
                    self.apply(Event::Seek(f));
                }
            }
            Command::SetVolume(v) => {
                self.volume = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
                if let Some(slot) = &self.out {
                    slot.shared.set_volume(self.gain());
                }
            }
            Command::SetOutput { device_id, config } => {
                let config = config.effective(device_id.as_deref());
                // Âm lượng có thể nhảy vọt (Exclusive bỏ qua âm lượng Windows, DoP bỏ qua cả
                // âm lượng app): không tự phát tiếp.
                let hold = config != self.config || config.locks_gain();
                self.device_id = device_id;
                self.config = config;
                // Cấu hình quyết định bài kế mở ở dạng DoP hay PCM.
                if self.opening.is_none() {
                    self.cancel_preload();
                }
                if hold {
                    self.awaiting_play = true;
                    self.hold_waiting();
                    self.apply(Event::OutputHeld);
                } else {
                    self.apply(Event::DeviceChanged);
                }
            }
            Command::Remote(cmd) => self.remote(cmd),
            Command::HoldRemote(on) => self.remote_held = on,
            Command::Slept(ack) => {
                self.lost = true;
                if self.state() != PlayState::Stopped {
                    self.slept = true;
                    self.hold_waiting();
                    self.apply(Event::OutputHeld);
                }
                if let Some(ack) = ack {
                    ack.done();
                }
            }
            Command::Shutdown => {}
        }
    }

    /// Lệnh từ ngoài cửa sổ app. Chỉ lệnh Phát làm ra tiếng khi đang im: các lệnh khác giữ trạng
    /// thái, như trong app.
    fn remote(&mut self, cmd: RemoteCmd) {
        match cmd {
            RemoteCmd::Play if self.state() == PlayState::Playing => {}
            RemoteCmd::Play if self.awaiting_play || self.remote_held || self.lost => {
                self.remote_refused = true;
                self.refusals += 1;
            }
            RemoteCmd::Play => self.play_pressed(false),
            RemoteCmd::Pause => self.command(Command::Pause),
            RemoteCmd::Stop => self.command(Command::Stop),
            RemoteCmd::Next => self.command(Command::Next),
            RemoteCmd::Previous => self.command(Command::Previous),
            RemoteCmd::Seek { item, secs } => {
                if self.queue.current() == Some(item) {
                    self.command(Command::Seek(secs));
                }
            }
        }
    }

    /// Người dùng vừa cho phát trong app: lệnh Phát từ ngoài lại có tác dụng.
    fn trust_remote(&mut self) {
        self.lost = false;
        self.slept = false;
        self.open_held = false;
        self.remote_refused = false;
    }

    /// Người dùng bấm Phát (hoặc nút phát/tạm dừng nếu `toggle`).
    fn play_pressed(&mut self, toggle: bool) {
        if self.source.is_none() && self.queue.is_empty() {
            return;
        }
        self.awaiting_play = false;
        self.trust_remote();
        if let Some(s) = self.waiting_state() {
            *s = if toggle && *s == PlayState::Playing {
                PlayState::Paused
            } else {
                PlayState::Playing
            };
        } else if self.source.is_some() {
            self.apply(if toggle {
                Event::TogglePause
            } else {
                Event::Play
            });
        } else if self.resume.is_some() {
            self.failures = 0;
            self.notice = None;
            self.try_load(Dir::Forward, PlayState::Playing);
        } else if self.queue.current().is_some() || self.queue.advance(false) || self.start_over() {
            // Bài đang chọn lần trước không mở được: thử lại.
            self.load(Dir::Forward, PlayState::Playing);
        }
    }

    /// Không có bài nào đang chọn và cũng không còn bài nào phía sau: quay lại bài đầu.
    fn start_over(&mut self) -> bool {
        self.queue.rewind();
        self.queue.advance(false)
    }

    /// Trạng thái người dùng đang thấy: đang bỏ qua file lỗi hay đang mở vẫn tính là đang phát.
    fn state(&self) -> PlayState {
        let skip = self.skip.as_ref().map(|s| s.state);
        let waiting = skip.or(self.opening.as_ref().map(|o| o.state));
        let resting = self.resume.as_ref().map(|r| r.state);
        waiting.or(resting).unwrap_or_else(|| self.core.state())
    }

    fn start_state(&mut self, autoplay: bool) -> PlayState {
        if autoplay && !self.awaiting_play {
            self.trust_remote();
            PlayState::Playing
        } else {
            PlayState::Stopped
        }
    }

    fn previous(&mut self) {
        let rate = self.source.as_ref().map(|s| s.info().sample_rate);
        let secs = match &self.resume {
            Some(r) => r.spot.secs(),
            None => rate.map_or(0.0, |r| position::frames_to_secs(self.position(), r)),
        };
        if secs <= RESTART_SECS && self.queue.back() {
            self.go(Dir::Back);
        } else if let Some(r) = &mut self.resume {
            r.spot.frame = 0;
        } else {
            self.heard = true;
            self.apply(Event::Seek(0));
        }
    }

    /// Hệ số khuếch đại cho thiết bị hiện tại. Tính từ cấu hình đi kèm thiết bị nên 1.0 của
    /// thiết bị bật DoP không thể lọt sang thiết bị khác.
    fn gain(&self) -> f32 {
        if self.config.locks_gain() {
            1.0
        } else {
            self.volume
        }
    }

    fn apply(&mut self, ev: Event) {
        self.lost |= matches!(ev, Event::OutputLost | Event::OutputFailed(_));
        for eff in self.core.handle(ev) {
            self.effect(eff);
        }
    }

    fn effect(&mut self, eff: Effect) {
        match eff {
            Effect::EnsureOutput => self.ensure_output(),
            Effect::SetPaused(p) => {
                if let Some(slot) = &self.out {
                    slot.shared.set_paused(p);
                }
            }
            Effect::ReleaseOutput => self.release_output(),
            Effect::Rewind => {
                self.latched = 0;
                self.need_resync = self.source.is_some();
            }
            Effect::SeekTo(frame) => self.seek(frame),
            Effect::EndOfStream => {
                self.source_eof = true;
                self.discard_block();
                self.send_eof();
            }
        }
    }

    // ---------- bài của phiên trước ----------

    /// Bài hiện tại của hàng đợi chờ bấm Phát, đứng ở `spot`. Không có bài nào thì thôi.
    fn rest(&mut self, spot: Spot, state: PlayState) {
        self.failures = 0;
        self.notice = None;
        // Lỗi của bài trước đó không còn liên quan.
        self.apply(Event::Opening { state });
        self.resume = self.queue.current().map(|id| Resume { id, spot, state });
        self.path = self.queue.current_path().map(|p| p.to_path_buf());
    }

    /// Hàng đợi vừa có thể bị sửa. Bài đang chờ không còn là bài hiện tại (bị xoá, hoặc lấy lại
    /// danh sách trước) thì bài đứng sau nó chờ thay, từ đầu bài.
    fn follow_resume(&mut self) {
        let gone = |r: &mut Resume| self.queue.current() != Some(r.id);
        let Some(r) = self.resume.take_if(gone) else {
            return;
        };
        // Đang mở file cho nó rồi thì `continue_opening` tự sang bài sau.
        if self.opening.is_none() {
            if self.queue.current().is_none() {
                self.queue.advance(false);
            }
            self.rest(Spot::START, r.state);
        }
    }

    /// Bài vừa nạp bắt đầu ở `spot` thay vì ở đầu. Gọi trước khi mở output: nguồn được tua trước
    /// khi đẩy mẫu đầu tiên, nên tiếng ra ngay ở đúng chỗ.
    fn start_at(&mut self, spot: Spot) {
        let Some(info) = self.source.as_ref().map(|s| s.info()) else {
            return;
        };
        let frame = spot.frame_in(info.sample_rate, info.total_frames);
        if frame > 0 {
            self.latched = frame;
            self.need_resync = true;
            // Như khi tua: đứng sát cuối bài nên không ra tiếng nào thì cũng không phải file lỗi.
            self.heard = true;
        }
    }

    // ---------- chuyển bài ----------

    /// Lệnh Kế/Trước vừa dời hàng đợi sang bài khác: giữ trạng thái phát, tạm dừng hay dừng.
    fn go(&mut self, dir: Dir) {
        let state = self.state();
        if self.source.is_none() && self.waiting_state().is_none() {
            // Chưa có bài nào được mở (vừa mở lại app): chỉ chọn bài, bấm Phát mới mở file.
            self.rest(Spot::START, state);
        } else {
            self.load(dir, state);
        }
    }

    /// Nạp bài đang chọn của hàng đợi theo yêu cầu người dùng, từ đầu bài.
    fn load(&mut self, dir: Dir, state: PlayState) {
        self.resume = None;
        self.failures = 0;
        self.notice = None;
        self.try_load(dir, state);
    }

    fn try_load(&mut self, dir: Dir, mut state: PlayState) {
        self.skip = None;
        self.opening = None;
        self.switching = None;
        let (Some(id), Some(path)) = (self.queue.current(), self.queue.current_path()) else {
            return;
        };
        // Hàng đợi đã sang bài khác: các bài trong ring không còn là "bài kế" nữa. Bỏ chúng trước
        // mọi việc khác, để không bài nào được coi là vừa tới lượt nghe.
        self.drop_ahead();
        // Output đang giữ đã hỏng mà chưa kịp xử lý: tạm dừng và báo như khi mất thiết bị, không
        // lặng lẽ mở lại.
        if state != PlayState::Stopped && self.lose_dead_output() {
            state = PlayState::Paused;
        }
        // Đang mở sẵn đúng bài này thì chờ tiếp lần mở đó.
        self.skipped.clear();
        let dop = self.open_dop_key().filter(|_| state != PlayState::Stopped);
        self.preload.request(id, path.clone(), dop);
        let slow = self.preload.wait(OPEN_GRACE).is_none();
        self.opening = Some(Opening {
            id,
            path,
            dir,
            state,
        });
        if slow {
            self.silence_for_opening();
        } else {
            self.continue_opening();
        }
    }

    /// Bài mới mở lâu: ngắt tiếng bài cũ ngay, nhưng giữ output (phát im lặng) vì bài mới có thể
    /// dùng lại nó.
    fn silence_for_opening(&mut self) {
        let Some(o) = &self.opening else { return };
        let (state, path) = (o.state, o.path.to_path_buf());
        self.apply(Event::Opening { state });
        self.source = None;
        self.path = Some(path);
        self.track_format = None;
        self.discard_block();
        self.source_eof = false;
        self.need_resync = false;
        self.heard = false;
        self.decode_failed = None;
        self.latched = 0;
        self.underruns_before = 0;
        self.late_before = 0;
        if self.out.is_some() {
            self.seek(0);
        }
        if let Some(slot) = &mut self.out {
            // Tạm dừng thì ring trống không bị tính là underrun, và DoP vẫn giữ marker.
            slot.shared.set_paused(true);
            slot.mark_counters();
        }
    }

    /// Xem bài đang mở đã xong chưa.
    fn continue_opening(&mut self) {
        let Some(o) = &self.opening else { return };
        let (id, state) = (o.id, o.state);
        if self.queue.current() != Some(id) {
            // Bị xoá khỏi hàng đợi trước khi kịp phát: sang bài sau nó.
            self.cancel_opening();
            if self.queue.advance(false) {
                self.try_load(Dir::Forward, state);
            } else {
                self.path = None;
                self.apply(Event::Stop);
            }
            return;
        }
        let Some(loaded) = self.preload.take(id) else {
            return;
        };
        let Some(Opening { path, dir, .. }) = self.opening.take() else {
            return;
        };
        match loaded {
            Ok(loaded) => {
                self.queue.mark_failed(id, false);
                let resume = self.resume.take();
                self.set_track(loaded, &path, state);
                if let Some(r) = resume {
                    self.start_at(r.spot);
                }
                self.apply(Event::Opened { state });
            }
            // Bài của phiên trước không mở được thì đứng yên: ổ mạng chưa nối mà cứ sang bài kế
            // thì cả danh sách lần lượt lỗi và mất chỗ đang nghe.
            Err(msg) if self.resume.is_some() => {
                self.queue.mark_failed(id, true);
                self.notice = Some(format!(
                    "Chưa mở được {} ({msg}). Bấm Phát để thử lại từ chỗ cũ, hoặc Kế để sang bài khác.",
                    file_name(&path)
                ));
            }
            Err(msg) => {
                self.queue.mark_failed(id, true);
                self.note_failure(&path, &msg);
                self.apply(Event::Skipped);
                self.source = None;
                self.path = None;
                match self.step(dir) {
                    Some(dir) => self.skip = Some(Skip { dir, state }),
                    None => self.apply(Event::OpenFailed(msg)),
                }
            }
        }
    }

    /// Bỏ bài đang mở: kết quả tới muộn không được dùng.
    fn cancel_opening(&mut self) {
        if self.opening.take().is_some() {
            self.cancel_preload();
        }
    }

    /// Trạng thái sẽ vào khi bài đang tìm hoặc đang mở sẵn sàng. `None`: không chờ bài nào.
    fn waiting_state(&mut self) -> Option<&mut PlayState> {
        match (&mut self.skip, &mut self.opening) {
            (Some(s), _) => Some(&mut s.state),
            (None, Some(o)) => Some(&mut o.state),
            (None, None) => None,
        }
    }

    /// Đang chờ thì thôi tự phát khi bài sẵn sàng.
    fn hold_waiting(&mut self) {
        if let Some(s) = self.waiting_state()
            && *s == PlayState::Playing
        {
            *s = PlayState::Paused;
        }
    }

    /// Dời hàng đợi qua một bài lỗi, trả hướng đi tiếp. `None`: hết bài, hoặc bài nào cũng lỗi.
    fn step(&mut self, dir: Dir) -> Option<Dir> {
        if self.failures >= self.queue.len() {
            return None;
        }
        if dir == Dir::Back && self.queue.back() {
            return Some(Dir::Back);
        }
        // Lùi tới đầu mà vẫn lỗi thì quay lại đi tới.
        self.queue.advance(false).then_some(Dir::Forward)
    }

    fn continue_skip(&mut self) {
        let Some(s) = self.skip.take() else { return };
        // Bài định thử có thể vừa bị xoá khỏi hàng đợi.
        if self.queue.current().is_some() || self.queue.advance(false) {
            self.try_load(s.dir, s.state);
        }
    }

    fn note_failure(&mut self, path: &Path, msg: &str) {
        self.failures += 1;
        let name = file_name(path);
        self.notice = Some(if self.failures == 1 {
            format!("Bài lỗi: {name} ({msg})")
        } else {
            format!(
                "{} bài lỗi liên tiếp, gần nhất: {name} ({msg})",
                self.failures
            )
        });
    }

    /// Output đang giữ đã chết thì xử lý như mất thiết bị. Trả true nếu đúng vậy.
    fn lose_dead_output(&mut self) -> bool {
        let Some(slot) = self.out.as_ref().filter(|s| s.dead()) else {
            return false;
        };
        if slot.shared.device_lost() {
            self.apply(Event::OutputLost);
        } else {
            self.apply(Event::OutputFailed("luồng output đã dừng".into()));
        }
        true
    }

    /// Đặt bài mới. Cùng khoá định dạng thì giữ output và chỉ flush, để DAC không phải khoá lại.
    fn set_track(&mut self, loaded: Loaded, path: &Path, state: PlayState) {
        let Loaded { source, format } = loaded;
        // Output DoP mà không mở được bản DoP: để ensure_output thử lại, rồi lùi về PCM kèm lý do.
        let keep = state != PlayState::Stopped
            && self.out_key == Some(self.key_for(format))
            && self.fits_output(source.info().kind);
        if !keep {
            self.release_output();
        }
        self.source = Some(source);
        self.path = Some(path.to_path_buf());
        self.track_format = Some(format);
        self.fresh = true;
        self.need_resync = false;
        self.discard_block();
        self.source_eof = false;
        self.heard = false;
        self.decode_failed = None;
        self.latched = 0;
        self.underruns_before = 0;
        self.late_before = 0;
        if keep {
            if let Some(slot) = &mut self.out {
                slot.mark_counters();
            }
            self.seek(0);
        }
    }

    fn fits_output(&self, kind: StreamKind) -> bool {
        let wire = wire_for(kind);
        wire.is_some() && wire == self.negotiated.as_ref().map(|n| n.wire)
    }

    /// Khoá của output nếu nó đang chạy DoP.
    fn open_dop_key(&self) -> Option<FormatKey> {
        self.out_key.filter(|_| self.fits_output(StreamKind::Dop))
    }

    // ---------- nối bài kế ----------

    /// Đọc `frames_played` MỘT lần rồi cho mọi thứ (bài đang nghe, hàng đợi, vị trí) theo đúng
    /// con số đó.
    fn settle(&mut self) {
        // Đang chờ ack thì số của output còn thuộc về đoạn trước.
        if self.pending.is_some() {
            return;
        }
        let Some(slot) = &self.out else { return };
        self.played = slot.shared.frames_played();
        let crossed = self.cut.take_if(|c| self.played > c.mark);
        let overrun = crossed.is_some();
        if let Some(cut) = crossed {
            self.timeline.restore(cut);
        }
        loop {
            // Bài ngắn có thể phát trọn giữa hai vòng lặp: ghi nhận trước khi rời nó.
            let heard = self.timeline.heard(self.played);
            let Some(track) = self.timeline.settle(self.played) else {
                break;
            };
            if heard {
                self.failures = 0;
            }
            self.enter(track);
        }
        if overrun {
            // Output lỡ qua vạch trước khi thấy nó: bài sau vạch đang được nghe thì nghe tiếp.
            // Vạch chỉ gỡ được bằng flush.
            self.seek(self.position());
        }
    }

    /// `t` vừa thành bài đang nghe.
    fn enter(&mut self, t: Track) {
        if self.failures == 0 {
            self.notice = None;
        }
        self.queue.enter(t.id, t.skipped.len() + 1);
        for (id, msg) in &t.skipped {
            if let Some(path) = self.queue.path_of(*id) {
                self.note_failure(&path, msg);
            }
            self.queue.mark_failed(*id, true);
        }
        self.queue.mark_failed(t.id, false);
        self.source = Some(t.source);
        self.path = Some(t.path);
        self.track_format = Some(t.format);
        self.fresh = false;
        self.heard = false;
        self.decode_failed = None;
        self.underruns_before = 0;
        self.late_before = 0;
        if let Some(slot) = &mut self.out {
            slot.mark_counters();
        }
        self.apply(Event::Advanced);
        if let Some(msg) = t.failed {
            self.decode_error(msg);
        }
    }

    /// Bài kế để nối, tính cả các bài đã ở trong ring và các bài lỗi đã bỏ qua.
    fn next_to_join(&mut self) -> Option<ItemId> {
        if self.skipped.len() >= self.queue.len() {
            return None;
        }
        let ahead: usize = self.timeline.ahead().map(|t| t.skipped.len() + 1).sum();
        self.queue.peek(ahead + self.skipped.len() + 1)
    }

    /// Hàng đợi vừa có thể bị sửa: những gì đã nối hoặc mở sẵn còn đúng thứ tự không.
    fn follow_queue(&mut self) {
        if self.opening.is_some() {
            return;
        }
        let mut n = 0;
        let mut wrong = None;
        for (i, t) in self.timeline.ahead().enumerate() {
            let ids = t.skipped.iter().map(|s| s.0).chain([t.id]);
            for id in ids {
                n += 1;
                if self.queue.peek(n) != Some(id) {
                    wrong = wrong.or(Some(i));
                }
            }
        }
        if let Some(i) = wrong {
            self.cancel_preload();
            if self.cut.is_some() {
                // Vạch cũ còn đó, mà vạch mới chỉ được đặt sau khi output ack.
                self.seek(self.position());
            } else if let (Some(cut), Some(slot)) = (self.timeline.cut(i), &self.out) {
                slot.shared.set_stop_at(cut.mark);
                self.cut = Some(cut);
                self.discard_block();
                self.tail = None;
                self.source_eof = true;
            }
            return;
        }
        for (id, _) in &self.skipped {
            n += 1;
            if self.queue.peek(n) != Some(*id) {
                return self.cancel_preload();
            }
        }
        if self.preload.wanted().is_some() && self.preload.wanted() != self.next_to_join() {
            self.preload.cancel();
        }
    }

    fn cancel_preload(&mut self) {
        self.preload.cancel();
        self.skipped.clear();
    }

    /// Bỏ các bài đã nối. Mẫu của chúng còn trong ring: phải flush hoặc bỏ output ngay sau đó.
    fn drop_ahead(&mut self) {
        self.timeline.clear_ahead();
        self.cut = None;
        self.tail = None;
    }

    /// Mở sẵn bài kế khi bài đang đọc sắp hết.
    fn preload_next(&mut self) {
        if self.out.is_none() || self.pending.is_some() || self.waiting_state().is_some() {
            return;
        }
        let reading = self.timeline.reading().map(|t| &t.source);
        let Some(info) = reading.or(self.source.as_ref()).map(|s| s.info()) else {
            return;
        };
        let left = info
            .total_frames
            .map(|t| t.saturating_sub(self.timeline.reading_position()));
        let near = left.is_none_or(|l| l <= u64::from(info.sample_rate) * PRELOAD_SECS);
        if !near && !self.source_eof {
            return;
        }
        if let Some(id) = self.next_to_join()
            && let Some(path) = self.queue.path_of(id)
        {
            self.preload.request(id, path, self.open_dop_key());
        }
    }

    /// Bài đang đọc đã hết: nối bài kế vào ring nếu được.
    fn try_join(&mut self) -> Join {
        // Bài đang nghe không ra frame nào (file rỗng, hoặc seek tới cuối): đi đường hết bài.
        // Còn phần cuối thì chưa hẳn: bài DSD rất ngắn nằm trọn trong đó.
        if self.timeline.len() == 0 && self.timeline.reading_frames() == 0 && self.tail.is_none() {
            return Join::End;
        }
        // Các frame cuối của bài trước phải vào ring trọn một lần, trước mốc của bài kế.
        let owed = self.tail.as_ref().map_or(0, DsdTail::frames);
        if self.timeline.len() >= MAX_AHEAD || self.out.as_ref().is_none_or(|s| s.room() < owed) {
            return Join::Wait;
        }
        // Không có gì để nối vẫn chờ ring sắp cạn mới báo eof: tới lúc đó người dùng còn có thể
        // thêm bài hay đổi thứ tự, mà eof thì không gỡ được.
        let low = self.out.as_ref().is_some_and(OutputSlot::running_low);
        let nothing = if low { Join::End } else { Join::Wait };
        let Some(id) = self.next_to_join() else {
            return nothing;
        };
        if self.preload.wanted() != Some(id) {
            self.preload_next();
        }
        let ready = match self.preload.ready() {
            Some(Ok(l)) => Some(Ok((l.format, l.source.info().kind))),
            Some(Err(msg)) => Some(Err(msg.clone())),
            None => None,
        };
        match ready {
            Some(Ok((format, kind))) => {
                if self.out_key != Some(self.key_for(format)) || !self.fits_output(kind) {
                    return nothing;
                }
                if let Some(path) = self.queue.path_of(id)
                    && let Some(Ok(l)) = self.preload.take(id)
                {
                    match self.join(id, &path, l) {
                        Ok(()) => return Join::Joined,
                        // Mở được mà đọc hỏng ngay: như bài không mở được, thử bài sau nữa.
                        Err(e) => self.skipped.push((id, e.to_string())),
                    }
                }
            }
            Some(Err(msg)) => {
                self.preload.cancel();
                self.skipped.push((id, msg));
            }
            None => {}
        }
        // Output chưa phát gì thì đang im lặng chờ dữ liệu: chờ thêm không làm đứt tiếng.
        let patience = if self.played == 0 {
            START_WAIT
        } else {
            JOIN_WAIT
        };
        let waited = self.ended_at.is_none_or(|t| t.elapsed() >= patience);
        if waited { nothing } else { Join::Wait }
    }

    fn join(&mut self, id: ItemId, path: &Path, loaded: Loaded) -> Result<(), DecodeError> {
        let Loaded { mut source, format } = loaded;
        if let Some(tail) = &self.tail {
            let end = source.start_after(tail)?;
            if let Some(slot) = &mut self.out {
                let pushed = push_frames(&mut slot.tx, &end, slot.channels);
                let channels = usize::from(slot.channels.max(1));
                self.timeline.add_pushed((pushed / channels) as u64);
            }
            self.tail = None;
        }
        self.timeline.join(Track {
            id,
            path: path.to_path_buf(),
            format,
            source,
            skipped: std::mem::take(&mut self.skipped),
            failed: None,
        });
        self.source_eof = false;
        Ok(())
    }

    /// Bài đang đọc vừa hết hoặc hỏng.
    fn reading_ended(&mut self, error: Option<String>) {
        self.source_eof = true;
        self.ended_at = Some(Instant::now());
        self.discard_block();
        let reading = self.timeline.reading_mut().map(|t| &mut t.source);
        self.tail = reading.or(self.source.as_mut()).and_then(|s| s.take_tail());
        // Bài DSD rất ngắn có thể nằm trọn trong phần cuối: nó không rỗng.
        let short = self.tail.as_ref().is_some_and(DsdTail::has_own_frames);
        if !short && let Some(t) = self.timeline.drop_empty() {
            // Đã nối mà không ra frame nào. Phần cuối nó đang giữ hộ bài trước vẫn nằm ở `tail`.
            self.skipped = t.skipped;
            self.skipped
                .push((t.id, error.unwrap_or_else(|| NO_SAMPLES.into())));
            return;
        }
        let Some(msg) = error else {
            return;
        };
        self.tail = None;
        // Bài hỏng giữa chừng: phát nốt rồi sang bài theo đường hết bài.
        match self.timeline.reading_mut() {
            Some(t) => {
                t.failed = Some(msg);
                self.send_eof();
            }
            None => self.decode_error(msg),
        }
    }

    fn send_eof(&mut self) {
        if let Some(slot) = &self.out {
            slot.shared.set_eof();
            self.eof_sent = true;
        }
    }

    /// Output đang mở bắt đầu đếm lại từ 0 (mới mở, hoặc vừa ack flush), từ vị trí `latched`.
    fn restart_timeline(&mut self) {
        self.timeline.restart(self.latched);
        self.played = 0;
        self.cut = None;
        self.tail = None;
    }

    /// Hết bài: sang bài kế, hoặc dừng nếu hết hàng đợi.
    fn track_ended(&mut self) {
        let failure = match self.decode_failed.take() {
            Some(m) => Some(m),
            None if !self.heard => Some(NO_SAMPLES.into()),
            None => None,
        };
        if self.failures == 0 {
            self.notice = None;
        }
        if let Some(msg) = &failure {
            if let Some(id) = self.queue.current() {
                self.queue.mark_failed(id, true);
            }
            if let Some(path) = self.path.clone() {
                self.note_failure(&path, msg);
            }
        }
        let all_failed = failure.is_some() && self.failures >= self.queue.len();
        // Bài lỗi thì không lặp lại chính nó, kể cả khi repeat một bài.
        if !all_failed && self.queue.advance(failure.is_none()) {
            self.try_load(Dir::Forward, PlayState::Playing);
        } else {
            self.apply(Event::Drained);
        }
    }

    fn key_for(&self, format: FormatKey) -> FormatKey {
        FormatKey {
            dop_rate: format.dop_rate.filter(|r| self.wants_dop(Some(*r))),
            ..format
        }
    }

    /// Vị trí hiện tại theo frame của nguồn.
    fn position(&self) -> u64 {
        if let Some(p) = &self.pending {
            return p.target;
        }
        let total = self.source.as_ref().and_then(|s| s.info().total_frames);
        match &self.out {
            Some(_) => position::current_position(self.timeline.position(self.played), 0, total),
            None => self.latched,
        }
    }

    fn release_output(&mut self) {
        // Chốt vị trí TRƯỚC khi bỏ output, để phát tiếp đúng chỗ. Các bài đã nối thì nối lại sau.
        self.switching = None;
        self.settle();
        self.latched = self.position();
        self.drop_ahead();
        self.pending = None;
        if let Some(slot) = self.out.take() {
            let (underruns, late) = slot.counters();
            slot.out.stop();
            self.underruns_before += underruns;
            self.late_before += late;
            self.need_resync = self.source.is_some();
            self.discard_block();
        }
        self.eof_sent = false;
        self.negotiated = None;
        self.out_key = None;
        self.fallback = None;
    }

    fn ensure_output(&mut self) {
        // Đang đổi giữa PCM và DoP: xong thì tự mở output.
        if self.out.is_none() && self.switching.is_none() {
            self.open_with(None);
        }
    }

    /// Mở output cho nguồn hiện tại. `no_dop`: lý do không phát được qua DoP, đã biết từ lần thử
    /// ngay trước đó.
    fn open_with(&mut self, no_dop: Option<String>) {
        self.fallback = None;
        let Some(info) = self.source.as_ref().map(|s| s.info().clone()) else {
            return;
        };
        let dop = no_dop.is_none() && self.wants_dop(info.dsd_rate);
        if dop != (info.kind == StreamKind::Dop) {
            return self.switch_source(dop, no_dop);
        }
        if self.need_resync && !self.resync_source(self.latched) {
            return;
        }
        if dop {
            return match self.open_output(ShareMode::Exclusive) {
                // Bận, bị cấm, đã rút: PCM Exclusive cũng sẽ hỏng, nên báo lỗi luôn.
                Err(
                    e @ (OutputError::FormatRejected { .. }
                    | OutputError::Unsupported(_)
                    | OutputError::Wasapi { .. }),
                ) => self.switch_source(false, Some(e.to_string())),
                r => self.output_result(r, Vec::new()),
            };
        }
        let mut notes: Vec<String> = Vec::new();
        notes.extend(no_dop.map(|e| format!("DoP: {e}; đang phát PCM")));
        let result = if self.config.exclusive {
            match self.open_output(ShareMode::Exclusive) {
                // Chỉ khi thiết bị không nhận định dạng mới chuyển sang Shared, và ghi rõ lý do.
                // Bận, bị cấm hay đã rút thì báo lỗi.
                Err(e @ OutputError::FormatRejected { .. }) => {
                    notes.push(format!("Exclusive: {e}; đang dùng Shared"));
                    self.open_output(ShareMode::Shared)
                }
                r => r,
            }
        } else {
            self.open_output(ShareMode::Shared)
        };
        self.output_result(result, notes);
    }

    fn output_result(&mut self, result: Result<OutputSlot, OutputError>, notes: Vec<String>) {
        match result {
            Ok(slot) => {
                self.negotiated = Some(slot.out.negotiated().clone());
                self.restart_timeline();
                self.eof_sent = slot.shared.eof();
                self.out = Some(slot);
                self.out_key = self.track_format.map(|f| self.key_for(f));
                self.fallback = (!notes.is_empty()).then(|| notes.join("  ·  "));
                self.core.output_opened();
            }
            Err(OutputError::DeviceLost) => self.apply(Event::OutputLost),
            Err(e) => {
                // Rút ra lúc không phát thì bây giờ mới biết.
                self.lost |= matches!(e, OutputError::DeviceNotFound(_));
                self.apply(Event::OutputOpenFailed(e.to_string()));
            }
        }
    }

    fn wants_dop(&self, dsd_rate: Option<u32>) -> bool {
        match (dsd_rate.and_then(dsd_multiple), self.config.dop_max) {
            (Some((mult, _)), Some(max)) => mult <= max,
            _ => false,
        }
    }

    /// Mở lại file ở dạng DoP hoặc PCM ở luồng phụ, rồi mở output. Chỉ gọi khi không có output.
    fn switch_source(&mut self, dop: bool, no_dop: Option<String>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let open = if dop {
            self.backends.open_dop_source.clone()
        } else {
            self.backends.open_source.clone()
        };
        let mut job = Job::spawn(move || open(&path));
        job.poll(OPEN_GRACE);
        self.switching = Some(Switch { job, dop, no_dop });
        self.continue_switch();
    }

    /// Xem bản DoP/PCM đang mở đã xong chưa; xong thì mở output. Lỗi thì nguồn cũ còn nguyên.
    fn continue_switch(&mut self) {
        let Some(result) = self.switching.as_mut().and_then(|s| s.job.take()) else {
            return;
        };
        let Some(Switch { dop, no_dop, .. }) = self.switching.take() else {
            return;
        };
        let want = if dop {
            StreamKind::Dop
        } else {
            StreamKind::Pcm
        };
        let result = result.and_then(|s| match s.info().kind == want {
            true => Ok(s),
            false => Err("nguồn sai dạng".to_string()),
        });
        match result {
            Ok(new) => {
                if let Some(old) = &self.source {
                    let (from, to) = (old.info().sample_rate, new.info().sample_rate);
                    self.latched = position::rescale(self.latched, from, to);
                }
                self.source = Some(new);
                self.fresh = true;
                self.discard_block();
                self.need_resync = true;
                self.open_with(no_dop);
            }
            // Bản DoP không mở được thì phát bản PCM đang có.
            Err(e) if dop => self.open_with(Some(e)),
            Err(e) => self.source_failed(e),
        }
    }

    /// Mở output với ring mới (lần mở hỏng đã tiêu thụ ring cũ).
    /// Dạng dữ liệu luôn suy ra từ nguồn: từ DoP lọt vào đường PCM sẽ thành tiếng ồn cực lớn.
    fn open_output(&self, mode: ShareMode) -> Result<OutputSlot, OutputError> {
        let Some(info) = self.source.as_ref().map(|s| s.info()) else {
            return Err(OutputError::other("chưa có nguồn"));
        };
        let Some(wire) = wire_for(info.kind) else {
            return Err(OutputError::Unsupported("nguồn DSD thô".into()));
        };
        let shared = OutputShared::new();
        shared.set_volume(self.gain());
        shared.set_paused(self.core.state() == PlayState::Paused);
        if self.source_eof {
            shared.set_eof();
        }
        let (tx, rx) = new_ring(info.sample_rate, info.channels, RING_MS);
        let req = OutputRequest {
            device_id: self.device_id.clone(),
            mode,
            wire,
            sample_rate: info.sample_rate,
            channels: info.channels,
        };
        let out = (self.backends.open_output)(req, rx, shared.clone())?;
        Ok(OutputSlot {
            out,
            tx,
            shared,
            sample_rate: info.sample_rate,
            channels: info.channels,
            underruns_mark: 0,
            late_mark: 0,
        })
    }

    /// Đưa nguồn về `frame`. Trả false nếu nguồn lỗi (đã báo DecodeFailed).
    fn resync_source(&mut self, frame: u64) -> bool {
        let Some(src) = self.source.as_mut() else {
            return false;
        };
        let at_start = frame == 0 && self.fresh;
        self.fresh = at_start;
        match if at_start { Ok(0) } else { src.seek(frame) } {
            Ok(actual) => {
                self.decode_failed = None;
                self.latched = actual;
                self.need_resync = false;
                self.source_eof = false;
                self.discard_block();
                true
            }
            Err(e) => {
                self.source_failed(e.to_string());
                false
            }
        }
    }

    fn decode_error(&mut self, msg: String) {
        self.decode_failed = Some(msg.clone());
        self.apply(Event::DecodeFailed(msg));
    }

    fn source_failed(&mut self, e: String) {
        self.need_resync = false;
        self.decode_error(e);
        // Không có output để phát nốt và báo drained: dừng hẳn, giữ thông báo lỗi.
        if self.out.is_none() && self.core.state() != PlayState::Stopped {
            self.apply(Event::Stop);
        }
    }

    fn seek(&mut self, frame: u64) {
        self.drop_ahead();
        self.source_eof = false;
        if let Some(p) = &mut self.pending {
            // Đang chờ ack của lần flush trước: chỉ đổi đích.
            p.target = frame;
            return;
        }
        match &self.out {
            Some(slot) => {
                // Xoá eof cũ TRƯỚC khi flush, để output không thấy eof mà bỏ qua chờ dữ liệu.
                // Vẫn xoá thêm lần nữa sau khi ack.
                slot.shared.clear_stream_flags();
                self.eof_sent = false;
                // Ngừng đẩy mẫu tới khi output ack.
                let epoch = slot.shared.request_flush();
                self.discard_block();
                self.pending = Some(PendingFlush {
                    epoch,
                    deadline: Instant::now() + ACK_TIMEOUT,
                    target: frame,
                });
            }
            None => {
                self.resync_source(frame);
            }
        }
    }

    fn check_flush(&mut self) {
        let Some(p) = &self.pending else { return };
        let Some(slot) = &self.out else {
            self.pending = None;
            return;
        };
        if slot.shared.flush_acked(p.epoch) {
            let target = p.target;
            self.pending = None;
            if let Some(slot) = &self.out {
                slot.shared.clear_stream_flags();
            }
            self.eof_sent = false;
            // frames_played đã về 0 lúc output ack. Nguồn lỗi thì giữ vị trí đích.
            self.latched = target;
            self.restart_timeline();
            if self.resync_source(target) {
                self.restart_timeline();
            }
        } else if slot.shared.finished() {
            // Để monitor_output xử lý (mất thiết bị/lỗi), vị trí chốt là đích seek.
        } else if Instant::now() >= p.deadline {
            // Output không ack: bỏ và mở lại tại đích seek.
            let resume_paused = self.core.state() == PlayState::Paused;
            self.release_output();
            if self.core.state() != PlayState::Stopped {
                self.ensure_output();
                self.effect(Effect::SetPaused(resume_paused));
            }
        }
    }

    fn monitor_output(&mut self) {
        if self.lose_dead_output() {
            self.hold_waiting();
            return;
        }
        if self.opening.is_some() {
            return;
        }
        // Đọc drained TRƯỚC: khi nó bật thì frames_played đã là con số cuối.
        let drained = self.out.as_ref().is_some_and(|s| s.shared.drained());
        let held = self.out.as_ref().is_some_and(|s| s.shared.held_at_stop());
        self.settle();
        // Đang chờ ack thì các số của output còn thuộc về đoạn trước.
        if self.out.is_none() || self.pending.is_some() {
            return;
        }
        if self.timeline.heard(self.played) {
            self.heard = true;
            self.failures = 0;
        }
        let at_mark = held && self.cut.as_ref().is_some_and(|c| self.played == c.mark);
        if (at_mark || self.eof_sent && drained)
            && self.timeline.len() == 0
            && self.core.state() == PlayState::Playing
        {
            self.track_ended();
        }
    }

    // ---------- đẩy mẫu ----------

    fn discard_block(&mut self) {
        self.block_off = self.block.len();
    }

    /// Đọc nguồn và đẩy vào ring. Trả true nếu còn việc ngay (không cần chờ).
    fn push(&mut self) -> bool {
        if self.pending.is_some()
            || self.cut.is_some()
            || self.eof_sent
            || self.out.is_none()
            || self.source.is_none()
        {
            return false;
        }
        // Output có thể được giữ qua nhiều bài: chốt chặn cuối để từ DoP không lọt vào đường PCM.
        let reading = self.timeline.reading().map(|t| &t.source);
        let kind = reading.or(self.source.as_ref()).map(|s| s.info().kind);
        if !kind.is_some_and(|k| self.fits_output(k)) {
            self.apply(Event::OutputFailed(
                "dạng dữ liệu của bài không khớp đầu ra".into(),
            ));
            return false;
        }
        for _ in 0..PUSH_BUDGET {
            if self.block_off >= self.block.len() {
                if self.eof_sent {
                    return false;
                }
                if self.source_eof {
                    match self.try_join() {
                        Join::Joined => {}
                        Join::Wait => return false,
                        Join::End => {
                            // Không có gì để nối: phần cuối bài được đệm im lặng.
                            let Some(tail) = self.tail.take() else {
                                self.send_eof();
                                return false;
                            };
                            self.block = Block::Pcm(tail.padded().to_vec());
                            self.block_off = 0;
                            continue;
                        }
                    }
                }
                let reading = self.timeline.reading_mut().map(|t| &mut t.source);
                let Some(src) = reading.or(self.source.as_mut()) else {
                    return false;
                };
                self.fresh = false;
                match src.read(&mut self.block) {
                    Ok(ReadStatus::Data) if matches!(self.block, Block::Pcm(_)) => {
                        self.block_off = 0;
                    }
                    Ok(ReadStatus::Data) => {
                        self.reading_ended(Some("nguồn trả DSD cho đường PCM".into()));
                    }
                    Ok(ReadStatus::EndOfStream) => self.reading_ended(None),
                    Err(e) => self.reading_ended(Some(e.to_string())),
                }
                continue;
            }
            let Some(slot) = self.out.as_mut() else {
                return false;
            };
            let channels = slot.channels;
            let Block::Pcm(samples) = &self.block else {
                return false;
            };
            let pushed = push_frames(&mut slot.tx, &samples[self.block_off..], channels);
            self.block_off += pushed;
            self.timeline
                .add_pushed((pushed / usize::from(channels.max(1))) as u64);
            if self.block_off < samples.len() {
                // Ring đầy.
                return false;
            }
        }
        true
    }

    fn publish(&mut self) {
        let pos = self.position();
        let (underruns, late_wakes) = self.out.as_ref().map_or((0, 0), OutputSlot::counters);
        let underruns = self.underruns_before + underruns;
        let late_wakes = self.late_before + late_wakes;
        let state = self.state();
        let queue = self.queue.version();
        let mut st = lock(&self.status);
        st.late_wakes = late_wakes;
        st.config = self.config;
        if st.fallback != self.fallback {
            st.fallback = self.fallback.clone();
        }
        st.state = state;
        if st.queue.version != queue {
            st.queue = Arc::new(self.queue.snapshot());
        }
        if st.notice != self.notice {
            st.notice = self.notice.clone();
        }
        st.position_frames = pos;
        st.underruns = underruns;
        st.volume = self.gain();
        st.awaiting_play = self.awaiting_play;
        st.slept = self.slept;
        st.open_held = self.open_held;
        st.remote_refused = self.remote_refused;
        st.refusals = self.refusals;
        st.opening = self.opening.is_some() || self.switching.is_some();
        st.resume = self.resume.as_ref().map(|r| r.spot);
        st.restored = self.restored;
        if st.error.as_ref() != self.core.error() {
            st.error = self.core.error().cloned();
        }
        if st.path != self.path {
            st.path = self.path.clone();
        }
        // Cùng khoá với vị trí: đổi giữa PCM và DoP thì đơn vị frame đổi theo.
        let info = self.source.as_ref().map(|s| s.info());
        if st.info.as_ref() != info {
            st.info = info.cloned();
        }
        if st.negotiated != self.negotiated {
            st.negotiated = self.negotiated.clone();
        }
        if st.device_id != self.device_id {
            st.device_id = self.device_id.clone();
        }
    }
}

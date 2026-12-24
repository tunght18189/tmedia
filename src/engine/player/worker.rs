//! Luồng decode: nhận lệnh, đọc nguồn, đẩy mẫu vào ring, theo dõi output.
//!
//! Không bao giờ chặn lâu: ring đầy, đang pause hay đang chờ ack flush thì vẫn nhận lệnh
//! (chờ lệnh có timeout ngắn).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::core::{Effect, Event, PlayState, PlayerCore};
use super::{
    Backends, Command, OutputConfig, PlayerStatus, Queue, RESTART_SECS, coalesce_seeks, lock,
    position,
};
use crate::engine::decode::{Block, DecodeError, ReadStatus, Source, StreamKind, dsd_multiple};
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

struct OutputSlot {
    out: Box<dyn Output>,
    tx: rtrb::Producer<f32>,
    shared: Arc<OutputShared>,
    /// Bộ đếm của output lúc bài hiện tại bắt đầu (output có thể được giữ qua nhiều bài).
    underruns_mark: u64,
    late_mark: u64,
}

impl OutputSlot {
    fn dead(&self) -> bool {
        self.shared.finished() || self.shared.device_lost() || self.shared.failed()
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

/// Những gì quyết định kết quả mở output, trên cùng thiết bị và cấu hình. Hai bài trùng khoá thì
/// dùng chung được output đang mở, kể cả khi nó đã lùi từ DoP về PCM hay từ Exclusive về Shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FormatKey {
    /// Tần số của bản PCM.
    sample_rate: u32,
    channels: u16,
    /// Tốc độ DSD nếu bài này muốn phát qua DoP.
    dop_rate: Option<u32>,
}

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
    /// Số bài lỗi liên tiếp mà chưa phát được frame nào.
    failures: usize,
    notice: Option<String>,

    source: Option<Box<dyn Source>>,
    path: Option<PathBuf>,
    block: Block,
    /// Vị trí (mẫu) trong `block` chưa đẩy vào ring.
    block_off: usize,
    source_eof: bool,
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
    /// Frame của nguồn ứng với `frames_played = 0` của output hiện tại.
    base: u64,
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
            failures: 0,
            notice: None,
            fresh: false,
            track_format: None,
            heard: false,
            decode_failed: None,
            out_key: None,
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
            base: 0,
            latched: 0,
            need_resync: false,
            underruns_before: 0,
            late_before: 0,
            fallback: None,
            volume: volume.clamp(0.0, 1.0),
            device_id,
            config,
            awaiting_play: config.locks_gain(),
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
                self.command(cmd);
            }
            if disconnected {
                break;
            }
            self.check_flush();
            self.monitor_output();
            self.continue_skip();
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
            Command::Open { paths, autoplay } => {
                if !paths.is_empty() {
                    self.queue.replace(paths);
                    self.queue.advance(false);
                    self.load(Dir::Forward, self.start_state(autoplay));
                }
            }
            Command::Enqueue { paths, autoplay } => {
                // Bài đã xoá khỏi hàng đợi có thể còn đang phát nốt: không ngắt nó.
                let idle = self.queue.is_empty() && self.state() == PlayState::Stopped;
                self.queue.append(paths);
                if idle && self.queue.advance(false) {
                    self.load(Dir::Forward, self.start_state(autoplay));
                }
            }
            Command::Remove(ids) => self.queue.remove(&ids),
            Command::MoveBefore { ids, before } => self.queue.move_before(&ids, before),
            Command::ClearQueue => self.queue.clear(),
            Command::Jump { id, autoplay } => {
                if self.queue.jump(id) {
                    self.load(Dir::Forward, self.start_state(autoplay));
                }
            }
            Command::Next => {
                if self.queue.advance(false) {
                    self.load(Dir::Forward, self.state());
                }
            }
            Command::Previous => self.previous(),
            Command::SetRepeat(r) => self.queue.set_repeat(r),
            Command::SetShuffle(on) => self.queue.set_shuffle(on),
            Command::Play => self.play_pressed(false),
            Command::TogglePause => self.play_pressed(true),
            Command::Pause => {
                if let Some(s) = &mut self.skip
                    && s.state == PlayState::Playing
                {
                    s.state = PlayState::Paused;
                }
                self.apply(Event::Pause);
            }
            Command::Stop => {
                self.skip = None;
                self.apply(Event::Stop);
            }
            Command::Seek(secs) => {
                if let Some(info) = self.source.as_ref().map(|s| s.info().clone()) {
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
                if hold {
                    self.awaiting_play = true;
                    if let Some(s) = &mut self.skip
                        && s.state == PlayState::Playing
                    {
                        s.state = PlayState::Paused;
                    }
                    self.apply(Event::OutputHeld);
                } else {
                    self.apply(Event::DeviceChanged);
                }
            }
            Command::Shutdown => {}
        }
    }

    /// Người dùng bấm Phát (hoặc nút phát/tạm dừng nếu `toggle`).
    fn play_pressed(&mut self, toggle: bool) {
        if self.source.is_none() && self.queue.is_empty() {
            return;
        }
        self.awaiting_play = false;
        if let Some(s) = &mut self.skip {
            s.state = if toggle && s.state == PlayState::Playing {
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
        } else if self.queue.current().is_some() || self.queue.advance(false) {
            // Bài đang chọn lần trước không mở được: thử lại.
            self.load(Dir::Forward, PlayState::Playing);
        }
    }

    /// Trạng thái người dùng đang thấy: đang bỏ qua file lỗi vẫn tính là đang phát.
    fn state(&self) -> PlayState {
        self.skip
            .as_ref()
            .map_or_else(|| self.core.state(), |s| s.state)
    }

    fn start_state(&self, autoplay: bool) -> PlayState {
        if autoplay && !self.awaiting_play {
            PlayState::Playing
        } else {
            PlayState::Stopped
        }
    }

    fn previous(&mut self) {
        let rate = self.source.as_ref().map(|s| s.info().sample_rate);
        let secs = rate.map_or(0.0, |r| position::frames_to_secs(self.position(), r));
        if secs <= RESTART_SECS && self.queue.back() {
            self.load(Dir::Back, self.state());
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
                self.base = 0;
                self.need_resync = self.source.is_some();
            }
            Effect::SeekTo(frame) => self.seek(frame),
            Effect::EndOfStream => {
                self.source_eof = true;
                self.discard_block();
                if let Some(slot) = &self.out {
                    slot.shared.set_eof();
                }
            }
        }
    }

    // ---------- chuyển bài ----------

    /// Nạp bài đang chọn của hàng đợi theo yêu cầu người dùng, từ đầu bài.
    fn load(&mut self, dir: Dir, state: PlayState) {
        self.failures = 0;
        self.notice = None;
        self.try_load(dir, state);
    }

    fn try_load(&mut self, dir: Dir, mut state: PlayState) {
        self.skip = None;
        let (Some(id), Some(path)) = (self.queue.current(), self.queue.current_path()) else {
            return;
        };
        // Output đang giữ đã hỏng mà chưa kịp xử lý: tạm dừng và báo như khi mất thiết bị, không
        // lặng lẽ mở lại.
        if state != PlayState::Stopped && self.lose_dead_output() {
            state = PlayState::Paused;
        }
        match (self.backends.open_source)(&path) {
            Ok(src) if src.info().kind == StreamKind::Pcm => {
                self.queue.mark_failed(id, false);
                self.set_track(src, &path, state);
                self.apply(Event::Opened { state });
            }
            r => {
                let msg = match r {
                    Ok(_) => "nguồn trả DSD thô cho đường PCM".to_string(),
                    Err(e) => e.to_string(),
                };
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
        let name = path.file_name().unwrap_or(path.as_os_str());
        let name = name.to_string_lossy();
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
    fn set_track(&mut self, src: Box<dyn Source>, path: &Path, state: PlayState) {
        let info = src.info();
        let format = FormatKey {
            sample_rate: info.sample_rate,
            channels: info.channels,
            dop_rate: info.dsd_rate,
        };
        let mut src = src;
        let keep = state != PlayState::Stopped
            && self.out_key == Some(self.key_for(format))
            && match self.negotiated.as_ref().map(|n| n.wire) {
                Some(WireFormat::Pcm) => true,
                Some(WireFormat::Dop) => match (self.backends.open_dop_source)(path) {
                    Ok(dop) if dop.info().kind == StreamKind::Dop => {
                        src = dop;
                        true
                    }
                    // Để ensure_output thử lại, rồi lùi về PCM và ghi lý do.
                    _ => false,
                },
                None => false,
            };
        if !keep {
            self.release_output();
        }
        self.source = Some(src);
        self.path = Some(path.to_path_buf());
        self.track_format = Some(format);
        self.fresh = true;
        self.need_resync = false;
        self.discard_block();
        self.source_eof = false;
        self.heard = false;
        self.decode_failed = None;
        self.base = 0;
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

    /// Hết bài: sang bài kế, hoặc dừng nếu hết hàng đợi.
    fn track_ended(&mut self) {
        let failure = match self.decode_failed.take() {
            Some(m) => Some(m),
            None if !self.heard => Some("không có mẫu âm thanh nào".into()),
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
            Some(slot) => position::current_position(self.base, slot.shared.frames_played(), total),
            None => self.latched,
        }
    }

    fn release_output(&mut self) {
        // Chốt vị trí TRƯỚC khi bỏ output, để phát tiếp đúng chỗ.
        self.latched = self.position();
        self.pending = None;
        if let Some(slot) = self.out.take() {
            let (underruns, late) = slot.counters();
            slot.out.stop();
            self.underruns_before += underruns;
            self.late_before += late;
            self.need_resync = self.source.is_some();
            self.discard_block();
        }
        self.negotiated = None;
        self.out_key = None;
        self.fallback = None;
    }

    fn ensure_output(&mut self) {
        if self.out.is_some() {
            return;
        }
        self.fallback = None;
        let Some(info) = self.source.as_ref().map(|s| s.info().clone()) else {
            return;
        };
        let mut notes: Vec<String> = Vec::new();
        let mut dop = self.wants_dop(info.dsd_rate);
        if dop != (info.kind == StreamKind::Dop)
            && let Err(e) = self.switch_source(dop)
        {
            if !dop {
                return self.source_failed(e);
            }
            notes.push(format!("DoP: {e}; đang phát PCM"));
            dop = false;
        }
        if self.need_resync && !self.resync_source(self.latched) {
            return;
        }
        if dop {
            match self.open_output(ShareMode::Exclusive) {
                // Bận, bị cấm, đã rút: PCM Exclusive cũng sẽ hỏng, nên báo lỗi luôn.
                Err(
                    e @ (OutputError::FormatRejected { .. }
                    | OutputError::Unsupported(_)
                    | OutputError::Wasapi { .. }),
                ) => {
                    notes.push(format!("DoP: {e}; đang phát PCM"));
                    if let Err(e) = self.switch_source(false) {
                        return self.source_failed(e);
                    }
                    if !self.resync_source(self.latched) {
                        return;
                    }
                }
                r => return self.output_result(r, notes),
            }
        }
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
                self.base = self.latched;
                self.out = Some(slot);
                self.out_key = self.track_format.map(|f| self.key_for(f));
                self.fallback = (!notes.is_empty()).then(|| notes.join("  ·  "));
                self.core.output_opened();
            }
            Err(OutputError::DeviceLost) => self.apply(Event::OutputLost),
            Err(e) => self.apply(Event::OutputOpenFailed(e.to_string())),
        }
    }

    fn wants_dop(&self, dsd_rate: Option<u32>) -> bool {
        match (dsd_rate.and_then(dsd_multiple), self.config.dop_max) {
            (Some((mult, _)), Some(max)) => mult <= max,
            _ => false,
        }
    }

    /// Mở lại file ở dạng DoP hoặc PCM, giữ nguyên vị trí. Chỉ gọi khi không có output.
    /// Lỗi thì nguồn cũ còn nguyên.
    fn switch_source(&mut self, dop: bool) -> Result<(), DecodeError> {
        let (Some(old), Some(path)) = (&self.source, &self.path) else {
            return Ok(());
        };
        let open = if dop {
            &self.backends.open_dop_source
        } else {
            &self.backends.open_source
        };
        let new = open(path)?;
        let want = if dop {
            StreamKind::Dop
        } else {
            StreamKind::Pcm
        };
        if new.info().kind != want {
            return Err(DecodeError::Unsupported("nguồn sai dạng".into()));
        }
        self.latched =
            position::rescale(self.latched, old.info().sample_rate, new.info().sample_rate);
        self.source = Some(new);
        self.fresh = true;
        self.discard_block();
        self.need_resync = true;
        Ok(())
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
                self.base = actual;
                self.need_resync = false;
                self.source_eof = false;
                self.discard_block();
                true
            }
            Err(e) => {
                self.source_failed(e);
                false
            }
        }
    }

    fn decode_error(&mut self, msg: String) {
        self.decode_failed = Some(msg.clone());
        self.apply(Event::DecodeFailed(msg));
    }

    fn source_failed(&mut self, e: DecodeError) {
        self.need_resync = false;
        self.decode_error(e.to_string());
        // Không có output để phát nốt và báo drained: dừng hẳn, giữ thông báo lỗi.
        if self.out.is_none() && self.core.state() != PlayState::Stopped {
            self.apply(Event::Stop);
        }
    }

    fn seek(&mut self, frame: u64) {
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
            self.resync_source(target);
            if let Some(slot) = &self.out {
                // frames_played đã về 0 lúc output ack.
                self.base = self.latched;
                if self.source_eof {
                    slot.shared.set_eof();
                }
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
            return;
        }
        let Some(slot) = &self.out else { return };
        // Đang chờ ack thì các số của output còn thuộc về đoạn trước.
        if self.pending.is_some() {
            return;
        }
        if slot.shared.frames_played() > 0 {
            self.heard = true;
            self.failures = 0;
        }
        if self.source_eof && slot.shared.drained() && self.core.state() == PlayState::Playing {
            self.track_ended();
        }
    }

    // ---------- đẩy mẫu ----------

    fn discard_block(&mut self) {
        self.block_off = self.block.len();
    }

    /// Đọc nguồn và đẩy vào ring. Trả true nếu còn việc ngay (không cần chờ).
    fn push(&mut self) -> bool {
        if self.pending.is_some() || self.source_eof || self.out.is_none() || self.source.is_none()
        {
            return false;
        }
        // Output có thể được giữ qua nhiều bài: chốt chặn cuối để từ DoP không lọt vào đường PCM.
        let wire = self.source.as_ref().and_then(|s| wire_for(s.info().kind));
        if wire.is_none() || wire != self.negotiated.as_ref().map(|n| n.wire) {
            self.apply(Event::OutputFailed(
                "dạng dữ liệu của bài không khớp đầu ra".into(),
            ));
            return false;
        }
        for _ in 0..PUSH_BUDGET {
            if self.block_off >= self.block.len() {
                let Some(src) = self.source.as_mut() else {
                    return false;
                };
                self.fresh = false;
                match src.read(&mut self.block) {
                    Ok(ReadStatus::Data) => self.block_off = 0,
                    Ok(ReadStatus::EndOfStream) => {
                        self.apply_end_of_stream();
                        return false;
                    }
                    Err(e) => {
                        self.decode_error(e.to_string());
                        return false;
                    }
                }
                if !matches!(self.block, Block::Pcm(_)) {
                    self.decode_error("nguồn trả DSD cho đường PCM".into());
                    return false;
                }
            }
            let (Some(slot), Some(src)) = (self.out.as_mut(), self.source.as_ref()) else {
                return false;
            };
            let Block::Pcm(samples) = &self.block else {
                return false;
            };
            let pushed = push_frames(
                &mut slot.tx,
                &samples[self.block_off..],
                src.info().channels,
            );
            self.block_off += pushed;
            if self.block_off < samples.len() {
                // Ring đầy.
                return false;
            }
        }
        true
    }

    fn apply_end_of_stream(&mut self) {
        // Đẩy mẫu cuối xong rồi mới đặt eof (Release trong set_eof).
        self.source_eof = true;
        if let Some(slot) = &self.out {
            slot.shared.set_eof();
        }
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

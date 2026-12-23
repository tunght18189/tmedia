//! Luồng decode: nhận lệnh, đọc nguồn, đẩy mẫu vào ring, theo dõi output.
//!
//! Không bao giờ chặn lâu: ring đầy, đang pause hay đang chờ ack flush thì vẫn nhận lệnh
//! (chờ lệnh có timeout ngắn).

use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::core::{Effect, Event, PlayState, PlayerCore};
use super::{Backends, Command, OutputConfig, PlayerStatus, coalesce_seeks, lock, position};
use crate::engine::decode::{
    Block, DecodeError, ReadStatus, Source, StreamInfo, StreamKind, dsd_multiple,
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

struct OutputSlot {
    out: Box<dyn Output>,
    tx: rtrb::Producer<f32>,
    shared: Arc<OutputShared>,
}

struct PendingFlush {
    epoch: u32,
    deadline: Instant,
    target: u64,
}

pub(super) struct Worker {
    backends: Backends,
    rx: mpsc::Receiver<Command>,
    status: Arc<Mutex<PlayerStatus>>,
    core: PlayerCore,

    source: Option<Box<dyn Source>>,
    path: Option<PathBuf>,
    block: Block,
    /// Vị trí (mẫu) trong `block` chưa đẩy vào ring.
    block_off: usize,
    source_eof: bool,

    out: Option<OutputSlot>,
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
        Self {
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
            busy = self.push();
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
            Command::Open { path, autoplay } => self.open(path, autoplay && !self.awaiting_play),
            Command::Play => {
                self.play_pressed();
                self.apply(Event::Play);
            }
            Command::Pause => self.apply(Event::Pause),
            Command::TogglePause => {
                self.play_pressed();
                self.apply(Event::TogglePause);
            }
            Command::Stop => self.apply(Event::Stop),
            Command::Seek(secs) => {
                if let Some(info) = self.source.as_ref().map(|s| s.info().clone()) {
                    let f = position::secs_to_frames(secs, info.sample_rate, info.total_frames);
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
                    self.apply(Event::OutputHeld);
                } else {
                    self.apply(Event::DeviceChanged);
                }
            }
            Command::Shutdown => {}
        }
    }

    /// Người dùng bấm Phát khi đã có bài.
    fn play_pressed(&mut self) {
        if self.source.is_some() {
            self.awaiting_play = false;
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

    fn open(&mut self, path: PathBuf, autoplay: bool) {
        self.release_output();
        self.source = None;
        self.path = None;
        self.discard_block();
        self.source_eof = false;
        self.base = 0;
        self.latched = 0;
        self.need_resync = false;
        self.underruns_before = 0;
        self.late_before = 0;
        match (self.backends.open_source)(&path) {
            Ok(src) if src.info().kind != StreamKind::Pcm => {
                self.apply(Event::OpenFailed("nguồn trả DSD thô cho đường PCM".into()));
            }
            Ok(src) => {
                self.source = Some(src);
                self.path = Some(path);
                self.apply(Event::Opened { autoplay });
            }
            Err(e) => self.apply(Event::OpenFailed(e.to_string())),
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
            slot.out.stop();
            self.underruns_before += slot.shared.underruns();
            self.late_before += slot.shared.late_wakes();
            self.need_resync = self.source.is_some();
            self.discard_block();
        }
        self.negotiated = None;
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
        let mut dop = self.wants_dop(&info);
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
                self.fallback = (!notes.is_empty()).then(|| notes.join("  ·  "));
                self.core.output_opened();
            }
            Err(OutputError::DeviceLost) => self.apply(Event::OutputLost),
            Err(e) => self.apply(Event::OutputOpenFailed(e.to_string())),
        }
    }

    fn wants_dop(&self, info: &StreamInfo) -> bool {
        match (info.dsd_rate.and_then(dsd_multiple), self.config.dop_max) {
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
        let wire = match info.kind {
            StreamKind::Pcm => WireFormat::Pcm,
            StreamKind::Dop => WireFormat::Dop,
            StreamKind::Dsd => {
                return Err(OutputError::Unsupported("nguồn DSD thô".into()));
            }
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
        Ok(OutputSlot { out, tx, shared })
    }

    /// Đưa nguồn về `frame`. Trả false nếu nguồn lỗi (đã báo DecodeFailed).
    fn resync_source(&mut self, frame: u64) -> bool {
        let Some(src) = self.source.as_mut() else {
            return false;
        };
        match src.seek(frame) {
            Ok(actual) => {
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

    fn source_failed(&mut self, e: DecodeError) {
        self.need_resync = false;
        self.apply(Event::DecodeFailed(e.to_string()));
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
        let Some(slot) = &self.out else { return };
        let sh = &slot.shared;
        if sh.finished() || sh.device_lost() || sh.failed() {
            if sh.device_lost() {
                self.apply(Event::OutputLost);
            } else {
                self.apply(Event::OutputFailed("luồng output đã dừng".into()));
            }
        } else if self.pending.is_none() && self.source_eof && sh.drained() {
            self.apply(Event::Drained);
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
        for _ in 0..PUSH_BUDGET {
            if self.block_off >= self.block.len() {
                let Some(src) = self.source.as_mut() else {
                    return false;
                };
                match src.read(&mut self.block) {
                    Ok(ReadStatus::Data) => self.block_off = 0,
                    Ok(ReadStatus::EndOfStream) => {
                        self.apply_end_of_stream();
                        return false;
                    }
                    Err(e) => {
                        self.apply(Event::DecodeFailed(e.to_string()));
                        return false;
                    }
                }
                if !matches!(self.block, Block::Pcm(_)) {
                    self.apply(Event::DecodeFailed("nguồn trả DSD cho đường PCM".into()));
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
        let underruns =
            self.underruns_before + self.out.as_ref().map_or(0, |s| s.shared.underruns());
        let late_wakes = self.late_before + self.out.as_ref().map_or(0, |s| s.shared.late_wakes());
        let mut st = lock(&self.status);
        st.late_wakes = late_wakes;
        st.config = self.config;
        if st.fallback != self.fallback {
            st.fallback = self.fallback.clone();
        }
        st.state = self.core.state();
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

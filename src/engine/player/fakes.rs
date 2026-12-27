//! Nguồn và output giả cho test player. Output giả chạy luồng riêng và dùng `fill()` thật,
//! nên flush/ack, priming, eof/drained giống hệt output thật.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::Backends;
use crate::engine::decode::{Block, DecodeError, ReadStatus, Source, StreamInfo, StreamKind};
use crate::engine::output::{
    DopFillState, FillState, NegotiatedFormat, Output, OutputError, OutputRequest, OutputShared,
    SampleLayout, ShareMode, WireFormat, fill, fill_dop,
};

pub const RATE: u32 = 48_000;
pub const CH: u16 = 2;
/// Bài mặc định: 60 giây.
pub const TOTAL: u64 = RATE as u64 * 60;
/// Output giả lấy 480 frame (10 ms) mỗi ~1 ms: nhanh gấp ~10 lần thời gian thực.
const FRAMES_PER_TICK: usize = 480;
/// Nguồn "@k" bản PCM: mẫu trái là (k * TAG_STEP + frame) / 2^23, mẫu phải là mẫu trái / 2^k.
/// Đọc ra được số bài kể cả khi đang ramp âm lượng.
pub const TAG_STEP: u32 = 100_000;

pub struct FakeSource {
    info: StreamInfo,
    tag: Option<u32>,
    pos: u64,
    fail_at: Option<u64>,
    no_seek: bool,
    seeks: Arc<AtomicUsize>,
}

impl Source for FakeSource {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError> {
        let buf = out.pcm_mut();
        buf.clear();
        if let Some(f) = self.fail_at
            && self.pos >= f
        {
            return Err(DecodeError::Corrupt("giả lập hỏng".into()));
        }
        let total = self.info.total_frames.unwrap_or(0);
        if self.pos >= total {
            return Ok(ReadStatus::EndOfStream);
        }
        let n = (total - self.pos).min(1024);
        for i in 0..n {
            let v = match self.info.kind {
                StreamKind::Dop => 30_000.0,
                _ => ((self.pos + i) % 1000) as f32 / 2000.0,
            };
            let mut frame = [v; CH as usize];
            if let Some(tag) = self.tag {
                let at = (self.pos + i) as u32;
                frame = if self.info.kind == StreamKind::Dop {
                    [(tag << 12 | at & 0xFFF) as f32; 2]
                } else {
                    let left = (tag * TAG_STEP + at % TAG_STEP) as f32 / (1 << 23) as f32;
                    [left, left / (1 << tag) as f32]
                };
            }
            buf.extend(&frame[..usize::from(self.info.channels)]);
        }
        self.pos += n;
        Ok(ReadStatus::Data)
    }

    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError> {
        self.seeks.fetch_add(1, Ordering::SeqCst);
        if self.no_seek {
            return Err(DecodeError::Corrupt("giả lập không seek được".into()));
        }
        self.pos = frame.min(self.info.total_frames.unwrap_or(0));
        Ok(self.pos)
    }
}

/// Điều khiển output giả. Các cờ `lose`/`fail`/`quit` dùng một lần.
#[derive(Default)]
pub struct FakeCtl {
    /// Lỗi khi mở DoP (`None` = mở được).
    pub dop_error: Mutex<Option<OutputError>>,
    /// Đường PCM nhận mẫu vượt ±1: từ DoP đã lọt vào.
    pub overload: AtomicBool,
    /// Lỗi khi mở Exclusive PCM (`None` = mở được).
    pub exclusive_error: Mutex<Option<OutputError>>,
    /// Chế độ và dạng dữ liệu của từng lần mở, kể cả lần bị từ chối.
    pub modes: Mutex<Vec<(ShareMode, WireFormat)>>,
    /// Output mở ra ở dạng ngược với yêu cầu (PCM thay DoP, DoP thay PCM), và báo đúng như thế.
    pub swap_wire: AtomicBool,
    /// Số mẫu nhiều nhất từng thấy trong ring.
    pub received: AtomicUsize,
    /// Ghi lại mọi thứ đã gửi ra thiết bị.
    pub record: AtomicBool,
    /// Nghỉ thêm chừng này mili giây giữa hai lần lấp, cho nguồn giải mã chậm.
    pub extra_ms: AtomicUsize,
    /// Lấp 20 lần liền mỗi nhịp (200 ms): như khi luồng decode bị hệ điều hành cho nghỉ lâu.
    pub burst: AtomicBool,
    /// Lần đặt vạch kế tiếp tới muộn: output lấp bằng giá trị cũ cho tới khi vượt vạch.
    pub miss_stop: AtomicBool,
    pub pcm_out: Mutex<Vec<f32>>,
    pub dop_out: Mutex<Vec<u32>>,
    pub alive: AtomicUsize,
    pub opened: AtomicUsize,
    pub stall: AtomicBool,
    pub lose: AtomicBool,
    pub fail: AtomicBool,
    pub quit: AtomicBool,
    pub refuse_open: AtomicBool,
    /// (thiết bị, gain) mà các output đã thấy, bỏ lặp liên tiếp.
    pub gains: Mutex<Vec<(Option<String>, f32)>>,
    pub last_device: Mutex<Option<Option<String>>>,
    pub source_seeks: Arc<AtomicUsize>,
    /// File "slow" mở mất chừng này mili giây; 0 là 400.
    pub slow_ms: AtomicUsize,
    /// Mọi lần mở file, kể cả lần hỏng.
    pub source_opens: Mutex<Vec<String>>,
    /// Không file nào mở được: ổ chưa nối.
    pub offline: AtomicBool,
}

struct FakeOutput {
    negotiated: NegotiatedFormat,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Output for FakeOutput {
    fn negotiated(&self) -> &NegotiatedFormat {
        &self.negotiated
    }
    fn stop(self: Box<Self>) {
        drop(self);
    }
}

impl Drop for FakeOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn open_fake_output(
    ctl: &Arc<FakeCtl>,
    mut req: OutputRequest,
    mut rx: rtrb::Consumer<f32>,
    shared: Arc<OutputShared>,
) -> Result<Box<dyn Output>, OutputError> {
    if let Ok(mut d) = ctl.last_device.lock() {
        *d = Some(req.device_id.clone());
    }
    if let Ok(mut m) = ctl.modes.lock() {
        m.push((req.mode, req.wire));
    }
    let error = match req.wire {
        WireFormat::Dop => &ctl.dop_error,
        WireFormat::Pcm => &ctl.exclusive_error,
    };
    if req.mode == ShareMode::Exclusive
        && let Ok(e) = error.lock()
        && let Some(e) = e.as_ref()
    {
        return Err(e.clone());
    }
    if ctl.refuse_open.load(Ordering::SeqCst) {
        return Err(OutputError::DeviceNotFound("giả".into()));
    }
    if ctl.swap_wire.load(Ordering::SeqCst) {
        req.wire = match req.wire {
            WireFormat::Pcm => WireFormat::Dop,
            WireFormat::Dop => WireFormat::Pcm,
        };
    }
    ctl.alive.fetch_add(1, Ordering::SeqCst);
    ctl.opened.fetch_add(1, Ordering::SeqCst);
    let stop = Arc::new(AtomicBool::new(false));
    let (c, s) = (ctl.clone(), stop.clone());
    let ch = req.channels;
    let device = req.device_id.clone();
    let thread = thread::spawn(move || {
        let mut st = FillState::new(ch, req.sample_rate, &shared);
        let mut dop = DopFillState::new(ch, req.sample_rate, &shared);
        let mut words = vec![0; FRAMES_PER_TICK * usize::from(ch)];
        let mut buf = vec![0.0f32; FRAMES_PER_TICK * usize::from(ch)];
        loop {
            if s.load(Ordering::SeqCst) {
                break;
            }
            if c.lose.swap(false, Ordering::SeqCst) {
                shared.mark_device_lost();
                break;
            }
            if c.fail.swap(false, Ordering::SeqCst) {
                shared.mark_failed();
                break;
            }
            if c.quit.swap(false, Ordering::SeqCst) {
                break;
            }
            if let Ok(mut g) = c.gains.lock() {
                let now = (device.clone(), shared.volume());
                if g.last() != Some(&now) {
                    g.push(now);
                }
            }
            c.received.fetch_max(rx.slots(), Ordering::SeqCst);
            let mut missed = None;
            if c.miss_stop.load(Ordering::SeqCst) {
                missed = shared.take_stop_at();
                if let Some(m) = missed.take_if(|m| shared.frames_played() > *m) {
                    shared.set_stop_at(m);
                    c.miss_stop.store(false, Ordering::SeqCst);
                }
            }
            if !c.stall.load(Ordering::SeqCst) {
                match req.wire {
                    WireFormat::Pcm => {
                        if c.burst.load(Ordering::SeqCst) {
                            for _ in 1..20 {
                                fill(&mut st, &mut rx, &shared, &mut buf, 0);
                            }
                        }
                        fill(&mut st, &mut rx, &shared, &mut buf, 0);
                        if c.record.load(Ordering::SeqCst)
                            && let Ok(mut o) = c.pcm_out.lock()
                        {
                            o.extend(&buf);
                        }
                        if buf.iter().any(|s| s.abs() > 1.0) {
                            c.overload.store(true, Ordering::SeqCst);
                        }
                    }
                    WireFormat::Dop => {
                        fill_dop(&mut dop, &mut rx, &shared, &mut words, 0);
                        if c.record.load(Ordering::SeqCst)
                            && let Ok(mut o) = c.dop_out.lock()
                        {
                            o.extend(&words);
                        }
                    }
                }
            }
            if let Some(m) = missed {
                shared.set_stop_at(m);
            }
            let extra = c.extra_ms.load(Ordering::SeqCst) as u64;
            thread::sleep(Duration::from_millis(1 + extra));
        }
        c.received.fetch_max(rx.slots(), Ordering::SeqCst);
        shared.mark_finished();
        c.alive.fetch_sub(1, Ordering::SeqCst);
    });
    Ok(Box::new(FakeOutput {
        negotiated: NegotiatedFormat {
            device_id: req.device_id.clone().unwrap_or_else(|| "mac-dinh".into()),
            device_name: "Thiết bị giả".into(),
            mode: req.mode,
            wire: req.wire,
            sample_rate: req.sample_rate,
            // Như thiết bị thật: mono được nhân đôi thành 2 kênh.
            channels: req.channels.max(2),
            layout: if req.mode == ShareMode::Exclusive {
                SampleLayout::I32
            } else {
                SampleLayout::F32
            },
            mixer_rate: req.sample_rate,
            buffer_frames: FRAMES_PER_TICK as u32,
        },
        stop,
        thread: Some(thread),
    }))
}

/// Tên file quyết định nguồn giả: "missing" lỗi mở, "dsd" là DSD, "short" dài 0,05 s,
/// "sacd" là file DSD64 họ 48k (PCM ở [`RATE`], DoP ở 4 lần [`RATE`]),
/// "r44" chạy ở 44 100 Hz, "dead" mở được nhưng hỏng ngay từ đầu, "zero" dài 0 mẫu,
/// "mid" dài 1,5 s, "mono" chỉ 1 kênh, "slow" mở chậm ([`FakeCtl::slow_ms`]), "@k" ghi số bài k vào mẫu,
/// "fail" hỏng ở giây thứ 1, "noseek" không seek được, còn lại dài [`TOTAL`].
fn open_fake_source(
    ctl: &Arc<FakeCtl>,
    path: &Path,
    dop: bool,
) -> Result<Box<dyn Source>, DecodeError> {
    let name = path.to_string_lossy();
    if let Ok(mut o) = ctl.source_opens.lock() {
        o.push(name.to_string());
    }
    if name.contains("slow") {
        let ms = match ctl.slow_ms.load(Ordering::SeqCst) {
            0 => 400,
            ms => ms as u64,
        };
        thread::sleep(Duration::from_millis(ms));
    }
    if name.contains("missing") || ctl.offline.load(Ordering::SeqCst) {
        return Err(DecodeError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "không có file",
        )));
    }
    let tag = name.split('@').nth(1).and_then(|s| s[..1].parse().ok());
    let total = if name.contains("short") {
        u64::from(RATE) / 20
    } else if name.contains("mid") {
        u64::from(RATE) * 3 / 2
    } else if name.contains("zero") {
        0
    } else {
        TOTAL
    };
    let scale = if dop { 4 } else { 1 };
    Ok(Box::new(FakeSource {
        info: StreamInfo {
            kind: if dop {
                StreamKind::Dop
            } else if name.contains("dsd") {
                StreamKind::Dsd
            } else {
                StreamKind::Pcm
            },
            sample_rate: if name.contains("r44") {
                44_100
            } else {
                RATE * scale
            },
            channels: if name.contains("mono") { 1 } else { CH },
            bits_per_sample: Some(24),
            total_frames: Some(total * u64::from(scale)),
            codec: "giả".into(),
            dsd_rate: name.contains("sacd").then_some(3_072_000),
        },
        tag,
        pos: 0,
        fail_at: if name.contains("dead") {
            Some(0)
        } else {
            name.contains("fail").then_some(u64::from(RATE))
        },
        no_seek: name.contains("noseek"),
        seeks: ctl.source_seeks.clone(),
    }))
}

pub fn backends(ctl: &Arc<FakeCtl>) -> Backends {
    let (c1, c2, c3) = (ctl.clone(), ctl.clone(), ctl.clone());
    Backends {
        open_source: Arc::new(move |p| open_fake_source(&c1, p, false)),
        open_dop_source: Arc::new(move |p| open_fake_source(&c3, p, true)),
        open_output: Box::new(move |req, rx, sh| open_fake_output(&c2, req, rx, sh)),
    }
}

//! Thiết bị đầu ra: WASAPI Shared (giai đoạn 1), Exclusive và DoP (giai đoạn 3), qua trait [`Output`].
//!
//! Luồng dữ liệu: decode -> `rtrb` (f32 xen kẽ) -> luồng output. Hai bên trao đổi trạng thái
//! chỉ qua các atomic trong [`OutputShared`]; luồng output không cấp phát, không khoá, không log.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

mod fill;
mod wasapi_out;

pub use fill::{FillReport, FillState, PRIME_MS, RAMP_MS, fill};

/// Một thiết bị phát, lấy lúc chạy từ Windows. Không viết cứng tên thiết bị trong code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// ID endpoint của Windows, ổn định giữa các lần chạy (có thể đổi khi cắm sang cổng USB khác).
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareMode {
    /// Windows trộn và tự đổi tần số/số kênh. Giai đoạn 1.
    Shared,
    /// Chiếm riêng thiết bị, bit-perfect. Giai đoạn 3: hiện trả [`OutputError::Unsupported`].
    Exclusive,
}

/// Dạng dữ liệu đi ra thiết bị.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireFormat {
    /// PCM thường: ring chở mẫu f32 trong [-1, 1), output áp volume và ramp.
    Pcm,
    /// DSD over PCM (giai đoạn 3, chưa có code; hiện trả [`OutputError::Unsupported`]).
    ///
    /// Hợp đồng khi làm:
    /// - Chỉ dùng với [`ShareMode::Exclusive`], khung PCM 24-bit ở tần số DSD / 16
    ///   (DSD64 = 176 400 Hz, DSD128 = 352 800 Hz, DSD256 = 705 600 Hz).
    /// - Mỗi mẫu trong ring chở 16 bit DSD của một kênh (MSB là bit đến trước), không phải âm lượng.
    /// - Output gắn byte marker 0x05/0xFA luân phiên theo từng khung vào byte cao.
    /// - Khi pause, underrun, flush: output tự phát im lặng DSD 0x69 (kèm marker đúng nhịp),
    ///   không phải số 0, và giữ luồng chạy để tránh tiếng "bụp".
    /// - Bỏ qua hoàn toàn volume và ramp: dữ liệu phải tới DAC nguyên vẹn từng bit.
    Dop,
}

/// Yêu cầu mở đầu ra.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputRequest {
    /// `None`: thiết bị mặc định của Windows.
    pub device_id: Option<String>,
    pub mode: ShareMode,
    pub wire: WireFormat,
    /// Tần số của nguồn. Ở Shared, Windows tự đổi sang tần số bộ trộn.
    pub sample_rate: u32,
    pub channels: u16,
}

/// Định dạng thực tế sau khi mở.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NegotiatedFormat {
    pub device_id: String,
    pub device_name: String,
    pub mode: ShareMode,
    pub wire: WireFormat,
    /// Tần số luồng gửi vào (bằng tần số nguồn ở Shared).
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub float: bool,
    /// Tần số bộ trộn của Windows (Shared). Khác `sample_rate` nghĩa là Windows đang resample.
    pub mixer_rate: u32,
    /// Kích thước bộ đệm thiết bị (frame).
    pub buffer_frames: u32,
}

#[derive(Debug)]
pub enum OutputError {
    Unsupported(String),
    DeviceNotFound(String),
    DeviceLost,
    Timeout,
    Wasapi(String),
}

impl fmt::Display for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OutputError::Unsupported(s) => write!(f, "chưa hỗ trợ: {s}"),
            OutputError::DeviceNotFound(id) => write!(f, "không tìm thấy thiết bị {id}"),
            OutputError::DeviceLost => write!(f, "thiết bị âm thanh đã bị ngắt"),
            OutputError::Timeout => write!(f, "mở thiết bị quá lâu không phản hồi"),
            OutputError::Wasapi(s) => write!(f, "lỗi WASAPI: {s}"),
        }
    }
}

impl std::error::Error for OutputError {}

/// Trạng thái dùng chung giữa luồng decode/player và luồng output. Chỉ atomic.
///
/// Thứ tự bộ nhớ:
/// - Decode đẩy mẫu cuối vào ring xong mới `set_eof()` (Release). Output đọc `eof()` (Acquire)
///   TRƯỚC, rồi mới xem ring rỗng; nhờ vậy không báo drained khi còn mẫu chưa thấy.
/// - Khi open/seek: decode gọi `clear_stream_flags()` (xoá eof, drained) trước khi đẩy mẫu mới.
/// - Flush: decode ngừng đẩy, `request_flush()`, chờ `flush_acked()`. Output bỏ hết mẫu trong ring,
///   đặt `frames_played = 0` rồi mới ack.
#[derive(Debug)]
pub struct OutputShared {
    volume_bits: AtomicU32,
    paused: AtomicBool,
    eof: AtomicBool,
    drained: AtomicBool,
    device_lost: AtomicBool,
    failed: AtomicBool,
    finished: AtomicBool,
    flush_req: AtomicU32,
    flush_ack: AtomicU32,
    frames_played: AtomicU64,
    underruns: AtomicU64,
}

impl Default for OutputShared {
    fn default() -> Self {
        Self {
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            paused: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            device_lost: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            flush_req: AtomicU32::new(0),
            flush_ack: AtomicU32::new(0),
            frames_played: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
        }
    }
}

impl OutputShared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Âm lượng tuyến tính 0..=1 (kẹp). Output ramp tới giá trị mới.
    pub fn set_volume(&self, v: f32) {
        let v = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
        self.volume_bits.store(v.to_bits(), Ordering::Relaxed);
    }
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Release);
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Decode gọi sau khi đã đẩy mẫu cuối cùng vào ring.
    pub fn set_eof(&self) {
        self.eof.store(true, Ordering::Release);
    }
    pub fn eof(&self) -> bool {
        self.eof.load(Ordering::Acquire)
    }
    /// Đã phát hết: eof, ring rỗng và thiết bị không còn mẫu thật nào.
    pub fn drained(&self) -> bool {
        self.drained.load(Ordering::Acquire)
    }
    /// Xoá eof và drained. Gọi khi open/seek, trước khi đẩy mẫu mới.
    pub fn clear_stream_flags(&self) {
        self.eof.store(false, Ordering::Release);
        self.drained.store(false, Ordering::Release);
    }

    /// Thiết bị bị rút/vô hiệu. Luồng output đã thoát.
    pub fn device_lost(&self) -> bool {
        self.device_lost.load(Ordering::Acquire)
    }
    /// Luồng output thoát vì lỗi khác (không phải mất thiết bị).
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
    /// Luồng output đã kết thúc (vì bất cứ lý do gì).
    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
    /// Luồng output (thật hoặc giả) gọi khi thoát vì mất thiết bị.
    pub fn mark_device_lost(&self) {
        self.device_lost.store(true, Ordering::Release);
    }
    /// Luồng output gọi khi thoát vì lỗi khác.
    pub fn mark_failed(&self) {
        self.failed.store(true, Ordering::Release);
    }
    /// Luồng output gọi cuối cùng, sau `mark_*` nếu có.
    pub fn mark_finished(&self) {
        self.finished.store(true, Ordering::Release);
    }
    /// Đặt lại cờ kết thúc trước khi mở một output mới trên cùng `OutputShared`.
    pub fn clear_output_flags(&self) {
        self.device_lost.store(false, Ordering::Release);
        self.failed.store(false, Ordering::Release);
        self.finished.store(false, Ordering::Release);
    }

    /// Yêu cầu output bỏ hết mẫu trong ring. Trả số hiệu để chờ [`Self::flush_acked`].
    pub fn request_flush(&self) -> u32 {
        self.flush_req
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }
    pub fn flush_acked(&self, epoch: u32) -> bool {
        self.flush_ack.load(Ordering::Acquire) == epoch
    }

    /// Số frame output đã lấy khỏi ring kể từ lần flush gần nhất.
    pub fn frames_played(&self) -> u64 {
        self.frames_played.load(Ordering::Acquire)
    }
    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }
}

/// Đầu ra đang mở. Dùng qua `Box<dyn Output>`; mọi đối tượng thiết bị sống trong luồng output riêng.
pub trait Output: Send {
    fn negotiated(&self) -> &NegotiatedFormat;
    /// Dừng luồng output và chờ nó thoát.
    fn stop(self: Box<Self>);
}

/// Liệt kê thiết bị phát đang hoạt động (hỏi Windows ngay lúc gọi).
pub fn list_devices() -> Result<Vec<DeviceInfo>, OutputError> {
    wasapi_out::list_devices()
}

/// Mở đầu ra. COM và mọi đối tượng WASAPI được tạo trong luồng output; hàm này chờ kết quả mở.
pub fn open(
    req: OutputRequest,
    rx: rtrb::Consumer<f32>,
    shared: Arc<OutputShared>,
) -> Result<Box<dyn Output>, OutputError> {
    if req.mode == ShareMode::Exclusive {
        return Err(OutputError::Unsupported(
            "WASAPI Exclusive (giai đoạn 3)".into(),
        ));
    }
    if req.wire == WireFormat::Dop {
        return Err(OutputError::Unsupported("DoP (giai đoạn 3)".into()));
    }
    if req.channels == 0 || req.sample_rate == 0 {
        return Err(OutputError::Unsupported("định dạng rỗng".into()));
    }
    shared.clear_output_flags();
    wasapi_out::open(req, rx, shared)
}

/// Dung lượng ring (mẫu) cho `ms` mili giây, luôn là bội số của `channels`.
pub fn ring_capacity(sample_rate: u32, channels: u16, ms: u32) -> usize {
    let ch = usize::from(channels.max(1));
    let frames = (u64::from(sample_rate) * u64::from(ms) / 1000).max(1) as usize;
    frames * ch
}

/// Tạo ring cho `channels` kênh, dung lượng bội số của `channels`.
pub fn new_ring(
    sample_rate: u32,
    channels: u16,
    ms: u32,
) -> (rtrb::Producer<f32>, rtrb::Consumer<f32>) {
    rtrb::RingBuffer::new(ring_capacity(sample_rate, channels, ms))
}

/// Đẩy càng nhiều frame trọn vẹn càng tốt. Trả số mẫu đã đẩy (bội số của `channels`).
pub fn push_frames(tx: &mut rtrb::Producer<f32>, samples: &[f32], channels: u16) -> usize {
    let ch = usize::from(channels.max(1));
    let n = (tx.slots() / ch * ch).min(samples.len() / ch * ch);
    let (pushed, _) = tx.push_partial_slice(&samples[..n]);
    pushed.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_capacity_is_multiple_of_channels() {
        for ch in 1..=8u16 {
            for rate in [44_100, 48_000, 96_000, 192_000] {
                let cap = ring_capacity(rate, ch, 333);
                assert_eq!(cap % usize::from(ch), 0);
                assert!(cap > 0);
            }
        }
        let (tx, _rx) = new_ring(44_100, 6, 7);
        assert_eq!(tx.buffer().capacity() % 6, 0);
    }

    #[test]
    fn push_frames_only_whole_frames_when_nearly_full() {
        // 5 frame stereo; L dương, R âm.
        let (mut tx, mut rx) = rtrb::RingBuffer::<f32>::new(10);
        let src: Vec<f32> = (1..=7).flat_map(|i| [i as f32, -(i as f32)]).collect();
        assert_eq!(push_frames(&mut tx, &src, 2), 10);
        // Ring đầy: không đẩy được gì, kể cả 1 mẫu lẻ.
        assert_eq!(push_frames(&mut tx, &src[10..], 2), 0);
        // Lấy 1 mẫu lẻ (không bao giờ xảy ra ở output, nhưng ring vẫn không được lệch kênh).
        assert!(rx.pop().is_ok());
        assert_eq!(
            push_frames(&mut tx, &src[10..], 2),
            0,
            "1 ô trống < 1 frame"
        );
        // Không truyền lát lẻ: đuôi lẻ bị bỏ, không đẩy nửa frame.
        assert!(rx.pop().is_ok());
        assert_eq!(push_frames(&mut tx, &src[10..13], 2), 2);
    }

    #[test]
    fn volume_is_clamped() {
        let s = OutputShared::new();
        s.set_volume(2.0);
        assert_eq!(s.volume(), 1.0);
        s.set_volume(-1.0);
        assert_eq!(s.volume(), 0.0);
        s.set_volume(f32::NAN);
        assert_eq!(s.volume(), 0.0);
    }

    #[test]
    fn flush_epochs_advance() {
        let s = OutputShared::new();
        let e1 = s.request_flush();
        assert!(!s.flush_acked(e1));
        let e2 = s.request_flush();
        assert_ne!(e1, e2);
    }

    #[test]
    fn exclusive_and_dop_are_rejected_for_now() {
        let s = OutputShared::new();
        let mk = |mode, wire| OutputRequest {
            device_id: None,
            mode,
            wire,
            sample_rate: 44_100,
            channels: 2,
        };
        let (_tx, rx) = new_ring(44_100, 2, 10);
        assert!(matches!(
            open(mk(ShareMode::Exclusive, WireFormat::Pcm), rx, s.clone()),
            Err(OutputError::Unsupported(_))
        ));
        let (_tx, rx) = new_ring(44_100, 2, 10);
        assert!(matches!(
            open(mk(ShareMode::Shared, WireFormat::Dop), rx, s),
            Err(OutputError::Unsupported(_))
        ));
    }
}

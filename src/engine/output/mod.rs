//! Thiết bị đầu ra: WASAPI Shared (giai đoạn 1), Exclusive và DoP (giai đoạn 3), qua trait [`Output`].
//!
//! Luồng dữ liệu: decode -> `rtrb` (f32 xen kẽ) -> luồng output. Hai bên trao đổi trạng thái
//! chỉ qua các atomic trong [`OutputShared`]; luồng output không cấp phát, không khoá, không log.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

mod encode;
mod fill;
mod fill_dop;
mod wasapi_out;

pub use encode::{SampleLayout, encode_dop, encode_pcm};
pub use fill::{FillReport, FillState, PRIME_MS, RAMP_MS, fill};
pub use fill_dop::{DOP_LEAD_IN_MS, DOP_LEAD_OUT_MS, DopFillState, fill_dop};

/// Một thiết bị phát, lấy lúc chạy từ Windows. Không viết cứng tên thiết bị trong code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// ID endpoint của Windows, ổn định giữa các lần chạy (có thể đổi khi cắm sang cổng USB khác).
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Tên thiết bị để đối chiếu khi ID đổi. Windows chèn số thứ tự khi đổi cổng USB:
/// "Headphones (HiBy FC4)" thành "Headphones (2- HiBy FC4)". Bỏ tiền tố "<số>- " ngay sau "(".
pub fn match_name(name: &str) -> String {
    let mut parts = name.split('(');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        out.push('(');
        let rest = part.trim_start_matches(|c: char| c.is_ascii_digit());
        out.push_str(match rest.strip_prefix("- ") {
            Some(tail) if rest.len() < part.len() => tail,
            _ => part,
        });
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareMode {
    /// Windows trộn và tự đổi tần số/số kênh. Giai đoạn 1.
    Shared,
    /// Chiếm riêng thiết bị, bit-perfect. Không tự chuyển sang Shared khi lỗi.
    Exclusive,
}

/// Dạng dữ liệu đi ra thiết bị.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireFormat {
    /// PCM thường: ring chở mẫu f32 trong [-1, 1), output áp volume và ramp.
    Pcm,
    /// DSD over PCM (`fill_dop.rs`). Hợp đồng:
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
    /// Số kênh gửi thiết bị (Exclusive: nguồn mono được nhân đôi thành 2).
    pub channels: u16,
    pub layout: SampleLayout,
    /// Tần số bộ trộn của Windows (Shared). Khác `sample_rate` nghĩa là Windows đang resample.
    /// 0 nếu không biết hoặc ở Exclusive.
    pub mixer_rate: u32,
    /// Kích thước bộ đệm thiết bị (frame).
    pub buffer_frames: u32,
}

/// Mã HRESULT của WASAPI mà app phân biệt.
pub mod hresult {
    pub const E_INVALIDARG: u32 = 0x8007_0057;
    pub const DEVICE_INVALIDATED: u32 = 0x8889_0004;
    pub const UNSUPPORTED_FORMAT: u32 = 0x8889_0008;
    pub const DEVICE_IN_USE: u32 = 0x8889_000A;
    pub const EXCLUSIVE_MODE_NOT_ALLOWED: u32 = 0x8889_000E;
    pub const BUFFER_SIZE_NOT_ALIGNED: u32 = 0x8889_0019;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputError {
    Unsupported(String),
    DeviceNotFound(String),
    /// Thiết bị đã rút hoặc bị vô hiệu.
    DeviceLost,
    /// Ứng dụng khác đang giữ thiết bị.
    Busy,
    /// Windows đang cấm chế độ Exclusive cho thiết bị này.
    ExclusiveNotAllowed,
    /// Thiết bị không nhận tần số/số kênh này ở bất kỳ dạng mẫu nào.
    FormatRejected {
        sample_rate: u32,
        channels: u16,
        code: u32,
    },
    Timeout,
    /// Lỗi khác, kèm mã HRESULT nếu có.
    Wasapi {
        code: Option<u32>,
        msg: String,
    },
}

impl OutputError {
    pub(crate) fn other(msg: impl fmt::Display) -> Self {
        OutputError::Wasapi {
            code: None,
            msg: msg.to_string(),
        }
    }

    /// Phân loại mã lỗi khi không hỏi về định dạng.
    pub fn from_hresult(code: u32, msg: String) -> Self {
        match code {
            hresult::DEVICE_INVALIDATED => OutputError::DeviceLost,
            hresult::DEVICE_IN_USE => OutputError::Busy,
            hresult::EXCLUSIVE_MODE_NOT_ALLOWED => OutputError::ExclusiveNotAllowed,
            _ => OutputError::Wasapi {
                code: Some(code),
                msg,
            },
        }
    }

    /// Phân loại mã lỗi khi hỏi hoặc mở một định dạng. Vài driver trả E_INVALIDARG thay vì
    /// UNSUPPORTED_FORMAT.
    pub fn from_format_hresult(code: u32, msg: String, sample_rate: u32, channels: u16) -> Self {
        match code {
            hresult::UNSUPPORTED_FORMAT | hresult::E_INVALIDARG => OutputError::FormatRejected {
                sample_rate,
                channels,
                code,
            },
            _ => Self::from_hresult(code, msg),
        }
    }
}

impl fmt::Display for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OutputError::Unsupported(s) => write!(f, "chưa hỗ trợ: {s}"),
            OutputError::DeviceNotFound(id) => write!(f, "không tìm thấy thiết bị {id}"),
            OutputError::DeviceLost => write!(f, "thiết bị âm thanh đã bị ngắt"),
            OutputError::Timeout => write!(f, "mở thiết bị quá lâu không phản hồi"),
            OutputError::Busy => write!(
                f,
                "thiết bị đang bị ứng dụng khác chiếm (0x{:08X})",
                hresult::DEVICE_IN_USE
            ),
            OutputError::ExclusiveNotAllowed => write!(
                f,
                "Windows đang cấm chế độ Exclusive cho thiết bị này (0x{:08X})",
                hresult::EXCLUSIVE_MODE_NOT_ALLOWED
            ),
            OutputError::FormatRejected {
                sample_rate,
                channels,
                code,
            } => write!(
                f,
                "thiết bị không nhận {sample_rate} Hz, {channels} kênh (0x{code:08X})"
            ),
            OutputError::Wasapi { code, msg } => {
                write!(f, "lỗi WASAPI: {msg}")?;
                match code {
                    Some(c) => write!(f, " (0x{c:08X})"),
                    None => Ok(()),
                }
            }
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
/// - Vạch `stop_at`: decode đặt sau khi đã đẩy hết các frame trước vạch. Chỉ output gỡ vạch, lúc
///   xử lý flush và trước khi ack; decode chỉ đặt vạch mới sau khi thấy ack. Một lần lấp đang chạy
///   có thể đã đọc giá trị cũ, nên decode phải tự kiểm tra `frames_played` đã vượt vạch chưa, và
///   chỉ coi là đã dừng ở vạch khi output báo `held_at_stop()` (đọc TRƯỚC `frames_played`).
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
    /// Không lấy quá frame này (theo `frames_played`); `u64::MAX`: không có vạch.
    stop_at: AtomicU64,
    /// Output đã thấy vạch và đang đứng ở đó.
    held: AtomicBool,
    underruns: AtomicU64,
    late_wakes: AtomicU64,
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
            stop_at: AtomicU64::new(u64::MAX),
            held: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            late_wakes: AtomicU64::new(0),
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
    /// Output phát tới đúng frame này rồi chờ (im lặng, không tính underrun) cho tới lần flush.
    pub fn set_stop_at(&self, frame: u64) {
        self.stop_at.store(frame, Ordering::Release);
    }
    /// Chỉ luồng output gọi: số frame còn được lấy trước vạch, `None` nếu không có vạch.
    fn frames_to_stop(&self) -> Option<u64> {
        match self.stop_at.load(Ordering::Acquire) {
            u64::MAX => None,
            at => Some(at.saturating_sub(self.frames_played.load(Ordering::Relaxed))),
        }
    }
    /// Chỉ luồng output gọi, khi xử lý flush và trước khi ack.
    fn clear_stop_at(&self) {
        self.stop_at.store(u64::MAX, Ordering::Release);
        self.held.store(false, Ordering::Release);
    }
    /// Chỉ luồng output gọi, sau khi đã cộng `frames_played` của lần lấp chạm vạch.
    fn hold_at_stop(&self) {
        self.held.store(true, Ordering::Release);
    }
    /// Output đã thấy vạch và không lấy thêm frame nào cho tới lần flush. Chỉ nhìn `frames_played`
    /// bằng vạch thì chưa đủ: một lần lấp đọc vạch cũ có thể đang lấy tiếp.
    pub fn held_at_stop(&self) -> bool {
        self.held.load(Ordering::Acquire)
    }
    /// Chỉ cho output giả: nhấc vạch ra để lấp như thể chưa thấy nó, rồi đặt lại.
    #[cfg(test)]
    pub fn take_stop_at(&self) -> Option<u64> {
        let at = self.stop_at.swap(u64::MAX, Ordering::AcqRel);
        (at != u64::MAX).then_some(at)
    }
    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    /// Số lần luồng output Exclusive thức dậy trễ (quá 1,5 chu kỳ).
    pub fn late_wakes(&self) -> u64 {
        self.late_wakes.load(Ordering::Relaxed)
    }
    /// Luồng output gọi khi thức dậy trễ.
    pub fn add_late_wake(&self) {
        self.late_wakes.fetch_add(1, Ordering::Relaxed);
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
    // Shared đi qua bộ trộn của Windows: marker sẽ hỏng và thành tiếng ồn.
    if req.wire == WireFormat::Dop && req.mode != ShareMode::Exclusive {
        return Err(OutputError::Unsupported("DoP chỉ chạy ở Exclusive".into()));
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
    fn match_name_drops_only_the_port_number_after_a_parenthesis() {
        for (name, want) in [
            ("Headphones (2- HiBy FC4)", "Headphones (HiBy FC4)"),
            ("Headphones (12- HiBy FC4)", "Headphones (HiBy FC4)"),
            ("Headphones (HiBy FC4)", "Headphones (HiBy FC4)"),
            ("2 - Q24G4 (2- AMD Audio)", "2 - Q24G4 (AMD Audio)"),
            // Không phải tiền tố của Windows: giữ nguyên.
            ("Loa (- X)", "Loa (- X)"),
            ("Loa (2-X)", "Loa (2-X)"),
            ("Loa (2 X)", "Loa (2 X)"),
            ("Loa (USB 2- X)", "Loa (USB 2- X)"),
            ("2- Loa", "2- Loa"),
            ("Loa (", "Loa ("),
            ("", ""),
        ] {
            assert_eq!(match_name(name), want);
        }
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
    fn dop_is_rejected_in_shared() {
        let s = OutputShared::new();
        let req = OutputRequest {
            device_id: None,
            mode: ShareMode::Shared,
            wire: WireFormat::Dop,
            sample_rate: 176_400,
            channels: 2,
        };
        let (_tx, rx) = new_ring(176_400, 2, 10);
        assert!(matches!(open(req, rx, s), Err(OutputError::Unsupported(_))));
    }

    #[test]
    fn error_codes_are_classified() {
        let general = |c| OutputError::from_hresult(c, "m".into());
        let format = |c| OutputError::from_format_hresult(c, "m".into(), 96_000, 2);
        for f in [&general as &dyn Fn(u32) -> OutputError, &format] {
            assert_eq!(f(hresult::DEVICE_INVALIDATED), OutputError::DeviceLost);
            assert_eq!(f(hresult::DEVICE_IN_USE), OutputError::Busy);
            assert_eq!(
                f(hresult::EXCLUSIVE_MODE_NOT_ALLOWED),
                OutputError::ExclusiveNotAllowed
            );
            let other = f(0x8889_0010);
            assert!(matches!(
                other,
                OutputError::Wasapi {
                    code: Some(0x8889_0010),
                    ..
                }
            ));
            assert!(other.to_string().contains("0x88890010"));
        }
        // E_INVALIDARG chỉ nghĩa là "không nhận định dạng" khi đang hỏi/mở định dạng.
        assert!(matches!(
            general(hresult::E_INVALIDARG),
            OutputError::Wasapi { .. }
        ));
        for c in [hresult::UNSUPPORTED_FORMAT, hresult::E_INVALIDARG] {
            let e = format(c);
            assert!(matches!(e, OutputError::FormatRejected { .. }));
            assert!(e.to_string().contains("96000 Hz, 2 kênh"));
        }
    }
}

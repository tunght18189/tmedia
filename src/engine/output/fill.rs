//! Lấp bộ đệm thiết bị từ ring: hàm thuần, không đụng WASAPI, không cấp phát, không khoá.
//! Chạy trong luồng output; test được không cần phần cứng.

use std::sync::atomic::Ordering;

use super::OutputShared;

/// Thời gian ramp âm lượng (pause/resume, đổi volume, sau flush) để tránh tiếng "bụp".
pub const RAMP_MS: u32 = 5;

/// Sau khi mở và sau flush: phát im lặng (không tính underrun) tới khi ring có ít nhất
/// chừng này dữ liệu, hoặc nguồn đã eof (bài ngắn vẫn phát hết).
pub const PRIME_MS: u32 = 100;

/// Theo dõi thiết bị còn giữ bao nhiêu frame thật (không phải im lặng), để biết khi nào phát hết.
#[derive(Debug, Default)]
pub(super) struct DeviceTail {
    /// Số frame im lặng đã ghi kể từ frame thật cuối cùng.
    silence_after_real: u64,
    real_in_device: u64,
}

impl DeviceTail {
    /// Vừa ghi `real` frame thật rồi `silence` frame im lặng; `padding` đo ngay trước đó.
    pub(super) fn update(&mut self, padding: u32, real: usize, silence: usize) {
        let padding = u64::from(padding);
        self.real_in_device = padding - self.silence_after_real.min(padding) + real as u64;
        self.silence_after_real = if real > 0 {
            silence as u64
        } else {
            self.silence_after_real.saturating_add(silence as u64)
        };
    }

    pub(super) fn real_in_device(&self) -> u64 {
        self.real_in_device
    }
}

/// Bỏ hết mẫu trong ring.
pub(super) fn discard_all(rx: &mut rtrb::Consumer<f32>) {
    let n = rx.slots();
    if let Ok(chunk) = rx.read_chunk(n) {
        chunk.commit_all();
    }
}

/// Đủ dữ liệu để bắt đầu phát chưa. Ngưỡng không vượt dung lượng ring để không bao giờ kẹt.
pub(super) fn prime_done(
    rx: &rtrb::Consumer<f32>,
    channels: usize,
    prime_frames: usize,
    eof: bool,
) -> bool {
    let need = prime_frames.min(rx.buffer().capacity() / channels).max(1);
    eof || rx.slots() / channels >= need
}

/// Số frame tối đa được lấy khi có thể có vạch.
pub(super) fn until(stop: Option<u64>) -> usize {
    stop.map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

/// Trạng thái riêng của luồng output giữa các lần lấp.
#[derive(Debug)]
pub struct FillState {
    channels: usize,
    /// Hệ số khuếch đại hiện tại, ramp dần tới đích.
    gain: f32,
    /// Bước thay đổi gain tối đa mỗi frame.
    ramp_step: f32,
    acked_epoch: u32,
    /// Đang chờ dữ liệu (sau khi mở hoặc flush).
    priming: bool,
    prime_frames: usize,
    /// Đang đóng output: ramp xuống 0 rồi chỉ phát im lặng.
    closing: bool,
    tail: DeviceTail,
}

/// Kết quả một lần lấp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillReport {
    /// Số frame lấy từ ring.
    pub frames_from_ring: usize,
    pub underrun: bool,
    pub flushed: bool,
    /// Vẫn đang chờ đủ dữ liệu sau lần lấp này.
    pub priming: bool,
}

impl FillState {
    /// `shared` dùng để nhận số hiệu flush hiện tại: output mới không bỏ nhầm mẫu của luồng mới,
    /// nhưng vẫn xử lý một yêu cầu flush còn đang chờ.
    pub fn new(channels: u16, sample_rate: u32, shared: &OutputShared) -> Self {
        Self::with_prime_ms(channels, sample_rate, shared, PRIME_MS)
    }

    /// Như [`Self::new`] nhưng chọn ngưỡng chờ dữ liệu (0 = phát ngay khi có mẫu).
    pub fn with_prime_ms(
        channels: u16,
        sample_rate: u32,
        shared: &OutputShared,
        prime_ms: u32,
    ) -> Self {
        let ramp_frames = (u64::from(sample_rate) * u64::from(RAMP_MS) / 1000).max(1);
        Self {
            channels: usize::from(channels.max(1)),
            gain: 0.0,
            ramp_step: 1.0 / ramp_frames as f32,
            acked_epoch: shared.flush_ack.load(Ordering::Acquire),
            priming: true,
            prime_frames: (u64::from(sample_rate) * u64::from(prime_ms) / 1000) as usize,
            closing: false,
            tail: DeviceTail::default(),
        }
    }

    /// Bắt đầu đóng output: các lần lấp sau ramp xuống 0 (chỉ đường PCM) rồi phát im lặng.
    pub fn begin_close(&mut self) {
        self.closing = true;
    }

    /// Đã ramp xong và thiết bị đã phát hết mẫu thật: dừng stream lúc này không có tiếng "bụp".
    pub fn close_done(&self) -> bool {
        self.closing && self.gain == 0.0 && self.tail.real_in_device() == 0
    }

    /// Số frame cần để ramp từ gain hiện tại xuống 0 (+1 bù sai số cộng dồn của f32).
    fn ramp_down_frames(&self) -> usize {
        if self.gain > 0.0 {
            (self.gain / self.ramp_step).ceil() as usize + 1
        } else {
            0
        }
    }

    /// Lấy tối đa `max` frame từ ring vào `out`, ramp gain về `target`. Trả số frame đã lấy.
    fn take_ramped(
        &mut self,
        rx: &mut rtrb::Consumer<f32>,
        out: &mut [f32],
        max: usize,
        target: f32,
    ) -> usize {
        let ch = self.channels;
        let n = (rx.slots() / ch).min(max).min(out.len() / ch);
        if n == 0 {
            return 0;
        }
        let (got, _) = rx.pop_partial_slice(&mut out[..n * ch]);
        let n = got.len() / ch;
        for frame in out[..n * ch].chunks_exact_mut(ch) {
            self.step_gain(target);
            let g = self.gain;
            if g != 1.0 {
                for s in frame.iter_mut() {
                    *s *= g;
                }
            }
        }
        n
    }

    pub fn is_priming(&self) -> bool {
        self.priming
    }

    pub fn gain(&self) -> f32 {
        self.gain
    }

    #[inline]
    fn step_gain(&mut self, target: f32) {
        if self.gain < target {
            self.gain = (self.gain + self.ramp_step).min(target);
        } else if self.gain > target {
            self.gain = (self.gain - self.ramp_step).max(target);
        }
    }
}

/// Lấp `out` (f32 xen kẽ, độ dài bội số của số kênh) từ ring.
///
/// `device_padding`: số frame thiết bị còn giữ chưa phát, đo ngay trước lần ghi này.
pub fn fill(
    st: &mut FillState,
    rx: &mut rtrb::Consumer<f32>,
    shared: &OutputShared,
    out: &mut [f32],
    device_padding: u32,
) -> FillReport {
    let ch = st.channels;
    let wanted = out.len() / ch;
    let out = &mut out[..wanted * ch];

    // 1. Flush: nếu đang có tiếng thì ramp xuống 0 bằng vài ms đầu của ring cũ (tránh "bụp"),
    //    bỏ phần còn lại, đặt lại vị trí, rồi mới ack. Frame ramp không tính vào frames_played.
    let req = shared.flush_req.load(Ordering::Acquire);
    let flushed = req != st.acked_epoch;
    let mut fade = 0;
    if flushed {
        // Ramp cũng không được vượt vạch: sau vạch là bài đã bị bỏ.
        let ramp = st.ramp_down_frames().min(until(shared.frames_to_stop()));
        fade = st.take_ramped(rx, out, ramp, 0.0);
        discard_all(rx);
        shared.frames_played.store(0, Ordering::Release);
        shared.clear_stop_at();
        st.gain = 0.0;
        st.tail.silence_after_real = 0;
        st.priming = true;
        st.acked_epoch = req;
        shared.flush_ack.store(req, Ordering::Release);
    }

    let paused = shared.paused.load(Ordering::Acquire) || st.closing;
    let target = if paused { 0.0 } else { shared.volume() };
    // eof đọc TRƯỚC khi xem ring (cặp với Release của decode).
    let eof = shared.eof.load(Ordering::Acquire);

    // Có vạch nghĩa là mọi frame trước vạch đã nằm trong ring: như eof, không cần chờ thêm.
    let stop = shared.frames_to_stop();
    if st.priming && prime_done(rx, ch, st.prime_frames, eof || stop.is_some()) {
        st.priming = false;
    }

    // 2. Lấy frame trọn vẹn sau phần ramp của flush. Khi pause/đóng chỉ lấy đủ để ramp xuống 0,
    //    phần còn lại giữ trong ring.
    let rest = &mut out[fade * ch..];
    let mut max = if st.priming { 0 } else { wanted - fade };
    max = max.min(until(stop));
    if paused {
        max = max.min(st.ramp_down_frames());
    }
    let take = st.take_ramped(rx, rest, max, target);
    rest[take * ch..].fill(0.0);
    // Đang đóng mà ring đã rỗng (vd. hết bài tự nhiên): phần còn lại là im lặng, không còn gì
    // để ramp, nên về 0 ngay để close_done() không phải chờ hết thời gian chờ đóng.
    let at_stop = take == until(stop);
    if st.closing && (rx.is_empty() || at_stop) {
        st.gain = 0.0;
    }
    let missing = wanted - fade - take;

    // 3. Thống kê và drained.
    let underrun = missing > 0 && !paused && !eof && !flushed && !st.priming && !at_stop;
    if underrun {
        shared.underruns.fetch_add(1, Ordering::Relaxed);
    }
    if take > 0 {
        shared
            .frames_played
            .fetch_add(take as u64, Ordering::Release);
    }
    if at_stop {
        shared.hold_at_stop();
    }

    st.tail.update(device_padding, fade + take, missing);
    if eof && rx.is_empty() && st.tail.real_in_device() == 0 {
        shared.drained.store(true, Ordering::Release);
    }

    FillReport {
        frames_from_ring: take,
        underrun,
        flushed,
        priming: st.priming,
    }
}

#[cfg(test)]
mod tests {
    use super::super::push_frames;
    use super::*;

    const RATE: u32 = 48_000;
    /// Số frame của một lần ramp ở 48 kHz.
    const RAMP: usize = (RATE * RAMP_MS / 1000) as usize;

    fn setup(
        ch: u16,
        cap_frames: usize,
    ) -> (
        FillState,
        rtrb::Producer<f32>,
        rtrb::Consumer<f32>,
        std::sync::Arc<OutputShared>,
    ) {
        let shared = OutputShared::new();
        // Các test cũ đo hành vi khác, nên tắt chờ dữ liệu; test riêng bên dưới.
        let st = FillState::with_prime_ms(ch, RATE, &shared, 0);
        let (tx, rx) = rtrb::RingBuffer::new(cap_frames * usize::from(ch));
        (st, tx, rx, shared)
    }

    /// Như `setup` nhưng giữ ngưỡng chờ dữ liệu mặc định (100 ms = 4800 frame ở 48 kHz).
    fn setup_primed(
        ch: u16,
        cap_frames: usize,
    ) -> (
        FillState,
        rtrb::Producer<f32>,
        rtrb::Consumer<f32>,
        std::sync::Arc<OutputShared>,
    ) {
        let shared = OutputShared::new();
        let st = FillState::new(ch, RATE, &shared);
        let (tx, rx) = rtrb::RingBuffer::new(cap_frames * usize::from(ch));
        (st, tx, rx, shared)
    }

    const PRIME: usize = (RATE * PRIME_MS / 1000) as usize;

    #[test]
    fn waits_for_100ms_before_playing_without_underrun() {
        let (mut st, mut tx, mut rx, sh) = setup_primed(2, 20_000);
        let mut out = vec![9.0; 480 * 2];
        // Ring rỗng rồi có 50 ms: im lặng, không lấy mẫu, không underrun.
        for frames in [0, PRIME / 2] {
            push_frames(&mut tx, &ones(frames, 2), 2);
            let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
            assert!(r.priming);
            assert!(!r.underrun);
            assert_eq!(r.frames_from_ring, 0);
            assert!(out.iter().all(|&s| s == 0.0));
        }
        assert_eq!(sh.underruns(), 0);
        assert_eq!(sh.frames_played(), 0);
        // Đủ 100 ms: bắt đầu phát.
        push_frames(&mut tx, &ones(PRIME - PRIME / 2, 2), 2);
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(!r.priming);
        assert_eq!(r.frames_from_ring, 480);
        // Từ đây ring rỗng khi chưa eof mới là underrun.
        let mut big = vec![0.0; PRIME * 2 * 2];
        let r = fill(&mut st, &mut rx, &sh, &mut big, 0);
        assert!(r.underrun);
        assert_eq!(sh.underruns(), 1);
    }

    #[test]
    fn short_track_under_100ms_plays_fully_and_drains() {
        let (mut st, mut tx, mut rx, sh) = setup_primed(1, 20_000);
        let n = PRIME / 3;
        push_frames(&mut tx, &ones(n, 1), 1);
        let mut out = vec![0.0; 256];
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(r.priming, "chưa eof: còn chờ");
        sh.set_eof();
        let mut played = 0;
        for _ in 0..100 {
            played += fill(&mut st, &mut rx, &sh, &mut out, 0).frames_from_ring;
            if sh.drained() {
                break;
            }
        }
        assert_eq!(played, n);
        assert!(sh.drained());
        assert_eq!(sh.underruns(), 0);
    }

    #[test]
    fn primes_again_after_flush() {
        let (mut st, mut tx, mut rx, sh) = setup_primed(1, 20_000);
        push_frames(&mut tx, &ones(PRIME, 1), 1);
        let mut out = vec![0.0; 100];
        assert!(!fill(&mut st, &mut rx, &sh, &mut out, 0).priming);
        sh.request_flush();
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(r.flushed && r.priming);
        push_frames(&mut tx, &ones(10, 1), 1);
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(r.priming && !r.underrun && r.frames_from_ring == 0);
        assert_eq!(sh.underruns(), 0);
    }

    #[test]
    fn small_ring_never_blocks_priming() {
        // Ring chỉ 20 ms < 100 ms: đầy ring là đủ.
        let (mut st, mut tx, mut rx, sh) = setup_primed(2, PRIME / 5);
        push_frames(&mut tx, &ones(PRIME, 2), 2);
        let mut out = vec![0.0; 64 * 2];
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(!r.priming);
        assert_eq!(r.frames_from_ring, 64);
    }

    fn ones(frames: usize, ch: usize) -> Vec<f32> {
        vec![1.0; frames * ch]
    }

    #[test]
    fn ramps_in_then_holds_volume() {
        let (mut st, mut tx, mut rx, sh) = setup(2, 4096);
        sh.set_volume(0.5);
        push_frames(&mut tx, &ones(2000, 2), 2);
        let mut out = vec![0.0; 2000 * 2];
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!(r.frames_from_ring, 2000);
        // Tăng dần, không vượt bước ramp, không vượt đích.
        let mut prev = 0.0;
        for f in out.as_chunks::<2>().0 {
            assert_eq!(f[0], f[1], "hai kênh cùng gain");
            assert!(f[0] >= prev && f[0] - prev <= 1.0 / RAMP as f32 + 1e-6);
            assert!(f[0] <= 0.5);
            prev = f[0];
        }
        assert_eq!(*out.last().expect("out"), 0.5);
        assert_eq!(sh.frames_played(), 2000);
        assert_eq!(sh.underruns(), 0);
    }

    #[test]
    fn full_volume_passes_samples_unchanged_after_ramp() {
        let (mut st, mut tx, mut rx, sh) = setup(1, 4096);
        push_frames(&mut tx, &ones(RAMP + 10, 1), 1);
        let mut out = vec![0.0; RAMP + 10];
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        let src: Vec<f32> = (0..100).map(|i| (i as f32 - 50.0) / 64.0).collect();
        push_frames(&mut tx, &src, 1);
        let mut out = vec![0.0; 100];
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!(out, src, "volume 1.0: không đổi bit nào");
    }

    #[test]
    fn pause_ramps_down_keeps_rest_and_resumes() {
        let (mut st, mut tx, mut rx, sh) = setup(2, 8192);
        push_frames(&mut tx, &ones(4000, 2), 2);
        let mut out = vec![0.0; 1000 * 2];
        fill(&mut st, &mut rx, &sh, &mut out, 0); // ramp lên xong
        assert_eq!(st.gain(), 1.0);

        sh.set_paused(true);
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        let ramped = r.frames_from_ring;
        assert!(
            (RAMP..=RAMP + 1).contains(&ramped),
            "chỉ lấy đủ để ramp xuống"
        );
        assert!(!r.underrun);
        assert_eq!(st.gain(), 0.0);
        assert!(out[ramped * 2..].iter().all(|&s| s == 0.0));
        assert!(out[0] > out[(RAMP - 1) * 2]);
        let left = rx.slots();
        assert_eq!(left, (3000 - ramped) * 2);

        // Đang pause: không lấy thêm, không tính underrun.
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!(r.frames_from_ring, 0);
        assert_eq!(rx.slots(), left);
        assert_eq!(sh.underruns(), 0);
        assert!(out.iter().all(|&s| s == 0.0));

        sh.set_paused(false);
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!(r.frames_from_ring, 1000);
        assert!(out[0] < 0.01, "resume cũng ramp lên");
    }

    #[test]
    fn underrun_plays_silence_and_counts() {
        let (mut st, mut tx, mut rx, sh) = setup(2, 1024);
        push_frames(&mut tx, &ones(100, 2), 2);
        let mut out = vec![9.0; 300 * 2];
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(r.underrun);
        assert_eq!(r.frames_from_ring, 100);
        assert!(out[200..].iter().all(|&s| s == 0.0));
        assert_eq!(sh.underruns(), 1);
        assert!(!sh.drained(), "chưa eof thì không drained");
    }

    #[test]
    fn drained_only_after_device_plays_last_real_frame() {
        let (mut st, mut tx, mut rx, sh) = setup(1, 1024);
        push_frames(&mut tx, &ones(10, 1), 1);
        sh.set_eof();
        let mut out = vec![0.0; 32];
        // Thiết bị rỗng; ghi 10 thật + 22 im lặng.
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(!r.underrun, "eof: thiếu mẫu không phải underrun");
        assert!(!sh.drained());
        // Thiết bị phát được 7 frame: còn 3 thật + 22 im lặng.
        let mut out = vec![0.0; 7];
        fill(&mut st, &mut rx, &sh, &mut out, 25);
        assert!(!sh.drained());
        // Thêm 3 frame được phát: chỉ còn im lặng.
        let mut out = vec![0.0; 3];
        fill(&mut st, &mut rx, &sh, &mut out, 29);
        assert!(sh.drained());
        assert_eq!(sh.underruns(), 0);
    }

    /// Exclusive: hai buffer luân phiên, mỗi sự kiện ghi trọn một buffer, padding luôn = 1 buffer.
    #[test]
    fn exclusive_rhythm_drains_and_closes_only_after_last_real_buffer_played() {
        const B: usize = 480;
        let (mut st, mut tx, mut rx, sh) = setup(2, 4 * B);
        push_frames(&mut tx, &ones(B + 100, 2), 2);
        sh.set_eof();
        let mut out = vec![0.0; B * 2];
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        let pad = B as u32;
        assert_eq!(
            fill(&mut st, &mut rx, &sh, &mut out, pad).frames_from_ring,
            100
        );
        assert!(!sh.drained());
        // Buffer có 100 frame cuối còn đang phát.
        fill(&mut st, &mut rx, &sh, &mut out, pad);
        assert!(!sh.drained());
        fill(&mut st, &mut rx, &sh, &mut out, pad);
        assert!(sh.drained());
        assert_eq!(sh.underruns(), 0);

        let (mut st, mut tx, mut rx, sh) = setup(2, 8 * B);
        push_frames(&mut tx, &ones(6 * B, 2), 2);
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        fill(&mut st, &mut rx, &sh, &mut out, pad);
        st.begin_close();
        fill(&mut st, &mut rx, &sh, &mut out, pad);
        assert!(!st.close_done(), "đoạn ramp chưa phát xong");
        fill(&mut st, &mut rx, &sh, &mut out, pad);
        assert!(!st.close_done());
        fill(&mut st, &mut rx, &sh, &mut out, pad);
        assert!(st.close_done());
    }

    #[test]
    fn not_drained_while_ring_has_data() {
        let (mut st, mut tx, mut rx, sh) = setup(1, 1024);
        push_frames(&mut tx, &ones(100, 1), 1);
        sh.set_eof();
        let mut out = vec![0.0; 10];
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(!sh.drained());
        sh.clear_stream_flags();
        assert!(!sh.eof());
    }

    #[test]
    fn flush_discards_resets_position_then_acks() {
        let (mut st, mut tx, mut rx, sh) = setup(2, 4096);
        push_frames(&mut tx, &ones(2000, 2), 2);
        let mut out = vec![0.0; 500 * 2];
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!(sh.frames_played(), 500);
        assert_eq!(st.gain(), 1.0);

        let epoch = sh.request_flush();
        assert!(!sh.flush_acked(epoch));
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(r.flushed);
        assert!(!r.underrun, "lần flush không tính underrun");
        assert_eq!(r.frames_from_ring, 0, "frame ramp không tính là đã phát");
        assert!(rx.is_empty(), "phần còn lại của ring cũ bị bỏ");
        assert_eq!(sh.frames_played(), 0, "frames_played = 0 lúc ack");
        assert!(sh.flush_acked(epoch));
        // Ramp xuống từ ~1 về 0 trong khoảng RAMP frame đầu, sau đó im lặng.
        assert!(out[0] > 0.99);
        let mut prev = f32::MAX;
        for f in out.as_chunks::<2>().0 {
            assert!(f[0] <= prev, "chỉ giảm dần");
            prev = f[0];
        }
        assert!(out[(RAMP + 1) * 2..].iter().all(|&s| s == 0.0));

        // Mẫu mới sau ack được phát, ramp từ 0.
        push_frames(&mut tx, &ones(50, 2), 2);
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!(r.frames_from_ring, 50);
        assert_eq!(sh.frames_played(), 50);
        assert!(out[0] < 0.01);
    }

    #[test]
    fn flush_while_silent_has_no_fade() {
        let (mut st, mut tx, mut rx, sh) = setup(1, 1024);
        push_frames(&mut tx, &ones(100, 1), 1);
        let mut out = vec![9.0; 64];
        sh.request_flush();
        // Gain đang 0 (vừa mở): không lấy gì để ramp, bỏ hết.
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(r.flushed);
        assert!(out.iter().all(|&s| s == 0.0));
        assert!(rx.is_empty());
    }

    #[test]
    fn closing_with_empty_ring_finishes_immediately() {
        let (mut st, mut tx, mut rx, sh) = setup(2, 4096);
        push_frames(&mut tx, &ones(1000, 2), 2);
        let mut out = vec![0.0; 1000 * 2];
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!(st.gain(), 1.0);
        assert!(rx.is_empty(), "hết bài: ring rỗng");
        st.begin_close();
        // Thiết bị còn 1000 frame thật: chưa xong, nhưng gain đã về 0 ngay.
        fill(&mut st, &mut rx, &sh, &mut out[..20], 1000);
        assert_eq!(st.gain(), 0.0);
        assert!(!st.close_done());
        // Thiết bị còn 1000 thật + 10 im lặng. Còn 20 frame nghĩa là vẫn còn 10 frame thật.
        fill(&mut st, &mut rx, &sh, &mut out[..20], 20);
        assert!(!st.close_done());
        // Chỉ còn im lặng (10 frame ghi trước + 10 vừa ghi): xong ngay, không chờ thêm.
        fill(&mut st, &mut rx, &sh, &mut out[..20], 20);
        assert!(st.close_done());
    }

    #[test]
    fn closing_ramps_down_then_waits_for_device() {
        let (mut st, mut tx, mut rx, sh) = setup(1, 8192);
        push_frames(&mut tx, &ones(4000, 1), 1);
        let mut out = vec![0.0; 1000];
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!(st.gain(), 1.0);
        st.begin_close();
        assert!(!st.close_done());
        let r = fill(&mut st, &mut rx, &sh, &mut out, 1000);
        assert!((RAMP..=RAMP + 1).contains(&r.frames_from_ring));
        assert_eq!(st.gain(), 0.0);
        assert!(out[RAMP + 1..].iter().all(|&s| s == 0.0));
        assert!(!r.underrun);
        // Thiết bị còn mẫu thật: chưa xong.
        assert!(!st.close_done());
        // Thiết bị đã phát hết phần thật (chỉ còn im lặng).
        let silence = (1000 - r.frames_from_ring) as u32;
        fill(&mut st, &mut rx, &sh, &mut out[..10], silence);
        assert!(st.close_done());
    }

    #[test]
    fn stops_exactly_at_mark_without_underrun_until_flush() {
        let (mut st, mut tx, mut rx, sh) = setup(1, 8192);
        push_frames(&mut tx, &ones(1000, 1), 1);
        push_frames(&mut tx, &vec![-1.0; 1000], 1);
        let mut out = vec![9.0; 700];
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        sh.set_stop_at(1000);
        assert!(!sh.held_at_stop(), "output chưa thấy vạch");
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert_eq!((r.frames_from_ring, r.underrun), (300, false));
        assert!(sh.held_at_stop());
        assert!(out[..300].iter().all(|&s| s == 1.0));
        assert!(
            out[300..].iter().all(|&s| s == 0.0),
            "không lọt bài sau vạch"
        );
        // Đứng ở vạch, kể cả khi pause rồi phát lại: không lấy gì, không tính underrun.
        for paused in [false, true, false] {
            sh.set_paused(paused);
            let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
            assert_eq!((r.frames_from_ring, r.underrun), (0, false));
            assert!(out.iter().all(|&s| s == 0.0));
        }
        assert_eq!((sh.frames_played(), sh.underruns()), (1000, 0));
        // Flush: ramp không lấy mẫu sau vạch; vạch được gỡ trước khi ack.
        let e = sh.request_flush();
        fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(sh.flush_acked(e) && sh.frames_to_stop().is_none());
        assert!(!sh.held_at_stop());
        assert!(out.iter().all(|&s| s == 0.0));
        push_frames(&mut tx, &ones(1500, 1), 1);
        assert_eq!(
            fill(&mut st, &mut rx, &sh, &mut out, 0).frames_from_ring,
            700
        );
    }

    #[test]
    fn mark_ends_priming_and_limits_every_ramp() {
        // Ít dữ liệu hơn ngưỡng chờ: có vạch thì vẫn phát, vì sẽ không có thêm mẫu nào.
        let (mut st, mut tx, mut rx, sh) = setup_primed(1, 20_000);
        push_frames(&mut tx, &ones(PRIME / 2, 1), 1);
        sh.set_stop_at(100);
        let mut out = vec![0.0; 480];
        assert_eq!(
            fill(&mut st, &mut rx, &sh, &mut out, 0).frames_from_ring,
            100
        );
        // Pause, flush hoặc đóng khi còn ít frame hơn một lần ramp trước vạch.
        for how in 0..3 {
            let (mut st, mut tx, mut rx, sh) = setup(1, 8192);
            push_frames(&mut tx, &ones(1000, 1), 1);
            push_frames(&mut tx, &vec![-1.0; 1000], 1);
            fill(&mut st, &mut rx, &sh, &mut [0.0; 990], 0);
            sh.set_stop_at(1000);
            match how {
                0 => sh.set_paused(true),
                1 => drop(sh.request_flush()),
                _ => st.begin_close(),
            }
            let mut out = vec![9.0; 480];
            fill(&mut st, &mut rx, &sh, &mut out, 0);
            assert!(out.iter().all(|&s| s >= 0.0), "cách {how}");
            if how == 2 {
                fill(&mut st, &mut rx, &sh, &mut out, 0);
                assert!(st.close_done(), "ring còn mẫu sau vạch vẫn đóng được");
            }
        }
    }

    /// Đặt vạch trong lúc luồng output đang lấp. Một lần lấp có thể đã đọc giá trị cũ, nhưng chỉ
    /// một lần: sau đó output đứng yên, và decode thấy được là đã vượt hay chưa.
    #[test]
    fn mark_set_during_fill_overshoots_by_at_most_one_fill() {
        const CHUNK: usize = 64;
        const TOTAL: usize = 200_000;
        let mut starved = 0;
        for round in 0..200u64 {
            let (mut st, mut tx, mut rx, sh) = setup(1, TOTAL);
            push_frames(&mut tx, &ones(TOTAL, 1), 1);
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (sh2, stop2) = (sh.clone(), stop.clone());
            let h = std::thread::spawn(move || {
                let mut out = vec![0.0; CHUNK];
                while !stop2.load(Ordering::Relaxed) {
                    fill(&mut st, &mut rx, &sh2, &mut out, 0);
                }
                for _ in 0..3 {
                    fill(&mut st, &mut rx, &sh2, &mut out, 0);
                }
            });
            while sh.frames_played() < 500 {
                std::hint::spin_loop();
            }
            let mark = sh.frames_played() + round % 150;
            sh.set_stop_at(mark);
            // Không có rào thì CPU được đọc `frames_played` trước khi luồng kia thấy vạch, và `seen`
            // cũ hơn thật. Player không cần rào: nó chờ `held_at_stop()`.
            std::sync::atomic::fence(Ordering::SeqCst);
            let seen = sh.frames_played();
            stop.store(true, Ordering::Relaxed);
            h.join().expect("luồng output");
            let played = sh.frames_played();
            if played == TOTAL as u64 {
                // Luồng này bị hệ điều hành cho nghỉ, output lấy cạn ring trước khi có vạch: lần
                // này không kiểm được gì.
                starved += 1;
                continue;
            }
            assert!(
                played <= mark.max(seen + CHUNK as u64),
                "vạch {mark}, thấy {seen}, tới {played}"
            );
            assert_eq!(sh.underruns(), 0);
        }
        assert!(starved < 100, "{starved} lần cạn ring");
    }

    #[test]
    fn new_output_handles_pending_flush_only() {
        let sh = OutputShared::new();
        let e = sh.request_flush();
        // Output cũ chết trước khi ack; output mới tạo sau.
        let mut st = FillState::new(2, RATE, &sh);
        let (_tx, mut rx) = rtrb::RingBuffer::<f32>::new(64);
        let mut out = vec![0.0; 8];
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(r.flushed);
        assert!(sh.flush_acked(e));
        let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
        assert!(!r.flushed);
    }

    #[test]
    fn nearly_full_ring_never_shifts_channels() {
        // Ring 7 frame, 3 kênh; đẩy và lấy xen kẽ những lượng lẻ.
        let ch = 3usize;
        let (mut st, mut tx, mut rx, sh) = setup(3, 7);
        // Kênh k của frame i có giá trị (k+1) * 1000 + i, chia nhỏ để nằm trong [-1, 1).
        let make_frames = |start: usize, n: usize| -> Vec<f32> {
            (start..start + n)
                .flat_map(|i| (0..ch).map(move |k| ((k + 1) * 1000 + i % 1000) as f32 / 4096.0))
                .collect()
        };
        // Bỏ ramp cho dễ so: chạy qua ramp bằng dữ liệu rác trước.
        let mut warm = vec![0.0; RAMP * ch];
        for _ in 0..RAMP * 2 {
            if st.gain() == 1.0 {
                break;
            }
            push_frames(&mut tx, &make_frames(0, 1), 3);
            fill(&mut st, &mut rx, &sh, &mut warm[..ch], 0);
        }
        assert_eq!(st.gain(), 1.0);

        let mut next = 0usize;
        let mut pending: Vec<f32> = Vec::new();
        let mut played: Vec<f32> = Vec::new();
        for round in 0..200 {
            let want = 1 + (round * 5) % 6;
            pending.extend(make_frames(next, want));
            next += want;
            let pushed = push_frames(&mut tx, &pending, 3);
            assert_eq!(pushed % ch, 0);
            pending.drain(..pushed);
            let mut out = vec![0.0; (1 + round % 4) * ch];
            let r = fill(&mut st, &mut rx, &sh, &mut out, 0);
            played.extend_from_slice(&out[..r.frames_from_ring * ch]);
        }
        for (i, f) in played.chunks_exact(ch).enumerate() {
            for (k, &s) in f.iter().enumerate() {
                let v = ((k + 1) * 1000 + i % 1000) as f32 / 4096.0;
                assert_eq!(s, v, "frame {i} kênh {k}");
            }
        }
        assert!(played.len() > 100 * ch);
    }
}

//! Lấp bộ đệm thiết bị cho DoP: hàm thuần như [`super::fill`], nhưng dữ liệu phải tới DAC
//! nguyên từng bit. Không volume, không ramp; im lặng là mẫu DSD 0x69.
//!
//! Marker 0x05/0xFA đảo sau MỖI frame ghi ra, dù là nhạc hay im lặng, và không bao giờ đặt lại:
//! lệch nhịp một lần là DAC có thể thoát chế độ DSD và phát ra tiếng ồn.

use std::sync::atomic::Ordering;

use super::fill::{DeviceTail, discard_all, prime_done, until};
use super::{FillReport, OutputShared, PRIME_MS};
use crate::engine::dop::{MARKERS, SILENCE_WORD};

/// Im lặng DoP ngay sau khi mở, để DAC kịp chuyển sang DSD trước khi vào nhạc.
pub const DOP_LEAD_IN_MS: u32 = 200;
/// Im lặng DoP trước khi dừng luồng.
pub const DOP_LEAD_OUT_MS: u32 = 100;

fn frames(rate: u32, ms: u32) -> usize {
    (u64::from(rate) * u64::from(ms) / 1000) as usize
}

/// Trạng thái riêng của luồng output giữa các lần lấp.
#[derive(Debug)]
pub struct DopFillState {
    channels: usize,
    /// Vị trí trong [`MARKERS`] của frame kế tiếp.
    marker: usize,
    acked_epoch: u32,
    priming: bool,
    prime_frames: usize,
    /// Số frame im lặng còn phải ghi trước khi được vào nhạc.
    lead_in: usize,
    closing: bool,
    /// Số frame im lặng còn phải ghi trước khi được dừng.
    lead_out: usize,
    tail: DeviceTail,
}

impl DopFillState {
    /// `sample_rate`: tần số DoP (tốc độ DSD / 16).
    pub fn new(channels: u16, sample_rate: u32, shared: &OutputShared) -> Self {
        Self {
            channels: usize::from(channels.max(1)),
            marker: 0,
            acked_epoch: shared.flush_ack.load(Ordering::Acquire),
            priming: true,
            prime_frames: frames(sample_rate, PRIME_MS),
            lead_in: frames(sample_rate, DOP_LEAD_IN_MS),
            closing: false,
            lead_out: frames(sample_rate, DOP_LEAD_OUT_MS),
            tail: DeviceTail::default(),
        }
    }

    /// Bắt đầu đóng output: từ đây chỉ ghi im lặng.
    pub fn begin_close(&mut self) {
        self.closing = true;
    }

    /// Đã ghi đủ im lặng và thiết bị không còn nhạc: dừng được.
    pub fn close_done(&self) -> bool {
        self.closing && self.lead_out == 0 && self.tail.real_in_device() == 0
    }
}

/// Lấp `out` (mẫu 24 bit trong u32, xen kẽ, đã gắn marker) từ ring chứa từ 16 bit DSD.
/// `device_padding` như ở [`super::fill`].
pub fn fill_dop(
    st: &mut DopFillState,
    rx: &mut rtrb::Consumer<f32>,
    shared: &OutputShared,
    out: &mut [u32],
    device_padding: u32,
) -> FillReport {
    let ch = st.channels;
    let wanted = out.len() / ch;
    let out = &mut out[..wanted * ch];

    let req = shared.flush_req.load(Ordering::Acquire);
    let flushed = req != st.acked_epoch;
    if flushed {
        discard_all(rx);
        shared.frames_played.store(0, Ordering::Release);
        shared.clear_stop_at();
        st.priming = true;
        st.acked_epoch = req;
        shared.flush_ack.store(req, Ordering::Release);
    }

    let paused = shared.paused.load(Ordering::Acquire) || st.closing;
    // eof đọc TRƯỚC khi xem ring (cặp với Release của decode).
    let eof = shared.eof.load(Ordering::Acquire);
    // Như ở `fill`: có vạch thì mọi frame trước vạch đã nằm trong ring.
    let stop = shared.frames_to_stop();
    if st.priming && prime_done(rx, ch, st.prime_frames, eof || stop.is_some()) {
        st.priming = false;
    }

    // Bố cục: [im lặng dẫn vào][nhạc][im lặng].
    let lead = st.lead_in.min(wanted);
    st.lead_in -= lead;
    let max = if paused || st.priming {
        0
    } else {
        wanted - lead
    };
    let mut take = (rx.slots() / ch).min(max).min(until(stop));
    out.fill(u32::from(SILENCE_WORD));
    if take > 0 {
        match rx.read_chunk(take * ch) {
            Ok(chunk) => {
                for (dst, w) in out[lead * ch..].iter_mut().zip(chunk) {
                    *dst = u32::from(w as u16);
                }
            }
            Err(_) => take = 0,
        }
    }
    for frame in out.chunks_exact_mut(ch) {
        let m = u32::from(MARKERS[st.marker]) << 16;
        st.marker ^= 1;
        for s in frame {
            *s |= m;
        }
    }

    let missing = wanted - lead - take;
    if st.closing {
        st.lead_out = st.lead_out.saturating_sub(wanted);
    }
    let at_stop = take == until(stop);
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
    st.tail.update(device_padding, take, wanted - take);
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
    use std::io::Cursor;
    use std::sync::Arc;

    use super::super::{SampleLayout, encode_dop, new_ring, push_frames};
    use super::*;
    use crate::engine::decode::testutil::{DsfSpec, dff_bytes, dsf_bytes, noise_bytes};
    use crate::engine::decode::{Block, DffSource, DsfSource, ReadStatus, Source};
    use crate::engine::dop::DopSource;

    const RATE: u32 = 176_400;
    /// Cỡ buffer lẻ, để marker phải nối đúng qua ranh giới buffer.
    const B: usize = 441;

    struct Rig {
        st: DopFillState,
        tx: rtrb::Producer<f32>,
        rx: rtrb::Consumer<f32>,
        sh: Arc<OutputShared>,
        /// Mọi mẫu đã ghi ra thiết bị.
        written: Vec<u32>,
        padding: u32,
    }

    impl Rig {
        fn new() -> Self {
            let sh = OutputShared::new();
            let (tx, rx) = new_ring(RATE, 2, 2000);
            Self {
                st: DopFillState::new(2, RATE, &sh),
                tx,
                rx,
                sh,
                written: Vec::new(),
                padding: 0,
            }
        }
        fn push(&mut self, frames: usize) {
            let v: Vec<f32> = (0..frames * 2).map(|i| (i % 60_000) as f32).collect();
            assert_eq!(push_frames(&mut self.tx, &v, 2), v.len());
        }
        fn step(&mut self) -> FillReport {
            let mut buf = vec![0; B * 2];
            let r = fill_dop(&mut self.st, &mut self.rx, &self.sh, &mut buf, self.padding);
            self.padding = B as u32;
            self.written.extend(buf);
            r
        }
        /// Bỏ qua đoạn im lặng dẫn vào.
        fn skip_lead_in(&mut self) {
            while self.st.lead_in > 0 {
                self.step();
            }
        }
        fn last(&self) -> &[u32] {
            &self.written[self.written.len() - B * 2..]
        }
        fn assert_markers(&self) {
            for (i, f) in self.written.as_chunks::<2>().0.iter().enumerate() {
                let want = if i % 2 == 0 { 0x05 } else { 0xFA };
                assert_eq!((f[0] >> 16, f[1] >> 16), (want, want), "frame {i}");
            }
        }
    }

    fn silent(s: &[u32]) -> bool {
        s.iter().all(|w| w & 0xFFFF == 0x6969)
    }

    #[test]
    fn markers_never_break_through_every_transition() {
        let mut r = Rig::new();
        r.step(); // ring rỗng, đang chờ dữ liệu
        r.push(30_000);
        r.skip_lead_in();
        r.step();
        r.sh.set_paused(true);
        r.step();
        r.step();
        r.sh.set_paused(false);
        r.step();
        r.sh.request_flush();
        r.step();
        r.push(20_000);
        while !r.step().underrun {}
        r.push(500);
        r.sh.set_eof();
        while !r.sh.drained() {
            r.step();
        }
        r.st.begin_close();
        while !r.st.close_done() {
            r.step();
        }
        r.assert_markers();
    }

    #[test]
    fn silence_is_0x69_when_paused_flushed_starved_and_finished() {
        let mut r = Rig::new();
        assert_eq!(r.step().frames_from_ring, 0);
        assert!(silent(r.last()));
        r.push(40_000);
        r.skip_lead_in();
        r.step();
        assert!(!silent(r.last()));

        r.sh.set_paused(true);
        let played = r.sh.frames_played();
        let rep = r.step();
        assert!(silent(r.last()) && !rep.underrun);
        assert_eq!(r.sh.frames_played(), played, "pause giữ dữ liệu trong ring");
        r.sh.set_paused(false);

        let e = r.sh.request_flush();
        assert!(r.step().flushed);
        assert!(silent(r.last()));
        assert!(r.sh.flush_acked(e));
        assert_eq!((r.sh.frames_played(), r.rx.slots()), (0, 0));

        r.push(frames(RATE, PRIME_MS));
        while !r.step().underrun {}
        r.step();
        assert!(silent(r.last()));
        assert_eq!(r.sh.underruns(), 2);
        r.sh.set_eof();
        assert!(!r.step().underrun);
        assert!(silent(r.last()));
    }

    #[test]
    fn lead_in_before_music_and_lead_out_before_stop() {
        let mut r = Rig::new();
        r.push(100_000);
        while r.sh.frames_played() == 0 {
            r.step();
        }
        let first = r
            .written
            .as_chunks::<2>()
            .0
            .iter()
            .position(|f| !silent(f.as_slice()))
            .expect("có nhạc");
        assert_eq!(first, frames(RATE, DOP_LEAD_IN_MS));
        // Seek không cần đoạn dẫn: luồng vẫn chạy.
        r.sh.request_flush();
        r.step();
        r.push(100_000);
        assert_eq!(r.step().frames_from_ring, B);

        r.st.begin_close();
        let start = r.written.len();
        while !r.st.close_done() {
            r.step();
        }
        let tail = &r.written[start..];
        assert!(silent(tail));
        assert!(tail.len() / 2 >= frames(RATE, DOP_LEAD_OUT_MS));
    }

    #[test]
    fn volume_never_touches_data() {
        let run = |vol| {
            let mut r = Rig::new();
            r.sh.set_volume(vol);
            r.push(60_000);
            for _ in 0..150 {
                r.step();
            }
            r.written
        };
        assert_eq!(run(0.0), run(1.0));
    }

    #[test]
    fn drained_only_after_last_music_played() {
        let mut r = Rig::new();
        r.push(B + 10);
        r.sh.set_eof();
        while r.sh.frames_played() < (B + 10) as u64 {
            r.step();
            assert!(!r.sh.drained());
        }
        r.step();
        assert!(!r.sh.drained(), "buffer cuối có nhạc còn đang phát");
        r.step();
        assert!(r.sh.drained());
    }

    #[test]
    fn mark_holds_with_silence_and_steady_markers() {
        let mut r = Rig::new();
        r.push(2_000);
        r.sh.set_stop_at(1_000);
        r.skip_lead_in();
        assert!(!r.sh.held_at_stop());
        while r.sh.frames_played() < 1_000 {
            r.step();
        }
        r.sh.set_paused(true);
        r.step();
        r.sh.set_paused(false);
        let rep = r.step();
        assert_eq!((rep.frames_from_ring, rep.underrun), (0, false));
        assert!(silent(r.last()));
        assert_eq!((r.sh.frames_played(), r.sh.underruns()), (1_000, 0));
        assert!(r.sh.held_at_stop());
        // Từ đầu tiên sau vạch là 2000: không được ra thiết bị.
        assert!(r.written.iter().all(|w| w & 0xFFFF != 2_000));
        assert!(r.written.iter().any(|w| w & 0xFFFF == 1_999));
        let e = r.sh.request_flush();
        r.step();
        assert!(r.sh.flush_acked(e) && r.sh.frames_to_stop().is_none());
        assert!(!r.sh.held_at_stop());
        r.push(30_000);
        assert_eq!(r.step().frames_from_ring, B);
        r.assert_markers();
    }

    /// Gỡ byte gửi thiết bị thành (marker, từ DSD).
    fn unpack(bytes: &[u8], layout: SampleLayout) -> Vec<(u8, u16)> {
        bytes
            .chunks_exact(layout.container_bytes())
            .map(|b| match *b {
                [lo, hi, m] => (m, u16::from_be_bytes([hi, lo])),
                [zero, lo, hi, m] => {
                    assert_eq!(zero, 0);
                    (m, u16::from_be_bytes([hi, lo]))
                }
                _ => panic!("dạng mẫu lạ"),
            })
            .collect()
    }

    /// Đường ống thật từ file tới byte gửi thiết bị, có pause, đói dữ liệu và seek.
    #[test]
    fn unpacked_dop_equals_original_file_bit_for_bit() {
        const N: usize = 60_000;
        const SEEK: usize = 1_001;
        let chans = [noise_bytes(11, N), noise_bytes(12, N)];
        let inter: Vec<u8> = (0..N).flat_map(|i| [chans[0][i], chans[1][i]]).collect();
        for layout in SampleLayout::DOP {
            for is_dsf in [true, false] {
                let inner: Box<dyn Source> = if is_dsf {
                    let f = dsf_bytes(&chans, &DsfSpec::default());
                    Box::new(DsfSource::new(Cursor::new(f)).expect("dsf"))
                } else {
                    let f = dff_bytes(&inter, 2, 2_822_400, b"DSD ");
                    Box::new(DffSource::new(Cursor::new(f)).expect("dff"))
                };
                let mut src = DopSource::new(inner).expect("dop");
                let mut r = Rig::new();
                let mut block = Block::default();
                let mut pump = |r: &mut Rig, src: &mut DopSource| {
                    if src.read(&mut block).expect("read") == ReadStatus::EndOfStream {
                        r.sh.set_eof();
                        return;
                    }
                    let Block::Pcm(v) = &block else {
                        panic!("sai biến thể")
                    };
                    assert_eq!(push_frames(&mut r.tx, v, 2), v.len());
                };
                for _ in 0..10 {
                    pump(&mut r, &mut src);
                }
                r.skip_lead_in();
                for i in 0..10 {
                    r.sh.set_paused(i % 3 == 1);
                    r.step();
                }
                r.sh.set_paused(false);
                while !r.step().underrun {}
                let before_seek = r.sh.frames_played() as usize;
                assert!(before_seek > 0);

                r.sh.request_flush();
                r.step();
                assert_eq!(src.seek(SEEK as u64).expect("seek"), SEEK as u64);
                while !r.sh.drained() {
                    if !r.sh.eof() {
                        pump(&mut r, &mut src);
                    }
                    r.step();
                }

                let mut bytes = vec![0xEE; r.written.len() * layout.container_bytes()];
                encode_dop(&r.written, layout, 1, &mut bytes);
                let got = unpack(&bytes, layout);
                for (i, f) in got.as_chunks::<2>().0.iter().enumerate() {
                    let want = MARKERS[i % 2];
                    assert_eq!((f[0].0, f[1].0), (want, want));
                }
                // Nhiễu ngẫu nhiên không có frame nào trùng mẫu im lặng.
                let music: Vec<u8> = got
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .filter(|f| (f[0].1, f[1].1) != (0x6969, 0x6969))
                    .flat_map(|f| {
                        let (l, r) = (f[0].1.to_be_bytes(), f[1].1.to_be_bytes());
                        [l[0], r[0], l[1], r[1]]
                    })
                    .collect();
                let mut want = inter[..before_seek * 4].to_vec();
                want.extend_from_slice(&inter[SEEK * 4..]);
                assert!(music == want, "{layout:?}, dsf: {is_dsf}");
            }
        }
    }
}

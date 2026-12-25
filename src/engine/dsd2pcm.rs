//! Lọc và hạ mẫu DSD sang PCM.
//!
//! FIR pha tuyến tính một tầng. Hệ số nhóm theo byte: mỗi byte của cửa sổ có một bảng 256 giá
//! trị tính sẵn, nên mỗi mẫu ra chỉ là phép cộng các ô tra được.
//!
//! Cửa sổ của mẫu ra `n` có tâm đúng tại bit `n * ratio`, nên không có trễ phải bù thêm. Kết quả
//! chỉ phụ thuộc các byte trong cửa sổ: seek rồi đọc giống hệt đọc liên tục.
//!
//! Nối bài: xếp bit của bài sau ngay sau bit của bài trước rồi lọc tiếp trên cùng lưới mẫu, nên mẫu
//! ra trùng với khi hai bài là một file. Xem [`DsdTail`].

use std::f64::consts::PI;

use super::decode::dsd_join::{BitQueue, PcmTail, TailBits};
use super::decode::{
    Block, DecodeError, DsdTail, ReadStatus, Source, StreamInfo, StreamKind, dsd_multiple,
};

/// Phẳng tới đây.
const PASS_HZ: f64 = 20_000.0;
/// Chặn từ đây trở lên.
const STOP_HZ: f64 = 44_100.0;
/// Mức chặn thiết kế; yêu cầu là 110 dB, phần dư là khoảng an toàn.
const STOP_DB: f64 = 120.0;
/// Số frame PCM tối đa mỗi lần đọc.
const FRAMES_PER_READ: u64 = 512;

/// Hàm Bessel I0, dùng cho cửa sổ Kaiser.
fn bessel_i0(x: f64) -> f64 {
    let q = x * x / 4.0;
    let (mut term, mut sum, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-17 {
        term *= q / (k * k);
        sum += term;
        k += 1.0;
    }
    sum
}

/// Nửa phải của đáp ứng xung đối xứng: `h[0]` là tâm, `h[k] = h[-k]`. Độ lợi DC bằng 1.
/// Độ dài là bội số của 8 (cửa sổ dài `2 * h.len()` bit, bit đầu có hệ số 0).
fn design(dsd_rate: u32) -> Vec<f64> {
    let fs = f64::from(dsd_rate);
    let beta = 0.1102 * (STOP_DB - 8.7);
    let width = 2.0 * PI * (STOP_HZ - PASS_HZ) / fs;
    let half = (STOP_DB - 7.95) / (2.285 * width) / 2.0;
    let len = (half as usize + 1).next_multiple_of(8);
    let m = (len - 1) as f64;
    let wc = PI * (PASS_HZ + STOP_HZ) / fs;
    let mut h: Vec<f64> = (0..len)
        .map(|k| {
            let k = k as f64;
            let sinc = if k == 0.0 {
                wc / PI
            } else {
                (wc * k).sin() / (PI * k)
            };
            sinc * bessel_i0(beta * (1.0 - (k / m).powi(2)).max(0.0).sqrt()) / bessel_i0(beta)
        })
        .collect();
    let dc = h[0] + 2.0 * h[1..].iter().sum::<f64>();
    for v in &mut h {
        *v /= dc;
    }
    h
}

/// `tables[i][b]`: đóng góp của byte `b` (MSB đến trước) ở vị trí `i` trong cửa sổ.
fn build_tables(h: &[f64]) -> Vec<[f64; 256]> {
    let coef = |bit: usize| h.get(bit.abs_diff(h.len())).copied().unwrap_or(0.0);
    (0..h.len() / 4)
        .map(|i| {
            std::array::from_fn(|b| {
                (0..8)
                    .map(|j| {
                        let c = coef(i * 8 + j);
                        if b & (0x80 >> j) != 0 { c } else { -c }
                    })
                    .sum()
            })
        })
        .collect()
}

/// Cộng 4 làn độc lập để CPU chạy song song được.
fn convolve(tables: &[[f64; 256]], window: &[u8]) -> f64 {
    let mut acc = [0.0f64; 4];
    let (t4, t_rest) = tables.as_chunks::<4>();
    let (w4, w_rest) = window.as_chunks::<4>();
    for (t, w) in t4.iter().zip(w4) {
        for k in 0..4 {
            acc[k] += t[k][usize::from(w[k])];
        }
    }
    let rest: f64 = t_rest
        .iter()
        .zip(w_rest)
        .map(|(t, &b)| t[usize::from(b)])
        .sum();
    acc.iter().sum::<f64>() + rest
}

/// Bọc một nguồn DSD, trả PCM 88 200 Hz (họ 44,1k) hoặc 96 000 Hz (họ 48k).
///
/// Giữ mức gốc: toàn bit 1 ứng với 1,0; không cộng 6 dB.
pub struct Dsd2PcmSource {
    inner: Box<dyn Source>,
    info: StreamInfo,
    total: u64,
    tables: Vec<[f64; 256]>,
    /// Nửa cửa sổ, tính theo byte.
    half: usize,
    /// Số byte DSD (mỗi kênh) cho một mẫu ra.
    step: usize,
    /// Bit chờ lọc; bắt đầu ở đầu cửa sổ của frame kế tiếp.
    pending: BitQueue,
    /// Số frame chưa trả, kể cả frame nhận từ bài trước.
    left: u64,
    /// Số frame thuộc riêng bài này (nối bài thì có thể ít hơn `total` một frame).
    own: u64,
    /// Tổng số bit mỗi kênh, và số bit chưa đọc.
    total_bits: u64,
    bits_left: u64,
    inner_eof: bool,
    hold_tail: bool,
    block: Block,
}

impl Dsd2PcmSource {
    pub fn new(inner: Box<dyn Source>) -> Result<Self, DecodeError> {
        let src = inner.info().clone();
        let unsupported = |what: &str| Err(DecodeError::Unsupported(what.to_string()));
        if src.kind != StreamKind::Dsd {
            return unsupported("nguồn không phải DSD");
        }
        let Some((_, base)) = dsd_multiple(src.sample_rate) else {
            return unsupported("tốc độ DSD lạ");
        };
        let Some(bits) = src.total_frames else {
            return unsupported("DSD không rõ độ dài");
        };
        let rate = base * 2;
        let ratio = src.sample_rate / rate;
        let total = bits.div_ceil(u64::from(ratio));
        let tables = build_tables(&design(src.sample_rate));
        let half = tables.len() / 2;
        let channels = usize::from(src.channels);
        Ok(Self {
            info: StreamInfo {
                kind: StreamKind::Pcm,
                sample_rate: rate,
                total_frames: Some(total),
                dsd_rate: Some(src.sample_rate),
                ..src
            },
            inner,
            total,
            tables,
            half,
            step: ratio as usize / 8,
            // Trước đầu bài là im lặng.
            pending: BitQueue::new(channels, half),
            left: total,
            own: total,
            total_bits: bits,
            bits_left: bits,
            inner_eof: false,
            hold_tail: false,
            block: Block::default(),
        })
    }

    /// Giữ các frame cuối mà cửa sổ tràn qua cuối bài cho [`Source::take_tail`].
    pub fn holding_tail(mut self) -> Self {
        self.hold_tail = true;
        self
    }

    fn window(&self) -> usize {
        self.half * 2
    }

    /// Số byte để lọc được `frames` frame kế tiếp (luôn đủ để bỏ `frames * step` byte sau đó).
    fn bytes_for(&self, frames: usize) -> usize {
        match frames {
            0 => 0,
            n => (n - 1) * self.step + self.window(),
        }
    }

    /// Đọc nguồn tới khi mỗi kênh có ít nhất `need` byte, hoặc hết bài.
    fn fill(&mut self, need: usize) -> Result<(), DecodeError> {
        let ch = u64::from(self.info.channels);
        while self.pending.len() < need && !self.inner_eof {
            match self.inner.read(&mut self.block)? {
                ReadStatus::EndOfStream => self.inner_eof = true,
                ReadStatus::Data => {
                    let Block::Dsd(bytes) = &self.block else {
                        return Err(DecodeError::Corrupt("nguồn DSD trả PCM".into()));
                    };
                    let valid = (bytes.len() as u64 / ch * 8).min(self.bits_left);
                    self.pending.push(bytes, valid);
                    self.bits_left -= valid;
                }
            }
        }
        Ok(())
    }

    /// Lọc `frames` frame kế tiếp; `pending` phải có đủ [`Self::bytes_for`] byte.
    fn filter(&self, pending: &BitQueue, frames: usize, buf: &mut Vec<f32>) {
        let ch = pending.channels().len();
        buf.clear();
        buf.resize(frames * ch, 0.0);
        for (c, p) in pending.channels().iter().enumerate() {
            for (dst, w) in buf[c..]
                .iter_mut()
                .step_by(ch)
                .zip(p.windows(self.window()).step_by(self.step))
            {
                *dst = convolve(&self.tables, w) as f32;
            }
        }
    }
}

impl Source for Dsd2PcmSource {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError> {
        let buf = out.pcm_mut();
        buf.clear();
        let mut frames = self.left.min(FRAMES_PER_READ) as usize;
        if frames == 0 {
            return Ok(ReadStatus::EndOfStream);
        }
        let need = self.bytes_for(frames);
        self.fill(need)?;
        if self.pending.len() < need {
            if self.hold_tail {
                let spare = self.pending.len().checked_sub(self.window());
                frames = spare.map_or(0, |s| s / self.step + 1);
                if frames == 0 {
                    return Ok(ReadStatus::EndOfStream);
                }
            } else {
                self.pending.pad(need);
            }
        }
        self.filter(&self.pending, frames, buf);
        self.pending.drop_front(frames * self.step);
        self.left -= frames as u64;
        Ok(ReadStatus::Data)
    }

    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError> {
        self.own = self.total;
        if frame >= self.total {
            self.left = 0;
            return Ok(self.total);
        }
        // Lùi nửa cửa sổ để nạp bộ lọc; phần trước đầu bài là im lặng.
        let center = frame * self.step as u64;
        let start = center.saturating_sub(self.half as u64);
        let lead = self.half - (center - start) as usize;
        if self.inner.seek(start * 8)? != start * 8 {
            return Err(DecodeError::Corrupt("seek DSD lệch vị trí".into()));
        }
        self.pending.reset(lead);
        self.bits_left = self.total_bits.saturating_sub(start * 8);
        self.inner_eof = false;
        self.left = self.total - frame;
        Ok(frame)
    }

    fn take_tail(&mut self) -> Option<DsdTail> {
        // Đọc dở (hoặc đọc lỗi) thì chưa có phần cuối nào.
        if !self.hold_tail || !self.inner_eof || self.left == 0 {
            return None;
        }
        let frames = self.left as usize;
        let mut full = self.pending.clone();
        full.pad(self.bytes_for(frames));
        let mut padded = Vec::new();
        self.filter(&full, frames, &mut padded);
        let own = self.left.min(self.own) as usize;
        self.left = 0;
        let bits = TailBits::Pcm(PcmTail {
            dsd_rate: self.inner.info().sample_rate,
            bits: self.pending.clone(),
        });
        let channels = usize::from(self.info.channels);
        Some(DsdTail::new(bits, padded, channels, own))
    }

    fn start_after(&mut self, tail: &DsdTail) -> Result<Vec<f32>, DecodeError> {
        let t = match &tail.bits {
            TailBits::Pcm(t)
                if t.dsd_rate == self.inner.info().sample_rate
                    && t.bits.channels().len() == self.pending.channels().len() =>
            {
                t
            }
            _ => return Ok(tail.padded().to_vec()),
        };
        self.pending = t.bits.clone();
        let owed = tail.frames();
        // Tâm của frame đầu tiên thuộc bài này, tính từ bit đầu của bài: 0 nếu bài trước chia hết
        // cho hệ số hạ mẫu, không thì lưới của bài trước chạy tiếp.
        let first = ((self.half + owed * self.step) as u64 * 8).saturating_sub(t.bits.bits());
        let own = self.total_bits.saturating_sub(first);
        self.own = own.div_ceil(self.step as u64 * 8);
        self.left = owed as u64 + self.own;
        let need = self.bytes_for(owed);
        self.fill(need)?;
        if self.pending.len() < need {
            return Ok(Vec::new());
        }
        let mut head = Vec::new();
        self.filter(&self.pending, owed, &mut head);
        self.pending.drop_front(owed * self.step);
        self.left = self.own;
        Ok(head)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, ErrorKind};

    use super::*;
    use crate::engine::decode::testutil::{
        DsfSpec, FailAfter, bit_slice, dff_bytes, dsf_bytes, noise_bytes, sigma_delta_sine,
    };
    use crate::engine::decode::{DffSource, DsfSource};
    use crate::engine::player::testing::{Rng, random_seed};

    const DSD64: u32 = 2_822_400;
    const RATES: [u32; 8] = [
        DSD64,
        DSD64 * 2,
        DSD64 * 4,
        DSD64 * 8,
        3_072_000,
        6_144_000,
        12_288_000,
        24_576_000,
    ];

    fn from_dsf(bytes: Vec<u8>) -> Dsd2PcmSource {
        let s = DsfSource::new(Cursor::new(bytes)).expect("dsf");
        Dsd2PcmSource::new(Box::new(s)).expect("dsd2pcm")
    }

    fn from_dff(bytes: Vec<u8>) -> Dsd2PcmSource {
        let s = DffSource::new(Cursor::new(bytes)).expect("dff");
        Dsd2PcmSource::new(Box::new(s)).expect("dsd2pcm")
    }

    fn read_all(s: &mut Dsd2PcmSource) -> Vec<f32> {
        let mut out = Block::default();
        let mut all = Vec::new();
        while s.read(&mut out).expect("read") == ReadStatus::Data {
            let Block::Pcm(v) = &out else {
                panic!("không phải PCM")
            };
            all.extend_from_slice(v);
        }
        all
    }

    fn channel(pcm: &[f32], ch: usize, c: usize) -> Vec<f64> {
        pcm.iter()
            .skip(c)
            .step_by(ch)
            .map(|&x| f64::from(x))
            .collect()
    }

    /// Khớp sin/cos tần số `f` (đoạn đo chứa số chu kỳ nguyên). Trả (biên độ sin, biên độ cos).
    fn fit(x: &[f64], first: usize, f: f64, rate: f64) -> (f64, f64) {
        let (mut s, mut c) = (0.0, 0.0);
        for (i, v) in x.iter().enumerate() {
            let p = 2.0 * PI * f * (first + i) as f64 / rate;
            s += v * p.sin();
            c += v * p.cos();
        }
        let k = 2.0 / x.len() as f64;
        (s * k, c * k)
    }

    fn db(ratio: f64) -> f64 {
        20.0 * ratio.max(1e-30).log10()
    }

    /// Tỉ số tín hiệu / mọi thứ còn lại trong 20 Hz - 20 kHz (dB), sau khi trừ sin `f`.
    /// Bin 10 Hz, cửa sổ Hann để nhiễu siêu âm không rò vào dải nghe.
    fn snr_db(x: &[f64], first: usize, f: f64, rate: f64) -> f64 {
        let (s, c) = fit(x, first, f, rate);
        let n = x.len() as f64;
        let res: Vec<f64> = x
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let p = 2.0 * PI * f * (first + i) as f64 / rate;
                let hann = 0.5 - 0.5 * (2.0 * PI * i as f64 / n).cos();
                (v - s * p.sin() - c * p.cos()) * hann
            })
            .collect();
        let bin_hz = rate / n;
        let (lo, hi) = ((20.0 / bin_hz) as usize, (20_000.0 / bin_hz) as usize);
        let mut noise = 0.0;
        for bin in lo..=hi {
            // Goertzel.
            let k = 2.0 * (2.0 * PI * bin as f64 / n).cos();
            let (mut a, mut b) = (0.0, 0.0);
            for v in &res {
                (a, b) = (v + k * a - b, a);
            }
            noise += a * a + b * b - k * a * b;
        }
        // Parseval một phía, chia cho trung bình bình phương của Hann (3/8).
        let noise = noise * 2.0 / (n * n) / 0.375;
        10.0 * ((s * s + c * c) / 2.0 / noise.max(1e-30)).log10()
    }

    /// 0,15 s; đo 0,1 s ở giữa (số chu kỳ nguyên cho mọi tần số bội 10 Hz).
    fn sine_bytes(rate: u32, f: f64) -> Vec<u8> {
        sigma_delta_sine(rate, f, 0.5, rate as usize * 15 / 100 / 8)
    }

    fn middle(x: &[f64], rate: u32) -> (usize, &[f64]) {
        let first = rate as usize / 40;
        (first, &x[first..first + rate as usize / 10])
    }

    #[test]
    fn filter_response_meets_spec_for_all_rates() {
        std::thread::scope(|sc| {
            for rate in RATES {
                sc.spawn(move || {
                    let h = design(rate);
                    let fs = f64::from(rate);
                    // H(f) = h0 + 2 * tổng h[k] cos(kw), cos tính bằng truy hồi.
                    let gain = |f: f64| {
                        let c1 = (2.0 * PI * f / fs).cos();
                        let (mut prev, mut cur, mut sum) = (1.0, c1, h[0]);
                        for v in &h[1..] {
                            sum += 2.0 * v * cur;
                            (prev, cur) = (cur, 2.0 * c1 * cur - prev);
                        }
                        sum
                    };
                    for i in 0..=200 {
                        let g = db(gain(PASS_HZ * f64::from(i) / 200.0));
                        assert!(g.abs() < 0.01, "{rate}: dải thông {g} dB");
                    }
                    // Dày gần mép dải chặn, thưa dần tới Nyquist của DSD.
                    let lobe = fs / (2 * h.len()) as f64;
                    let near = (0..800).map(|i| STOP_HZ + lobe * f64::from(i) / 4.0);
                    let far =
                        (0..2000).map(|i| STOP_HZ + (fs / 2.0 - STOP_HZ) * f64::from(i) / 1999.0);
                    let worst = near
                        .chain(far)
                        .filter(|f| *f <= fs / 2.0)
                        .map(|f| db(gain(f).abs()))
                        .fold(f64::MIN, f64::max);
                    assert!(worst <= -110.0, "{rate}: dải chặn {worst} dB");
                });
            }
        });
    }

    #[test]
    fn sine_has_right_frequency_level_phase_and_low_noise() {
        std::thread::scope(|sc| {
            for rate in [DSD64, DSD64 * 2, 3_072_000] {
                sc.spawn(move || {
                    let spec = DsfSpec {
                        rate,
                        ..Default::default()
                    };
                    let mut s = from_dsf(dsf_bytes(&[sine_bytes(rate, 1000.0)], &spec));
                    let out_rate = s.info().sample_rate;
                    assert_eq!(out_rate, if rate == 3_072_000 { 96_000 } else { 88_200 });
                    let pcm = channel(&read_all(&mut s), 1, 0);
                    let (first, x) = middle(&pcm, out_rate);
                    let r = f64::from(out_rate);
                    let (a, b) = fit(x, first, 1000.0, r);
                    let level = db(a.hypot(b) / 0.5);
                    assert!(level.abs() <= 0.05, "{rate}: lệch mức {level} dB");
                    // Pha 0 nghĩa là không có trễ: 1e-4 rad ở 1 kHz là 16 ns.
                    let phase = b.atan2(a);
                    assert!(phase.abs() < 1e-3, "{rate}: lệch pha {phase} rad");
                    let snr = snr_db(x, first, 1000.0, r);
                    println!("{rate}: mức {level:.5} dB, pha {phase:.2e}, SNR {snr:.1} dB");
                    assert!(snr >= 80.0, "{rate}: SNR {snr} dB");
                });
            }
        });
    }

    #[test]
    fn channels_do_not_mix() {
        let chans = [sine_bytes(DSD64, 1000.0), sine_bytes(DSD64, 3000.0)];
        let inter: Vec<u8> = chans[0]
            .iter()
            .zip(&chans[1])
            .flat_map(|(l, r)| [*l, *r])
            .collect();
        let sources = [
            from_dsf(dsf_bytes(&chans, &DsfSpec::default())),
            from_dff(dff_bytes(&inter, 2, DSD64, b"DSD ")),
        ];
        for mut s in sources {
            let pcm = read_all(&mut s);
            for (c, own, other) in [(0, 1000.0, 3000.0), (1, 3000.0, 1000.0)] {
                let x = channel(&pcm, 2, c);
                let (first, x) = middle(&x, 88_200);
                let (a, b) = fit(x, first, own, 88_200.0);
                assert!(db(a.hypot(b) / 0.5).abs() <= 0.05);
                let (a, b) = fit(x, first, other, 88_200.0);
                let leak = db(a.hypot(b) / 0.5);
                assert!(leak <= -80.0, "kênh {c} lẫn {leak} dB");
            }
        }
    }

    #[test]
    fn bit_order_same_result_and_wrong_order_is_noise() {
        let sine = sine_bytes(DSD64, 1000.0);
        let lsb = dsf_bytes(std::slice::from_ref(&sine), &DsfSpec::default());
        let msb = dsf_bytes(
            std::slice::from_ref(&sine),
            &DsfSpec {
                lsb: false,
                ..Default::default()
            },
        );
        let good = read_all(&mut from_dsf(lsb.clone()));
        assert_eq!(read_all(&mut from_dsf(msb)), good);
        assert_eq!(
            read_all(&mut from_dff(dff_bytes(&sine, 1, DSD64, b"DSD "))),
            good
        );

        // Dữ liệu LSB trước nhưng header khai MSB trước (bits per sample ở offset 60).
        let mut wrong = lsb;
        assert_eq!(wrong[60], 1);
        wrong[60] = 8;
        let x = channel(&read_all(&mut from_dsf(wrong)), 1, 0);
        let (first, x) = middle(&x, 88_200);
        let snr = snr_db(x, first, 1000.0, 88_200.0);
        println!("sai thứ tự bit: SNR {snr:.1} dB");
        assert!(snr < 40.0, "sai thứ tự bit mà SNR vẫn {snr} dB");
    }

    #[test]
    fn seek_is_bit_identical_to_continuous_read() {
        for rate in [DSD64, DSD64 * 4] {
            let chans = [noise_bytes(1, 30_001), noise_bytes(2, 30_001)];
            let spec = DsfSpec {
                rate,
                ..Default::default()
            };
            let mut s = from_dsf(dsf_bytes(&chans, &spec));
            let all = read_all(&mut s);
            let total = (all.len() / 2) as u64;
            assert_eq!(s.info().total_frames, Some(total));
            assert_eq!(total, (30_001u64 * 8).div_ceil(u64::from(rate / 88_200)));
            let edge = 4096 / (u64::from(rate / 88_200) / 8);
            for f in [0, 1, 5, edge - 1, edge, edge + 1, total / 2, total - 1] {
                assert_eq!(s.seek(f).expect("seek"), f);
                assert_eq!(read_all(&mut s), all[f as usize * 2..], "{rate}: frame {f}");
            }
            // Seek khi mới đọc dở, và quá cuối rồi quay lại.
            s.seek(0).expect("seek");
            s.read(&mut Block::default()).expect("read");
            s.seek(7).expect("seek");
            assert_eq!(read_all(&mut s), all[14..]);
            assert_eq!(s.seek(u64::MAX).expect("seek"), total);
            assert!(read_all(&mut s).is_empty());
            s.seek(0).expect("seek");
            assert_eq!(read_all(&mut s), all);
        }
    }

    #[test]
    fn silence_is_near_zero_including_edges() {
        for rate in RATES {
            // Số mẫu lẻ: các bit thừa của byte cuối cũng phải là im lặng.
            let spec = DsfSpec {
                rate,
                sample_count: Some(20_000 * 8 - 3),
                ..Default::default()
            };
            let pcm = read_all(&mut from_dsf(dsf_bytes(&[vec![0x69; 20_000]], &spec)));
            let peak = pcm.iter().fold(0f32, |m, x| m.max(x.abs()));
            assert!(db(f64::from(peak)) < -110.0, "{rate}: đỉnh {peak}");
        }
    }

    #[test]
    fn full_scale_keeps_unity_gain() {
        let pcm = read_all(&mut from_dsf(dsf_bytes(
            &[vec![0xFF; 20_000]],
            &DsfSpec::default(),
        )));
        assert!((pcm[pcm.len() / 2] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn tiny_and_truncated_files_do_not_panic() {
        for n in [1usize, 2, 3, 100] {
            let pcm = read_all(&mut from_dsf(dsf_bytes(
                &[noise_bytes(1, n)],
                &DsfSpec::default(),
            )));
            assert_eq!(pcm.len(), (n * 8).div_ceil(32));
        }
        let full = dsf_bytes(
            &[noise_bytes(1, 9000), noise_bytes(2, 9000)],
            &DsfSpec::default(),
        );
        for n in (92..full.len()).step_by(997) {
            let mut s = from_dsf(full[..n].to_vec());
            let total = s.info().total_frames.expect("total");
            assert_eq!(read_all(&mut s).len() as u64, total * 2);
        }
    }

    #[test]
    fn read_error_is_reported_not_end_of_stream() {
        let bytes = dsf_bytes(&[noise_bytes(1, 200_000)], &DsfSpec::default());
        let r = FailAfter::new(bytes, 100_000, ErrorKind::NotConnected);
        let inner = DsfSource::new(r).expect("dsf");
        let mut s = Dsd2PcmSource::new(Box::new(inner)).expect("dsd2pcm");
        let mut out = Block::default();
        let err = loop {
            match s.read(&mut out) {
                Ok(ReadStatus::Data) => {}
                Ok(ReadStatus::EndOfStream) => panic!("lỗi đọc bị coi là hết bài"),
                Err(e) => break e,
            }
        };
        assert!(matches!(err, DecodeError::Io(e) if e.kind() == ErrorKind::NotConnected));
    }

    // ---------- nối bài ----------

    /// Bộ lọc viết thẳng, không chia khối: cả bài, im lặng DSD hai đầu, cửa sổ tâm ở `n * ratio`.
    fn reference(chan: &[u8], bits: usize, rate: u32) -> Vec<f32> {
        let tables = build_tables(&design(rate));
        let (window, half) = (tables.len(), tables.len() / 2);
        let ratio = rate as usize / dsd_multiple(rate).map_or(0, |(_, b)| b as usize * 2);
        let mut all = vec![0x69; half];
        all.extend(bit_slice(chan, 0, bits));
        if !bits.is_multiple_of(8) {
            *all.last_mut().expect("có byte") |= 0x69 & 0xFF >> (bits % 8);
        }
        all.resize(all.len() + window, 0x69);
        (0..bits.div_ceil(ratio))
            .map(|n| convolve(&tables, &all[n * ratio / 8..][..window]) as f32)
            .collect()
    }

    fn piece(chans: &[Vec<u8>], from: usize, to: usize, rate: u32) -> Dsd2PcmSource {
        let part: Vec<_> = chans
            .iter()
            .map(|c| bit_slice(c, from, to - from))
            .collect();
        let spec = DsfSpec {
            rate,
            sample_count: Some((to - from) as u64),
            ..Default::default()
        };
        from_dsf(dsf_bytes(&part, &spec))
    }

    /// Nối như worker. Trả mẫu của từng bài: các frame cuối tính cho bài trước.
    fn play(sources: impl IntoIterator<Item = Dsd2PcmSource>) -> Vec<Vec<f32>> {
        let mut tracks: Vec<Vec<f32>> = Vec::new();
        let mut tail: Option<DsdTail> = None;
        for s in sources {
            let mut s = s.holding_tail();
            if let Some(t) = tail.take() {
                let end = s.start_after(&t).expect("nối");
                tracks.last_mut().expect("có bài trước").extend(end);
            }
            tracks.push(read_all(&mut s));
            tail = s.take_tail();
            assert!(s.take_tail().is_none(), "chỉ lấy được một lần");
        }
        if let Some(t) = tail {
            tracks.last_mut().expect("có bài").extend(t.padded());
        }
        tracks
    }

    fn same(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
    }

    #[test]
    fn single_track_output_is_unchanged() {
        for rate in RATES {
            for bits in [1, 13, 100, 999, 40_001, 160_000] {
                let chans = [noise_bytes(1, 20_000), noise_bytes(2, 20_000)];
                let (l, r) = (
                    reference(&chans[0], bits, rate),
                    reference(&chans[1], bits, rate),
                );
                let want: Vec<f32> = l.iter().zip(&r).flat_map(|(l, r)| [*l, *r]).collect();
                let got = read_all(&mut piece(&chans, 0, bits, rate));
                assert!(same(&got, &want), "{rate}, {bits} bit");
                // Bài lẻ trong player đi đường giữ phần cuối.
                let got = play([piece(&chans, 0, bits, rate)]).concat();
                assert!(same(&got, &want), "{rate}, {bits} bit, giữ phần cuối");
            }
        }
    }

    #[test]
    fn pieces_cut_at_random_bits_equal_the_uncut_track() {
        let mut rng = Rng::new(random_seed());
        for round in 0..60 {
            let rate = [DSD64, DSD64 * 2, 3_072_000, DSD64 * 4][round % 4];
            let window = design(rate).len() * 2;
            let chans = [noise_bytes(3, 20_000), noise_bytes(4, 20_000)];
            let total = 160_000 - rng.below(40);
            let mut cuts = vec![1 + rng.below(total - 1)];
            // Thêm các bài ngắn hơn bộ lọc, có khi chỉ vài bit, đứng liền nhau.
            for _ in 0..round % 5 {
                let max = [20, window][rng.below(2)];
                let len = 1 + rng.below(max);
                cuts.push((cuts[cuts.len() - 1] + len).min(total - 1));
            }
            cuts.dedup();
            let edges: Vec<usize> = [0].into_iter().chain(cuts).chain([total]).collect();
            let want = read_all(&mut piece(&chans, 0, total, rate));
            let parts = edges.windows(2).map(|e| piece(&chans, e[0], e[1], rate));
            let got = play(parts).concat();
            assert!(same(&got, &want), "{rate}, cắt ở {edges:?}");
        }
    }

    #[test]
    fn end_frames_belong_to_the_track_that_ends() {
        for cut in [64_000, 64_005, 64_031] {
            let chans = [noise_bytes(5, 20_000)];
            let tracks = play([
                piece(&chans, 0, cut, DSD64),
                piece(&chans, cut, 160_000, DSD64),
            ]);
            assert_eq!(tracks[0].len(), cut.div_ceil(32));
            // Bài trước chỉ khác bản phát riêng ở nửa cửa sổ cuối: bài sau bị bỏ thì ảnh hưởng của
            // nó không lan xa hơn.
            let alone = read_all(&mut piece(&chans, 0, cut, DSD64));
            let overlap = design(DSD64).len().div_ceil(32);
            let safe = alone.len() - overlap;
            assert!(same(&tracks[0][..safe], &alone[..safe]), "cắt ở {cut}");
            assert!(!same(&tracks[0], &alone));
        }
    }

    #[test]
    fn unjoinable_tracks_keep_every_end_frame() {
        let chans = [noise_bytes(6, 20_000), noise_bytes(7, 20_000)];
        let first = || piece(&chans, 0, 100_003, DSD64);
        let want = read_all(&mut first());
        let mut others = [
            piece(&chans, 0, 90_000, DSD64 * 2),
            piece(&chans[..1], 0, 90_000, DSD64),
        ];
        for other in &mut others {
            let mut a = first().holding_tail();
            let mut got = read_all(&mut a);
            let tail = a.take_tail().expect("có phần cuối");
            got.extend(other.start_after(&tail).expect("nối"));
            assert!(same(&got, &want));
            let own = read_all(other);
            other.seek(0).expect("seek");
            assert!(same(&own, &read_all(other)), "bài sau như phát riêng");
        }
    }

    #[test]
    fn read_error_at_the_join_leaves_the_tail_usable() {
        let chans = [noise_bytes(8, 20_000)];
        let mut a = piece(&chans, 0, 80_005, DSD64).holding_tail();
        read_all(&mut a);
        let tail = a.take_tail().expect("có phần cuối");
        let bytes = dsf_bytes(&chans, &DsfSpec::default());
        let r = FailAfter::new(bytes, 100, ErrorKind::NotConnected);
        let bad = DsfSource::new(r).expect("dsf");
        let mut bad = Dsd2PcmSource::new(Box::new(bad)).expect("dsd2pcm");
        assert!(bad.start_after(&tail).is_err());
        let mut b = piece(&chans, 80_005, 160_000, DSD64);
        let end = b.start_after(&tail).expect("nối");
        let whole = read_all(&mut piece(&chans, 0, 160_000, DSD64));
        let at = 80_005usize.div_ceil(32);
        assert!(same(&end, &whole[at - end.len()..at]));
        assert!(same(&read_all(&mut b), &whole[at..]));
    }

    #[test]
    fn seek_after_a_join_equals_the_track_on_its_own() {
        let chans = [noise_bytes(9, 20_000)];
        let mut a = piece(&chans, 0, 80_005, DSD64).holding_tail();
        read_all(&mut a);
        let tail = a.take_tail().expect("có phần cuối");
        let own = read_all(&mut piece(&chans, 80_005, 160_000, DSD64));
        for frame in [0usize, 1, 5, 1000] {
            for read_first in [false, true] {
                let mut b = piece(&chans, 80_005, 160_000, DSD64);
                b.start_after(&tail).expect("nối");
                if read_first {
                    b.read(&mut Block::default()).expect("read");
                }
                assert_eq!(b.seek(frame as u64).expect("seek"), frame as u64);
                assert!(same(&read_all(&mut b), &own[frame..]), "frame {frame}");
            }
        }
        // Seek tới cuối: không còn nợ frame nào.
        let mut b = piece(&chans, 80_005, 160_000, DSD64).holding_tail();
        b.start_after(&tail).expect("nối");
        b.seek(u64::MAX).expect("seek");
        assert!(read_all(&mut b).is_empty() && b.take_tail().is_none());
    }

    #[test]
    fn dsf_joins_dff() {
        let chans = [noise_bytes(10, 20_000), noise_bytes(11, 20_000)];
        let want = read_all(&mut piece(&chans, 0, 160_000, DSD64));
        let rest: Vec<u8> = (9_001..20_000)
            .flat_map(|i| [chans[0][i], chans[1][i]])
            .collect();
        let got = play([
            piece(&chans, 0, 9_001 * 8, DSD64),
            from_dff(dff_bytes(&rest, 2, DSD64, b"DSD ")),
        ]);
        assert!(same(&got.concat(), &want));
    }
}

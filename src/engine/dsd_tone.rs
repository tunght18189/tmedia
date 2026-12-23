//! Sin nhỏ dạng DSD, để thử DoP mà không cần file nhạc.

use std::f64::consts::TAU;

use super::decode::{Block, DecodeError, ReadStatus, Source, StreamInfo, StreamKind};

/// Khoảng -36 dB so với điều chế toàn phần: đủ nghe, không giật mình.
pub const TONE_AMPLITUDE: f64 = 0.0158;
pub const TONE_HZ: f64 = 440.0;
const FADE_SECS: f64 = 0.05;
const CHANNELS: u16 = 2;
const CHUNK_BYTES: u64 = 2048;

/// Bộ điều chế sigma-delta 1 bit bậc 4 dạng error-feedback, NTF = B/A.
/// Bậc 2 ở DSD64 còn nghe được tiếng xì.
#[derive(Default)]
pub struct SigmaDelta {
    /// e và h của 4 bit trước, mới nhất ở đầu.
    e: [f64; 4],
    h: [f64; 4],
}

impl SigmaDelta {
    const B: [f64; 4] = [-4.0, 6.0, -4.0, 1.0];
    const A: [f64; 4] = [
        -3.1943643157760073,
        3.892021387732836,
        -2.1358363653772883,
        0.4444445977805329,
    ];

    #[inline]
    pub fn push(&mut self, x: f64) -> bool {
        let (e, h) = (self.e, self.h);
        let h0: f64 = (0..4)
            .map(|i| (Self::B[i] - Self::A[i]) * e[i] - Self::A[i] * h[i])
            .sum();
        let v = x + h0;
        let y = if v >= 0.0 { 1.0 } else { -1.0 };
        self.e = [y - v, e[0], e[1], e[2]];
        self.h = [h0, h[0], h[1], h[2]];
        y > 0.0
    }
}

/// Nguồn DSD stereo phát sin [`TONE_HZ`] trong một số giây, có fade hai đầu.
pub struct DsdTone {
    info: StreamInfo,
    /// Byte mỗi kênh.
    total: u64,
    pos: u64,
    modulator: SigmaDelta,
}

impl DsdTone {
    pub fn new(dsd_rate: u32, secs: f64) -> Self {
        let total = (f64::from(dsd_rate) * secs / 16.0) as u64 * 2;
        Self {
            info: StreamInfo {
                kind: StreamKind::Dsd,
                sample_rate: dsd_rate,
                channels: CHANNELS,
                bits_per_sample: Some(1),
                total_frames: Some(total * 8),
                codec: "sin".into(),
                dsd_rate: Some(dsd_rate),
            },
            total,
            pos: 0,
            modulator: SigmaDelta::default(),
        }
    }
}

impl Source for DsdTone {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError> {
        let buf = out.dsd_mut();
        buf.clear();
        let n = CHUNK_BYTES.min(self.total - self.pos);
        if n == 0 {
            return Ok(ReadStatus::EndOfStream);
        }
        let rate = f64::from(self.info.sample_rate);
        let end = self.total * 8;
        for byte in self.pos..self.pos + n {
            let mut b = 0u8;
            for bit in byte * 8..byte * 8 + 8 {
                let edge = bit.min(end - bit) as f64 / rate;
                let gain = TONE_AMPLITUDE * (edge / FADE_SECS).min(1.0);
                let x = gain * (TAU * TONE_HZ * bit as f64 / rate).sin();
                b = b << 1 | u8::from(self.modulator.push(x));
            }
            buf.extend([b; CHANNELS as usize]);
        }
        self.pos += n;
        Ok(ReadStatus::Data)
    }

    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError> {
        self.pos = (frame / 8).min(self.total);
        self.modulator = SigmaDelta::default();
        Ok(self.pos * 8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::dsd2pcm::Dsd2PcmSource;

    #[test]
    fn tone_has_expected_level_and_frequency() {
        let mut s = Dsd2PcmSource::new(Box::new(DsdTone::new(2_822_400, 0.3))).expect("pcm");
        let rate = f64::from(s.info().sample_rate);
        let mut out = Block::default();
        let mut left = Vec::new();
        while s.read(&mut out).expect("read") == ReadStatus::Data {
            if let Block::Pcm(v) = &out {
                left.extend(v.iter().step_by(2).map(|&x| f64::from(x)));
            }
        }
        // 44 chu kỳ nguyên (0,1 s), bắt đầu từ 0,1 s: ngoài đoạn fade.
        let n = (rate * 0.1) as usize;
        let (mut a, mut b, mut power) = (0.0, 0.0, 0.0);
        for (i, x) in left[n..2 * n].iter().enumerate() {
            let p = TAU * TONE_HZ * i as f64 / rate;
            a += x * p.sin();
            b += x * p.cos();
            power += x * x;
        }
        let amp = (a * a + b * b).sqrt() * 2.0 / n as f64;
        assert!((amp / TONE_AMPLITUDE - 1.0).abs() < 0.01, "biên độ {amp}");
        // Gần như toàn bộ năng lượng nằm ở 440 Hz.
        let noise = power / n as f64 - amp * amp / 2.0;
        assert!(noise < amp * amp / 2.0 * 0.01, "nhiễu {noise}");
        assert!(left[0].abs() < TONE_AMPLITUDE / 10.0);
    }
}

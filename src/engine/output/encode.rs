//! Đổi mẫu f32 sang byte gửi thiết bị. Hàm thuần, không cấp phát: chạy trong luồng output.

use std::fmt;

use crate::engine::convert::{f32_to_i16, f32_to_i24, f32_to_i32};

/// Dạng một mẫu trong bộ đệm thiết bị. Mọi dạng đều little-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleLayout {
    /// Số thực 32 bit (Shared).
    F32,
    /// 32 bit nguyên.
    I32,
    /// 24 bit nằm ở phần cao của ô 32 bit, byte thấp nhất bằng 0.
    I24In32,
    /// 24 bit gói 3 byte.
    I24Packed,
    I16,
}

impl SampleLayout {
    /// Thứ tự thử cho PCM Exclusive: nhiều bit trước, để không mất bit của nguồn.
    pub const PCM_EXCLUSIVE: [Self; 4] = [Self::I32, Self::I24In32, Self::I24Packed, Self::I16];

    /// Thứ tự thử cho DoP. Khung DoP cần đủ 24 bit, nên không bao giờ dùng 16 bit.
    pub const DOP: [Self; 3] = [Self::I24Packed, Self::I24In32, Self::I32];

    /// Số byte một mẫu chiếm trong bộ đệm.
    pub fn container_bytes(self) -> usize {
        match self {
            Self::F32 | Self::I32 | Self::I24In32 => 4,
            Self::I24Packed => 3,
            Self::I16 => 2,
        }
    }

    /// Số bit nguyên giữ được chính xác.
    pub fn valid_bits(self) -> u16 {
        match self {
            Self::I32 => 32,
            Self::F32 | Self::I24In32 | Self::I24Packed => 24,
            Self::I16 => 16,
        }
    }
}

impl fmt::Display for SampleLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::F32 => "32 bit float",
            Self::I32 => "32 bit",
            Self::I24In32 => "24 bit trong 32",
            Self::I24Packed => "24 bit",
            Self::I16 => "16 bit",
        })
    }
}

/// Ghi `samples` vào `out`, mỗi mẫu lặp `repeat` lần (mono ra stereo: 2, còn lại: 1).
/// `out` dài đúng `samples.len() * repeat * layout.container_bytes()`.
pub fn encode_pcm(samples: &[f32], layout: SampleLayout, repeat: usize, out: &mut [u8]) {
    match layout {
        SampleLayout::F32 => put(samples, repeat, out, f32::to_le_bytes),
        SampleLayout::I32 => put(samples, repeat, out, |s| f32_to_i32(s).to_le_bytes()),
        SampleLayout::I24In32 => put(samples, repeat, out, |s| (f32_to_i24(s) << 8).to_le_bytes()),
        SampleLayout::I24Packed => put(samples, repeat, out, |s| {
            let [a, b, c, _] = f32_to_i24(s).to_le_bytes();
            [a, b, c]
        }),
        SampleLayout::I16 => put(samples, repeat, out, |s| f32_to_i16(s).to_le_bytes()),
    }
}

/// Ghi mẫu DoP 24 bit (marker ở byte cao nhất) vào `out`. Ở ô 32 bit, khung nằm ở 24 bit cao và
/// byte thấp nhất bằng 0. Dạng không chở được DoP thì ghi 0 (không bao giờ được chọn).
pub fn encode_dop(words: &[u32], layout: SampleLayout, repeat: usize, out: &mut [u8]) {
    match layout {
        SampleLayout::I24Packed => put(words, repeat, out, |w| {
            let [a, b, c, _] = w.to_le_bytes();
            [a, b, c]
        }),
        SampleLayout::I24In32 | SampleLayout::I32 => {
            put(words, repeat, out, |w| (w << 8).to_le_bytes());
        }
        SampleLayout::F32 | SampleLayout::I16 => out.fill(0),
    }
}

#[inline]
fn put<T: Copy, const N: usize>(
    samples: &[T],
    repeat: usize,
    out: &mut [u8],
    to_bytes: impl Fn(T) -> [u8; N],
) {
    debug_assert_eq!(out.len(), samples.len() * repeat * N);
    for (cell, &s) in out.chunks_exact_mut(N * repeat.max(1)).zip(samples) {
        let b = to_bytes(s);
        for dst in cell.as_chunks_mut::<N>().0 {
            *dst = b;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{FillState, OutputShared, RAMP_MS, fill, new_ring, push_frames};
    use super::*;
    use crate::engine::convert::{i16_to_f32, i24_to_f32};
    use SampleLayout::*;

    fn enc(samples: &[f32], layout: SampleLayout, repeat: usize) -> Vec<u8> {
        let mut out = vec![0xEE; samples.len() * repeat * layout.container_bytes()];
        encode_pcm(samples, layout, repeat, &mut out);
        out
    }

    #[test]
    fn exact_bytes_for_every_integer_layout() {
        let s = [
            i24_to_f32(0x12_3456),
            i24_to_f32(-2),
            i24_to_f32(-8_388_608),
            i24_to_f32(8_388_607),
        ];
        assert_eq!(
            enc(&s, I32, 1),
            [
                0, 0x56, 0x34, 0x12, 0, 0xFE, 0xFF, 0xFF, 0, 0, 0, 0x80, 0, 0xFF, 0xFF, 0x7F
            ]
        );
        assert_eq!(enc(&s, I24In32, 1), enc(&s, I32, 1));
        assert_eq!(
            enc(&s, I24Packed, 1),
            [
                0x56, 0x34, 0x12, 0xFE, 0xFF, 0xFF, 0, 0, 0x80, 0xFF, 0xFF, 0x7F
            ]
        );
        let s = [
            i16_to_f32(0x1234),
            i16_to_f32(-2),
            i16_to_f32(i16::MIN),
            i16_to_f32(i16::MAX),
        ];
        assert_eq!(
            enc(&s, I16, 1),
            [0x34, 0x12, 0xFE, 0xFF, 0, 0x80, 0xFF, 0x7F]
        );
    }

    #[test]
    fn dop_frame_has_marker_on_top_and_first_dsd_byte_next() {
        // DSD tới theo thứ tự 0x12 rồi 0x34.
        let words = [0x05_1234, 0xFA_6969];
        let run = |layout: SampleLayout, repeat: usize| {
            let mut out = vec![0xEE; words.len() * repeat * layout.container_bytes()];
            encode_dop(&words, layout, repeat, &mut out);
            out
        };
        assert_eq!(run(I24Packed, 1), [0x34, 0x12, 0x05, 0x69, 0x69, 0xFA]);
        for l in [I24In32, I32] {
            assert_eq!(run(l, 1), [0, 0x34, 0x12, 0x05, 0, 0x69, 0x69, 0xFA]);
        }
        assert_eq!(run(I24Packed, 2)[..6], [0x34, 0x12, 0x05, 0x34, 0x12, 0x05]);
    }

    #[test]
    fn full_scale_float_is_clamped_and_24_in_32_keeps_low_byte_zero() {
        assert_eq!(enc(&[1.0], I32, 1), [0xFF, 0xFF, 0xFF, 0x7F]);
        assert_eq!(enc(&[1.0], I24In32, 1), [0, 0xFF, 0xFF, 0x7F]);
        assert_eq!(enc(&[1.0], I24Packed, 1), [0xFF, 0xFF, 0x7F]);
        assert_eq!(enc(&[1.0], I16, 1), [0xFF, 0x7F]);
        assert_eq!(enc(&[0.5], F32, 1), 0.5f32.to_le_bytes());
    }

    #[test]
    fn mono_is_duplicated_bit_for_bit() {
        let s = [i16_to_f32(0x0102), i16_to_f32(-3)];
        assert_eq!(
            enc(&s, I16, 2),
            [0x02, 0x01, 0x02, 0x01, 0xFD, 0xFF, 0xFD, 0xFF]
        );
        for l in SampleLayout::PCM_EXCLUSIVE {
            let stereo = [s[0], s[0], s[1], s[1]];
            assert_eq!(enc(&s, l, 2), enc(&stereo, l, 1));
        }
    }

    /// Đi hết ring -> fill -> encode ở volume 100%; trả byte sau đoạn ramp đầu.
    fn through_pipeline(samples: &[f32], layout: SampleLayout, skip: usize) -> Vec<u8> {
        const RATE: u32 = 44_100;
        let sh = OutputShared::new();
        let mut st = FillState::new(2, RATE, &sh);
        let (mut tx, mut rx) = new_ring(RATE, 2, 2000);
        assert_eq!(push_frames(&mut tx, samples, 2), samples.len());
        sh.set_eof();
        let mut bytes = Vec::new();
        let mut buf = vec![0.0; 441 * 2];
        let mut padding = 0;
        while !rx.is_empty() {
            fill(&mut st, &mut rx, &sh, &mut buf, padding);
            padding = 441;
            bytes.extend(enc(&buf, layout, 1));
        }
        let b = layout.container_bytes();
        bytes[skip * b..samples.len() * b].to_vec()
    }

    #[test]
    fn pipeline_is_bit_perfect_for_16_and_24_bit_sources() {
        // Bỏ qua đoạn ramp mở đầu (5 ms), cộng 1 frame bù sai số cộng dồn.
        let skip = (44_100 * RAMP_MS as usize / 1000 + 2) * 2;
        let mut x = 0x1234_5678u32;
        let mut noise = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as i32
        };
        let mut s16: Vec<i16> = (0..40_000).map(|_| (noise() >> 16) as i16).collect();
        let mut s24: Vec<i32> = (0..40_000).map(|_| noise() >> 8).collect();
        s16.extend([i16::MIN, i16::MAX, 0, -1]);
        s24.extend([-8_388_608, 8_388_607, 0, -1]);

        let f16: Vec<f32> = s16.iter().map(|&s| i16_to_f32(s)).collect();
        let f24: Vec<f32> = s24.iter().map(|&s| i24_to_f32(s)).collect();
        let (w16, w24) = (&s16[skip..], &s24[skip..]);

        let want: Vec<u8> = w16.iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(through_pipeline(&f16, I16, skip), want);
        let want: Vec<u8> = w16
            .iter()
            .flat_map(|&s| (i32::from(s) << 16).to_le_bytes())
            .collect();
        assert_eq!(through_pipeline(&f16, I32, skip), want);
        assert_eq!(through_pipeline(&f16, I24In32, skip), want);
        let want: Vec<u8> = w16
            .iter()
            .flat_map(|s| [0, s.to_le_bytes()[0], s.to_le_bytes()[1]])
            .collect();
        assert_eq!(through_pipeline(&f16, I24Packed, skip), want);

        let want: Vec<u8> = w24.iter().flat_map(|&s| (s << 8).to_le_bytes()).collect();
        assert_eq!(through_pipeline(&f24, I32, skip), want);
        assert_eq!(through_pipeline(&f24, I24In32, skip), want);
        let want: Vec<u8> = w24
            .iter()
            .flat_map(|s| s.to_le_bytes()[..3].to_vec())
            .collect();
        assert_eq!(through_pipeline(&f24, I24Packed, skip), want);
    }
}

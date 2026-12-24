//! DSD over PCM: gói 16 bit DSD của mỗi kênh vào một mẫu, tần số = tốc độ DSD / 16.
//!
//! [`DopSource`] chỉ gói dữ liệu, không đụng tới giá trị bit nào. Byte marker do luồng output
//! gắn (xem `output/fill_dop.rs`), vì nó phải liên tục cả khi không có nhạc.

use super::decode::dsd_join::BitPacker;
use super::decode::{
    Block, DSD_SILENCE, DecodeError, DsdTail, ReadStatus, Source, StreamInfo, StreamKind,
    dsd_multiple,
};

/// Hai marker luân phiên theo từng frame, nằm ở byte cao nhất của mẫu 24 bit.
pub const MARKERS: [u8; 2] = [0x05, 0xFA];
/// 16 bit DSD im lặng.
pub const SILENCE_WORD: u16 = u16::from_be_bytes([DSD_SILENCE; 2]);
/// Số bit DSD mỗi kênh trong một frame DoP.
pub const BITS_PER_FRAME: u32 = 16;

/// Bọc nguồn DSD, trả [`Block::Pcm`] mà mỗi phần tử là một số nguyên 0..=65535 (f32 giữ chính
/// xác): byte DSD đến trước nằm ở byte cao. KHÔNG phải mẫu âm thanh: chỉ được gửi tới output
/// mở với `WireFormat::Dop`, nhận biết qua [`StreamKind::Dop`].
pub struct DopSource {
    inner: Box<dyn Source>,
    info: StreamInfo,
    raw: Block,
    packer: BitPacker,
    /// Tổng số bit mỗi kênh, và số bit chưa đọc.
    total_bits: u64,
    left: u64,
    hold_tail: bool,
}

impl DopSource {
    pub fn new(inner: Box<dyn Source>) -> Result<Self, DecodeError> {
        let src = inner.info().clone();
        if src.kind != StreamKind::Dsd || dsd_multiple(src.sample_rate).is_none() {
            return Err(DecodeError::Unsupported("nguồn không phải DSD".into()));
        }
        let total_bits = src.total_frames.unwrap_or(u64::MAX);
        Ok(Self {
            inner,
            packer: BitPacker::new(src.channels),
            total_bits,
            left: total_bits,
            hold_tail: false,
            info: StreamInfo {
                kind: StreamKind::Dop,
                sample_rate: src.sample_rate / BITS_PER_FRAME,
                total_frames: src
                    .total_frames
                    .map(|b| b.div_ceil(u64::from(BITS_PER_FRAME))),
                dsd_rate: Some(src.sample_rate),
                ..src
            },
            raw: Block::default(),
        })
    }

    /// Giữ phần lẻ cuối bài cho [`Source::take_tail`], thay vì tự đệm im lặng.
    pub fn holding_tail(mut self) -> Self {
        self.hold_tail = true;
        self
    }
}

impl Source for DopSource {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError> {
        let words = out.pcm_mut();
        words.clear();
        match self.inner.read(&mut self.raw)? {
            ReadStatus::Data => {
                let Block::Dsd(bytes) = &self.raw else {
                    return Err(DecodeError::Unsupported("nguồn DSD trả PCM".into()));
                };
                self.packer.push(bytes, self.left, words);
                let bits = (bytes.len() / usize::from(self.info.channels) * 8) as u64;
                self.left = self.left.saturating_sub(bits);
                Ok(ReadStatus::Data)
            }
            ReadStatus::EndOfStream if self.hold_tail || self.packer.tail().is_empty() => {
                Ok(ReadStatus::EndOfStream)
            }
            ReadStatus::EndOfStream => {
                words.extend(self.packer.tail().padded());
                self.packer.clear();
                Ok(ReadStatus::Data)
            }
        }
    }

    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError> {
        self.packer.clear();
        let bits = u64::from(BITS_PER_FRAME);
        if let Some(total) = self.info.total_frames
            && frame >= total
        {
            self.inner.seek(total * bits)?;
            self.left = 0;
            return Ok(total);
        }
        if self.inner.seek(frame * bits)? != frame * bits {
            return Err(DecodeError::Corrupt("seek DSD lệch vị trí".into()));
        }
        self.left = self.total_bits - frame * bits;
        Ok(frame)
    }

    fn take_tail(&mut self) -> Option<DsdTail> {
        self.packer.take_tail()
    }

    fn start_after(&mut self, tail: DsdTail) {
        self.packer.start_after(tail);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::engine::decode::testutil::{DsfSpec, dff_bytes, dsf_bytes, noise_bytes};
    use crate::engine::decode::{DffSource, DsfSource};

    fn read_words(s: &mut DopSource) -> Vec<u16> {
        let mut out = Block::default();
        let mut all = Vec::new();
        while s.read(&mut out).expect("read") == ReadStatus::Data {
            let Block::Pcm(v) = &out else {
                panic!("sai biến thể")
            };
            all.extend(v.iter().map(|&w| w as u16));
        }
        all
    }

    fn dsf(chans: &[Vec<u8>], block_size: usize) -> DopSource {
        let spec = DsfSpec {
            block_size,
            ..Default::default()
        };
        let s = DsfSource::new(Cursor::new(dsf_bytes(chans, &spec))).expect("dsf");
        DopSource::new(Box::new(s)).expect("dop")
    }

    fn words_of(chans: &[Vec<u8>]) -> Vec<u16> {
        (0..chans[0].len().div_ceil(2))
            .flat_map(|i| {
                chans.iter().map(move |c| {
                    let lo = c.get(i * 2 + 1).copied().unwrap_or(DSD_SILENCE);
                    u16::from_be_bytes([c[i * 2], lo])
                })
            })
            .collect()
    }

    #[test]
    fn info_uses_dop_rate_and_frames() {
        let s = dsf(&[vec![1; 1001], vec![2; 1001]], 4096);
        let i = s.info();
        assert_eq!(
            (i.kind, i.sample_rate, i.channels),
            (StreamKind::Dop, 176_400, 2)
        );
        assert_eq!(i.total_frames, Some(501));
        assert_eq!(i.dsd_rate, Some(2_822_400));
    }

    #[test]
    fn first_dsd_byte_goes_to_high_byte() {
        let mut s = dsf(&[vec![0x12, 0x34], vec![0x56, 0x78]], 4096);
        assert_eq!(read_words(&mut s), [0x1234, 0x5678]);
    }

    #[test]
    fn odd_blocks_and_odd_length_lose_nothing() {
        // Block lẻ làm mỗi lần đọc trả số byte lẻ; tổng lẻ thì byte cuối bù im lặng.
        for (len, block) in [(10_000, 4096), (9_999, 4096), (5_000, 333), (4_999, 1)] {
            let chans = [noise_bytes(3, len), noise_bytes(4, len)];
            let mut s = dsf(&chans, block);
            assert_eq!(
                read_words(&mut s),
                words_of(&chans),
                "len {len} block {block}"
            );
        }
    }

    #[test]
    fn dff_matches_and_seek_is_exact() {
        let chans = [noise_bytes(5, 9_000), noise_bytes(6, 9_000)];
        let inter: Vec<u8> = (0..9_000)
            .flat_map(|i| [chans[0][i], chans[1][i]])
            .collect();
        let d = DffSource::new(Cursor::new(dff_bytes(&inter, 2, 5_644_800, b"DSD "))).expect("dff");
        let mut sources = [DopSource::new(Box::new(d)).expect("dop"), dsf(&chans, 333)];
        let all = words_of(&chans);
        for s in &mut sources {
            assert_eq!(read_words(s), all);
            for f in [0u64, 1, 7, 2047, 2048, 4_499] {
                assert_eq!(s.seek(f).expect("seek"), f);
                assert_eq!(read_words(s), all[f as usize * 2..]);
            }
            assert_eq!(s.seek(99_999).expect("seek"), 4_500);
            assert!(read_words(s).is_empty());
        }
    }

    /// Các bit `from..from + n` của `src` (MSB trước), đóng lại thành byte.
    fn bit_slice(src: &[u8], from: usize, n: usize) -> Vec<u8> {
        let bit = |i: usize| src[i / 8] >> (7 - i % 8) & 1;
        let mut out = vec![0u8; n.div_ceil(8)];
        for i in 0..n {
            out[i / 8] |= bit(from + i) << (7 - i % 8);
        }
        out
    }

    #[test]
    fn pieces_joined_at_any_bit_equal_the_uncut_stream() {
        let whole = [noise_bytes(7, 9_000), noise_bytes(8, 9_000)];
        let total = 9_000 * 8 - 3;
        let piece = |from: usize, to: usize| {
            let chans: Vec<_> = whole
                .iter()
                .map(|c| bit_slice(c, from, to - from))
                .collect();
            let spec = DsfSpec {
                sample_count: Some((to - from) as u64),
                ..Default::default()
            };
            let s = DsfSource::new(Cursor::new(dsf_bytes(&chans, &spec))).expect("dsf");
            DopSource::new(Box::new(s)).expect("dop")
        };
        let want = read_words(&mut piece(0, total));
        for cuts in [
            vec![32_768],
            vec![32_776],
            vec![40_001],
            vec![33_333, 50_000],
            // Bài ngắn hơn một frame DoP.
            vec![20_005, 20_008, 20_010, 60_007],
        ] {
            let edges: Vec<usize> = [0].into_iter().chain(cuts).chain([total]).collect();
            let (mut got, mut tail) = (Vec::new(), None);
            for e in edges.windows(2) {
                let mut s = piece(e[0], e[1]).holding_tail();
                if let Some(t) = tail.take() {
                    s.start_after(t);
                }
                got.extend(read_words(&mut s));
                tail = s.take_tail();
            }
            if let Some(t) = tail {
                got.extend(t.padded().iter().map(|&w| w as u16));
            }
            assert!(got == want, "cắt ở {edges:?}");
        }
        // Seek bỏ phần lẻ của bài trước, về lưới riêng.
        let mut first = piece(0, 40_001).holding_tail();
        read_words(&mut first);
        let mut second = piece(40_001, total);
        let own = read_words(&mut second);
        second.seek(0).expect("seek");
        second.start_after(first.take_tail().expect("có phần lẻ"));
        assert_ne!(read_words(&mut second), own);
        assert_eq!(second.seek(5).expect("seek"), 5);
        assert_eq!(read_words(&mut second), own[10..]);
    }
}

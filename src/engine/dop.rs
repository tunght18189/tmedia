//! DSD over PCM: gói 16 bit DSD của mỗi kênh vào một mẫu, tần số = tốc độ DSD / 16.
//!
//! [`DopSource`] chỉ gói dữ liệu, không đụng tới giá trị bit nào. Byte marker do luồng output
//! gắn (xem `output/fill_dop.rs`), vì nó phải liên tục cả khi không có nhạc.

use super::decode::{
    Block, DSD_SILENCE, DecodeError, ReadStatus, Source, StreamInfo, StreamKind, dsd_multiple,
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
    /// Byte chưa đủ một frame DoP (nhiều nhất 1 byte mỗi kênh).
    carry: Vec<u8>,
}

impl DopSource {
    pub fn new(inner: Box<dyn Source>) -> Result<Self, DecodeError> {
        let src = inner.info().clone();
        if src.kind != StreamKind::Dsd || dsd_multiple(src.sample_rate).is_none() {
            return Err(DecodeError::Unsupported("nguồn không phải DSD".into()));
        }
        Ok(Self {
            inner,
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
            carry: Vec::new(),
        })
    }
}

impl Source for DopSource {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError> {
        let ch = usize::from(self.info.channels);
        let words = out.pcm_mut();
        words.clear();
        match self.inner.read(&mut self.raw)? {
            ReadStatus::Data => {
                let Block::Dsd(bytes) = &self.raw else {
                    return Err(DecodeError::Unsupported("nguồn DSD trả PCM".into()));
                };
                self.carry.extend_from_slice(bytes);
            }
            ReadStatus::EndOfStream if self.carry.is_empty() => {
                return Ok(ReadStatus::EndOfStream);
            }
            // Số byte lẻ: bù nửa frame cuối bằng im lặng.
            ReadStatus::EndOfStream => self.carry.resize(ch * 2, DSD_SILENCE),
        }
        let used = self.carry.len() / (ch * 2) * (ch * 2);
        for frame in self.carry[..used].chunks_exact(ch * 2) {
            let (first, second) = frame.split_at(ch);
            words.extend(
                first
                    .iter()
                    .zip(second)
                    .map(|(&a, &b)| f32::from(u16::from_be_bytes([a, b]))),
            );
        }
        self.carry.drain(..used);
        Ok(ReadStatus::Data)
    }

    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError> {
        self.carry.clear();
        let bits = u64::from(BITS_PER_FRAME);
        if let Some(total) = self.info.total_frames
            && frame >= total
        {
            self.inner.seek(total * bits)?;
            return Ok(total);
        }
        if self.inner.seek(frame * bits)? != frame * bits {
            return Err(DecodeError::Corrupt("seek DSD lệch vị trí".into()));
        }
        Ok(frame)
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
}

//! Bộ đọc DSF (Sony): little-endian, dữ liệu theo khối từng kênh, khối cuối có phần đệm.

use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

use super::dsd_io::{MAX_CHUNK, check_format, mask_tail, read_at, read_header, stream_len};
use super::{Block, DecodeError, ReadStatus, Source, StreamInfo, StreamKind};

/// Chuẩn DSF luôn dùng 4096; trần này chỉ để chặn header rác.
const MAX_BLOCK_SIZE: u32 = 1 << 20;

pub struct DsfSource<R = File> {
    reader: R,
    info: StreamInfo,
    /// Offset byte đầu tiên của dữ liệu trong file.
    data_start: u64,
    /// Byte mỗi kênh trong một khối.
    block_size: u64,
    lsb_first: bool,
    total_bits: u64,
    /// Byte kế tiếp sẽ đọc, tính theo mỗi kênh.
    pos: u64,
    scratch: Vec<u8>,
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
}

fn corrupt(what: &str) -> DecodeError {
    DecodeError::Corrupt(format!("DSF: {what}"))
}

impl DsfSource<File> {
    pub fn open(path: &Path) -> Result<Self, DecodeError> {
        Self::new(File::open(path)?)
    }
}

impl<R: Read + Seek> DsfSource<R> {
    pub fn new(mut reader: R) -> Result<Self, DecodeError> {
        let file_len = stream_len(&mut reader)?;

        let head: [u8; 28] = read_header(&mut reader, 0)?;
        if &head[..4] != b"DSD " {
            return Err(corrupt("thiếu chunk DSD"));
        }
        let fmt_pos = le64(&head, 4);
        if fmt_pos < 28 || fmt_pos > file_len {
            return Err(corrupt("kích thước chunk DSD sai"));
        }

        let fmt: [u8; 52] = read_header(&mut reader, fmt_pos)?;
        if &fmt[..4] != b"fmt " {
            return Err(corrupt("thiếu chunk fmt"));
        }
        let data_pos = fmt_pos
            .checked_add(le64(&fmt, 4))
            .filter(|&p| p >= fmt_pos + 52 && p <= file_len)
            .ok_or_else(|| corrupt("kích thước chunk fmt sai"))?;
        if le32(&fmt, 16) != 0 {
            return Err(DecodeError::Unsupported("DSF không phải DSD thô".into()));
        }
        let rate = le32(&fmt, 28);
        let channels = check_format(rate, le32(&fmt, 24))?;
        let lsb_first = match le32(&fmt, 32) {
            1 => true,
            8 => false,
            n => {
                return Err(DecodeError::Unsupported(format!(
                    "DSF có bits per sample = {n}"
                )));
            }
        };
        let sample_count = le64(&fmt, 36);
        let block_size = le32(&fmt, 44);
        if block_size == 0 || block_size > MAX_BLOCK_SIZE {
            return Err(corrupt("block size sai"));
        }
        let block_size = u64::from(block_size);

        let data: [u8; 12] = read_header(&mut reader, data_pos)?;
        if &data[..4] != b"data" {
            return Err(corrupt("thiếu chunk data"));
        }
        let data_start = data_pos + 12;
        let bytes = le64(&data, 4)
            .saturating_sub(12)
            .min(file_len.saturating_sub(data_start));

        // Nhóm khối cuối bị cụt: kênh cuối nằm sau cùng nên quyết định phần dùng được.
        let ch = u64::from(channels);
        let group = block_size * ch;
        let last = (bytes % group).saturating_sub(block_size * (ch - 1));
        let per_channel = bytes / group * block_size + last;
        let total_bits = sample_count.min(per_channel * 8);

        Ok(Self {
            reader,
            info: StreamInfo {
                kind: StreamKind::Dsd,
                sample_rate: rate,
                channels,
                bits_per_sample: Some(1),
                total_frames: Some(total_bits),
                codec: "dsf".into(),
                dsd_rate: Some(rate),
            },
            data_start,
            block_size,
            lsb_first,
            total_bits,
            pos: 0,
            scratch: Vec::new(),
        })
    }
}

impl<R: Read + Seek + Send> Source for DsfSource<R> {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError> {
        let buf = out.dsd_mut();
        buf.clear();
        let end = self.total_bits.div_ceil(8);
        if self.pos >= end {
            return Ok(ReadStatus::EndOfStream);
        }
        let ch = usize::from(self.info.channels);
        let in_block = self.pos % self.block_size;
        let group_start =
            self.data_start + self.pos / self.block_size * self.block_size * ch as u64;
        let n = (self.block_size - in_block)
            .min(end - self.pos)
            .min(MAX_CHUNK) as usize;

        buf.resize(n * ch, 0);
        self.scratch.resize(n, 0);
        for c in 0..ch {
            let at = group_start + c as u64 * self.block_size + in_block;
            if let Err(e) = read_at(&mut self.reader, at, &mut self.scratch) {
                buf.clear();
                return Err(DecodeError::Io(e));
            }
            for (dst, &b) in buf[c..].iter_mut().step_by(ch).zip(&self.scratch) {
                *dst = if self.lsb_first { b.reverse_bits() } else { b };
            }
        }
        self.pos += n as u64;
        if self.pos == end {
            let valid = self.total_bits - (end - 1) * 8;
            for b in &mut buf[(n - 1) * ch..] {
                *b = mask_tail(*b, valid);
            }
        }
        Ok(ReadStatus::Data)
    }

    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError> {
        if frame >= self.total_bits {
            self.pos = self.total_bits.div_ceil(8);
            return Ok(self.total_bits);
        }
        self.pos = frame / 8;
        Ok(self.pos * 8)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::super::testutil::{DsfSpec, FailAfter, dsf_bytes, noise_bytes, read_all_dsd};
    use super::*;

    fn src(bytes: Vec<u8>) -> DsfSource<Cursor<Vec<u8>>> {
        DsfSource::new(Cursor::new(bytes)).expect("open")
    }

    fn interleave(chans: &[Vec<u8>]) -> Vec<u8> {
        (0..chans[0].len())
            .flat_map(|i| chans.iter().map(move |c| c[i]))
            .collect()
    }

    #[test]
    fn info_and_data_for_both_bit_orders() {
        let chans = [noise_bytes(1, 10_000), noise_bytes(2, 10_000)];
        for lsb in [true, false] {
            let mut s = src(dsf_bytes(
                &chans,
                &DsfSpec {
                    lsb,
                    ..Default::default()
                },
            ));
            assert_eq!(s.info().kind, StreamKind::Dsd);
            assert_eq!(s.info().sample_rate, 2_822_400);
            assert_eq!(s.info().channels, 2);
            assert_eq!(s.info().total_frames, Some(80_000));
            // Phần đệm trong file là 0xAA: không được lọt ra.
            assert_eq!(read_all_dsd(&mut s), interleave(&chans));
        }
    }

    #[test]
    fn odd_sample_count_masks_last_byte_and_ignores_trailing_tag() {
        let chans = [vec![0xFF; 5000]];
        let mut bytes = dsf_bytes(
            &chans,
            &DsfSpec {
                sample_count: Some(4999 * 8 + 3),
                ..Default::default()
            },
        );
        bytes.extend_from_slice(b"ID3 the o cuoi file");
        let mut s = src(bytes);
        assert_eq!(s.info().total_frames, Some(4999 * 8 + 3));
        let got = read_all_dsd(&mut s);
        assert_eq!(got.len(), 5000);
        assert!(got[..4999].iter().all(|&b| b == 0xFF));
        assert_eq!(got[4999], 0b1110_1001);
    }

    #[test]
    fn seek_matches_continuous_read() {
        let chans = [noise_bytes(3, 20_000), noise_bytes(4, 20_000)];
        let all = interleave(&chans);
        let mut s = src(dsf_bytes(&chans, &DsfSpec::default()));
        for byte in [0usize, 1, 4095, 4096, 4097, 12_288, 19_999] {
            let at = s.seek(byte as u64 * 8 + 5).expect("seek");
            assert_eq!(at, byte as u64 * 8);
            assert_eq!(read_all_dsd(&mut s), all[byte * 2..]);
        }
        assert_eq!(s.seek(u64::MAX).expect("seek"), 160_000);
        assert!(read_all_dsd(&mut s).is_empty());
    }

    #[test]
    fn truncated_data_ends_normally_with_whole_frames() {
        let chans = [noise_bytes(5, 10_000), noise_bytes(6, 10_000)];
        let all = interleave(&chans);
        let full = dsf_bytes(&chans, &DsfSpec::default());
        // Nhóm khối thứ hai: khối trái đủ, khối phải còn 100 byte.
        for (extra, want) in [(0, 4096), (3000, 4096), (4096, 4096), (4196, 4196)] {
            let mut s = src(full[..92 + 8192 + extra].to_vec());
            assert_eq!(s.info().total_frames, Some(want as u64 * 8));
            assert_eq!(read_all_dsd(&mut s), all[..want * 2]);
        }
    }

    #[test]
    fn truncated_header_is_error_not_panic() {
        let full = dsf_bytes(&[noise_bytes(7, 100)], &DsfSpec::default());
        for n in 0..92 {
            assert!(
                matches!(
                    DsfSource::new(Cursor::new(full[..n].to_vec())),
                    Err(DecodeError::Corrupt(_))
                ),
                "cắt ở {n}"
            );
        }
    }

    #[test]
    fn corrupted_header_bytes_never_panic() {
        let full = dsf_bytes(&[noise_bytes(8, 100)], &DsfSpec::default());
        for i in 0..92 {
            for v in [0x00, 0x7F, 0xFF] {
                let mut b = full.clone();
                b[i] = v;
                if let Ok(mut s) = DsfSource::new(Cursor::new(b)) {
                    read_all_dsd(&mut s);
                    let _ = s.seek(u64::MAX);
                    let _ = s.seek(50);
                    read_all_dsd(&mut s);
                }
            }
        }
    }

    #[test]
    fn real_read_error_is_io_not_end_of_stream() {
        let chans = [noise_bytes(9, 20_000), noise_bytes(10, 20_000)];
        let full = dsf_bytes(&chans, &DsfSpec::default());
        for kind in [
            std::io::ErrorKind::NotConnected,
            // File bị rút ngắn sau khi mở: cũng không phải hết bài.
            std::io::ErrorKind::UnexpectedEof,
        ] {
            let mut s = DsfSource::new(FailAfter::new(full.clone(), 10_000, kind)).expect("open");
            let mut out = Block::default();
            assert_eq!(s.read(&mut out).expect("khối đầu"), ReadStatus::Data);
            assert!(matches!(s.read(&mut out), Err(DecodeError::Io(e)) if e.kind() == kind));
            assert!(out.is_empty());
        }
    }
}

//! Bộ đọc DFF (DSDIFF, Philips): chunk big-endian, dữ liệu MSB trước, xen kẽ từng byte.
//! Không hỗ trợ DST (DSD nén).

use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

use super::dsd_io::{MAX_CHUNK, check_format, read_at, read_header, stream_len};
use super::{Block, DecodeError, ReadStatus, Source, StreamInfo, StreamKind};

/// Chặn file rác toàn chunk rỗng bắt duyệt mãi.
const MAX_CHUNKS: usize = 10_000;

pub struct DffSource<R = File> {
    reader: R,
    info: StreamInfo,
    data_start: u64,
    /// Số byte mỗi kênh.
    total_bytes: u64,
    pos: u64,
}

fn corrupt(what: &str) -> DecodeError {
    DecodeError::Corrupt(format!("DFF: {what}"))
}

fn dst() -> DecodeError {
    DecodeError::Unsupported("DFF nén DST".into())
}

/// Header một chunk: tên, offset nội dung, kích thước nội dung.
struct Chunk {
    id: [u8; 4],
    body: u64,
    size: u64,
}

impl Chunk {
    fn read(r: &mut (impl Read + Seek), pos: u64) -> Result<Self, DecodeError> {
        let h: [u8; 12] = read_header(r, pos)?;
        Ok(Self {
            id: [h[0], h[1], h[2], h[3]],
            body: pos + 12,
            size: u64::from_be_bytes([h[4], h[5], h[6], h[7], h[8], h[9], h[10], h[11]]),
        })
    }

    /// Vị trí chunk kế tiếp (nội dung lẻ byte được đệm cho chẵn).
    fn next(&self) -> Result<u64, DecodeError> {
        self.size
            .checked_next_multiple_of(2)
            .and_then(|s| self.body.checked_add(s))
            .ok_or_else(|| corrupt("kích thước chunk sai"))
    }
}

#[derive(Default)]
struct Props {
    rate: Option<u32>,
    channels: Option<u16>,
}

fn read_props(r: &mut (impl Read + Seek), prop: &Chunk) -> Result<Props, DecodeError> {
    let mut props = Props::default();
    let kind: [u8; 4] = read_header(r, prop.body)?;
    if &kind != b"SND " {
        return Ok(props);
    }
    let end = prop.next()?;
    let mut pos = prop.body + 4;
    for _ in 0..MAX_CHUNKS {
        if pos.saturating_add(12) > end {
            return Ok(props);
        }
        let c = Chunk::read(r, pos)?;
        match &c.id {
            b"FS  " => props.rate = Some(u32::from_be_bytes(read_header(r, c.body)?)),
            b"CHNL" => props.channels = Some(u16::from_be_bytes(read_header(r, c.body)?)),
            b"CMPR" => match &read_header::<4>(r, c.body)? {
                b"DSD " => {}
                b"DST " => return Err(dst()),
                _ => return Err(DecodeError::Unsupported("kiểu nén DFF lạ".into())),
            },
            _ => {}
        }
        pos = c.next()?;
    }
    Err(corrupt("quá nhiều chunk"))
}

impl DffSource<File> {
    pub fn open(path: &Path) -> Result<Self, DecodeError> {
        Self::new(File::open(path)?)
    }
}

impl<R: Read + Seek> DffSource<R> {
    pub fn new(mut reader: R) -> Result<Self, DecodeError> {
        let file_len = stream_len(&mut reader)?;
        let head: [u8; 16] = read_header(&mut reader, 0)?;
        if &head[..4] != b"FRM8" || &head[12..] != b"DSD " {
            return Err(corrupt("thiếu header FRM8"));
        }

        let mut props = Props::default();
        let mut pos = 16;
        let mut data = None;
        for _ in 0..MAX_CHUNKS {
            let c = Chunk::read(&mut reader, pos)?;
            match &c.id {
                b"PROP" => props = read_props(&mut reader, &c)?,
                b"DST " => return Err(dst()),
                b"DSD " => {
                    data = Some(c);
                    break;
                }
                _ => {}
            }
            pos = c.next()?;
        }
        let data = data.ok_or_else(|| corrupt("quá nhiều chunk"))?;
        let rate = props.rate.ok_or_else(|| corrupt("thiếu tần số mẫu"))?;
        let channels = props.channels.ok_or_else(|| corrupt("thiếu số kênh"))?;
        let channels = check_format(rate, u32::from(channels))?;

        let bytes = data.size.min(file_len.saturating_sub(data.body));
        let total_bytes = bytes / u64::from(channels);
        Ok(Self {
            reader,
            info: StreamInfo {
                kind: StreamKind::Dsd,
                sample_rate: rate,
                channels,
                bits_per_sample: Some(1),
                total_frames: Some(total_bytes * 8),
                codec: "dff".into(),
                dsd_rate: Some(rate),
            },
            data_start: data.body,
            total_bytes,
            pos: 0,
        })
    }
}

impl<R: Read + Seek + Send> Source for DffSource<R> {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError> {
        let buf = out.dsd_mut();
        buf.clear();
        if self.pos >= self.total_bytes {
            return Ok(ReadStatus::EndOfStream);
        }
        let ch = u64::from(self.info.channels);
        let n = (self.total_bytes - self.pos).min(MAX_CHUNK);
        buf.resize((n * ch) as usize, 0);
        if let Err(e) = read_at(&mut self.reader, self.data_start + self.pos * ch, buf) {
            buf.clear();
            return Err(DecodeError::Io(e));
        }
        self.pos += n;
        Ok(ReadStatus::Data)
    }

    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError> {
        self.pos = (frame / 8).min(self.total_bytes);
        Ok(self.pos * 8)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::super::testutil::{FailAfter, dff_bytes, noise_bytes, read_all_dsd};
    use super::*;

    const RATE: u32 = 2_822_400;

    fn src(bytes: Vec<u8>) -> DffSource<Cursor<Vec<u8>>> {
        DffSource::new(Cursor::new(bytes)).expect("open")
    }

    #[test]
    fn info_data_and_seek() {
        let data = noise_bytes(1, 20_000);
        let mut s = src(dff_bytes(&data, 2, RATE, b"DSD "));
        assert_eq!(s.info().sample_rate, RATE);
        assert_eq!(s.info().channels, 2);
        assert_eq!(s.info().total_frames, Some(80_000));
        assert_eq!(read_all_dsd(&mut s), data);
        for byte in [0usize, 1, 4096, 9999] {
            assert_eq!(s.seek(byte as u64 * 8 + 7).expect("seek"), byte as u64 * 8);
            assert_eq!(read_all_dsd(&mut s), data[byte * 2..]);
        }
        assert_eq!(s.seek(u64::MAX).expect("seek"), 80_000);
        assert!(read_all_dsd(&mut s).is_empty());
    }

    #[test]
    fn dst_is_unsupported() {
        for id in [b"DST ", b"XYZ "] {
            assert!(matches!(
                DffSource::new(Cursor::new(dff_bytes(&[0; 8], 2, RATE, id))),
                Err(DecodeError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn truncated_data_ends_normally() {
        let data = noise_bytes(2, 20_000);
        let full = dff_bytes(&data, 2, RATE, b"DSD ");
        let header = full.len() - data.len();
        let mut s = src(full[..header + 10_001].to_vec());
        assert_eq!(s.info().total_frames, Some(5000 * 8));
        assert_eq!(read_all_dsd(&mut s), data[..10_000]);
    }

    #[test]
    fn bad_headers_never_panic() {
        let data = noise_bytes(3, 64);
        let full = dff_bytes(&data, 2, RATE, b"DSD ");
        let header = full.len() - data.len();
        for n in 0..header {
            assert!(
                matches!(
                    DffSource::new(Cursor::new(full[..n].to_vec())),
                    Err(DecodeError::Corrupt(_))
                ),
                "cắt ở {n}"
            );
        }
        for i in 0..header {
            for v in [0x00, 0x7F, 0xFF] {
                let mut b = full.clone();
                b[i] = v;
                if let Ok(mut s) = DffSource::new(Cursor::new(b)) {
                    read_all_dsd(&mut s);
                    let _ = s.seek(u64::MAX);
                    read_all_dsd(&mut s);
                }
            }
        }
        // Chỉ toàn chunk rỗng: phải dừng.
        let mut b = full[..16].to_vec();
        b.resize(16 + 12 * (MAX_CHUNKS + 10), 0);
        assert!(DffSource::new(Cursor::new(b)).is_err());
    }

    #[test]
    fn real_read_error_is_io_not_end_of_stream() {
        let full = dff_bytes(&noise_bytes(4, 40_000), 2, RATE, b"DSD ");
        for kind in [
            std::io::ErrorKind::NotConnected,
            std::io::ErrorKind::UnexpectedEof,
        ] {
            let mut s = DffSource::new(FailAfter::new(full.clone(), 10_000, kind)).expect("open");
            let mut out = Block::default();
            assert_eq!(s.read(&mut out).expect("khối đầu"), ReadStatus::Data);
            assert!(matches!(s.read(&mut out), Err(DecodeError::Io(e)) if e.kind() == kind));
        }
    }
}

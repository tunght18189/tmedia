//! Phần dùng chung của bộ đọc DSF và DFF.
//!
//! Phân biệt hai trường hợp thiếu dữ liệu:
//! - File cắt cụt: biết ngay lúc mở (so header với kích thước thật), tổng số frame được rút
//!   ngắn, đọc tới đó là hết bài bình thường.
//! - Lỗi đọc khi đang phát (rút ổ USB, file bị rút ngắn): luôn là [`DecodeError::Io`].

use std::io::{self, Read, Seek, SeekFrom};

use super::DecodeError;

/// Byte im lặng của DSD (MSB trước).
pub const DSD_SILENCE: u8 = 0x69;
pub(super) const MAX_CHANNELS: u16 = 6;
/// Số byte mỗi kênh tối đa trả về trong một lần đọc.
pub(super) const MAX_CHUNK: u64 = 4096;

/// Tách tốc độ DSD thành (bội số, tần số gốc): 2 822 400 thành (64, 44 100).
/// `None` nếu không phải DSD64/128/256/512 của họ 44,1k hoặc 48k.
pub fn dsd_multiple(rate: u32) -> Option<(u32, u32)> {
    [44_100, 48_000]
        .into_iter()
        .filter(|base| rate.is_multiple_of(*base))
        .map(|base| (rate / base, base))
        .find(|(mult, _)| matches!(mult, 64 | 128 | 256 | 512))
}

pub(super) fn check_format(rate: u32, channels: u32) -> Result<u16, DecodeError> {
    if dsd_multiple(rate).is_none() {
        return Err(DecodeError::Unsupported(format!("tốc độ DSD {rate} Hz")));
    }
    u16::try_from(channels)
        .ok()
        .filter(|c| (1..=MAX_CHANNELS).contains(c))
        .ok_or_else(|| DecodeError::Unsupported(format!("DSD {channels} kênh")))
}

pub(super) fn stream_len(r: &mut impl Seek) -> io::Result<u64> {
    r.seek(SeekFrom::End(0))
}

/// Đọc đủ `buf` từ `pos`. Mọi lỗi, kể cả thiếu dữ liệu, trả nguyên dạng `io::Error`.
pub(super) fn read_at(r: &mut (impl Read + Seek), pos: u64, buf: &mut [u8]) -> io::Result<()> {
    r.seek(SeekFrom::Start(pos))?;
    r.read_exact(buf)
}

/// Như [`read_at`] nhưng cho header: hết file giữa chừng nghĩa là file hỏng, lỗi khác vẫn là Io.
pub(super) fn read_header<const N: usize>(
    r: &mut (impl Read + Seek),
    pos: u64,
) -> Result<[u8; N], DecodeError> {
    let mut buf = [0u8; N];
    match read_at(r, pos, &mut buf) {
        Ok(()) => Ok(buf),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            Err(DecodeError::Corrupt("header bị cắt cụt".into()))
        }
        Err(e) => Err(DecodeError::Io(e)),
    }
}

/// Thay các bit sau bit cuối cùng hợp lệ của bài bằng mẫu im lặng (byte MSB trước).
pub(super) fn mask_tail(b: u8, valid_bits: u64) -> u8 {
    if valid_bits >= 8 {
        return b;
    }
    let keep = !(0xFFu8 >> valid_bits);
    (b & keep) | (DSD_SILENCE & !keep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiples() {
        assert_eq!(dsd_multiple(2_822_400), Some((64, 44_100)));
        assert_eq!(dsd_multiple(5_644_800), Some((128, 44_100)));
        assert_eq!(dsd_multiple(22_579_200), Some((512, 44_100)));
        assert_eq!(dsd_multiple(3_072_000), Some((64, 48_000)));
        for bad in [0, 1, 44_100, 1_411_200, 2_822_401, u32::MAX] {
            assert_eq!(dsd_multiple(bad), None, "{bad}");
        }
    }

    #[test]
    fn tail_mask_keeps_first_bits() {
        assert_eq!(mask_tail(0xFF, 8), 0xFF);
        assert_eq!(mask_tail(0xFF, 3), 0b1110_1001);
        assert_eq!(mask_tail(0x00, 1), 0b0110_1001);
        assert_eq!(mask_tail(0x00, 7), 0b0000_0001);
    }
}

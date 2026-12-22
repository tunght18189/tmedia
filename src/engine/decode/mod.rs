//! Bộ giải mã: symphonia (PCM) và DSD (.dsf/.dff), cùng trả về trait [`Source`].
//!
//! Quy ước chung:
//! - 1 frame = 1 mẫu cho mỗi kênh. Với DSD, 1 frame = 1 bit cho mỗi kênh, nên
//!   `sample_rate` của DSD là tốc độ bit (DSD64 = 2 822 400) và `total_frames` đếm bit.
//! - Vị trí và `seek()` tính bằng frame kể từ đầu bài (đã bỏ encoder delay/padding).

use std::fmt;
use std::io;
use std::path::Path;

mod symphonia_source;

pub use self::symphonia_source::SymphoniaSource;

/// Loại dữ liệu nguồn trả về.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    /// PCM, đọc ra [`Block::Pcm`].
    Pcm,
    /// DSD 1-bit, đọc ra [`Block::Dsd`] (giai đoạn 2).
    Dsd,
}

/// Thông tin luồng, cố định trong suốt một bài.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamInfo {
    pub kind: StreamKind,
    /// PCM: Hz. DSD: tốc độ bit mỗi kênh (2 822 400, 5 644 800...).
    pub sample_rate: u32,
    pub channels: u16,
    /// Số bit gốc của file nếu biết (16, 24...). `None` với codec nén mất dữ liệu (MP3, AAC).
    /// DSD: `Some(1)`.
    pub bits_per_sample: Option<u16>,
    /// Tổng số frame nếu container cho biết.
    pub total_frames: Option<u64>,
    /// Tên ngắn của codec, để hiển thị ("flac", "mp3", "dsf"...).
    pub codec: String,
}

/// Một khối mẫu đã giải mã. Bộ đệm được tái dùng giữa các lần `read()`.
#[derive(Debug)]
pub enum Block {
    /// Mẫu f32 xen kẽ theo kênh, độ dài là bội số của `channels`.
    Pcm(Vec<f32>),
    /// Byte DSD, MSB là bit đến trước, xen kẽ từng byte theo kênh
    /// (L0 R0 L1 R1 ... với stereo). Độ dài là bội số của `channels`.
    Dsd(Vec<u8>),
}

impl Default for Block {
    fn default() -> Self {
        Block::Pcm(Vec::new())
    }
}

impl Block {
    /// Số phần tử hiện có (mẫu PCM hoặc byte DSD).
    pub fn len(&self) -> usize {
        match self {
            Block::Pcm(v) => v.len(),
            Block::Dsd(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Lấy bộ đệm PCM, đổi biến thể nếu cần (giữ dung lượng khi đã đúng biến thể).
    pub fn pcm_mut(&mut self) -> &mut Vec<f32> {
        if !matches!(self, Block::Pcm(_)) {
            *self = Block::Pcm(Vec::new());
        }
        match self {
            Block::Pcm(v) => v,
            Block::Dsd(_) => unreachable!("vừa đặt Block::Pcm"),
        }
    }
}

/// Kết quả một lần đọc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadStatus {
    /// `out` có dữ liệu mới (có thể rỗng nếu gói chỉ chứa delay bị cắt bỏ).
    Data,
    /// Hết bài. File cắt cụt cũng kết thúc ở đây, không báo lỗi.
    EndOfStream,
}

#[derive(Debug)]
pub enum DecodeError {
    /// Định dạng hoặc codec không hỗ trợ.
    Unsupported(String),
    /// Dữ liệu hỏng không thể đọc tiếp (vd. quá nhiều gói hỏng liên tiếp).
    Corrupt(String),
    /// Lỗi đọc file.
    Io(io::Error),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Unsupported(s) => write!(f, "không hỗ trợ: {s}"),
            DecodeError::Corrupt(s) => write!(f, "file hỏng: {s}"),
            DecodeError::Io(e) => write!(f, "lỗi đọc file: {e}"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DecodeError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for DecodeError {
    fn from(e: io::Error) -> Self {
        DecodeError::Io(e)
    }
}

/// Nguồn mẫu âm thanh đã giải mã. Chạy trong luồng decode, không bao giờ trong luồng output.
pub trait Source: Send {
    fn info(&self) -> &StreamInfo;

    /// Đọc khối kế tiếp vào `out`, ghi đè nội dung cũ.
    ///
    /// Hàm tự đặt đúng biến thể [`Block`] theo [`StreamInfo::kind`] và tái dùng dung lượng
    /// bộ đệm. Gói hỏng lẻ tẻ bị bỏ qua; quá nhiều gói hỏng liên tiếp trả
    /// [`DecodeError::Corrupt`].
    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError>;

    /// Nhảy tới `frame` (kẹp trong độ dài bài), trả frame thực tế sẽ được đọc kế tiếp.
    /// DSD: làm tròn xuống bội số của 8 (một byte mỗi kênh).
    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError>;
}

/// Mở file nhạc. Giai đoạn 2 thêm nhánh .dsf/.dff trước symphonia.
pub fn open(path: &Path) -> Result<Box<dyn Source>, DecodeError> {
    Ok(Box::new(SymphoniaSource::open(path)?))
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::fs;
    use std::path::Path;

    /// Ghi WAV PCM nguyên. `samples` xen kẽ, mỗi giá trị nằm trong dải của `bits`.
    /// `claimed_frames` khác `None` thì header khai số frame đó (để giả lập file cắt cụt).
    /// `extra_tail` thêm vài byte lẻ cuối file (frame dở dang).
    pub fn write_wav(
        path: &Path,
        rate: u32,
        channels: u16,
        bits: u16,
        samples: &[i32],
        claimed_frames: Option<u32>,
        extra_tail: &[u8],
    ) {
        let bytes_per_sample = u32::from(bits / 8);
        let block_align = u32::from(channels) * bytes_per_sample;
        let mut data = Vec::new();
        for &s in samples {
            let le = s.to_le_bytes();
            data.extend_from_slice(&le[..bytes_per_sample as usize]);
        }
        data.extend_from_slice(extra_tail);
        let data_len = match claimed_frames {
            Some(n) => n * block_align,
            None => data.len() as u32,
        };
        let mut f = Vec::new();
        f.extend_from_slice(b"RIFF");
        f.extend_from_slice(&(36 + data_len).to_le_bytes());
        f.extend_from_slice(b"WAVEfmt ");
        f.extend_from_slice(&16u32.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes()); // PCM
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * block_align).to_le_bytes());
        f.extend_from_slice(&(block_align as u16).to_le_bytes());
        f.extend_from_slice(&bits.to_le_bytes());
        f.extend_from_slice(b"data");
        f.extend_from_slice(&data_len.to_le_bytes());
        f.extend_from_slice(&data);
        fs::write(path, f).expect("ghi wav");
    }
}

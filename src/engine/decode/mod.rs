//! Bộ giải mã: symphonia (PCM) và DSD (.dsf/.dff), cùng trả về trait [`Source`].
//!
//! Quy ước chung:
//! - 1 frame = 1 mẫu cho mỗi kênh. Với DSD, 1 frame = 1 bit cho mỗi kênh, nên
//!   `sample_rate` của DSD là tốc độ bit (DSD64 = 2 822 400) và `total_frames` đếm bit.
//! - Vị trí và `seek()` tính bằng frame kể từ đầu bài (đã bỏ encoder delay/padding).

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use super::dop::DopSource;
use super::dsd2pcm::Dsd2PcmSource;

mod dff;
mod dsd_io;
pub(in crate::engine) mod dsd_join;
mod dsf;
mod symphonia_source;

pub use self::dff::DffSource;
pub use self::dsd_io::{DSD_SILENCE, dsd_multiple};
pub use self::dsd_join::DsdTail;
pub use self::dsf::DsfSource;
pub use self::symphonia_source::SymphoniaSource;

/// Loại dữ liệu nguồn trả về.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    /// PCM, đọc ra [`Block::Pcm`].
    Pcm,
    /// DSD 1-bit, đọc ra [`Block::Dsd`].
    Dsd,
    /// Từ 16 bit DSD chở trong [`Block::Pcm`] (xem [`super::dop::DopSource`]). Không phải mẫu
    /// âm thanh: gửi vào đường PCM sẽ thành tiếng ồn cực lớn.
    Dop,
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
    /// Tốc độ bit DSD gốc nếu bài là DSD, kể cả khi nguồn đã đổi sang PCM.
    pub dsd_rate: Option<u32>,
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

    /// Như [`Block::pcm_mut`], cho bộ đệm DSD.
    pub fn dsd_mut(&mut self) -> &mut Vec<u8> {
        if !matches!(self, Block::Dsd(_)) {
            *self = Block::Dsd(Vec::new());
        }
        match self {
            Block::Dsd(v) => v,
            Block::Pcm(_) => unreachable!("vừa đặt Block::Dsd"),
        }
    }
}

/// Kết quả một lần đọc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadStatus {
    /// `out` có dữ liệu mới (có thể rỗng nếu gói chỉ chứa delay bị cắt bỏ).
    Data,
    /// Hết bài. File cắt cụt cũng kết thúc ở đây, không báo lỗi. Với DSD, lỗi đọc thật
    /// (vd. rút ổ USB) luôn là [`DecodeError::Io`].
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

    /// Sau [`ReadStatus::EndOfStream`]: phần cuối bài mà nguồn đã giữ lại thay vì tự đệm, để nối
    /// sang bài kế. Không nối được thì người gọi tự phát [`DsdTail::padded`].
    fn take_tail(&mut self) -> Option<DsdTail> {
        None
    }

    /// Bắt đầu bài ngay sau phần cuối của bài trước, trả các frame cuối của BÀI TRƯỚC (hoàn tất
    /// bằng dữ liệu của bài này, hoặc bằng im lặng nếu hai bài không nối được). Bài này quá ngắn
    /// để hoàn tất thì trả rỗng, và các frame đó đi cùng phần cuối của chính nó.
    ///
    /// Chỉ gọi khi chưa đọc gì. Lỗi thì bỏ nguồn này; `tail` vẫn dùng được cho bài khác. Seek thì
    /// bài trở về lưới frame của riêng nó (lệch dưới một frame), không còn dấu vết bài trước.
    fn start_after(&mut self, tail: &DsdTail) -> Result<Vec<f32>, DecodeError> {
        Ok(tail.padded().to_vec())
    }
}

/// Mở file nhạc. DSD (.dsf, .dff) được đổi sang PCM; còn lại đi qua symphonia.
///
/// DSD nhận theo nội dung trước, đuôi file sau: file đặt sai đuôi vẫn mở đúng bộ đọc.
pub fn open(path: &Path) -> Result<Box<dyn Source>, DecodeError> {
    match open_dsd(path)? {
        Some(dsd) => Ok(Box::new(Dsd2PcmSource::new(dsd)?)),
        None => Ok(Box::new(SymphoniaSource::open(path)?)),
    }
}

/// Như [`open`], nhưng phần cuối bài DSD phải lấy bằng [`Source::take_tail`], để nối bài.
pub fn open_joinable(path: &Path) -> Result<Box<dyn Source>, DecodeError> {
    match open_dsd(path)? {
        Some(dsd) => Ok(Box::new(Dsd2PcmSource::new(dsd)?.holding_tail())),
        None => Ok(Box::new(SymphoniaSource::open(path)?)),
    }
}

/// Mở file DSD để phát qua DoP ([`StreamKind::Dop`]). File không phải DSD thì trả lỗi.
/// Phần lẻ cuối bài phải lấy bằng [`Source::take_tail`].
pub fn open_dop(path: &Path) -> Result<Box<dyn Source>, DecodeError> {
    match open_dsd(path)? {
        Some(dsd) => Ok(Box::new(DopSource::new(dsd)?.holding_tail())),
        None => Err(DecodeError::Unsupported("file không phải DSD".into())),
    }
}

/// Mở bằng bộ đọc DSD, hoặc `None` nếu không phải file DSD.
fn open_dsd(path: &Path) -> Result<Option<Box<dyn Source>>, DecodeError> {
    let mut magic = Vec::new();
    File::open(path)?.take(4).read_to_end(&mut magic)?;
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let dsd: Box<dyn Source> = match (magic.as_slice(), ext.as_str()) {
        (b"DSD ", _) => Box::new(DsfSource::open(path)?),
        (b"FRM8", _) => Box::new(DffSource::open(path)?),
        (_, "dsf") => Box::new(DsfSource::open(path)?),
        (_, "dff") => Box::new(DffSource::open(path)?),
        (_, "dsd") => {
            return Err(DecodeError::Unsupported(
                "file .dsd là DSD thô, không có header nên không biết tốc độ và số kênh; \
                 hãy dùng bản .dsf hoặc .dff"
                    .into(),
            ));
        }
        _ => return Ok(None),
    };
    Ok(Some(dsd))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::testutil::{DsfSpec, dff_bytes, dsf_bytes, noise_bytes, write_wav};
    use super::*;

    #[test]
    fn open_routes_by_content_then_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, bytes: &[u8]| {
            let p = dir.path().join(name);
            fs::write(&p, bytes).expect("write");
            p
        };
        let data = noise_bytes(1, 8000);
        let dsf = dsf_bytes(&[data.clone(), data.clone()], &DsfSpec::default());
        let dff = dff_bytes(&data, 2, 5_644_800, b"DSD ");
        for (name, bytes, codec, dsd_rate, frames) in [
            ("a.dsf", &dsf, "dsf", 2_822_400, 2000),
            ("A.DFF", &dff, "dff", 5_644_800, 500),
            ("sai-duoi.dsd", &dsf, "dsf", 2_822_400, 2000),
        ] {
            let src = open(&write(name, bytes)).expect("open");
            let i = src.info();
            assert_eq!(i.kind, StreamKind::Pcm);
            assert_eq!((i.sample_rate, i.channels), (88_200, 2));
            assert_eq!(i.codec, codec);
            assert_eq!(i.dsd_rate, Some(dsd_rate));
            assert_eq!(i.total_frames, Some(frames));
        }

        let wav = dir.path().join("a.wav");
        write_wav(&wav, 44_100, 2, 16, &[1, 2, 3, 4], None, &[]);
        assert_eq!(open(&wav).expect("open").info().dsd_rate, None);

        for name in ["rac.dsf", "rac.dff"] {
            let r = open(&write(name, &[0x55; 4000]));
            assert!(matches!(r, Err(DecodeError::Corrupt(_))), "{name}");
        }
        assert!(matches!(
            open(&dir.path().join("khong-co.dsf")),
            Err(DecodeError::Io(_))
        ));
    }

    #[test]
    fn raw_dsd_is_refused_with_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("a.DSD");
        fs::write(&p, noise_bytes(1, 5000)).expect("write");
        match open(&p) {
            Err(DecodeError::Unsupported(m)) => {
                assert!(m.contains("không có header") && m.contains(".dsf"), "{m}");
            }
            _ => panic!("phải từ chối .dsd thô"),
        }
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::fs;
    use std::io::{self, Cursor, Read, Seek, SeekFrom};
    use std::path::Path;

    use super::{Block, ReadStatus, Source};
    use crate::engine::dsd_tone::SigmaDelta;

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

    /// Byte giả ngẫu nhiên lặp lại được (xorshift).
    pub fn noise_bytes(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect()
    }

    /// Các bit `from..from + n` của `src` (MSB trước), đóng lại thành byte.
    pub fn bit_slice(src: &[u8], from: usize, n: usize) -> Vec<u8> {
        let bit = |i: usize| src[i / 8] >> (7 - i % 8) & 1;
        let mut out = vec![0u8; n.div_ceil(8)];
        for i in 0..n {
            out[i / 8] |= bit(from + i) << (7 - i % 8);
        }
        out
    }

    /// Sin 1-bit (MSB trước).
    pub fn sigma_delta_sine(rate: u32, freq: f64, amp: f64, bytes: usize) -> Vec<u8> {
        let w = 2.0 * std::f64::consts::PI * freq / f64::from(rate);
        let mut m = SigmaDelta::default();
        let mut n = 0u64;
        (0..bytes)
            .map(|_| {
                (0..8).fold(0u8, |byte, _| {
                    let bit = m.push(amp * (w * n as f64).sin());
                    n += 1;
                    byte << 1 | u8::from(bit)
                })
            })
            .collect()
    }

    pub fn read_all_dsd(src: &mut dyn Source) -> Vec<u8> {
        let mut out = Block::default();
        let mut all = Vec::new();
        while src.read(&mut out).expect("read") == ReadStatus::Data {
            match &out {
                Block::Dsd(v) => all.extend_from_slice(v),
                Block::Pcm(_) => panic!("nguồn DSD trả PCM"),
            }
        }
        all
    }

    pub struct DsfSpec {
        pub rate: u32,
        /// Ghi bit LSB trước (và khai đúng như vậy trong header).
        pub lsb: bool,
        pub block_size: usize,
        /// Khác `None` thì header khai số mẫu này.
        pub sample_count: Option<u64>,
    }

    impl Default for DsfSpec {
        fn default() -> Self {
            Self {
                rate: 2_822_400,
                lsb: true,
                block_size: 4096,
                sample_count: None,
            }
        }
    }

    /// Dựng file DSF. `chans`: byte MSB trước của từng kênh. Phần đệm là 0xAA để lộ lỗi cắt sai.
    pub fn dsf_bytes(chans: &[Vec<u8>], spec: &DsfSpec) -> Vec<u8> {
        let mut data = Vec::new();
        for start in (0..chans[0].len()).step_by(spec.block_size) {
            for c in chans {
                let part = &c[start..c.len().min(start + spec.block_size)];
                data.extend(
                    part.iter()
                        .map(|b| if spec.lsb { b.reverse_bits() } else { *b }),
                );
                data.resize(data.len() + spec.block_size - part.len(), 0xAA);
            }
        }
        let ch = chans.len() as u32;
        let samples = spec.sample_count.unwrap_or(chans[0].len() as u64 * 8);
        let mut f = Vec::new();
        f.extend_from_slice(b"DSD ");
        f.extend_from_slice(&28u64.to_le_bytes());
        f.extend_from_slice(&(92 + data.len() as u64).to_le_bytes());
        f.extend_from_slice(&0u64.to_le_bytes());
        f.extend_from_slice(b"fmt ");
        f.extend_from_slice(&52u64.to_le_bytes());
        for v in [1, 0, ch, ch, spec.rate, if spec.lsb { 1 } else { 8 }] {
            f.extend_from_slice(&u32::to_le_bytes(v));
        }
        f.extend_from_slice(&samples.to_le_bytes());
        f.extend_from_slice(&(spec.block_size as u32).to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(b"data");
        f.extend_from_slice(&(12 + data.len() as u64).to_le_bytes());
        f.extend_from_slice(&data);
        f
    }

    fn be_chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut c = id.to_vec();
        c.extend_from_slice(&(body.len() as u64).to_be_bytes());
        c.extend_from_slice(body);
        if body.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

    /// Dựng file DFF từ dữ liệu đã xen kẽ. Có chunk lẻ byte (COMT, CMPR) để kiểm phần đệm.
    pub fn dff_bytes(data: &[u8], channels: u16, rate: u32, cmpr: &[u8; 4]) -> Vec<u8> {
        let mut chnl = channels.to_be_bytes().to_vec();
        for i in 0..channels {
            chnl.extend_from_slice(format!("C{i:03}").as_bytes());
        }
        let mut name = cmpr.to_vec();
        name.extend_from_slice(b"\x0enot compressed");
        let mut prop = b"SND ".to_vec();
        prop.extend(be_chunk(b"FS  ", &rate.to_be_bytes()));
        prop.extend(be_chunk(b"CHNL", &chnl));
        prop.extend(be_chunk(b"CMPR", &name));
        let mut form = b"DSD ".to_vec();
        form.extend(be_chunk(b"FVER", &[1, 5, 0, 0]));
        form.extend(be_chunk(b"COMT", b"abc"));
        form.extend(be_chunk(b"PROP", &prop));
        form.extend(be_chunk(b"DSD ", data));
        be_chunk(b"FRM8", &form)
    }

    /// Trình đọc giả lập rút ổ đĩa: đọc chạm tới offset `limit` thì trả lỗi `kind`.
    pub struct FailAfter {
        inner: Cursor<Vec<u8>>,
        limit: u64,
        kind: io::ErrorKind,
    }

    impl FailAfter {
        pub fn new(data: Vec<u8>, limit: u64, kind: io::ErrorKind) -> Self {
            Self {
                inner: Cursor::new(data),
                limit,
                kind,
            }
        }
    }

    impl Read for FailAfter {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.inner.position() + buf.len() as u64 > self.limit {
                return Err(self.kind.into());
            }
            self.inner.read(buf)
        }
    }

    impl Seek for FailAfter {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.inner.seek(to)
        }
    }
}

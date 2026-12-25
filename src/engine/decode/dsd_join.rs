//! Nối hai bài DSD ở mức bit, để dòng bit ra liền như một file.
//!
//! - DoP: độ dài bài hiếm khi chia hết cho 16 bit của một frame. Phần lẻ cuối bài trước được
//!   chuyển sang đầu bài sau thay vì đệm im lặng.
//! - Đổi sang PCM: cửa sổ lọc của vài mẫu cuối bài trước tràn sang bài sau. Bài trước giữ lại các
//!   mẫu đó, bài sau hoàn tất chúng bằng bit thật của nó.

use super::DSD_SILENCE;

const WORD: u32 = 16;

/// Phần cuối bài chưa phát được nếu không biết bài sau.
#[derive(Clone, Debug)]
pub struct DsdTail {
    pub(in crate::engine) bits: TailBits,
    /// Các frame còn nợ, tính với im lặng ở phía sau.
    padded: Vec<f32>,
    channels: usize,
    own: usize,
}

#[derive(Clone, Debug)]
pub(in crate::engine) enum TailBits {
    Dop(Words),
    Pcm(PcmTail),
}

/// Bit để bộ lọc chạy tiếp, từ đầu cửa sổ của frame còn nợ đầu tiên.
#[derive(Clone, Debug)]
pub(in crate::engine) struct PcmTail {
    pub dsd_rate: u32,
    pub bits: BitQueue,
}

impl DsdTail {
    /// `own`: số frame còn nợ thuộc về chính bài vừa hết (phần còn lại nhận từ bài trước nó).
    pub(in crate::engine) fn new(
        bits: TailBits,
        padded: Vec<f32>,
        channels: usize,
        own: usize,
    ) -> Self {
        Self {
            bits,
            padded,
            channels: channels.max(1),
            own,
        }
    }

    /// Các frame cuối khi không có gì để nối: phần thiếu là im lặng DSD.
    pub fn padded(&self) -> &[f32] {
        &self.padded
    }

    pub fn frames(&self) -> usize {
        self.padded.len() / self.channels
    }

    /// Bài vừa hết có frame của riêng nó trong đây, dù có thể chưa trả frame nào qua `read()`.
    pub fn has_own_frames(&self) -> bool {
        self.own > 0
    }
}

/// Byte DSD (MSB trước) của từng kênh, nối được ở bất kỳ bit nào.
#[derive(Clone, Debug)]
pub(in crate::engine) struct BitQueue {
    bytes: Vec<Vec<u8>>,
    /// `carry_bits` bit cao là các bit cuối chưa đủ một byte, phần còn lại là 0.
    carry: Vec<u8>,
    carry_bits: u32,
}

impl BitQueue {
    /// Bắt đầu bằng `silence` byte im lặng.
    pub fn new(channels: usize, silence: usize) -> Self {
        Self {
            bytes: vec![vec![DSD_SILENCE; silence]; channels.max(1)],
            carry: vec![0; channels.max(1)],
            carry_bits: 0,
        }
    }

    pub fn reset(&mut self, silence: usize) {
        for p in &mut self.bytes {
            p.clear();
            p.resize(silence, DSD_SILENCE);
        }
        self.carry.fill(0);
        self.carry_bits = 0;
    }

    pub fn channels(&self) -> &[Vec<u8>] {
        &self.bytes
    }

    /// Số byte trọn vẹn mỗi kênh.
    pub fn len(&self) -> usize {
        self.bytes[0].len()
    }

    pub fn bits(&self) -> u64 {
        self.len() as u64 * 8 + u64::from(self.carry_bits)
    }

    pub fn drop_front(&mut self, n: usize) {
        for p in &mut self.bytes {
            p.drain(..n);
        }
    }

    /// Thêm `valid` bit đầu của mỗi kênh trong `data` (xen kẽ từng byte theo kênh).
    pub fn push(&mut self, data: &[u8], valid: u64) {
        let ch = self.bytes.len();
        let full = (valid / 8) as usize;
        let rest = (valid % 8) as u32;
        let n = self.carry_bits;
        for (c, (p, carry)) in self.bytes.iter_mut().zip(&mut self.carry).enumerate() {
            let mut own = data.iter().skip(c).step_by(ch);
            if n == 0 {
                p.extend(own.by_ref().take(full));
            } else {
                p.extend(own.by_ref().take(full).map(|&b| {
                    let out = *carry | b >> n;
                    *carry = b << (8 - n);
                    out
                }));
            }
            if rest > 0
                && let Some(&b) = own.next()
            {
                let b = b & !(0xFF >> rest);
                let [hi, lo] = (u16::from_be_bytes([*carry, 0]) | u16::from_be_bytes([b, 0]) >> n)
                    .to_be_bytes();
                *carry = if n + rest >= 8 {
                    p.push(hi);
                    lo
                } else {
                    hi
                };
            }
        }
        self.carry_bits = (n + rest) % 8;
    }

    /// Thêm im lặng cho tới khi mỗi kênh có ít nhất `need` byte.
    pub fn pad(&mut self, need: usize) {
        for (p, carry) in self.bytes.iter_mut().zip(&mut self.carry) {
            if self.carry_bits > 0 {
                p.push(*carry | DSD_SILENCE & 0xFF >> self.carry_bits);
                *carry = 0;
            }
            if p.len() < need {
                p.resize(need, DSD_SILENCE);
            }
        }
        self.carry_bits = 0;
    }
}

/// Các bit chưa đủ một frame DoP, giống nhau về số lượng ở mọi kênh.
#[derive(Clone, Debug)]
pub(in crate::engine) struct Words {
    /// Mỗi kênh một phần tử, bit đến sau nằm ở vị trí thấp.
    acc: Vec<u32>,
    /// Số bit hợp lệ (0..16).
    bits: u32,
}

/// Gom byte DSD (MSB trước) thành từ 16 bit, bắt đầu từ bất kỳ bit nào.
#[derive(Debug)]
pub(in crate::engine) struct BitPacker {
    left: Words,
}

impl BitPacker {
    pub fn new(channels: u16) -> Self {
        Self {
            left: Words {
                acc: vec![0; usize::from(channels.max(1))],
                bits: 0,
            },
        }
    }

    pub fn clear(&mut self) {
        self.left.bits = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.left.bits == 0
    }

    /// Frame cuối, phần thiếu là im lặng. Rỗng nếu không có bit lẻ nào.
    pub fn padded(&self) -> Vec<f32> {
        if self.is_empty() {
            return Vec::new();
        }
        let missing = WORD - self.left.bits;
        let silence = u32::from(u16::from_be_bytes([DSD_SILENCE; 2])) & ((1 << missing) - 1);
        let words = self.left.acc.iter();
        words
            .map(|a| ((a << missing | silence) & 0xFFFF) as f32)
            .collect()
    }

    /// Bắt đầu sau phần lẻ của bài trước. Trả false nếu không nối được.
    pub fn start_after(&mut self, tail: &DsdTail) -> bool {
        match &tail.bits {
            TailBits::Dop(w) if w.acc.len() == self.left.acc.len() => {
                self.left = w.clone();
                true
            }
            _ => false,
        }
    }

    pub fn take_tail(&mut self) -> Option<DsdTail> {
        if self.is_empty() {
            return None;
        }
        let bits = TailBits::Dop(self.left.clone());
        let t = DsdTail::new(bits, self.padded(), self.left.acc.len(), 0);
        self.clear();
        Some(t)
    }

    /// Thêm `bytes` xen kẽ theo kênh, chỉ `valid` bit đầu của mỗi kênh là thuộc bài.
    pub fn push(&mut self, bytes: &[u8], valid: u64, out: &mut Vec<f32>) {
        let t = &mut self.left;
        let mut left = valid;
        for group in bytes.chunks_exact(t.acc.len()) {
            let n = left.min(8) as u32;
            if n == 0 {
                break;
            }
            left -= u64::from(n);
            t.bits += n;
            for (acc, &b) in t.acc.iter_mut().zip(group) {
                // Nhiều nhất 15 + 8 bit còn nghĩa; các bit cũ hơn trôi khỏi u32.
                *acc = *acc << n | u32::from(b) >> (8 - n);
            }
            if t.bits >= WORD {
                t.bits -= WORD;
                out.extend(t.acc.iter().map(|a| (a >> t.bits & 0xFFFF) as f32));
            }
        }
    }
}

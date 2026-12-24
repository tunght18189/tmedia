//! Nối hai bài DSD ở mức bit. Độ dài bài hiếm khi chia hết cho 16 bit của một frame DoP: phần lẻ
//! cuối bài trước được chuyển sang đầu bài sau thay vì đệm im lặng, nên dòng bit ra liền như một
//! file.

use super::DSD_SILENCE;

const WORD: u32 = 16;

/// Các bit cuối bài chưa đủ một frame, giống nhau về số lượng ở mọi kênh.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DsdTail {
    /// Mỗi kênh một phần tử, bit đến sau nằm ở vị trí thấp.
    acc: Vec<u32>,
    /// Số bit hợp lệ (0..16).
    bits: u32,
}

impl DsdTail {
    pub fn is_empty(&self) -> bool {
        self.bits == 0
    }

    /// Frame cuối, phần thiếu là im lặng. Rỗng nếu không có bit lẻ nào.
    pub fn padded(&self) -> Vec<f32> {
        if self.is_empty() {
            return Vec::new();
        }
        let missing = WORD - self.bits;
        let silence = u32::from(u16::from_be_bytes([DSD_SILENCE; 2])) & ((1 << missing) - 1);
        let words = self.acc.iter();
        words
            .map(|a| ((a << missing | silence) & 0xFFFF) as f32)
            .collect()
    }
}

/// Gom byte DSD (MSB trước) thành từ 16 bit, bắt đầu từ bất kỳ bit nào.
#[derive(Debug)]
pub(in crate::engine) struct BitPacker {
    tail: DsdTail,
}

impl BitPacker {
    pub fn new(channels: u16) -> Self {
        Self {
            tail: DsdTail {
                acc: vec![0; usize::from(channels.max(1))],
                bits: 0,
            },
        }
    }

    pub fn clear(&mut self) {
        self.tail.bits = 0;
    }

    /// Bắt đầu sau phần lẻ của bài trước. Khác số kênh thì bỏ qua.
    pub fn start_after(&mut self, tail: DsdTail) {
        if tail.acc.len() == self.tail.acc.len() {
            self.tail = tail;
        }
    }

    pub fn tail(&self) -> &DsdTail {
        &self.tail
    }

    pub fn take_tail(&mut self) -> Option<DsdTail> {
        let t = self.tail.clone();
        self.clear();
        (!t.is_empty()).then_some(t)
    }

    /// Thêm `bytes` xen kẽ theo kênh, chỉ `valid` bit đầu của mỗi kênh là thuộc bài.
    pub fn push(&mut self, bytes: &[u8], valid: u64, out: &mut Vec<f32>) {
        let t = &mut self.tail;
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

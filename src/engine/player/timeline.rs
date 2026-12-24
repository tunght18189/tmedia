//! Bài nào đang được nghe, bài nào đang được đọc. Thuần: không I/O, không luồng.
//!
//! Ring chứa 2 giây nên các bài sau có thể đã nằm trong đó khi bài trước còn đang nghe. Mọi mốc
//! tính theo `frames_played` của output, từ số frame THẬT SỰ đã đẩy: header có thể khai sai độ dài.

use std::collections::VecDeque;

/// Số bài sau tối đa cùng nằm trong ring (các bài rất ngắn).
pub(super) const MAX_AHEAD: usize = 8;

#[derive(Debug)]
struct Segment<T> {
    /// Giá trị `frames_played` lúc output lấy frame đầu của bài.
    start: u64,
    item: T,
}

/// Các bài bị bỏ sau một mốc mà output chưa chắc đã dừng kịp trước mốc.
#[derive(Debug)]
pub(super) struct Cut<T> {
    /// Output không được lấy quá frame này.
    pub mark: u64,
    dropped: VecDeque<Segment<T>>,
    pushed: u64,
}

/// Bài đang nghe do worker giữ; ở đây chỉ có mốc của nó và các bài theo sau (`T`).
#[derive(Debug)]
pub(super) struct Timeline<T> {
    /// Mốc và frame nguồn mà bài đang nghe bắt đầu.
    start: u64,
    base: u64,
    pushed: u64,
    ahead: VecDeque<Segment<T>>,
}

impl<T> Default for Timeline<T> {
    fn default() -> Self {
        Self {
            start: 0,
            base: 0,
            pushed: 0,
            ahead: VecDeque::new(),
        }
    }
}

impl<T> Timeline<T> {
    /// Output mới, hoặc vừa ack flush: đếm lại từ 0, bài đang nghe chạy từ frame `base`.
    pub fn restart(&mut self, base: u64) {
        *self = Self {
            base,
            ..Self::default()
        };
    }

    pub fn add_pushed(&mut self, frames: u64) {
        self.pushed += frames;
    }

    /// Bài kế bắt đầu ngay sau frame cuối đã đẩy.
    pub fn join(&mut self, item: T) {
        self.ahead.push_back(Segment {
            start: self.pushed,
            item,
        });
    }

    /// Output đã lấy `played` frame: trả bài kế nếu nó vừa thành bài đang nghe. Gọi lặp tới `None`.
    pub fn settle(&mut self, played: u64) -> Option<T> {
        let next = self.ahead.pop_front_if(|s| s.start <= played)?;
        self.start = next.start;
        self.base = 0;
        Some(next.item)
    }

    /// Vị trí (frame nguồn) của bài đang nghe.
    pub fn position(&self, played: u64) -> u64 {
        self.base.saturating_add(played.saturating_sub(self.start))
    }

    /// Bài đang nghe đã có frame nào ra chưa.
    pub fn heard(&self, played: u64) -> bool {
        played > self.start
    }

    /// Bài đang đọc, nếu khác bài đang nghe.
    pub fn reading(&self) -> Option<&T> {
        self.ahead.back().map(|s| &s.item)
    }
    pub fn reading_mut(&mut self) -> Option<&mut T> {
        self.ahead.back_mut().map(|s| &mut s.item)
    }

    /// Số frame đã đẩy của bài đang đọc.
    pub fn reading_frames(&self) -> u64 {
        self.pushed - self.ahead.back().map_or(self.start, |s| s.start)
    }

    /// Frame nguồn kế tiếp sẽ đẩy của bài đang đọc.
    pub fn reading_position(&self) -> u64 {
        let base = if self.ahead.is_empty() { self.base } else { 0 };
        base.saturating_add(self.reading_frames())
    }

    /// Gỡ bài đang đọc nếu nó chưa đẩy được frame nào.
    pub fn drop_empty(&mut self) -> Option<T> {
        let pushed = self.pushed;
        let s = self.ahead.pop_back_if(|s| s.start == pushed)?;
        Some(s.item)
    }

    pub fn ahead(&self) -> impl Iterator<Item = &T> {
        self.ahead.iter().map(|s| &s.item)
    }
    pub fn len(&self) -> usize {
        self.ahead.len()
    }

    pub fn clear_ahead(&mut self) {
        self.ahead.clear();
    }

    /// Bỏ bài thứ `i` trong các bài theo sau, và mọi bài sau nó.
    pub fn cut(&mut self, i: usize) -> Option<Cut<T>> {
        let mark = self.ahead.get(i)?.start;
        let pushed = std::mem::replace(&mut self.pushed, mark);
        Some(Cut {
            mark,
            dropped: self.ahead.split_off(i),
            pushed,
        })
    }

    /// Output đã lỡ vượt mốc: các bài vừa bỏ thật ra đang được nghe.
    pub fn restore(&mut self, cut: Cut<T>) {
        self.pushed = cut.pushed;
        self.ahead.extend(cut.dropped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::player::queue::Rng;
    use crate::engine::player::tests::random_seed;

    #[test]
    fn position_follows_the_audible_track_not_the_read_one() {
        let mut t = Timeline::default();
        t.restart(1000);
        t.add_pushed(300);
        t.join('b');
        t.add_pushed(50);
        assert_eq!((t.reading_frames(), t.reading_position()), (50, 50));
        assert_eq!(t.settle(299), None);
        assert_eq!(t.position(299), 1299);
        // Đúng mốc: bài trước đã được lấy trọn.
        assert_eq!(t.settle(300), Some('b'));
        assert_eq!(t.settle(300), None);
        assert_eq!((t.position(300), t.heard(300)), (0, false));
        assert_eq!((t.position(340), t.heard(340)), (40, true));
        assert_eq!(t.reading_position(), 50);
        assert!(t.reading().is_none());
    }

    #[test]
    fn empty_tracks_can_be_dropped_only_before_any_frame() {
        let mut t = Timeline::default();
        t.add_pushed(10);
        assert_eq!(t.drop_empty(), None, "bài đang nghe không bị gỡ");
        t.join('b');
        assert_eq!(t.drop_empty(), Some('b'));
        t.join('c');
        t.add_pushed(1);
        assert_eq!(t.drop_empty(), None);
        assert_eq!(t.reading(), Some(&'c'));
    }

    #[test]
    fn cut_keeps_earlier_tracks_and_can_be_undone() {
        let mut t = Timeline::default();
        t.add_pushed(100);
        for c in ['b', 'c', 'd'] {
            t.join(c);
            t.add_pushed(10);
        }
        assert!(t.cut(3).is_none());
        let cut = t.cut(1).expect("có bài c");
        assert_eq!(cut.mark, 110);
        assert_eq!(t.ahead().copied().collect::<Vec<_>>(), ['b']);
        assert_eq!(t.reading_frames(), 10);
        t.restore(cut);
        assert_eq!(t.ahead().copied().collect::<Vec<_>>(), ['b', 'c', 'd']);
        assert_eq!(t.reading_frames(), 10);
        let heard: String = std::iter::from_fn(|| t.settle(125)).collect();
        assert_eq!((heard.as_str(), t.position(125)), ("bcd", 5));
    }

    /// Đối chiếu với danh sách phẳng: frame thứ n của output thuộc bài nào, ở vị trí nào.
    #[test]
    fn random_tracks_match_a_flat_list() {
        let mut rng = Rng::new(random_seed());
        for _ in 0..200 {
            let base = rng.below(50) as u64;
            let mut t = Timeline::default();
            t.restart(base);
            let mut flat = Vec::new();
            let (mut reading, mut at) = (0, base);
            let (mut heard, mut played) = (0, 0);
            for _ in 0..100 {
                if rng.below(3) == 0 && t.len() < MAX_AHEAD {
                    reading += 1;
                    at = 0;
                    t.join(reading);
                }
                let n = rng.below(6) as u64;
                t.add_pushed(n);
                flat.extend((at..at + n).map(|p| (reading, p)));
                at += n;
                assert_eq!(t.reading_position(), at);
                played += rng.below(flat.len() - played + 1);
                while let Some(x) = t.settle(played as u64) {
                    heard = x;
                }
                if played > 0 && t.heard(played as u64) {
                    let (track, pos) = flat[played - 1];
                    assert_eq!((heard, t.position(played as u64)), (track, pos + 1));
                }
            }
        }
    }
}

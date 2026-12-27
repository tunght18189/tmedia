//! Tính vị trí phát và điểm seek. Hàm thuần.

/// Một chỗ trong bài, đếm theo frame của tần số `rate`. Lưu phiên bằng số nguyên này chứ không
/// bằng giây, để đọc ra rồi ghi lại bao nhiêu lần cũng không trôi.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spot {
    pub frame: u64,
    pub rate: u32,
    /// Độ dài bài, nếu biết.
    pub total: Option<u64>,
}

impl Spot {
    /// Đầu một bài chưa mở bao giờ nên chưa biết gì về nó.
    pub const START: Self = Self {
        frame: 0,
        rate: 1,
        total: None,
    };

    pub fn secs(&self) -> f64 {
        frames_to_secs(self.frame, self.rate)
    }

    pub fn total_secs(&self) -> Option<f64> {
        Some(frames_to_secs(self.total?, self.rate))
    }

    /// Chỗ này trong file vừa mở ở tần số `rate`, dài `total` frame. File nay ngắn hơn (đã bị
    /// thay) thì về đầu bài.
    pub fn frame_in(&self, rate: u32, total: Option<u64>) -> u64 {
        let frame = rescale(self.frame, self.rate, rate);
        if total.is_some_and(|t| frame > t) {
            0
        } else {
            frame
        }
    }
}

/// Frame sang giây.
pub fn frames_to_secs(frames: u64, rate: u32) -> f64 {
    if rate == 0 {
        return 0.0;
    }
    frames as f64 / f64::from(rate)
}

/// Đổi vị trí sang tần số khác, làm tròn xuống.
pub fn rescale(frame: u64, from: u32, to: u32) -> u64 {
    let f = u128::from(frame) * u128::from(to) / u128::from(from.max(1));
    u64::try_from(f).unwrap_or(u64::MAX)
}

/// Giây sang frame, kẹp trong [0, total]. Giá trị âm hoặc NaN thành 0.
pub fn secs_to_frames(secs: f64, rate: u32, total: Option<u64>) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        return match (secs.is_nan(), total) {
            (false, Some(t)) if secs == f64::INFINITY => t,
            _ => 0,
        };
    }
    let f = (secs * f64::from(rate)).round();
    let f = if f >= u64::MAX as f64 {
        u64::MAX
    } else {
        f as u64
    };
    clamp_to_total(f, total)
}

/// Tỉ lệ 0..1 trên thanh seek sang frame. Không biết tổng thì trả 0.
pub fn fraction_to_frames(frac: f64, total: Option<u64>) -> u64 {
    let Some(t) = total else { return 0 };
    if !frac.is_finite() || frac <= 0.0 {
        return 0;
    }
    if frac >= 1.0 {
        return t;
    }
    ((t as f64) * frac).round() as u64
}

/// Vị trí 0..1 cho thanh seek.
pub fn fraction_of(pos: u64, total: Option<u64>) -> f64 {
    match total {
        Some(t) if t > 0 => (pos.min(t) as f64 / t as f64).clamp(0.0, 1.0),
        _ => 0.0,
    }
}

/// Vị trí hiện tại = điểm bắt đầu (sau seek) + số frame output đã lấy, không vượt tổng.
pub fn current_position(base: u64, played: u64, total: Option<u64>) -> u64 {
    clamp_to_total(base.saturating_add(played), total)
}

fn clamp_to_total(f: u64, total: Option<u64>) -> u64 {
    match total {
        Some(t) => f.min(t),
        None => f,
    }
}

/// "m:ss" hoặc "h:mm:ss".
pub fn format_time(secs: f64) -> String {
    let s = if secs.is_finite() && secs > 0.0 {
        secs as u64
    } else {
        0
    };
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_secs_round_trip() {
        assert_eq!(frames_to_secs(44_100, 44_100), 1.0);
        assert_eq!(frames_to_secs(48_000, 96_000), 0.5);
        assert_eq!(frames_to_secs(5, 0), 0.0);
        for rate in [44_100, 48_000, 96_000, 192_000] {
            for f in [0u64, 1, 12_345, 10_000_000] {
                let s = frames_to_secs(f, rate);
                assert_eq!(secs_to_frames(s, rate, None), f);
            }
        }
    }

    #[test]
    fn secs_to_frames_clamps() {
        assert_eq!(secs_to_frames(-1.0, 44_100, Some(100)), 0);
        assert_eq!(secs_to_frames(f64::NAN, 44_100, Some(100)), 0);
        assert_eq!(secs_to_frames(10.0, 44_100, Some(100)), 100);
        assert_eq!(secs_to_frames(f64::INFINITY, 44_100, Some(100)), 100);
        assert_eq!(secs_to_frames(f64::INFINITY, 44_100, None), 0);
        assert_eq!(secs_to_frames(2.0, 48_000, None), 96_000);
    }

    #[test]
    fn fraction_conversions() {
        let t = Some(1_000_000);
        assert_eq!(fraction_to_frames(0.0, t), 0);
        assert_eq!(fraction_to_frames(0.5, t), 500_000);
        assert_eq!(fraction_to_frames(1.0, t), 1_000_000);
        assert_eq!(fraction_to_frames(1.7, t), 1_000_000);
        assert_eq!(fraction_to_frames(-0.2, t), 0);
        assert_eq!(fraction_to_frames(f64::NAN, t), 0);
        assert_eq!(fraction_to_frames(0.5, None), 0);
        assert_eq!(fraction_of(250, Some(1000)), 0.25);
        assert_eq!(fraction_of(5000, Some(1000)), 1.0);
        assert_eq!(fraction_of(5, Some(0)), 0.0);
        assert_eq!(fraction_of(5, None), 0.0);
    }

    #[test]
    fn current_position_is_base_plus_played_clamped() {
        assert_eq!(current_position(1000, 500, Some(10_000)), 1500);
        assert_eq!(current_position(9000, 5000, Some(10_000)), 10_000);
        assert_eq!(current_position(u64::MAX, 5, None), u64::MAX);
        assert_eq!(current_position(0, 0, Some(0)), 0);
    }

    #[test]
    fn spot_in_the_opened_file() {
        let spot = |frame, rate| Spot {
            frame,
            rate,
            total: None,
        };
        assert_eq!(
            spot(12_345, 44_100).frame_in(44_100, Some(12_345)),
            12_345,
            "cùng tần số thì đúng từng frame, kể cả ở cuối bài"
        );
        // Đã phát qua DoP (176,4 kHz), nay mở bản PCM 88,2 kHz.
        assert_eq!(spot(200_001, 176_400).frame_in(88_200, None), 100_000);
        for (saved, rate, total) in [
            (spot(501, 100), 100, 500),
            (spot(u64::MAX, 1), 192_000, 1_000_000),
            (spot(500, 0), 44_100, 1_000_000),
            (spot(5, 100), 100, 0),
        ] {
            assert_eq!(saved.frame_in(rate, Some(total)), 0, "{saved:?}");
        }
        assert_eq!((Spot::START.secs(), Spot::START.total_secs()), (0.0, None));
        let s = Spot {
            total: Some(441_000),
            ..spot(66_150, 44_100)
        };
        assert_eq!((s.secs(), s.total_secs()), (1.5, Some(10.0)));
    }

    #[test]
    fn time_format() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(65.9), "1:05");
        assert_eq!(format_time(3600.0 + 61.0), "1:01:01");
        assert_eq!(format_time(-3.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
    }
}

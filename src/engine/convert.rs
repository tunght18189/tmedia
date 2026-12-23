//! Chuyển đổi mẫu PCM giữa số nguyên và f32. Hàm thuần, không cấp phát: dùng được
//! trong luồng output.
//!
//! Quy ước giống symphonia: nguyên N bit chia cho 2^(N-1), nên dải là [-1.0, 1.0).
//! Với nguồn <= 24 bit, đi f32 rồi quay về cùng độ sâu bit là chính xác tuyệt đối.

/// Số nguyên 16 bit sang f32.
#[inline]
pub fn i16_to_f32(s: i16) -> f32 {
    f32::from(s) / 32_768.0
}

/// Số nguyên 24 bit (nằm trong i32, giá trị -2^23..2^23-1) sang f32.
#[inline]
pub fn i24_to_f32(s: i32) -> f32 {
    s as f32 / 8_388_608.0
}

/// Số nguyên 32 bit sang f32 (mất 8 bit thấp, f32 chỉ có 24 bit định trị).
#[inline]
pub fn i32_to_f32(s: i32) -> f32 {
    (f64::from(s) / 2_147_483_648.0) as f32
}

/// f32 sang 16 bit: làm tròn gần nhất, kẹp biên, NaN thành 0.
#[inline]
pub fn f32_to_i16(x: f32) -> i16 {
    if x.is_nan() {
        return 0;
    }
    (x * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

/// f32 sang 24 bit (trả trong i32): làm tròn gần nhất, kẹp biên, NaN thành 0.
#[inline]
pub fn f32_to_i24(x: f32) -> i32 {
    if x.is_nan() {
        return 0;
    }
    (x * 8_388_608.0).round().clamp(-8_388_608.0, 8_388_607.0) as i32
}

/// f32 sang 32 bit: làm tròn gần nhất, kẹp biên, NaN thành 0.
#[inline]
pub fn f32_to_i32(x: f32) -> i32 {
    if x.is_nan() {
        return 0;
    }
    (f64::from(x) * 2_147_483_648.0)
        .round()
        .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_to_float_edges() {
        assert_eq!(i16_to_f32(0), 0.0);
        assert_eq!(i16_to_f32(i16::MIN), -1.0);
        assert!(i16_to_f32(i16::MAX) < 1.0);
        assert_eq!(i24_to_f32(-8_388_608), -1.0);
        assert!(i24_to_f32(8_388_607) < 1.0);
        assert_eq!(i32_to_f32(i32::MIN), -1.0);
        assert_eq!(i32_to_f32(0), 0.0);
    }

    #[test]
    fn i16_round_trip_all_values() {
        for s in i16::MIN..=i16::MAX {
            assert_eq!(f32_to_i16(i16_to_f32(s)), s);
        }
    }

    #[test]
    fn i24_round_trip_is_bit_exact() {
        // Toàn dải 24 bit, bước nhỏ ở biên và bước lớn ở giữa.
        let mut s = -8_388_608i32;
        while s <= 8_388_607 {
            assert_eq!(f32_to_i24(i24_to_f32(s)), s, "mẫu {s}");
            s += if s.abs() > 8_388_000 || s.abs() < 1000 {
                1
            } else {
                997
            };
        }
    }

    #[test]
    fn float_to_int_clamps_and_handles_nan() {
        assert_eq!(f32_to_i16(1.0), i16::MAX);
        assert_eq!(f32_to_i16(2.5), i16::MAX);
        assert_eq!(f32_to_i16(-3.0), i16::MIN);
        assert_eq!(f32_to_i16(f32::NAN), 0);
        assert_eq!(f32_to_i24(1.0), 8_388_607);
        assert_eq!(f32_to_i24(-1.5), -8_388_608);
        assert_eq!(f32_to_i24(f32::INFINITY), 8_388_607);
        assert_eq!(f32_to_i24(f32::NAN), 0);
        assert_eq!(f32_to_i32(1.0), i32::MAX);
        assert_eq!(f32_to_i32(-1.0), i32::MIN);
        assert_eq!(f32_to_i32(f32::NAN), 0);
    }

    #[test]
    fn float_to_int_rounds_to_nearest() {
        assert_eq!(f32_to_i16(0.4 / 32_768.0), 0);
        assert_eq!(f32_to_i16(0.6 / 32_768.0), 1);
        assert_eq!(f32_to_i16(-0.6 / 32_768.0), -1);
    }
}

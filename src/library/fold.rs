//! Chuỗi để tìm và sắp: không phân biệt hoa thường và dấu. Thuần.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// "Trịnh Công Sơn" thành "trinh cong son", "Đ" thành "d".
pub fn fold(s: &str) -> String {
    s.nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        // Chữ thường của "İ" lại sinh ra dấu rời.
        .filter(|c| !is_combining_mark(*c))
        .map(|c| match c {
            'đ' => 'd',
            'ø' => 'o',
            'ł' => 'l',
            c => c,
        })
        .collect()
}

/// Các từ cần tìm; mọi từ đều phải có mặt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query(Vec<String>);

impl Query {
    pub fn new(text: &str) -> Self {
        Self(fold(text).split_whitespace().map(Into::into).collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `haystack` đã qua [`fold`].
    pub fn matches(&self, haystack: &str) -> bool {
        self.0.iter().all(|w| haystack.contains(w.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_and_diacritics_do_not_matter() {
        assert_eq!(fold("Trịnh Công Sơn"), "trinh cong son");
        assert_eq!(fold("ĐƯỜNG Đời đầu"), "duong doi dau");
        let nfd: String = "Trịnh Công Sơn".nfd().collect();
        assert_eq!(fold(&nfd), fold("trịnh công sơn"));
        assert_eq!(fold("Björk Ø Łódź İ"), "bjork o lodz i");
        assert_eq!(fold("久石譲 AC/DC"), "久石譲 ac/dc");
    }

    #[test]
    fn every_word_must_match_in_any_order() {
        let hay = fold("Diễm Xưa\nKhánh Ly, Trịnh Công Sơn\nĐêm thấy ta là thác đổ");
        for q in [
            "trinh cong son",
            "SƠN diễm",
            "đêm",
            "dem",
            "  ",
            "",
            "thac do",
        ] {
            assert!(Query::new(q).matches(&hay), "{q}");
        }
        for q in ["trinh cong z", "diem xua ha trang"] {
            assert!(!Query::new(q).matches(&hay), "{q}");
        }
        assert!(Query::new(" \t").is_empty());
    }
}

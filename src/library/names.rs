//! Đoán số bài, ca sĩ, tên bài, album từ tên file và thư mục, khi không có thẻ. Thuần, không I/O.

use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NameGuess {
    pub track_no: Option<u32>,
    pub artist: Option<String>,
    pub title: String,
}

fn is_dash(c: char) -> bool {
    matches!(c, '-' | '–')
}

/// Tách số bài ở đầu: "01 - Tên" hoặc "01. Tên". `bool`: dùng gạch nối.
fn track_number(stem: &str) -> Option<(u32, bool, &str)> {
    let digits = stem.bytes().take_while(u8::is_ascii_digit).count();
    // Bốn chữ số trở lên là năm hoặc một phần của tên.
    if !(1..=3).contains(&digits) {
        return None;
    }
    let (number, rest) = stem.split_at(digits);
    let (dash, rest) = match rest.strip_prefix('.') {
        Some(r) => (false, r),
        None => (true, rest.trim_start().strip_prefix(is_dash)?),
    };
    let title = rest.trim_start();
    (rest.len() != title.len() && !title.is_empty())
        .then(|| Some((number.parse().ok()?, dash, title)))?
}

/// Các đoạn ngăn bởi " - ", không tính dấu nằm trong ngoặc.
fn parts(s: &str) -> Vec<&str> {
    let (mut out, mut start, mut depth) = (Vec::new(), 0, 0usize);
    let mut before = None;
    for (i, c) in s.char_indices() {
        let after = &s[i + c.len_utf8()..];
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if is_dash(c) && depth == 0 && before == Some(' ') && after.starts_with(' ') => {
                out.push(s[start..i].trim());
                start = i + c.len_utf8();
            }
            _ => {}
        }
        before = Some(c);
    }
    out.push(s[start..].trim());
    out
}

/// Đoán cho mọi file nhạc trong MỘT thư mục (tên không kèm đuôi), theo đúng thứ tự đưa vào.
///
/// Chỉ tách ca sĩ khi mọi file cùng dạng "số - ca sĩ - tên bài": một tên lẻ như "Ngày - đêm"
/// không cho biết đâu là ca sĩ.
pub fn guess_folder(stems: &[String]) -> Vec<NameGuess> {
    let numbered: Vec<_> = stems.iter().map(|s| track_number(s)).collect();
    let artists: Option<Vec<(&str, &str)>> = numbered
        .iter()
        .map(|n| match n {
            Some((_, true, rest)) => match parts(rest)[..] {
                [artist, title] if !artist.is_empty() && !title.is_empty() => Some((artist, title)),
                _ => None,
            },
            _ => None,
        })
        .collect();
    stems
        .iter()
        .zip(&numbered)
        .enumerate()
        .map(|(i, (stem, n))| {
            let track_no = n.map(|(no, ..)| no);
            let pair = artists.as_ref().map(|a| a[i]);
            NameGuess {
                track_no,
                artist: pair.map(|(a, _)| a.nfc().collect()),
                title: pair
                    .map(|(_, t)| t)
                    .or(n.map(|(_, _, rest)| rest))
                    .unwrap_or(stem)
                    .nfc()
                    .collect(),
            }
        })
        .collect()
}

/// Số đĩa nếu tên thư mục là của một đĩa trong bộ: "CD1", "Disc 2", "Đĩa 01", "CD 2 - Live".
pub fn disc_folder(name: &str) -> Option<u32> {
    let name = name.nfc().collect::<String>().to_lowercase();
    let rest = ["disc", "disk", "cd", "đĩa", "dĩa"]
        .iter()
        .find_map(|p| name.trim().strip_prefix(p))?
        .trim_start_matches([' ', '-', '_', '.', '#']);
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let ends = !rest[digits..].starts_with(char::is_alphanumeric);
    ((1..=2).contains(&digits) && ends).then(|| rest[..digits].parse().ok())?
}

/// Tách đường dẫn tính từ gốc thành (thư mục, tên file).
pub fn split_rel(rel: &str) -> (&str, &str) {
    rel.rsplit_once(['\\', '/']).unwrap_or(("", rel))
}

/// Thư mục album của một thư mục chứa nhạc (bỏ cấp "CD1"), và số đĩa nếu có.
pub fn album_folder(dir: &str) -> (&str, Option<u32>) {
    let (parent, name) = split_rel(dir);
    match disc_folder(name) {
        Some(n) => (parent, Some(n)),
        None => (dir, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guess(names: &[&str]) -> Vec<(Option<u32>, Option<String>, String)> {
        let stems: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        let all = guess_folder(&stems).into_iter();
        all.map(|g| (g.track_no, g.artist, g.title)).collect()
    }
    fn one(name: &str) -> (Option<u32>, String) {
        // Thêm một file khác dạng để không tách ca sĩ.
        let g = guess(&[name, "khác"]).remove(0);
        assert_eq!(g.1, None);
        (g.0, g.2)
    }

    #[test]
    fn leading_track_number() {
        assert_eq!(one("01 - Diễm Xưa"), (Some(1), "Diễm Xưa".into()));
        assert_eq!(one("12. Hạ Trắng"), (Some(12), "Hạ Trắng".into()));
        assert_eq!(one("3 – Biển Nhớ"), (Some(3), "Biển Nhớ".into()));
        for same in [
            "Diễm Xưa",
            "1999 - Prince",
            "1.5 tấn",
            "01",
            "01 - ",
            "7 Years",
            "99 Luftballons",
        ] {
            assert_eq!(one(same), (None, same.to_string()), "{same}");
        }
    }

    #[test]
    fn artist_only_when_every_file_has_the_same_shape() {
        let g = guess(&["01 - Khánh Ly - Diễm Xưa", "02 - Lệ Thu - Hạ Trắng"]);
        assert_eq!(g[0], (Some(1), Some("Khánh Ly".into()), "Diễm Xưa".into()));
        assert_eq!(g[1].1.as_deref(), Some("Lệ Thu"));
        // Một file khác dạng: không tách file nào.
        for odd in ["03 - Biển Nhớ", "Lời ngỏ", "03 - A - B - C", "03. A - B"] {
            let g = guess(&["01 - Khánh Ly - Diễm Xưa", odd]);
            assert_eq!(g[0], (Some(1), None, "Khánh Ly - Diễm Xưa".into()), "{odd}");
        }
    }

    #[test]
    fn brackets_stay_in_the_title() {
        let g = guess(&["01 - Khánh Ly - Diễm Xưa (Live - 1999) [Remaster]"]);
        assert_eq!(g[0].1.as_deref(), Some("Khánh Ly"));
        assert_eq!(g[0].2, "Diễm Xưa (Live - 1999) [Remaster]");
        // Dấu gạch trong ngoặc không được tính là có ca sĩ.
        let g = guess(&["01 - Diễm Xưa (Live - 1999)"]);
        assert_eq!(g[0], (Some(1), None, "Diễm Xưa (Live - 1999)".into()));
    }

    #[test]
    fn decomposed_vietnamese_becomes_composed() {
        let nfd: String = "01 - Diễm Xưa".nfd().collect();
        assert_eq!(one(&nfd).1, "Diễm Xưa");
        assert_eq!(guess(&[]), []);
    }

    #[test]
    fn disc_folders() {
        for (name, n) in [
            ("CD1", 1),
            ("cd 02", 2),
            ("Disc-3", 3),
            ("Đĩa 4", 4),
            ("CD 2 - Live", 2),
        ] {
            assert_eq!(disc_folder(name), Some(n), "{name}");
        }
        for name in [
            "CD",
            "CD 2008",
            "Discovery",
            "Cda1",
            "CD1a",
            "Album CD1",
            "",
        ] {
            assert_eq!(disc_folder(name), None, "{name}");
        }
        assert_eq!(
            album_folder("Trịnh\\Ca khúc\\CD2"),
            ("Trịnh\\Ca khúc", Some(2))
        );
        assert_eq!(album_folder("CD2"), ("", Some(2)));
        assert_eq!(album_folder("Trịnh\\Ca khúc"), ("Trịnh\\Ca khúc", None));
        assert_eq!(split_rel("a\\b\\c.flac"), ("a\\b", "c.flac"));
    }
}

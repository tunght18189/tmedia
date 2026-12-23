//! Hộp "Giới thiệu": phiên bản, link repo và toàn văn giấy phép (nhúng trong exe để file tải lẻ
//! cũng mang đủ).

use eframe::egui;

use super::APP_VERSION;

const REPO: &str = env!("CARGO_PKG_REPOSITORY");
const LICENSE: &str = include_str!("../../LICENSE");
const THIRD_PARTY: &str = include_str!("../../THIRD-PARTY-LICENSES.txt");

/// Số ký tự tối đa mỗi dòng. Mọi dòng phải cao bằng nhau để chỉ vẽ phần đang thấy, nên dòng dài
/// được ngắt sẵn thay vì để egui tự xuống dòng.
const WRAP: usize = 90;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    TMedia,
    ThirdParty,
}

#[derive(Debug)]
pub struct About {
    tab: Tab,
    license: Vec<&'static str>,
    third_party: Vec<&'static str>,
}

impl Default for About {
    fn default() -> Self {
        Self {
            tab: Tab::TMedia,
            license: wrap_lines(LICENSE, WRAP),
            third_party: wrap_lines(THIRD_PARTY, WRAP),
        }
    }
}

/// Tách dòng, ngắt dòng dài hơn `max` ký tự ở dấu cách gần nhất (không có thì cắt ngang).
fn wrap_lines(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_end();
        // Có ký tự thứ `max` (tính từ 0) nghĩa là dòng còn quá dài.
        while let Some((limit, c)) = rest.char_indices().nth(max) {
            let indent = rest.len() - rest.trim_start().len();
            // Dấu cách ngay tại `limit` vẫn dùng được; dấu cách thụt đầu dòng thì không.
            let cut = rest[..limit + c.len_utf8()]
                .rfind(' ')
                .filter(|cut| *cut > indent)
                .unwrap_or(limit);
            out.push(rest[..cut].trim_end());
            rest = rest[cut..].trim_start();
        }
        out.push(rest);
    }
    out
}

/// Vẽ hộp, chặn mọi thao tác phía sau. Trả true khi người dùng đóng.
pub fn draw(ctx: &egui::Context, about: &mut About) -> bool {
    let screen = ctx.content_rect().size();
    let modal = egui::Modal::new(egui::Id::unique("gioi-thieu")).show(ctx, |ui| {
        ui.set_width((screen.x - 60.0).clamp(200.0, 720.0));
        ui.heading("TMedia");
        ui.label(format!("Phiên bản {APP_VERSION}"));
        ui.hyperlink(REPO);
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut about.tab, Tab::TMedia, "Giấy phép TMedia (MIT)");
            ui.selectable_value(&mut about.tab, Tab::ThirdParty, "Thư viện bên thứ ba");
        });
        ui.separator();
        let lines = match about.tab {
            Tab::TMedia => &about.license,
            Tab::ThirdParty => &about.third_party,
        };
        let row = ui.text_style_height(&egui::TextStyle::Monospace);
        // Thanh cuộn luôn hiện, không đợi rê chuột.
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        egui::ScrollArea::both()
            .id_salt(about.tab as u8)
            .auto_shrink(false)
            .max_height((screen.y - 230.0).clamp(60.0, 480.0))
            .show_rows(ui, row, lines.len(), |ui, range| {
                for line in lines.get(range).unwrap_or_default() {
                    let text = egui::RichText::new(*line).monospace();
                    ui.add(egui::Label::new(text).extend());
                }
            });
        ui.separator();
        ui.button("Đóng").clicked()
    });
    modal.inner || modal.should_close()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_keeps_every_character() {
        let dense = |s: &str| s.split_whitespace().collect::<String>();
        for text in [LICENSE, THIRD_PARTY] {
            let lines = wrap_lines(text, WRAP);
            assert!(lines.iter().all(|l| l.chars().count() <= WRAP));
            assert!(dense(&lines.join("\n")) == dense(text), "mất chữ khi ngắt");
        }
    }

    #[test]
    fn wrapping_edge_cases() {
        assert_eq!(wrap_lines("a\n\nb", 5), ["a", "", "b"]);
        assert_eq!(wrap_lines("một hai ba", 7), ["một hai", "ba"]);
        assert_eq!(wrap_lines("ạạạạạ", 2), ["ạạ", "ạạ", "ạ"]);
        assert_eq!(wrap_lines("   dàiquá", 5), ["   dà", "iquá"]);
    }

    #[test]
    fn license_is_mit_with_owner() {
        assert!(LICENSE.starts_with("MIT License"));
        assert!(LICENSE.contains("Copyright (c) 2026 tunght18189"));
    }

    #[test]
    fn draws_only_visible_lines() {
        let ctx = egui::Context::default();
        let mut about = About::default();
        for tab in [Tab::TMedia, Tab::ThirdParty] {
            about.tab = tab;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..Default::default()
            };
            // Khung đầu egui chỉ đo kích thước, khung sau mới hiện.
            let mut texts = 0;
            for _ in 0..3 {
                let mut out = ctx.run_ui(input.clone(), |ui| {
                    assert!(!draw(ui.ctx(), &mut about));
                });
                out.textures_delta.clear();
                texts = out
                    .shapes
                    .iter()
                    .filter(|s| matches!(s.shape, egui::Shape::Text(_)))
                    .count();
            }
            assert!((10..100).contains(&texts), "{tab:?} vẽ {texts} dòng chữ");
        }
    }
}

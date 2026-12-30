//! Mini player: cửa sổ nhỏ với bìa, tên bài, nút điều khiển và mọi lời báo của cửa sổ lớn.

use eframe::egui;
use egui::{Align, Color32, CornerRadius, Layout, Rect, Sense, TextureHandle, pos2, vec2};

use super::{OPENING, UiAction, UiState, UiView, WARN, notices, seek_bar, transport, volume_bar};
use crate::library::model::Cover;
use crate::playlist::model::Song;

/// Cạnh ô bìa.
const COVER: f32 = 76.0;
const EDGE: i8 = 8;
const TO_LARGE: &str = "Mở lớn";

/// Vẽ mini player; trả thêm chiều cao cần để không cắt mất dòng nào.
pub fn draw(ui: &mut egui::Ui, state: &mut UiState, view: &UiView) -> (Vec<UiAction>, f32) {
    let mut actions = Vec::new();
    let frame = egui::Frame::central_panel(ui.style()).inner_margin(EDGE);
    let panel = egui::CentralPanel::default().frame(frame).show(ui, |ui| {
        let content = ui.vertical(|ui| content(ui, state, view, &mut actions));
        content.response.rect.height()
    });
    (actions, panel.inner + 2.0 * f32::from(EDGE))
}

fn content(ui: &mut egui::Ui, state: &mut UiState, view: &UiView, actions: &mut Vec<UiAction>) {
    let s = view.status;
    let library = &view.library.library;
    let song = s.path.as_ref().map(|p| Song::find(library, p));
    let cover = s.path.as_ref().and_then(|p| match library.cover_at(p) {
        Some(Cover::File(name)) => state.library.cover(ui.ctx(), view.library.version, name),
        _ => None,
    });
    ui.horizontal(|ui| {
        paint(ui, cover);
        ui.vertical(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                if ui.button(TO_LARGE).clicked() {
                    actions.push(UiAction::Mini(false));
                }
                ui.with_layout(Layout::left_to_right(Align::Min), |ui| {
                    let title = song.as_ref().map_or("Chưa mở bài nào", |x| &x.title);
                    ui.add(egui::Label::new(egui::RichText::new(title).strong()).truncate());
                });
            });
            let by = song.map(|x| {
                let parts = [x.artist, x.album].into_iter().filter(|t| !t.is_empty());
                parts.collect::<Vec<_>>().join(" · ")
            });
            let by = egui::RichText::new(by.unwrap_or_default()).weak();
            ui.add(egui::Label::new(by).truncate());
            ui.horizontal_wrapped(|ui| transport(ui, view, actions));
        });
    });
    seek_bar(ui, state, view, actions);
    // Còn chỗ cho "Chỉnh âm lượng trên DAC" khi DoP khoá thanh này.
    let width = (ui.available_width() - 240.0).max(60.0);
    volume_bar(ui, state, view, width, actions);
    if s.opening {
        ui.horizontal(|ui| (ui.spinner(), ui.label(OPENING)));
    }
    if let Some(n) = view.scanning {
        ui.label(format!("Đang quét: {n} file"));
    }
    if let Some(reason) = &s.fallback {
        ui.weak(reason.to_string());
    }
    for n in notices(view) {
        ui.colored_label(WARN, n);
    }
}

/// Bìa giữ tỉ lệ trong ô vuông; chưa có thì ô trống.
fn paint(ui: &mut egui::Ui, cover: Option<TextureHandle>) {
    let (square, _) = ui.allocate_exact_size(vec2(COVER, COVER), Sense::hover());
    let Some(texture) = cover else {
        let fill = ui.visuals().extreme_bg_color;
        ui.painter()
            .rect_filled(square, CornerRadius::same(4), fill);
        return;
    };
    let size = texture.resolution_vec2();
    let rect = Rect::from_center_size(square.center(), size * (COVER / size.max_elem().max(1.0)));
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
}

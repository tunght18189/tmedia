//! Giao diện egui. Chỉ vẽ và gửi lệnh, không gọi engine trực tiếp.

use eframe::egui;

/// Màn hình chính (giai đoạn 0: trống).
pub fn draw_main(ui: &mut egui::Ui) {
    egui::CentralPanel::default().show(ui, |ui| {
        ui.heading("TMedia");
    });
}

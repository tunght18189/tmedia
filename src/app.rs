//! Vòng đời cửa sổ eframe. Không chứa logic âm thanh.

use std::path::PathBuf;

use eframe::egui;

use crate::settings::Settings;

pub struct TMediaApp {
    settings: Settings,
    settings_path: PathBuf,
}

impl eframe::App for TMediaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let (closing, rect) = ui
            .ctx()
            .input(|i| (i.viewport().close_requested(), i.viewport().inner_rect));
        if closing {
            if let Some(r) = rect {
                self.settings.window_width = r.width();
                self.settings.window_height = r.height();
            }
            let _ = self.settings.save(&self.settings_path);
        }
        crate::ui::draw_main(ui);
    }
}

pub fn run(settings: Settings, settings_path: PathBuf) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("TMedia")
            .with_inner_size([settings.window_width, settings.window_height])
            .with_min_inner_size([480.0, 320.0]),
        ..Default::default()
    };
    eframe::run_native(
        "TMedia",
        options,
        Box::new(move |_cc| {
            Ok(Box::new(TMediaApp {
                settings,
                settings_path,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

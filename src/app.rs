//! Vòng đời cửa sổ eframe: nối giao diện với player, danh sách thiết bị và cài đặt.
//! Không chứa logic âm thanh; mọi việc với engine đi qua `Player::send`.

use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use eframe::egui;

use crate::engine::output::DeviceInfo;
use crate::engine::player::{Backends, Command, OutputConfig, PlayState, Player, PlayerError};
use crate::settings::Settings;
use crate::ui::devices::{DeviceLoader, DeviceSel, resolve};
use crate::ui::{UiAction, UiState, UiView, slider_to_gain};

/// Đuôi file mở được ở giai đoạn 1.
const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "wav", "m4a", "mp4", "aac", "ogg", "oga", "dsf", "dff",
];

pub struct TMediaApp {
    settings: Settings,
    settings_path: PathBuf,
    player: Player,
    ui: UiState,
    loader: DeviceLoader,
    devices: Vec<DeviceInfo>,
    device_list_error: Option<String>,
    /// Thiết bị đã lưu chưa kết nối: không tự phát, chờ người dùng chọn.
    device_missing: Option<String>,
    /// File chờ mở khi chưa có danh sách thiết bị lần đầu (vd. file từ dòng lệnh).
    pending_open: Option<PathBuf>,
    devices_ready: bool,
    dialog: Option<mpsc::Receiver<Option<PathBuf>>>,
    was_device_lost: bool,
    /// Exclusive cho thiết bị đang chọn. Chưa lưu; đổi thiết bị thì tắt.
    exclusive: bool,
}

impl TMediaApp {
    fn new(settings: Settings, settings_path: PathBuf, initial_file: Option<PathBuf>) -> Self {
        let player = Player::new(
            Backends::real(),
            slider_to_gain(settings.volume),
            settings.output_device_id.clone(),
        );
        let mut loader = DeviceLoader::default();
        loader.refresh();
        Self {
            ui: UiState::new(settings.volume),
            settings,
            settings_path,
            player,
            loader,
            devices: Vec::new(),
            device_list_error: None,
            device_missing: None,
            pending_open: initial_file,
            devices_ready: false,
            dialog: None,
            was_device_lost: false,
            exclusive: false,
        }
    }

    fn save_settings(&self) {
        let _ = self.settings.save(&self.settings_path);
    }

    fn send_output(&self, device_id: Option<String>) {
        self.player.send(Command::SetOutput {
            device_id,
            config: OutputConfig {
                exclusive: self.exclusive,
                dop_max: None,
            },
        });
    }

    fn open_file(&mut self, path: PathBuf) {
        if self.devices_ready {
            self.player.send(Command::Open {
                path,
                autoplay: self.device_missing.is_none(),
            });
        } else {
            self.pending_open = Some(path);
        }
    }

    fn on_devices(
        &mut self,
        result: Result<Vec<DeviceInfo>, String>,
        player_device: Option<String>,
    ) {
        match result {
            Ok(list) => {
                self.devices = list;
                self.device_list_error = None;
                match resolve(
                    self.settings.output_device_id.as_deref(),
                    self.settings.output_device_name.as_deref(),
                    &self.devices,
                ) {
                    DeviceSel::Default => {
                        self.device_missing = None;
                        if player_device.is_some() {
                            self.exclusive = false;
                            self.send_output(None);
                        }
                    }
                    DeviceSel::Id(id) => {
                        self.device_missing = None;
                        if self.settings.output_device_id.as_deref() != Some(id.as_str()) {
                            // Tìm lại theo tên: ID đã đổi, lưu ID mới.
                            self.settings.output_device_id = Some(id.clone());
                            self.save_settings();
                        }
                        if player_device.as_deref() != Some(id.as_str()) {
                            self.send_output(Some(id));
                        }
                    }
                    DeviceSel::Missing { name } => self.device_missing = Some(name),
                }
            }
            Err(e) => self.device_list_error = Some(e),
        }
        if !self.devices_ready {
            self.devices_ready = true;
            if let Some(p) = self.pending_open.take() {
                self.open_file(p);
            }
        }
    }

    fn handle(&mut self, action: UiAction) {
        match action {
            UiAction::Player(cmd) => self.player.send(cmd),
            UiAction::OpenDialog => {
                if self.dialog.is_some() {
                    return;
                }
                let (tx, rx) = mpsc::channel();
                let spawned = thread::Builder::new()
                    .name("tmedia-open-dialog".into())
                    .spawn(move || {
                        let picked = rfd::FileDialog::new()
                            .set_title("Mở file nhạc")
                            .add_filter("Nhạc", AUDIO_EXTS)
                            .add_filter("Mọi file", &["*"])
                            .pick_file();
                        let _ = tx.send(picked);
                    });
                if spawned.is_ok() {
                    self.dialog = Some(rx);
                }
            }
            UiAction::RefreshDevices => self.loader.refresh(),
            UiAction::SelectDevice(dev) => {
                let id = dev.as_ref().map(|d| d.id.clone());
                self.settings.output_device_id = id.clone();
                self.settings.output_device_name = dev.map(|d| d.name);
                self.device_missing = None;
                self.save_settings();
                self.exclusive = false;
                self.send_output(id);
            }
            UiAction::Exclusive(on) => {
                self.exclusive = on;
                self.send_output(self.settings.output_device_id.clone());
            }
            UiAction::Volume(v) => {
                self.settings.volume = v;
                self.player.send(Command::SetVolume(slider_to_gain(v)));
            }
        }
    }
}

impl eframe::App for TMediaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let (closing, rect) =
            ctx.input(|i| (i.viewport().close_requested(), i.viewport().inner_rect));
        if closing {
            if let Some(r) = rect {
                self.settings.window_width = r.width();
                self.settings.window_height = r.height();
            }
            self.save_settings();
        }

        // Space: phát/tạm dừng, trừ khi đang gõ trong ô nhập chữ; bỏ qua lặp khi giữ phím.
        // Lấy phím trước để nút đang focus không nhận thêm lần nữa.
        if !ctx.text_edit_focused()
            && ctx.input_mut(|i| crate::ui::take_space_press(&mut i.events))
            && self.device_missing.is_none()
        {
            self.player.send(Command::TogglePause);
        }

        // Kéo thả file.
        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(p) = dropped {
            self.open_file(p);
        }

        // Hộp thoại mở file (chạy ở luồng riêng).
        if let Some(rx) = &self.dialog {
            match rx.try_recv() {
                Ok(picked) => {
                    self.dialog = None;
                    if let Some(p) = picked {
                        self.open_file(p);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.dialog = None,
            }
        }

        let status = self.player.status();

        // Mất thiết bị: làm mới danh sách để hiện đúng "chưa kết nối".
        let lost = status.error == Some(PlayerError::DeviceLost);
        if lost && !self.was_device_lost {
            self.loader.refresh();
        }
        self.was_device_lost = lost;

        if let Some(r) = self.loader.poll() {
            self.on_devices(r, status.device_id.clone());
        }

        let view = UiView {
            status: &status,
            devices: &self.devices,
            devices_loading: self.loader.is_loading(),
            device_list_error: self.device_list_error.as_deref(),
            device_missing: self.device_missing.as_deref(),
            selected_id: self.settings.output_device_id.as_deref(),
            exclusive: self.exclusive,
        };
        let actions = crate::ui::draw_main(ui, &mut self.ui, &view);
        for a in actions {
            self.handle(a);
        }

        let busy = status.state == PlayState::Playing
            || self.loader.is_loading()
            || self.dialog.is_some()
            || self.pending_open.is_some();
        ctx.request_repaint_after(Duration::from_millis(if busy { 100 } else { 250 }));
    }
}

/// Font mặc định của egui có thể thiếu dấu tiếng Việt: thêm Segoe UI của Windows nếu có.
fn setup_fonts(ctx: &egui::Context) {
    let Some(windir) = std::env::var_os("WINDIR") else {
        return;
    };
    let path = PathBuf::from(windir).join("Fonts").join("segoeui.ttf");
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "segoe-ui".into(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(list) = fonts.families.get_mut(&family) {
            // Chữ thường: Segoe UI trước. Chữ đơn cách: giữ font gốc, Segoe UI làm dự phòng.
            let pos = if family == egui::FontFamily::Monospace {
                list.len().min(1)
            } else {
                0
            };
            list.insert(pos, "segoe-ui".into());
        }
    }
    ctx.set_fonts(fonts);
}

pub fn run(
    settings: Settings,
    settings_path: PathBuf,
    initial_file: Option<PathBuf>,
) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("TMedia")
            .with_inner_size([settings.window_width, settings.window_height])
            .with_min_inner_size([480.0, 320.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "TMedia",
        options,
        Box::new(move |cc| {
            setup_fonts(&cc.egui_ctx);
            Ok(Box::new(TMediaApp::new(
                settings,
                settings_path,
                initial_file,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

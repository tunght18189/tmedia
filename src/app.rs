//! Vòng đời cửa sổ eframe: nối giao diện với player, danh sách thiết bị và cài đặt.
//! Không chứa logic âm thanh; mọi việc với engine đi qua `Player::send`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use eframe::egui;

use crate::engine::dop_test::play_tone;
use crate::engine::output::{self, DeviceInfo};
use crate::engine::player::{Backends, Command, OutputConfig, PlayState, Player, PlayerError};
use crate::settings::{DeviceProfile, Settings};
use crate::ui::about::{self, About};
use crate::ui::devices::{DeviceLoader, DeviceSel, resolve};
use crate::ui::dop_dialog::{self, DopDialogAction, DopTest};
use crate::ui::{UiAction, UiState, UiView, slider_to_gain};

/// Đuôi file mở được ở giai đoạn 1.
const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "wav", "m4a", "mp4", "aac", "ogg", "oga", "dsf", "dff",
];

/// Icon cửa sổ và thanh tác vụ (icon của file exe do `build.rs` nhúng).
const WINDOW_ICON: &[u8] = include_bytes!("../assets/tmedia-256.png");

/// Độ dài sin của hộp "Thử DoP".
const TONE_SECS: f64 = 4.0;

/// Sin đang phát ở luồng riêng. Bỏ đi thì dừng sin và chờ thiết bị được trả.
struct ToneJob {
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<(), String>>,
}

impl ToneJob {
    fn spawn(device_id: String, dsd_rate: u32) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        thread::Builder::new()
            .name("tmedia-dop-test".into())
            .spawn(move || {
                let r = play_tone(output::open, device_id, dsd_rate, TONE_SECS, &flag);
                let _ = tx.send(r.map(|_| ()).map_err(|e| e.to_string()));
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { cancel, rx })
    }
}

impl Drop for ToneJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        let _ = self.rx.recv_timeout(Duration::from_secs(1));
    }
}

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
    pending_open: Vec<PathBuf>,
    devices_ready: bool,
    dialog: Option<mpsc::Receiver<Option<PathBuf>>>,
    was_device_lost: bool,
    /// Thiết bị và cấu hình đã gửi player lần gần nhất.
    sent: (Option<String>, OutputConfig),
    dop_test: Option<DopTest>,
    /// Hộp "Giới thiệu" đang mở.
    about: Option<About>,
    tone: Option<ToneJob>,
}

impl TMediaApp {
    fn new(settings: Settings, settings_path: PathBuf, initial_files: Vec<PathBuf>) -> Self {
        let device_id = settings.output_device_id.clone();
        let config = device_id
            .as_deref()
            .map_or(OutputConfig::default(), |id| settings.profile(id).config());
        let player = Player::new(
            Backends::real(),
            slider_to_gain(settings.volume),
            device_id.clone(),
            config,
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
            pending_open: initial_files,
            devices_ready: false,
            dialog: None,
            was_device_lost: false,
            sent: (device_id, config),
            dop_test: None,
            about: None,
            tone: None,
        }
    }

    fn save_settings(&self) {
        let _ = self.settings.save(&self.settings_path);
    }

    fn profile(&self) -> DeviceProfile {
        self.settings
            .output_device_id
            .as_deref()
            .map(|id| self.settings.profile(id))
            .unwrap_or_default()
    }

    /// Gửi thiết bị đang chọn cùng cấu hình của nó, chỉ khi khác lần gửi trước.
    fn sync_output(&mut self) {
        let next = (
            self.settings.output_device_id.clone(),
            self.profile().config(),
        );
        if next != self.sent {
            self.sent = next.clone();
            self.player.send(Command::SetOutput {
                device_id: next.0,
                config: next.1,
            });
        }
    }

    /// Sửa hồ sơ của thiết bị đang chọn, lưu, rồi áp dụng.
    fn edit_profile(&mut self, f: impl FnOnce(&mut DeviceProfile)) {
        let Some(id) = self.settings.output_device_id.clone() else {
            return;
        };
        let name = self.settings.output_device_name.clone().unwrap_or_default();
        self.settings.edit_profile(&id, &name, f);
        self.save_settings();
        self.sync_output();
    }

    fn dop_dialog(&mut self, ctx: &egui::Context, player_idle: bool) {
        let Some(test) = &mut self.dop_test else {
            return;
        };
        if player_idle && test.released() {
            match ToneJob::spawn(test.device.id.clone(), test.dsd_rate()) {
                Ok(job) => self.tone = Some(job),
                Err(e) => test.finished(Err(e)),
            }
        }
        if let Some(job) = &self.tone {
            let result = match job.rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("luồng phát thử dừng bất ngờ".into()))
                }
            };
            if let Some(r) = result {
                self.tone = None;
                test.finished(r);
            }
        }
        let level = test.level;
        match dop_dialog::draw(ctx, test) {
            None => {}
            Some(DopDialogAction::Start) => {
                test.start();
                self.player.send(Command::Stop);
            }
            Some(DopDialogAction::CancelTone) => {
                test.cancel();
                if let Some(job) = &self.tone {
                    job.cancel.store(true, Ordering::Release);
                }
            }
            Some(DopDialogAction::Confirmed) => {
                self.dop_test = None;
                self.edit_profile(|p| p.confirm(level));
            }
            Some(DopDialogAction::Rejected) => {
                self.dop_test = None;
                self.edit_profile(|p| p.reject(level));
            }
            Some(DopDialogAction::Close) => self.dop_test = None,
        }
    }

    fn open_files(&mut self, paths: Vec<PathBuf>) {
        if self.devices_ready {
            self.player.send(Command::Open {
                paths,
                autoplay: self.device_missing.is_none() && self.dop_test.is_none(),
            });
        } else {
            self.pending_open = paths;
        }
    }

    fn on_devices(&mut self, result: Result<Vec<DeviceInfo>, String>) {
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
                        self.sync_output();
                    }
                    DeviceSel::Id(id) => {
                        self.device_missing = None;
                        let mut changed = false;
                        if let Some(d) = self.devices.iter().find(|d| d.id == id) {
                            changed = self.settings.adopt_profile(d, &self.devices);
                            if self.settings.output_device_name.as_ref() != Some(&d.name) {
                                self.settings.output_device_name = Some(d.name.clone());
                                changed = true;
                            }
                        }
                        if self.settings.output_device_id.as_deref() != Some(id.as_str()) {
                            // Tìm lại theo tên: ID đã đổi, lưu ID mới.
                            self.settings.output_device_id = Some(id);
                            changed = true;
                        }
                        if changed {
                            self.save_settings();
                        }
                        self.sync_output();
                    }
                    DeviceSel::Missing { name } => self.device_missing = Some(name),
                }
            }
            Err(e) => self.device_list_error = Some(e),
        }
        if !self.devices_ready {
            self.devices_ready = true;
            let paths = std::mem::take(&mut self.pending_open);
            self.open_files(paths);
        }
    }

    fn handle(&mut self, action: UiAction) {
        match action {
            UiAction::About => self.about = Some(About::default()),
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
                if let Some(d) = &dev {
                    self.settings.adopt_profile(d, &self.devices);
                }
                self.settings.output_device_id = dev.as_ref().map(|d| d.id.clone());
                self.settings.output_device_name = dev.map(|d| d.name);
                self.device_missing = None;
                self.save_settings();
                self.sync_output();
            }
            UiAction::Exclusive(on) => self.edit_profile(|p| p.set_exclusive(on)),
            UiAction::Dop(on) => self.edit_profile(|p| p.set_dop(on)),
            UiAction::DopMax(level) => self.edit_profile(|p| p.set_dop_max(level)),
            UiAction::TestDop => {
                let id = self.settings.output_device_id.as_deref();
                if let Some(d) = self.devices.iter().find(|d| Some(d.id.as_str()) == id) {
                    self.dop_test = Some(DopTest::new(d.clone(), self.profile().dop_max));
                }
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
            && self.dop_test.is_none()
            && self.about.is_none()
        {
            self.player.send(Command::TogglePause);
        }

        // Kéo thả file.
        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        // Đang thử DoP thì thiết bị phải để trống cho sin.
        if let Some(p) = dropped
            && self.dop_test.is_none()
        {
            self.open_files(vec![p]);
        }

        // Hộp thoại mở file (chạy ở luồng riêng).
        if let Some(rx) = &self.dialog {
            match rx.try_recv() {
                Ok(picked) => {
                    self.dialog = None;
                    if let Some(p) = picked {
                        self.open_files(vec![p]);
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
            self.on_devices(r);
        }

        let view = UiView {
            status: &status,
            devices: &self.devices,
            devices_loading: self.loader.is_loading(),
            device_list_error: self.device_list_error.as_deref(),
            device_missing: self.device_missing.as_deref(),
            selected_id: self.settings.output_device_id.as_deref(),
            profile: self.profile(),
        };
        let actions = crate::ui::draw_main(ui, &mut self.ui, &view);
        for a in actions {
            self.handle(a);
        }

        let idle = status.state == PlayState::Stopped && status.negotiated.is_none();
        self.dop_dialog(&ctx, idle);
        if self.about.as_mut().is_some_and(|a| about::draw(&ctx, a)) {
            self.about = None;
        }

        let busy = status.state == PlayState::Playing
            || self.loader.is_loading()
            || self.dialog.is_some()
            || self.dop_test.is_some()
            || !self.pending_open.is_empty();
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
    initial_files: Vec<PathBuf>,
) -> anyhow::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("TMedia")
        .with_inner_size([settings.window_width, settings.window_height])
        .with_min_inner_size([480.0, 320.0])
        .with_drag_and_drop(true);
    // Icon hỏng thì vẫn mở cửa sổ bình thường.
    if let Ok(icon) = eframe::icon_data::from_png_bytes(WINDOW_ICON) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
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
                initial_files,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_icon_decodes() {
        let icon = eframe::icon_data::from_png_bytes(WINDOW_ICON).expect("icon PNG hợp lệ");
        assert_eq!((icon.width, icon.height), (256, 256));
    }
}

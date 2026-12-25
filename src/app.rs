//! Vòng đời cửa sổ eframe: nối giao diện với player, danh sách thiết bị và cài đặt.
//! Không chứa logic âm thanh; mọi việc với engine đi qua `Player::send`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::engine::dop_test::play_tone;
use crate::engine::output::{self, DeviceInfo};
use crate::engine::player::{Backends, Command, OutputConfig, PlayState, Player, PlayerError};
use crate::library::covers;
use crate::library::scan::{AUDIO_EXTS, Found, Origin, Scan};
use crate::library::worker::{Access, LibraryCmd, LibraryHandle, LibraryState};
use crate::settings::{DeviceProfile, LibraryFolder, Settings};
use crate::ui::about::{self, About};
use crate::ui::devices::{DeviceLoader, DeviceSel, resolve};
use crate::ui::dop_dialog::{self, DopDialogAction, DopTest};
use crate::ui::library_view::LibraryView;
use crate::ui::{UiAction, UiState, UiView, slider_to_gain};

/// Icon cửa sổ và thanh tác vụ (icon của file exe do `build.rs` nhúng).
const WINDOW_ICON: &[u8] = include_bytes!("../assets/tmedia-256.png");

/// Cửa sổ nhỏ nhất vẫn còn chỗ cho vài dòng của danh sách.
const MIN_SIZE: [f32; 2] = [560.0, 520.0];

/// Độ dài sin của hộp "Thử DoP".
const TONE_SECS: f64 = 4.0;

/// Chờ chừng này sau khung hình đầu tiên rồi mới tự quét thư viện.
const STARTUP_SCAN_DELAY: Duration = Duration::from_secs(2);

/// Hẹn giờ cho lần tự quét khi mở app: chỉ một lần, sau khi cửa sổ đã hiện và không tranh ổ đĩa
/// với việc mở bài đầu tiên.
#[derive(Debug, Default)]
struct StartupScan {
    shown: Option<Instant>,
    done: bool,
}

impl StartupScan {
    /// Gọi sau mỗi khung hình. `quiet`: không còn việc gì của lúc mở app.
    fn due(&mut self, now: Instant, quiet: bool) -> bool {
        let shown = *self.shown.get_or_insert(now);
        if self.done || !quiet || now.duration_since(shown) < STARTUP_SCAN_DELAY {
            return false;
        }
        self.done = true;
        true
    }
}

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

/// Dùng những gì chọn được vào việc gì.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PickFor {
    /// Thay danh sách đang phát.
    Open,
    /// Thêm vào cuối danh sách đang phát.
    Add,
    Library,
}

/// Hộp thoại chọn file hoặc thư mục đang mở ở luồng riêng.
struct Picker {
    target: PickFor,
    rx: mpsc::Receiver<Option<Vec<PathBuf>>>,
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
    /// Chưa có danh sách thiết bị lần đầu thì chưa gửi bài nào cho player.
    devices_ready: bool,
    dialog: Option<Picker>,
    /// Các lần quét đang chạy, kèm "thêm vào cuối" hay không; gửi player theo đúng thứ tự.
    scans: VecDeque<(bool, Scan)>,
    scan_notice: Option<String>,
    was_device_lost: bool,
    /// Thiết bị và cấu hình đã gửi player lần gần nhất.
    sent: (Option<String>, OutputConfig),
    dop_test: Option<DopTest>,
    /// Hộp "Giới thiệu" đang mở.
    about: Option<About>,
    tone: Option<ToneJob>,
    library: LibraryHandle,
    /// Phiên bản thư viện đã đối chiếu với cài đặt.
    library_seen: u64,
    startup_scan: StartupScan,
}

impl TMediaApp {
    fn new(
        settings: Settings,
        settings_path: PathBuf,
        library_path: PathBuf,
        initial_files: Vec<PathBuf>,
    ) -> Self {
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
        let covers_dir = covers::dir_beside(&library_path);
        let library = LibraryHandle::spawn(
            library_path,
            settings.library_folders.clone(),
            Access::real(),
        );
        let mut ui = UiState::new(settings.volume);
        ui.library = LibraryView::new(covers_dir, settings.library_as_list);
        let mut app = Self {
            library,
            library_seen: 0,
            startup_scan: StartupScan::default(),
            ui,
            settings,
            settings_path,
            player,
            loader,
            devices: Vec::new(),
            device_list_error: None,
            device_missing: None,
            devices_ready: false,
            dialog: None,
            scans: VecDeque::new(),
            scan_notice: None,
            was_device_lost: false,
            sent: (device_id, config),
            dop_test: None,
            about: None,
            tone: None,
        };
        if !initial_files.is_empty() {
            app.scan(initial_files, false, Origin::CommandLine);
        }
        app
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

    /// Chưa được tự phát khi thiết bị đã lưu chưa cắm, hoặc đang thử DoP (thiết bị phải trống).
    fn autoplay(&self) -> bool {
        self.device_missing.is_none() && self.dop_test.is_none()
    }

    /// Chưa biết thiết bị thì chưa gửi bài nào; đang thử DoP thì thiết bị phải trống.
    fn library_can_play(&self) -> bool {
        self.devices_ready && self.dop_test.is_none()
    }

    /// Mọi đường mở file từ đĩa đều qua đây. Mở mới (không phải thêm) thì bỏ các lần quét cũ.
    fn scan(&mut self, inputs: Vec<PathBuf>, add: bool, origin: Origin) {
        self.scan_notice = None;
        if !add {
            self.scans.clear();
        }
        match Scan::spawn(inputs, origin) {
            Ok(s) => self.scans.push_back((add, s)),
            Err(e) => self.scan_notice = Some(format!("Không quét được: {e}")),
        }
    }

    /// Gửi player các lần quét đã xong, theo thứ tự người dùng yêu cầu.
    fn poll_scans(&mut self) {
        while self.devices_ready
            && let Some((add, scan)) = self.scans.front()
            && let Some(found) = scan.poll()
        {
            let add = *add;
            self.scans.pop_front();
            if let Some(n) = scan_notice(&found) {
                self.scan_notice = Some(n);
            }
            if found.files.is_empty() {
                continue;
            }
            let (paths, autoplay) = (found.files, self.autoplay());
            self.player.send(if add {
                Command::Enqueue { paths, autoplay }
            } else {
                Command::Open {
                    paths,
                    start: None,
                    autoplay,
                }
            });
        }
    }

    /// Giữ bản sao danh sách thư mục trong cài đặt, để dựng lại khi `library.db` hỏng.
    fn sync_library_folders(&mut self, s: &LibraryState) {
        if !s.ready || s.version == self.library_seen {
            return;
        }
        self.library_seen = s.version;
        let folders: Vec<LibraryFolder> = s
            .library
            .roots
            .iter()
            .map(|r| LibraryFolder {
                path: r.path.clone(),
                no_tags: r.no_tags,
            })
            .collect();
        if folders != self.settings.library_folders {
            self.settings.library_folders = folders;
            self.save_settings();
        }
    }

    fn pick(&mut self, folder: bool, target: PickFor) {
        if self.dialog.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("tmedia-open-dialog".into())
            .spawn(move || {
                let d = rfd::FileDialog::new().set_title(match (folder, target) {
                    (_, PickFor::Library) => "Thêm thư mục vào thư viện",
                    (false, PickFor::Open) => "Mở file nhạc",
                    (false, PickFor::Add) => "Thêm file nhạc",
                    (true, PickFor::Open) => "Mở thư mục nhạc",
                    (true, PickFor::Add) => "Thêm thư mục nhạc",
                });
                let _ = tx.send(if folder {
                    d.pick_folders()
                } else {
                    d.add_filter("Nhạc", AUDIO_EXTS)
                        .add_filter("Mọi file", &["*"])
                        .pick_files()
                });
            });
        if spawned.is_ok() {
            self.dialog = Some(Picker { target, rx });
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
        self.devices_ready = true;
    }

    fn handle(&mut self, action: UiAction) {
        match action {
            UiAction::About => self.about = Some(About::default()),
            UiAction::Player(cmd) => self.player.send(cmd),
            UiAction::Pick { folder, add } => {
                self.pick(folder, if add { PickFor::Add } else { PickFor::Open });
            }
            UiAction::PickLibraryFolder => self.pick(true, PickFor::Library),
            UiAction::Library(cmd) => self.library.send(cmd),
            UiAction::PlayFromLibrary { paths, start } => {
                if self.library_can_play() {
                    // Lần mở thư mục đang chờ không được ghi đè lựa chọn mới hơn này.
                    self.scans.clear();
                    self.scan_notice = None;
                    let autoplay = self.autoplay();
                    self.player.send(Command::Open {
                        paths,
                        start,
                        autoplay,
                    });
                }
            }
            UiAction::AddFromLibrary(paths) => {
                if self.library_can_play() {
                    // Đi cùng đường với các lần thêm khác để giữ đúng thứ tự người dùng bấm.
                    self.scan(paths, true, Origin::CommandLine);
                }
            }
            UiAction::LibraryAsList(on) => {
                self.settings.library_as_list = on;
                self.save_settings();
            }
            UiAction::CancelLibrary => self.library.cancel(),
            UiAction::CancelScan => self.scans.clear(),
            UiAction::Jump(id) => self.player.send(Command::Jump {
                id,
                autoplay: self.autoplay(),
            }),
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
            && self.autoplay()
            && self.about.is_none()
            && !self.ui.queue.is_asking()
            && !self.ui.library.is_asking()
        {
            self.player.send(Command::TogglePause);
        }

        // Kéo thả file hoặc thư mục: luôn thêm vào cuối.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            let files = i.raw.dropped_files.iter();
            files.map(|f| f.path().to_path_buf()).collect()
        });
        // Đang thử DoP thì thiết bị phải để trống cho sin.
        if !dropped.is_empty() && self.dop_test.is_none() {
            self.scan(dropped, true, Origin::Drop);
        }

        // Hộp thoại mở file (chạy ở luồng riêng).
        if let Some(d) = &self.dialog {
            match d.rx.try_recv() {
                Ok(picked) => {
                    let target = d.target;
                    self.dialog = None;
                    let paths = picked.unwrap_or_default();
                    if target == PickFor::Library {
                        for p in paths {
                            self.library.send(LibraryCmd::AddRoot(p));
                        }
                    } else if !paths.is_empty() {
                        self.scan(paths, target == PickFor::Add, Origin::Dialog);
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
        self.poll_scans();
        let library = self.library.state();
        self.sync_library_folders(&library);

        let view = UiView {
            status: &status,
            devices: &self.devices,
            devices_loading: self.loader.is_loading(),
            device_list_error: self.device_list_error.as_deref(),
            device_missing: self.device_missing.as_deref(),
            selected_id: self.settings.output_device_id.as_deref(),
            profile: self.profile(),
            scanning: (!self.scans.is_empty())
                .then(|| self.scans.iter().map(|(_, s)| s.count()).sum()),
            scan_notice: self.scan_notice.as_deref(),
            dialog_open: self.dop_test.is_some() || self.about.is_some(),
            library: &library,
            library_can_play: self.library_can_play(),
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

        let quiet = self.devices_ready && self.scans.is_empty() && !status.opening;
        if self.startup_scan.due(Instant::now(), quiet) {
            self.library.send(LibraryCmd::StartupScan);
        }

        let busy = status.state == PlayState::Playing
            || self.loader.is_loading()
            || status.opening
            || self.dialog.is_some()
            || self.dop_test.is_some()
            || !self.scans.is_empty()
            || library.progress.is_some()
            || library.covers.is_some();
        ctx.request_repaint_after(Duration::from_millis(if busy { 100 } else { 250 }));
    }
}

/// Câu báo sau khi quét; `None` khi không có gì đáng nói.
fn scan_notice(found: &Found) -> Option<String> {
    let mut parts = Vec::new();
    if found.files.is_empty() {
        parts.push("Không tìm thấy file nhạc nào".to_string());
    }
    if found.not_audio > 0 {
        parts.push(format!("Đã bỏ {} file không phải nhạc", found.not_audio));
    }
    if let Some(dir) = found.unreadable.first() {
        parts.push(format!(
            "Bỏ qua {} thư mục không đọc được, vd. {}",
            found.unreadable.len(),
            dir.display()
        ));
    }
    (!parts.is_empty()).then(|| parts.join(". "))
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
    library_path: PathBuf,
    initial_files: Vec<PathBuf>,
) -> anyhow::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("TMedia")
        // Kích thước đã lưu có thể nhỏ hơn mức tối thiểu của bản này.
        .with_inner_size([
            settings.window_width.max(MIN_SIZE[0]),
            settings.window_height.max(MIN_SIZE[1]),
        ])
        .with_min_inner_size(MIN_SIZE)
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
                library_path,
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

    #[test]
    fn startup_scan_waits_for_the_window_and_the_first_track() {
        let (t, mut s) = (Instant::now(), StartupScan::default());
        assert!(!s.due(t, true), "khung hình đầu tiên");
        assert!(!s.due(t + STARTUP_SCAN_DELAY / 2, true));
        assert!(!s.due(t + STARTUP_SCAN_DELAY, false), "đang mở bài");
        assert!(s.due(t + STARTUP_SCAN_DELAY * 2, true));
        assert!(!s.due(t + STARTUP_SCAN_DELAY * 3, true), "chỉ một lần");
    }

    #[test]
    fn scan_notice_reports_only_problems() {
        let mut f = Found {
            files: vec!["a.flac".into()],
            ..Default::default()
        };
        assert_eq!(scan_notice(&f), None);
        f.not_audio = 3;
        assert_eq!(
            scan_notice(&f).as_deref(),
            Some("Đã bỏ 3 file không phải nhạc")
        );
        f.not_audio = 0;
        f.unreadable.push("D:/kin".into());
        assert!(scan_notice(&f).is_some_and(|t| t.starts_with("Bỏ qua 1 thư mục")));
        assert!(scan_notice(&Found::default()).is_some_and(|t| t.starts_with("Không tìm thấy")));
    }
}

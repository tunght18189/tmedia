//! Vòng đời cửa sổ eframe: nối giao diện với player, danh sách thiết bị và cài đặt.
//! Không chứa logic âm thanh; mọi việc với engine đi qua `Player::send`.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::engine::dop_test::play_tone;
use crate::engine::output::{self, DeviceInfo};
use crate::engine::player::{
    Backends, Command, OutputConfig, PlayState, Player, PlayerError, PlayerStatus, Session,
};
use crate::instance::{Entry, Inbox, is_own_exe};
use crate::library::covers;
use crate::library::model::Library;
use crate::library::scan::{AUDIO_EXTS, Found, Origin, Scan};
use crate::library::worker::{Access, LibraryCmd, LibraryHandle, LibraryState};
use crate::paths::AppPaths;
use crate::playlist::Shelf;
use crate::playlist::check::Probe;
use crate::playlist::export::{self, SaveError};
use crate::playlist::m3u::{self, M3u, is_m3u};
use crate::playlist::model::{PlaylistCmd, PlaylistId, Song};
use crate::power::PowerWatch;
use crate::session;
use crate::settings::{DeviceProfile, LibraryFolder, Settings};
use crate::shape::{MIN_SIZE, Shape};
use crate::smtc::{Links, Smtc};
use crate::store::Claim;
use crate::ui::about::{self, About};
use crate::ui::devices::{DeviceLoader, DeviceSel, resolve};
use crate::ui::dop_dialog::{self, DopDialogAction, DopTest};
use crate::ui::library_view::LibraryView;
use crate::ui::{Tab, UiAction, UiState, UiView, slider_to_gain};

/// Icon cửa sổ và thanh tác vụ (icon của file exe do `build.rs` nhúng).
const WINDOW_ICON: &[u8] = include_bytes!("../assets/tmedia-256.png");

/// Độ dài sin của hộp "Thử DoP".
const TONE_SECS: f64 = 4.0;

/// Chờ chừng này sau khung hình đầu tiên rồi mới tự quét thư viện.
const STARTUP_SCAN_DELAY: Duration = Duration::from_secs(2);

/// Thanh âm lượng hoặc mini player đứng yên chừng này thì lưu.
const SAVE_DELAY: Duration = Duration::from_secs(2);

const SECOND_WINDOW: &str = "TMedia đang mở ở cửa sổ khác nhưng cửa sổ đó không phản hồi: \
     cửa sổ này không lưu cài đặt và danh sách phát.";
const LISTS_LOCKED: &str = "TMedia đang mở ở cửa sổ khác: ở cửa sổ này playlist chỉ xem, phát và xuất, \
     không sửa được.";

const NO_PLAYLIST_SHOWN: &str = "Mở một playlist rồi mới thả file nhạc vào.";

/// Đóng app mà playlist chưa ghi xong thì chờ chừng này rồi mới hỏi người dùng.
const LAST_SAVE: Duration = Duration::from_millis(1500);

/// Lệnh Phát từ phím media bị từ chối nhiều lần, lần sau cách lần trước chưa tới chừng này: vẫn là
/// một lần, không hiện cửa sổ lại.
const REFUSAL_GAP: Duration = Duration::from_secs(5);

/// Những gì đọc từ đĩa trước khi mở cửa sổ.
pub struct Startup {
    /// `None`: một cửa sổ TMedia khác đang giữ quyền ghi.
    claim: Option<Claim>,
    settings: Settings,
    /// `None`: lần chạy này không được ghi cài đặt.
    settings_path: Option<PathBuf>,
    /// Vì sao không được ghi.
    not_saving: Option<String>,
    session: session::Loaded,
    session_files: session::Files,
    library_path: PathBuf,
    playlists_dir: PathBuf,
    /// File trên dòng lệnh và file các tiến trình khác gửi tới.
    inbox: Inbox,
}

impl Startup {
    pub fn read(paths: &AppPaths, entry: Entry) -> Self {
        let Entry { claim, inbox } = entry;
        let session_files = paths.session_files();
        let session = match claim {
            Some(_) => session::load(&session_files),
            None => session::Loaded::default(),
        };
        let path = paths.settings_file();
        let (settings, error) = match Settings::load(&path) {
            Ok(s) => (s, None),
            Err(e) => (Settings::default(), Some(e)),
        };
        let not_saving = match (&claim, error) {
            (None, _) => Some(SECOND_WINDOW.to_string()),
            (Some(_), Some(e)) => Some(format!(
                "Không đọc được cài đặt ({e}): đang dùng cài đặt mặc định và không lưu, để không \
                 ghi đè file cũ."
            )),
            (Some(_), None) => None,
        };
        Self {
            claim,
            settings,
            settings_path: not_saving.is_none().then_some(path),
            not_saving,
            session,
            session_files,
            library_path: paths.library_file(),
            playlists_dir: paths.playlists_dir(),
            inbox,
        }
    }
}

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

/// Đưa các bài quét được vào đâu.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dest {
    /// Thay danh sách đang phát; `start` như ở [`Command::Open`].
    Replace { start: Option<usize> },
    /// Mở từ ngoài cửa sổ. Các lần cùng số là cùng một lần chọn trong Explorer.
    Outside(u64),
    /// Thêm vào cuối.
    Append,
    /// Thêm vào cuối một playlist. File M3U thì luôn thành playlist mới.
    Playlist(PlaylistId),
    /// Mỗi file M3U thành một playlist mới.
    NewPlaylist,
}

impl Dest {
    /// Kết quả vào playlist, không liên quan tới danh sách đang phát.
    fn is_playlist(self) -> bool {
        matches!(self, Self::Playlist(_) | Self::NewPlaylist)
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
    /// Nhập M3U thành playlist.
    Import,
}

/// Một lần xuất playlist. Nội dung chốt từ lúc bấm nút.
struct Export {
    name: String,
    songs: Vec<Song>,
    /// Ghi đường dẫn đầy đủ thay vì tính từ chỗ đặt file.
    absolute: bool,
    step: ExportStep,
}

enum ExportStep {
    /// Hộp thoại chọn chỗ lưu đang mở ở luồng riêng.
    Picking(mpsc::Receiver<Option<PathBuf>>),
    /// Hỏi có ghi đè file này không, khi hộp thoại của Windows chưa hỏi.
    Asking(PathBuf),
    Writing(PathBuf, mpsc::Receiver<Result<export::Report, SaveError>>),
}

/// Hộp thoại chọn file hoặc thư mục đang mở ở luồng riêng.
struct Picker {
    target: PickFor,
    rx: mpsc::Receiver<Option<Vec<PathBuf>>>,
}

pub struct TMediaApp {
    claim: Option<Claim>,
    settings: Settings,
    /// `None`: không được ghi cài đặt.
    settings_path: Option<PathBuf>,
    not_saving: Option<String>,
    /// Lần chỉnh âm lượng hoặc kéo mini player gần nhất, nếu chưa lưu.
    to_save: Option<Instant>,
    /// Phiên trước, chờ gửi player khi đã có danh sách thiết bị.
    session: Option<Session>,
    saver: Option<session::Saver>,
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
    export: Option<Export>,
    /// Các lần quét đang chạy, kèm [`Player::sleeps`] lúc bắt đầu; gửi player theo đúng thứ tự.
    scans: VecDeque<(Dest, Scan, u64)>,
    /// Báo nhẹ, hiện tới lần mở bài kế tiếp.
    notice: Option<String>,
    was_device_lost: bool,
    /// Thiết bị và cấu hình đã gửi player lần gần nhất.
    sent: (Option<String>, OutputConfig),
    dop_test: Option<DopTest>,
    /// Hộp "Giới thiệu" đang mở.
    about: Option<About>,
    tone: Option<ToneJob>,
    library: LibraryHandle,
    covers_dir: PathBuf,
    shelf: Shelf,
    /// Cửa sổ đang được chọn ở khung hình trước.
    was_focused: bool,
    /// Người dùng muốn đóng app nhưng playlist chưa ghi xong.
    closing: bool,
    /// Đã đồng ý đóng và bỏ những thay đổi chưa ghi được.
    discard: bool,
    /// [`LAST_SAVE`]; test đặt giá trị khác để không phụ thuộc tốc độ máy.
    last_save: Duration,
    /// Phiên bản thư viện đã đối chiếu với cài đặt.
    library_seen: u64,
    startup_scan: StartupScan,
    /// Đã từng có danh sách thiết bị.
    devices_listed: bool,
    /// Đang chặn lệnh Phát từ ngoài: giá trị đã gửi player lần gần nhất.
    remote_held: bool,
    /// Số lần từ chối đã xử lý, và lúc của lần gần nhất.
    refusals_seen: u64,
    refused_at: Option<Instant>,
    /// Có ứng dụng khác đang chiếm toàn màn hình không.
    fullscreen: fn() -> bool,
    smtc: Option<Smtc>,
    power: Option<PowerWatch>,
    inbox: Inbox,
    /// Nhóm file từ ngoài đã mở thành danh sách gần nhất.
    opened_group: Option<u64>,
    /// HWND của cửa sổ này.
    window: Option<isize>,
    /// Cửa sổ lớn hay mini player.
    shape: Shape,
}

impl TMediaApp {
    fn new(startup: Startup, backends: Backends) -> Self {
        let Startup {
            claim,
            settings,
            settings_path,
            not_saving,
            session,
            session_files,
            library_path,
            playlists_dir,
            inbox,
        } = startup;
        let locked = claim.is_none().then(|| LISTS_LOCKED.to_string());
        let shelf = Shelf::open(playlists_dir, locked, Probe::real());
        let device_id = settings.output_device_id.clone();
        let config = device_id
            .as_deref()
            .map_or(OutputConfig::default(), |id| settings.profile(id).config());
        let player = Player::new(
            backends,
            slider_to_gain(settings.volume),
            device_id.clone(),
            config,
        );
        let saver = session::Saver::spawn(session_files, &session, player.status_reader());
        let mut loader = DeviceLoader::default();
        loader.refresh();
        let covers_dir = covers::dir_beside(&library_path);
        let library = LibraryHandle::spawn(
            library_path,
            settings.library_folders.clone(),
            Access::real(),
        );
        let mut ui = UiState::new(settings.volume);
        ui.library = LibraryView::new(covers_dir.clone(), settings.library_as_list);
        let mut app = Self {
            claim,
            not_saving,
            to_save: None,
            session: Some(session.session),
            saver,
            library,
            covers_dir,
            shelf,
            was_focused: true,
            closing: false,
            discard: false,
            last_save: LAST_SAVE,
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
            export: None,
            scans: VecDeque::new(),
            notice: None,
            was_device_lost: false,
            sent: (device_id, config),
            dop_test: None,
            about: None,
            tone: None,
            devices_listed: false,
            // Như player lúc mới tạo.
            remote_held: true,
            refusals_seen: 0,
            refused_at: None,
            fullscreen: fullscreen_app,
            smtc: None,
            power: None,
            inbox,
            opened_group: None,
            window: None,
            shape: Shape::default(),
        };
        app.notice = app.notice.or(session.notice);
        app
    }

    /// Hiện TMedia trong bảng điều khiển nhạc của Windows. Không được thì thôi.
    fn start_smtc(&mut self, window: isize, ctx: egui::Context) {
        let links = Links {
            status: self.player.status_reader(),
            library: self.library.state_reader(),
            covers: self.covers_dir.clone(),
            remote: self.player.remote(),
            wake: move || ctx.request_repaint(),
        };
        self.smtc = Smtc::spawn(window, links);
    }

    /// Báo player khi điều kiện nhận lệnh Phát từ ngoài đổi. Cùng điều kiện với phím Space, và phải
    /// đã biết có những thiết bị nào.
    fn sync_remote(&mut self) {
        let held = !(self.devices_listed && self.autoplay());
        if held != self.remote_held {
            self.remote_held = held;
            self.player.send(Command::HoldRemote(held));
        }
    }

    /// Lệnh Phát từ ngoài bị từ chối: hiện cửa sổ để người dùng thấy lời nhắc và bấm Phát ở đó.
    fn show_refusal(&mut self, ctx: &egui::Context, now: Instant) {
        let refusals = self.player.status().refusals;
        if refusals == self.refusals_seen {
            return;
        }
        self.refusals_seen = refusals;
        let last = self.refused_at.replace(now);
        if last.is_some_and(|t| now.duration_since(t) < REFUSAL_GAP) {
            return;
        }
        if (self.fullscreen)() {
            let blink = egui::UserAttentionType::Informational;
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(blink));
            return;
        }
        if ctx.input(|i| i.viewport().minimized) == Some(true) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn save_settings(&self) {
        if let Some(path) = &self.settings_path {
            let _ = self.settings.save(path);
        }
    }

    /// Lưu âm lượng khi thanh trượt đã đứng yên, để app bị tắt ngang thì lần sau không quay về
    /// mức to hơn. Trả thời gian còn phải chờ.
    fn save_later(&mut self, now: Instant) -> Option<Duration> {
        let wait = SAVE_DELAY.saturating_sub(now.duration_since(self.to_save?));
        if wait.is_zero() {
            self.to_save = None;
            self.save_settings();
        }
        (!wait.is_zero()).then_some(wait)
    }

    /// Ghi nốt cài đặt, playlist và phiên, rồi nhường quyền ghi cho cửa sổ mở sau.
    fn close(&mut self) {
        // Trước khi nhường quyền ghi: file chưa nhận thì tiến trình gửi tự mở cửa sổ mới.
        self.inbox.close();
        // Đang chờ callback thì chỉ chờ player, có giới hạn; player đóng sau.
        self.power = None;
        // Bảng của Windows gắn với cửa sổ sắp bị huỷ.
        self.smtc = None;
        self.save_settings();
        self.shelf.close();
        self.saver = None;
        self.settings_path = None;
        self.claim = None;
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

    fn dop_dialog(&mut self, ctx: &egui::Context, device_free: bool) {
        let Some(test) = &mut self.dop_test else {
            return;
        };
        if device_free && test.released() {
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
                if !device_free {
                    self.player.send(Command::Stop);
                }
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
    fn scan(&mut self, inputs: Vec<PathBuf>, dest: Dest, origin: Origin) {
        self.scan_since(inputs, dest, origin, self.player.sleeps());
    }

    /// `sleeps`: [`Player::sleeps`] lúc người dùng yêu cầu.
    fn scan_since(&mut self, inputs: Vec<PathBuf>, dest: Dest, origin: Origin, sleeps: u64) {
        self.notice = None;
        match dest {
            Dest::Replace { .. } => self.drop_player_scans(),
            // Phần tới trước của cùng lần chọn thì phải giữ.
            Dest::Outside(_) => self.scans.retain(|(d, ..)| d.is_playlist() || *d == dest),
            _ => {}
        }
        match Scan::spawn(inputs, origin) {
            Ok(s) => self.scans.push_back((dest, s, sleeps)),
            Err(e) => self.notice = Some(format!("Không quét được: {e}")),
        }
    }

    /// Nhận file mở từ Explorer, dòng lệnh và tiến trình khác. Chạy cả khi cửa sổ thu nhỏ.
    fn take_outside(&mut self, ctx: &egui::Context, now: Instant) {
        if self.inbox.take_raise() {
            self.raise(ctx);
        }
        for d in self.inbox.collect(now) {
            let paths: Vec<PathBuf> = d.paths.into_iter().filter(|p| !is_own_exe(p)).collect();
            if !paths.is_empty() {
                let sleeps = d.sleeps.unwrap_or(u64::MAX);
                self.scan_since(paths, Dest::Outside(d.group), Origin::Outside, sleeps);
            }
        }
        if let Some(wait) = self.inbox.wait(now) {
            ctx.request_repaint_after(wait);
        }
    }

    /// Đưa cửa sổ lên trước. Tiến trình gửi file đã nhường quyền đó cho app này.
    fn raise(&self, ctx: &egui::Context) {
        if let Some(window) = self.window {
            raise_window(window);
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// Những việc phải chạy cả khi cửa sổ thu nhỏ: danh sách thiết bị, file từ ngoài, kết quả quét.
    fn pump(&mut self, ctx: &egui::Context) {
        self.take_outside(ctx, Instant::now());
        if let Some(r) = self.loader.poll() {
            self.on_devices(r);
        }
        self.poll_scans();
        self.sync_remote();
        if !self.scans.is_empty() || !self.devices_ready {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// Bỏ các lần quét dành cho danh sách đang phát, vì người dùng vừa chọn danh sách khác. Bài
    /// đang thêm vào playlist thì vẫn phải tới nơi.
    fn drop_player_scans(&mut self) {
        self.scans.retain(|(dest, ..)| dest.is_playlist());
    }

    /// Người dùng bấm "Huỷ quét": bỏ hết, và nói rõ playlist nào chưa nhận được bài.
    fn cancel_scans(&mut self) {
        let mut names: Vec<String> = Vec::new();
        let mut parts = Vec::new();
        for (dest, ..) in self.scans.drain(..) {
            if dest == Dest::NewPlaylist && parts.is_empty() {
                parts.push("file M3U chưa được nhập thành playlist".to_string());
            }
            if let Dest::Playlist(id) = dest
                && let Some(p) = self.shelf.lists().get(id)
            {
                let name = format!("\"{}\"", p.name);
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        if !names.is_empty() {
            parts.push(format!(
                "các file vừa thả chưa được thêm vào playlist {}",
                names.join(", ")
            ));
        }
        if !parts.is_empty() {
            self.notice = Some(format!("Đã huỷ quét: {}.", parts.join("; ")));
        }
    }

    /// Lần quét kế tiếp đã xong. Playlist và danh sách đang phát mỗi bên giữ thứ tự riêng, không
    /// chờ nhau; playlist cũng không phải chờ danh sách thiết bị.
    fn next_found(&mut self) -> Option<(Dest, Found, u64)> {
        for playlist in [true, false] {
            if !playlist && !self.devices_ready {
                continue;
            }
            let mut scans = self.scans.iter();
            if let Some(i) = scans.position(|(d, ..)| d.is_playlist() == playlist)
                && let Some(found) = self.scans[i].1.poll()
            {
                let scan = self.scans.remove(i);
                return scan.map(|(dest, _, sleeps)| (dest, found, sleeps));
            }
        }
        None
    }

    /// Dùng các lần quét đã xong, theo thứ tự người dùng yêu cầu.
    fn poll_scans(&mut self) {
        while let Some((dest, mut found, sleeps)) = self.next_found() {
            if dest.is_playlist() && !found.lists.is_empty() {
                self.import(found);
                continue;
            }
            if let Some(n) = scan_notice(&found) {
                self.notice = Some(n);
            }
            let paths = found.playable();
            if paths.is_empty() {
                continue;
            }
            // Máy đã ngủ từ lúc người dùng yêu cầu thì thôi tự phát.
            let slept = sleeps != self.player.sleeps();
            let autoplay = self.autoplay() && !slept;
            if dest == Dest::NewPlaylist {
                self.notice = Some(NO_PLAYLIST_SHOWN.to_string());
                continue;
            }
            if let Dest::Playlist(id) = dest {
                if self.shelf.lists().get(id).is_none() {
                    let n = paths.len();
                    self.notice = Some(format!(
                        "Playlist đã bị xoá trong lúc quét: {n} bài vừa thả chưa được thêm vào đâu."
                    ));
                    continue;
                }
                let lib = self.library.state().library;
                let songs = paths.iter().map(|p| Song::find(&lib, p)).collect();
                self.edit_playlist(PlaylistCmd::Add(id, songs));
                continue;
            }
            self.player.send(match dest {
                Dest::Append | Dest::Playlist(_) | Dest::NewPlaylist => {
                    Command::Enqueue { paths, autoplay }
                }
                Dest::Replace { start } => Command::Open {
                    paths,
                    start,
                    autoplay,
                },
                Dest::Outside(g) if self.opened_group == Some(g) => Command::JoinOutside(paths),
                Dest::Outside(g) => {
                    self.opened_group = Some(g);
                    Command::OpenOutside {
                        paths,
                        autoplay,
                        slept,
                    }
                }
            });
        }
    }

    /// Mỗi file M3U thành một playlist mới. Bài không tìm thấy file vẫn được giữ, hiện mờ.
    fn import(&mut self, found: Found) {
        if let Some(why) = self.shelf.locked() {
            self.notice = Some(why.to_string());
            return;
        }
        let mut notes = Vec::new();
        let songs: usize = found.lists.iter().map(|l| l.items.len()).sum();
        let lib = self.library.state().library;
        for list in &found.lists {
            // Còn trong thư viện thì lấy thẻ của thư viện, chính xác hơn dòng #EXTINF.
            let songs = list.items.iter().map(|i| fresh(&lib, &i.song)).collect();
            let name = list.name.clone();
            self.edit_playlist(PlaylistCmd::Create { name, songs });
        }
        let made = self.ui.playlists.selected;
        let name = made.and_then(|id| self.shelf.lists().get(id));
        notes.push(match (found.lists.len(), name) {
            (1, Some(p)) => format!("Đã nhập {songs} bài thành playlist \"{}\"", p.name),
            (n, _) => format!("Đã nhập {songs} bài thành {n} playlist"),
        });
        notes.extend(scan_notes(&found));
        self.notice = Some(notes.join(". "));
    }

    /// Mở hộp chọn chỗ lưu file .m3u8. Cửa sổ thứ hai cũng xuất được.
    fn export(&mut self, id: PlaylistId, absolute: bool) {
        if self.export.is_some() || self.dialog.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let Some(export) = self.export_of(id, absolute, rx) else {
            return;
        };
        let file = export::file_name(&export.name);
        let spawned = thread::Builder::new()
            .name("tmedia-save-dialog".into())
            .spawn(move || {
                let d = rfd::FileDialog::new().set_title("Xuất playlist");
                let d = d.add_filter("Playlist M3U8", &["m3u8"]);
                let _ = tx.send(d.set_file_name(file).save_file());
            });
        if spawned.is_ok() {
            self.notice = None;
            self.export = Some(export);
        }
    }

    fn export_of(
        &self,
        id: PlaylistId,
        absolute: bool,
        picked: mpsc::Receiver<Option<PathBuf>>,
    ) -> Option<Export> {
        let p = self.shelf.lists().get(id)?;
        let lib = self.library.state().library;
        Some(Export {
            name: p.name.clone(),
            songs: p.entries.iter().map(|e| fresh(&lib, &e.song)).collect(),
            absolute,
            step: ExportStep::Picking(picked),
        })
    }

    /// `picked`: chỗ người dùng chọn trong hộp thoại. Hộp thoại chỉ hỏi ghi đè với đúng tên nó
    /// trả về, nên khi phải đổi đuôi thì app tự hỏi.
    fn export_to(&mut self, picked: PathBuf) {
        let path = export::with_ext(picked.clone());
        let replace = path == picked;
        self.write_export(path, replace);
    }

    fn write_export(&mut self, path: PathBuf, replace: bool) {
        let Some(e) = &mut self.export else { return };
        let (tx, rx) = mpsc::channel();
        let (name, songs) = (e.name.clone(), e.songs.clone());
        let (to, absolute) = (path.clone(), e.absolute);
        // Chỗ người dùng chọn có thể là ổ mạng: không ghi ở luồng giao diện.
        let spawned = thread::Builder::new()
            .name("tmedia-export".into())
            .spawn(move || {
                let dir = to.parent().filter(|_| !absolute);
                let (text, report) = export::render(&name, &songs, dir);
                let _ = tx.send(export::save(&to, &text, replace).map(|()| report));
            });
        match spawned {
            Ok(_) => e.step = ExportStep::Writing(path, rx),
            Err(e) => {
                self.export = None;
                self.notice = Some(format!("Không xuất được: {e}"));
            }
        }
    }

    fn poll_export(&mut self) {
        let Some(e) = &mut self.export else { return };
        match &e.step {
            ExportStep::Asking(_) => {}
            ExportStep::Picking(rx) => match rx.try_recv() {
                Ok(Some(path)) => self.export_to(path),
                Err(mpsc::TryRecvError::Empty) => {}
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => self.export = None,
            },
            ExportStep::Writing(path, rx) => {
                let died = || SaveError::Io(std::io::Error::other("luồng ghi dừng bất ngờ"));
                let result = match rx.try_recv() {
                    Ok(r) => r,
                    Err(mpsc::TryRecvError::Empty) => return,
                    Err(mpsc::TryRecvError::Disconnected) => Err(died()),
                };
                let path = path.clone();
                match result {
                    Err(SaveError::Exists) => {
                        e.step = ExportStep::Asking(path);
                        return;
                    }
                    Err(SaveError::Io(e)) => {
                        self.notice = Some(format!("Không xuất được ra {}: {e}", path.display()));
                    }
                    Ok(report) => self.notice = Some(export_notice(&path, report)),
                }
                self.export = None;
            }
        }
    }

    fn asks_export(&self) -> bool {
        let step = self.export.as_ref().map(|e| &e.step);
        matches!(step, Some(ExportStep::Asking(_)))
    }

    fn is_exporting(&self) -> bool {
        let step = self.export.as_ref().map(|e| &e.step);
        matches!(step, Some(ExportStep::Writing(..)))
    }

    /// Hỏi trước khi ghi đè một file mà hộp thoại của Windows chưa hỏi.
    fn export_dialog(&mut self, ctx: &egui::Context) {
        let step = self.export.as_ref().map(|e| &e.step);
        let Some(ExportStep::Asking(path)) = step else {
            return;
        };
        let path = path.clone();
        let modal = egui::Modal::new(egui::Id::unique("ghi-de-m3u8")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Ghi đè file có sẵn?");
            ui.label(path.display().to_string());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let yes = ui.button("Ghi đè").clicked();
                (yes, ui.button("Không ghi").clicked())
            })
            .inner
        });
        let (yes, no) = modal.inner;
        if yes {
            self.write_export(path, true);
        } else if no || modal.should_close() {
            self.export = None;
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
        if self.dialog.is_some() || self.export.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("tmedia-open-dialog".into())
            .spawn(move || {
                let d = rfd::FileDialog::new().set_title(match (folder, target) {
                    (_, PickFor::Library) => "Thêm thư mục vào thư viện",
                    (_, PickFor::Import) => "Nhập playlist M3U",
                    (false, PickFor::Open) => "Mở file nhạc",
                    (false, PickFor::Add) => "Thêm file nhạc",
                    (true, PickFor::Open) => "Mở thư mục nhạc",
                    (true, PickFor::Add) => "Thêm thư mục nhạc",
                });
                let _ = tx.send(if folder {
                    d.pick_folders()
                } else if target == PickFor::Import {
                    d.add_filter("Playlist M3U", m3u::EXTS).pick_files()
                } else {
                    let all = [AUDIO_EXTS, m3u::EXTS].concat();
                    d.add_filter("Nhạc và playlist M3U", &all)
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
                self.devices_listed = true;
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
        // Tới player trước mọi bài sắp mở: file trên dòng lệnh thay danh sách cũ, và danh sách đó
        // còn lấy lại được.
        if let Some(s) = self.session.take() {
            self.player.send(Command::RestoreSession(Box::new(s)));
        }
    }

    /// Sửa playlist, chọn playlist vừa tạo hay vừa lấy lại, và báo khi kết quả nằm ở thẻ khác.
    fn edit_playlist(&mut self, cmd: PlaylistCmd) {
        if let Some(why) = self.shelf.locked() {
            self.notice = Some(why.to_string());
            return;
        }
        let shows = matches!(
            cmd,
            PlaylistCmd::Create { .. } | PlaylistCmd::Duplicate(_) | PlaylistCmd::Undo(_)
        );
        let done = match &cmd {
            PlaylistCmd::Create { .. } => Some("Đã tạo playlist".to_string()),
            PlaylistCmd::Add(_, songs) => Some(format!("Đã thêm {} bài vào", songs.len())),
            _ => None,
        };
        let Some(id) = self.shelf.apply(cmd) else {
            return;
        };
        if shows {
            self.ui.playlists.selected = Some(id);
        }
        if self.ui.tab != Tab::Playlists
            && let (Some(done), Some(p)) = (done, self.shelf.lists().get(id))
        {
            self.notice = Some(format!("{done} \"{}\".", p.name));
        }
    }

    /// Thả file vào thẻ Playlist: thêm vào playlist đang xem, còn file M3U thì thành playlist mới.
    fn drop_on_playlist(&mut self, paths: Vec<PathBuf>) {
        let shown = self.ui.playlists.selected;
        let shown = shown.filter(|id| self.shelf.lists().get(*id).is_some());
        // Thả lẫn cả hai thì quét xong mới biết là nhập hay thêm.
        let import = paths.iter().any(|p| is_m3u(p));
        let all = paths.iter().all(|p| is_m3u(p));
        let dest = shown.filter(|_| !all).map(Dest::Playlist);
        self.notice = match (self.shelf.locked(), dest) {
            (Some(why), _) => Some(why.to_string()),
            (None, Some(dest)) => return self.scan(paths, dest, Origin::Drop),
            (None, None) if import => return self.scan(paths, Dest::NewPlaylist, Origin::Drop),
            (None, None) => Some(NO_PLAYLIST_SHOWN.to_string()),
        };
    }

    /// Gọi khi cửa sổ sắp đóng: có được đóng luôn không. Playlist chưa ghi xong thì chờ một chút.
    fn may_close(&mut self) -> bool {
        if self.discard {
            return true;
        }
        let until = Instant::now() + self.last_save;
        while (self.is_adding() || self.is_exporting()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
            self.poll_scans();
            self.poll_export();
        }
        if !self.shelf.is_saved() {
            self.shelf.retry();
            let left = until.saturating_duration_since(Instant::now());
            self.shelf.wait_saved(left);
        }
        self.closing = !self.is_settled();
        !self.closing
    }

    /// Còn file vừa thả vào playlist chưa quét xong.
    fn is_adding(&self) -> bool {
        let mut scans = self.scans.iter();
        scans.any(|(dest, ..)| dest.is_playlist())
    }

    /// Mọi thay đổi của playlist đã nằm trên đĩa, và không đang xuất dở.
    fn is_settled(&self) -> bool {
        self.shelf.is_saved() && !self.is_adding() && !self.is_exporting()
    }

    /// Hộp hiện khi muốn đóng app mà còn thay đổi chưa ghi được.
    fn closing_dialog(&mut self, ctx: &egui::Context) {
        if !self.closing {
            return;
        }
        if self.is_settled() {
            self.closing = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let error = self.shelf.view().error;
        let modal = egui::Modal::new(egui::Id::unique("chua-luu-playlist")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Playlist chưa được lưu");
            match &error {
                Some(e) => ui.colored_label(crate::ui::WARN, e),
                None => {
                    ui.horizontal(|ui| (ui.spinner(), ui.label("Đang lưu…")).1)
                        .inner
                }
            };
            ui.label("Đóng lúc này thì các thay đổi chưa lưu sẽ mất.");
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let retry = egui::Button::new("Thử lại");
                if ui.add_enabled(error.is_some(), retry).clicked() {
                    self.shelf.retry();
                }
                let discard = ui.button("Đóng và bỏ thay đổi").clicked();
                (discard, ui.button("Không đóng").clicked())
            })
            .inner
        });
        let (discard, stay) = modal.inner;
        if discard {
            self.discard = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if discard || stay || modal.should_close() {
            self.closing = false;
        }
    }

    /// Có hộp hỏi đang chờ người dùng.
    fn is_asking(&self) -> bool {
        self.dop_test.is_some()
            || self.about.is_some()
            || self.closing
            || self.asks_export()
            || self.ui.queue.is_asking()
            || self.ui.library.is_asking()
            || self.ui.playlists.is_asking()
    }

    /// Đang chọn file hay đang xuất cũng không: việc đó có thể kết thúc bằng một hộp hỏi.
    fn can_mini(&self) -> bool {
        !self.is_asking() && self.dialog.is_none() && self.export.is_none()
    }

    /// Đổi giữa cửa sổ lớn và mini player. Không đụng tới player.
    fn show_mini(&mut self, ctx: &egui::Context, on: bool) {
        if !on {
            self.shape.to_large(ctx);
        } else if self.can_mini() {
            // Lưu ngay: app bị tắt ngang khi đang ở mini thì lần sau cửa sổ lớn vẫn đúng cỡ.
            self.save_settings();
            let s = &self.settings;
            let size = egui::vec2(s.window_width, s.window_height);
            self.shape.to_mini(ctx, self.window, size);
        }
    }

    /// Việc phải chạy cả khi cửa sổ thu nhỏ.
    fn tick(&mut self, ctx: &egui::Context) {
        if let Some(wait) = self.save_later(Instant::now()) {
            ctx.request_repaint_after(wait);
        }
        self.show_refusal(ctx, Instant::now());
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.may_close() {
                // Từ đây không nhận gì nữa: file nhận lúc này sẽ mất theo cửa sổ.
                self.inbox.close();
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                // Đang thu nhỏ thì hộp hỏi không hiện ra được.
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
            }
        }
        self.pump(ctx);
    }

    fn handle(&mut self, action: UiAction) {
        match action {
            UiAction::About => self.about = Some(About::default()),
            // Cần `Context`, nên `draw` đã xử lý.
            UiAction::Mini(_) => {}
            UiAction::Player(cmd) => self.player.send(cmd),
            UiAction::Pick { folder, add } => {
                self.pick(folder, if add { PickFor::Add } else { PickFor::Open });
            }
            UiAction::PickLibraryFolder => self.pick(true, PickFor::Library),
            UiAction::Library(cmd) => self.library.send(cmd),
            UiAction::PlayPaths { paths, start } => {
                if self.library_can_play() {
                    // Lần mở thư mục đang chờ không được ghi đè lựa chọn mới hơn này.
                    self.drop_player_scans();
                    self.notice = None;
                    let autoplay = self.autoplay();
                    self.player.send(Command::Open {
                        paths,
                        start,
                        autoplay,
                    });
                }
            }
            UiAction::AddPaths(paths) => {
                if self.library_can_play() {
                    // Đi cùng đường với các lần thêm khác để giữ đúng thứ tự người dùng bấm.
                    self.scan(paths, Dest::Append, Origin::App);
                }
            }
            UiAction::Playlist(cmd) => self.edit_playlist(cmd),
            UiAction::AskNewPlaylist { name, songs } => self.ui.playlists.ask_new(name, songs),
            UiAction::ImportM3u => self.pick(false, PickFor::Import),
            UiAction::ExportM3u { id, absolute } => self.export(id, absolute),
            UiAction::RecheckPlaylist => self.shelf.show(self.ui.playlists.selected, true),
            UiAction::LibraryAsList(on) => {
                self.settings.library_as_list = on;
                self.save_settings();
            }
            UiAction::CancelLibrary => self.library.cancel(),
            UiAction::CancelScan => self.cancel_scans(),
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
                self.to_save = Some(Instant::now());
                self.player.send(Command::SetVolume(slider_to_gain(v)));
            }
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Lưu lúc đóng app, mà lúc đó có thể đang thu nhỏ nên không còn hỏi được nữa.
        if let Some(size) = self.shape.normal_size(&ctx) {
            self.settings.window_width = size.x;
            self.settings.window_height = size.y;
        }
        // Hộp hỏi không vừa mini player.
        if self.is_asking() {
            self.shape.to_large(&ctx);
        }
        let mini = self.shape.is_mini();

        // Space: phát/tạm dừng, trừ khi đang gõ trong ô nhập chữ; bỏ qua lặp khi giữ phím.
        // Lấy phím trước để nút đang focus không nhận thêm lần nữa.
        if !ctx.text_edit_focused()
            && ctx.input_mut(|i| crate::ui::take_space_press(&mut i.events))
            && self.autoplay()
            && !self.is_asking()
        {
            self.player.send(Command::TogglePause);
        }

        // Kéo thả file hoặc thư mục: luôn thêm vào cuối danh sách đang phát, hoặc playlist đang xem.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            let files = i.raw.dropped_files.iter();
            files.map(|f| f.path().to_path_buf()).collect()
        });
        // Đang thử DoP thì thiết bị phải để trống cho sin.
        if !dropped.is_empty() && self.dop_test.is_none() {
            if self.ui.tab == Tab::Playlists && !mini {
                self.drop_on_playlist(dropped);
            } else {
                self.scan(dropped, Dest::Append, Origin::Drop);
            }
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
                        let dest = match target {
                            PickFor::Add => Dest::Append,
                            PickFor::Import => Dest::NewPlaylist,
                            _ => Dest::Replace { start: None },
                        };
                        self.scan(paths, dest, Origin::Dialog);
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

        self.pump(&ctx);
        self.poll_export();
        let library = self.library.state();
        self.sync_library_folders(&library);

        self.shelf.poll();
        let focused = ctx.input(|i| i.focused);
        let shown = self.ui.playlists.selected;
        let shown = shown.filter(|_| self.ui.tab == Tab::Playlists);
        // Quay lại cửa sổ: có thể vừa cắm hay rút ổ.
        self.shelf.show(shown, focused && !self.was_focused);
        self.was_focused = focused;
        let save_error = self.saver.as_ref().and_then(|s| s.error());

        let view = UiView {
            status: &status,
            devices: &self.devices,
            devices_loading: self.loader.is_loading(),
            device_list_error: self.device_list_error.as_deref(),
            device_missing: self.device_missing.as_deref(),
            selected_id: self.settings.output_device_id.as_deref(),
            profile: self.profile(),
            scanning: (!self.scans.is_empty())
                .then(|| self.scans.iter().map(|(_, s, _)| s.count()).sum()),
            notice: self.notice.as_deref(),
            not_saving: self.not_saving.as_deref().or(save_error.as_deref()),
            dialog_open: self.dop_test.is_some()
                || self.about.is_some()
                || self.closing
                || self.asks_export(),
            library: &library,
            shelf: self.shelf.view(),
            library_can_play: self.library_can_play(),
            can_mini: self.can_mini(),
        };
        let (actions, height) = if mini {
            let (actions, height) = crate::ui::mini::draw(ui, &mut self.ui, &view);
            (actions, Some(height))
        } else {
            (crate::ui::draw_main(ui, &mut self.ui, &view), None)
        };
        let place = &mut self.settings.mini;
        if self.shape.frame(&ctx, self.window, place, height) {
            self.to_save = Some(Instant::now());
        }
        for a in actions {
            match a {
                UiAction::Mini(on) => self.show_mini(&ctx, on),
                a => self.handle(a),
            }
        }

        self.sync_remote();
        // Đang ở mini thì chờ về cửa sổ lớn đã.
        if self.shape.is_large() {
            self.closing_dialog(&ctx);
            self.export_dialog(&ctx);
        }
        self.dop_dialog(&ctx, device_free(&status));
        if self.about.as_mut().is_some_and(|a| about::draw(&ctx, a)) {
            self.about = None;
        }

        let quiet = self.devices_ready && self.scans.is_empty() && !status.opening;
        if self.startup_scan.due(Instant::now(), quiet) {
            self.library.send(LibraryCmd::StartupScan);
        }

        // Mini chỉ có đồng hồ tính bằng giây: khi đang phát đều thì vẽ thưa hơn.
        let busy = (status.state == PlayState::Playing && !mini)
            || self.loader.is_loading()
            || status.opening
            || self.dialog.is_some()
            || self.export.is_some()
            || self.dop_test.is_some()
            || !self.scans.is_empty()
            || self.closing
            || self.shelf.is_checking()
            || library.progress.is_some()
            || library.covers.is_some();
        ctx.request_repaint_after(Duration::from_millis(if busy { 100 } else { 250 }));
    }
}

impl eframe::App for TMediaApp {
    /// Khác với `ui()`, được gọi cả khi cửa sổ thu nhỏ.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }

    fn on_exit(&mut self) {
        self.close();
    }
}

/// Player không giữ thiết bị và cũng không sắp mở nó. Bài của phiên trước chưa được phát thì không
/// cần `Stop` để thử DoP: lệnh đó làm mất chỗ đang nghe dở.
fn device_free(s: &PlayerStatus) -> bool {
    let resting = s.state == PlayState::Stopped || s.resume.is_some();
    resting && !s.opening && s.negotiated.is_none()
}

/// Bài của playlist kèm thẻ mới nhất trong thư viện; đường dẫn giữ nguyên.
fn fresh(lib: &Library, song: &Song) -> Song {
    let Some(track) = lib.track_at(&song.path) else {
        return song.clone();
    };
    let now = Song::of(track);
    Song {
        path: song.path.clone(),
        ms: now.ms.or(song.ms),
        ..now
    }
}

fn export_notice(path: &Path, r: export::Report) -> String {
    let mut parts = vec![format!("Đã xuất {} bài ra {}", r.written, path.display())];
    if r.elsewhere > 0 {
        parts.push(format!(
            "{} bài nằm ở ổ khác nên ghi đường dẫn đầy đủ",
            r.elsewhere
        ));
    }
    if r.skipped > 0 {
        parts.push(format!(
            "Bỏ {} bài có tên file không ghi được vào M3U8",
            r.skipped
        ));
    }
    parts.join(". ")
}

/// Câu báo sau khi quét để phát hoặc thêm bài; `None` khi không có gì đáng nói.
fn scan_notice(found: &Found) -> Option<String> {
    let mut notes = scan_notes(found);
    let mut items = found.lists.iter().flat_map(|l| &l.items);
    if found.files.is_empty() && found.bad_lists.is_empty() && !items.any(|i| i.found) {
        notes.insert(0, "Không tìm thấy file nhạc nào".to_string());
    }
    (!notes.is_empty()).then(|| notes.join(". "))
}

/// Những điều đáng nói sau khi quét.
fn scan_notes(found: &Found) -> Vec<String> {
    let mut parts = Vec::new();
    let sum = |f: fn(&M3u) -> usize| found.lists.iter().map(f).sum::<usize>();
    for (n, text) in [
        (sum(M3u::missing), "dòng không tìm thấy file"),
        (sum(|l| l.network), "địa chỉ mạng đã bỏ qua"),
        (sum(|l| l.other), "dòng không phải file nhạc đã bỏ qua"),
        (
            found.extra_lists,
            "file M3U đã bỏ qua vì đi kèm file nhạc hoặc thư mục",
        ),
    ] {
        if n > 0 {
            parts.push(format!("{n} {text}"));
        }
    }
    for (path, why) in &found.bad_lists {
        let name = path.file_name().unwrap_or(path.as_os_str());
        parts.push(format!(
            "Không đọc được \"{}\": {why}",
            name.to_string_lossy()
        ));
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
    parts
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

/// HWND của cửa sổ chính.
#[cfg(windows)]
fn main_window(cc: &eframe::CreationContext) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn main_window(_: &eframe::CreationContext) -> Option<isize> {
    None
}

/// Đưa cửa sổ lên trước mà không giả lập phím Alt như winit. Windows không cho thì nhấp nháy ở
/// thanh tác vụ. Chạy ở luồng riêng: các lệnh này có thể chờ chính luồng giao diện.
#[cfg(windows)]
fn raise_window(window: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, IsIconic, SW_RESTORE,
        SetForegroundWindow, ShowWindowAsync,
    };
    let raise = move || {
        let hwnd = window as windows_sys::Win32::Foundation::HWND;
        // SAFETY: handle cửa sổ đã bị huỷ thì các hàm này chỉ báo lỗi.
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindowAsync(hwnd, SW_RESTORE);
            }
            if SetForegroundWindow(hwnd) == 0 {
                let flash = FLASHWINFO {
                    cbSize: size_of::<FLASHWINFO>() as u32,
                    hwnd,
                    dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
                    uCount: 0,
                    dwTimeout: 0,
                };
                FlashWindowEx(&flash);
            }
        }
    };
    let _ = thread::Builder::new()
        .name("tmedia-raise".into())
        .spawn(raise);
}

#[cfg(not(windows))]
fn raise_window(_: isize) {}

/// Đang có trò chơi, phim hay bài thuyết trình toàn màn hình. Không hỏi được thì coi là không.
#[cfg(windows)]
fn fullscreen_app() -> bool {
    use windows_sys::Win32::UI::Shell::{
        QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
        SHQueryUserNotificationState,
    };
    let mut state = 0;
    // SAFETY: `state` là nơi nhận hợp lệ.
    let asked = unsafe { SHQueryUserNotificationState(&mut state) } >= 0;
    let full = [
        QUNS_BUSY,
        QUNS_RUNNING_D3D_FULL_SCREEN,
        QUNS_PRESENTATION_MODE,
    ];
    asked && full.contains(&state)
}

#[cfg(not(windows))]
fn fullscreen_app() -> bool {
    false
}

pub fn run(startup: Startup) -> anyhow::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("TMedia")
        // Kích thước đã lưu có thể nhỏ hơn mức tối thiểu của bản này.
        .with_inner_size([
            startup.settings.window_width.max(MIN_SIZE.x),
            startup.settings.window_height.max(MIN_SIZE.y),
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
            let mut app = TMediaApp::new(startup, Backends::real());
            app.power = PowerWatch::start(app.player.sleep_bell());
            app.window = main_window(cc);
            let wake = cc.egui_ctx.clone();
            let sleeps = app.player.sleeps_reader();
            app.inbox.attach(move || wake.request_repaint(), sleeps);
            if let Some(window) = main_window(cc) {
                app.start_smtc(window, cc.egui_ctx.clone());
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    use crate::engine::decode::DecodeError;
    use crate::engine::output::OutputError;
    use crate::engine::player::{RemoteCmd, Spot};
    use crate::store;
    use egui::ViewportCommand as V;

    /// Thời gian chờ ghi đĩa lúc đóng app, dài hơn hẳn mọi lần ghi.
    const PATIENT: Duration = Duration::from_secs(60);

    /// Chỗ đang nghe dở của phiên trước.
    const AT: Spot = Spot {
        frame: 83 * 44_100 + 7,
        rate: 44_100,
        total: Some(296 * 44_100),
    };

    /// Thư mục dữ liệu và thư mục nhạc của riêng một test. Không file nào phát được và không có
    /// thiết bị nào, nên test không bao giờ ra tiếng.
    struct Desk {
        dir: tempfile::TempDir,
        /// Các file player đã đòi mở.
        opened: Arc<Mutex<Vec<PathBuf>>>,
        /// Đang bật thì mở file nào cũng treo.
        stall: Arc<AtomicBool>,
    }

    impl Desk {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            fs::create_dir(dir.path().join("data")).expect("mkdir");
            for name in ["a.flac", "b.flac", "c.flac", "y.flac", "z.flac"] {
                fs::write(dir.path().join(name), "không phải nhạc").expect("ghi");
            }
            Self {
                dir,
                opened: Arc::default(),
                stall: Arc::default(),
            }
        }

        fn paths(&self) -> AppPaths {
            AppPaths {
                portable: true,
                fallback: false,
                exe_dir: self.dir.path().into(),
                data_dir: self.dir.path().join("data"),
            }
        }

        fn music(&self, names: &[&str]) -> Vec<PathBuf> {
            names.iter().map(|n| self.dir.path().join(n)).collect()
        }

        /// Phiên trước: ba bài đang trộn, nghe dở `b.flac`.
        fn save_session(&self) {
            let files = self.paths().session_files();
            let session = serde_json::json!({
                "version": 1, "list": 3, "repeat": "all", "previous": null, "spot": null,
                "queue": {
                    "paths": self.music(&["a.flac", "b.flac", "c.flac"]),
                    "order": [2, 1, 0],
                    "cursor": {"at": 0},
                },
            });
            let place = serde_json::json!({
                "list": 3, "cursor": {"at": 1},
                "spot": {"frame": AT.frame, "rate": AT.rate, "total": AT.total},
            });
            fs::write(files.session, session.to_string()).expect("ghi");
            fs::write(files.place, place.to_string()).expect("ghi");
        }

        fn save_settings(&self, edit: impl FnOnce(&mut Settings)) {
            let mut s = Settings::default();
            edit(&mut s);
            s.save(&self.paths().settings_file()).expect("ghi");
        }

        fn settings(&self) -> Settings {
            Settings::load(&self.paths().settings_file()).expect("đọc")
        }

        /// Nội dung các file mà app ghi lại.
        fn saved(&self) -> Vec<(&'static str, Option<Vec<u8>>)> {
            ["settings.json", "session.json", "session-pos.json"]
                .map(|n| (n, fs::read(self.paths().data_dir.join(n)).ok()))
                .into()
        }

        fn opened(&self) -> Vec<PathBuf> {
            self.opened.lock().expect("khoá").clone()
        }

        fn backends(&self) -> Backends {
            let (opened, stall) = (self.opened.clone(), self.stall.clone());
            let open = Arc::new(move |p: &Path| {
                opened.lock().expect("khoá").push(p.to_path_buf());
                while stall.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(DecodeError::Corrupt("file giả".into()))
            });
            Backends {
                open_source: open.clone(),
                open_dop_source: open,
                open_output: Box::new(|_, _, _| Err(OutputError::DeviceLost)),
            }
        }

        fn entry(&self, files: &[&str]) -> Entry {
            Entry {
                claim: store::claim(&self.paths().lock_file(), Duration::from_millis(500)),
                inbox: Inbox::local(self.music(files)),
            }
        }

        /// Mở app như `main`, `files` là dòng lệnh. Danh sách thiết bị do test đưa vào.
        fn launch(&self, files: &[&str]) -> TMediaApp {
            let startup = Startup::read(&self.paths(), self.entry(files));
            let mut app = TMediaApp::new(startup, self.backends());
            app.loader = DeviceLoader::default();
            // Ổ đĩa của máy chạy test có thể rất chậm.
            app.last_save = PATIENT;
            *app.shelf.last_write() = PATIENT;
            if let Some(s) = &mut app.saver {
                s.last_write = PATIENT;
            }
            app
        }
    }

    impl Drop for Desk {
        fn drop(&mut self) {
            self.stall.store(false, Ordering::SeqCst);
            // Luồng thư viện nhả `library.db` sau khi app đóng một lát.
            for _ in 0..500 {
                if fs::remove_dir_all(self.dir.path()).is_ok() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Đóng cửa sổ như eframe.
    fn exit(mut app: TMediaApp) {
        eframe::App::on_exit(&mut app);
    }

    /// Vẽ từng khung hình tới khi `done`, trả trạng thái lúc đó.
    fn run_until(app: &mut TMediaApp, done: impl Fn(&PlayerStatus) -> bool) -> PlayerStatus {
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
            out.textures_delta.clear();
            let s = app.player.status();
            if done(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "quá lâu: {s:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn names(s: &PlayerStatus) -> Vec<String> {
        let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
        let items = s.queue.items.iter();
        items.filter_map(|x| name(&x.path)).collect()
    }

    fn dac() -> DeviceInfo {
        DeviceInfo {
            id: "dac".into(),
            name: "DAC".into(),
            is_default: false,
        }
    }

    #[test]
    fn opening_and_closing_again_and_again_keeps_every_byte() {
        let desk = Desk::new();
        desk.save_session();
        desk.save_settings(|s| {
            s.volume = 0.2;
            s.edit_profile("dac", "DAC", |p| p.confirm(128));
        });
        let before = desk.saved();
        exit(desk.launch(&[]));
        assert_eq!(desk.saved(), before, "đóng khi chưa kịp dựng lại phiên");
        for _ in 0..3 {
            let mut app = desk.launch(&[]);
            app.on_devices(Ok(vec![]));
            let s = run_until(&mut app, |s| s.restored);
            assert_eq!(names(&s), ["a.flac", "b.flac", "c.flac"]);
            assert_eq!(s.path, Some(desk.dir.path().join("b.flac")));
            assert_eq!((s.state, s.resume), (PlayState::Paused, Some(AT)));
            assert!(s.queue.shuffle && !s.queue.can_restore);
            assert_eq!(app.not_saving, None);
            exit(app);
            assert_eq!(desk.saved(), before);
        }
        assert_eq!(
            desk.opened(),
            [""; 0].map(PathBuf::from),
            "không mở file nào"
        );
    }

    /// Dù DAC có cắm hay không, DoP bật hay tắt, thêm bài hay đổi cấu hình: mở lại app thì im.
    #[test]
    fn a_restored_session_never_plays_by_itself() {
        for (connected, dop) in [(true, true), (true, false), (false, true)] {
            let desk = Desk::new();
            desk.save_session();
            desk.save_settings(|s| {
                (s.output_device_id, s.output_device_name) =
                    (Some("dac".into()), Some("DAC".into()));
                s.edit_profile("dac", "DAC", |p| {
                    p.confirm(64);
                    p.set_exclusive(true);
                    p.set_dop(dop);
                });
            });
            let mut app = desk.launch(&[]);
            app.on_devices(Ok(if connected { vec![dac()] } else { vec![] }));
            let s = run_until(&mut app, |s| s.restored);
            assert_eq!(s.awaiting_play, dop, "còn lời nhắc vặn nhỏ");
            assert_eq!(s.volume, if dop { 1.0 } else { 0.25 });

            app.handle(UiAction::AddPaths(desk.music(&["z.flac"])));
            run_until(&mut app, |s| s.queue.items.len() == 4);
            app.handle(UiAction::Exclusive(false));
            app.handle(UiAction::SelectDevice(None));
            let s = run_until(&mut app, |s| s.device_id.is_none());
            assert_eq!((s.state, s.resume), (PlayState::Paused, Some(AT)));
            assert_eq!(s.volume, 0.25);
            exit(app);
            assert_eq!(desk.opened(), desk.music(&[]), "không mở file nào");
        }
    }

    #[test]
    fn a_file_on_the_command_line_replaces_the_session_but_keeps_it_restorable() {
        let desk = Desk::new();
        desk.save_session();
        desk.stall.store(true, Ordering::SeqCst);
        let given = ["z.flac", "y.flac", "c.flac", "a.flac", "b.flac"];
        let mut app = desk.launch(&given);
        app.on_devices(Ok(vec![]));
        let s = run_until(&mut app, |s| s.opening);
        assert_eq!(names(&s), given);
        assert_eq!(s.state, PlayState::Playing);
        let first = Some(desk.dir.path().join("z.flac"));
        assert_eq!(s.path, first, "file đầu tiên, dù đang trộn");
        assert!(s.queue.shuffle && s.queue.can_restore);
        exit(app);

        // Đóng rồi mở lại: danh sách mới, và danh sách cũ hơn vẫn lấy lại được.
        let mut app = desk.launch(&[]);
        app.on_devices(Ok(vec![]));
        let s = run_until(&mut app, |s| s.restored);
        assert_eq!(names(&s), given);
        assert_eq!((s.state, s.path), (PlayState::Paused, first));
        app.handle(UiAction::Player(Command::RestoreQueue));
        let s = run_until(&mut app, |s| s.queue.items.len() == 3);
        assert_eq!(s.path, Some(desk.dir.path().join("b.flac")), "bài bị ngắt");
        assert_eq!((s.state, s.resume), (PlayState::Paused, Some(Spot::START)));
        assert_eq!(
            desk.opened(),
            desk.music(&["z.flac"]),
            "chỉ file trên dòng lệnh"
        );
        desk.stall.store(false, Ordering::SeqCst);
        exit(app);
    }

    #[test]
    fn the_second_window_saves_nothing() {
        let desk = Desk::new();
        desk.save_session();
        desk.save_settings(|s| {
            s.volume = 0.2;
            s.edit_profile("dac", "DAC", |p| p.confirm(128));
        });
        let before = desk.saved();
        let mut first = desk.launch(&[]);
        first.on_devices(Ok(vec![]));
        run_until(&mut first, |s| s.restored);

        let mut second = desk.launch(&[]);
        assert_eq!(second.not_saving.as_deref(), Some(SECOND_WINDOW));
        assert_eq!(second.settings.volume, 0.2, "vẫn dùng cài đặt đã lưu");
        second.on_devices(Ok(vec![dac()]));
        let s = run_until(&mut second, |s| s.restored);
        assert_eq!(names(&s), [""; 0], "không lấy phiên của cửa sổ kia");
        // Mọi thứ thường làm app ghi cài đặt hoặc phiên.
        second.handle(UiAction::Volume(1.0));
        assert_eq!(second.save_later(Instant::now() + SAVE_DELAY), None);
        second.handle(UiAction::SelectDevice(Some(dac())));
        second.handle(UiAction::Exclusive(true));
        second.handle(UiAction::LibraryAsList(true));
        second.handle(UiAction::AddPaths(desk.music(&["z.flac"])));
        run_until(&mut second, |s| s.queue.items.len() == 1);
        exit(second);
        assert_eq!(desk.saved(), before);

        exit(first);
        assert_eq!(desk.saved(), before);
        let third = desk.launch(&[]);
        assert_eq!(
            third.not_saving, None,
            "cửa sổ kia đóng rồi thì lưu bình thường"
        );
        exit(third);
    }

    /// Nâng cấp: file do chính mã v0.1.0 ghi ra (`Settings::save` ở tag `v0.1.0`).
    #[test]
    fn upgrading_from_0_1_0_keeps_device_volume_and_dop() {
        const OLD: &str = include_str!("fixtures/settings-v0.1.0.json");
        let id = "{0.0.0.00000000}.{6f1c2a34-5b6d-4e7f-8a9b-0c1d2e3f4a5b}";
        let other = "{0.0.0.00000000}.{11111111-2222-3333-4444-555555555555}";
        let check = |s: &Settings, id: &str, name: &str| {
            assert_eq!((s.window_width, s.window_height), (1280.0, 720.5));
            assert_eq!(s.volume, 0.35);
            assert_eq!(s.output_device_id.as_deref(), Some(id));
            assert_eq!(s.output_device_name.as_deref(), Some(name));
            let dac = s.profile(id);
            assert!(dac.exclusive && dac.dop && dac.dop_allowed());
            assert_eq!((dac.dop_max, dac.dop_confirmed), (128, 128));
            let second = s.profile(other);
            assert!(second.exclusive && !second.dop && !second.dop_allowed());
            assert_eq!(s.device_profiles.len(), 2);
            assert!(s.library_folders.is_empty() && !s.library_as_list);
        };
        // Cắm nguyên chỗ cũ, rồi cắm sang cổng USB khác: Windows đổi cả ID lẫn số thứ tự.
        for (id, name) in [(id, "Loa (2- DAC thử)"), ("cổng khác", "Loa (3- DAC thử)")] {
            let desk = Desk::new();
            fs::write(desk.paths().settings_file(), OLD).expect("ghi");
            let mut app = desk.launch(&[]);
            assert_eq!(app.not_saving, None);
            app.on_devices(Ok(vec![DeviceInfo {
                id: id.into(),
                name: name.into(),
                is_default: false,
            }]));
            assert_eq!(app.device_missing, None);
            check(&app.settings, id, name);
            let s = run_until(&mut app, |s| {
                s.restored && s.device_id.as_deref() == Some(id)
            });
            // DoP đã bật từ bản cũ: khoá âm lượng và không tự phát.
            assert!(s.awaiting_play);
            assert_eq!(s.volume, 1.0);
            assert_eq!(app.profile().config().dop_max, Some(128));
            exit(app);
            check(&desk.settings(), id, name);
            assert!(!desk.paths().data_dir.join("settings.json.bak").exists());
        }
    }

    #[test]
    fn volume_is_saved_once_the_slider_rests() {
        let desk = Desk::new();
        let mut app = desk.launch(&[]);
        assert_eq!(app.save_later(Instant::now()), None);
        app.handle(UiAction::Volume(0.9));
        app.handle(UiAction::Volume(0.1));
        let moved = app.to_save.expect("chưa lưu");
        let wait = app.save_later(moved + SAVE_DELAY / 4);
        assert_eq!(wait, Some(SAVE_DELAY / 4 * 3));
        assert_eq!(
            desk.settings(),
            Settings::default(),
            "đang kéo thì chưa ghi"
        );
        assert_eq!(app.save_later(moved + SAVE_DELAY), None);
        assert_eq!(desk.settings().volume, 0.1);
        assert_eq!(app.to_save, None, "chỉ một lần");
        // Đóng app ngay sau khi kéo cũng không mất.
        app.handle(UiAction::Volume(0.3));
        exit(app);
        assert_eq!(desk.settings().volume, 0.3);
    }

    /// Không đọc được cài đặt thì chạy bằng mặc định, nhưng không được ghi mặc định lên file cũ:
    /// trong đó có mức DoP đã xác nhận.
    #[test]
    fn unreadable_settings_are_never_overwritten() {
        let desk = Desk::new();
        desk.save_session();
        let path = desk.paths().settings_file();
        fs::create_dir(&path).expect("mkdir");
        let mut app = desk.launch(&[]);
        let shown = app.not_saving.clone();
        assert!(shown.is_some_and(|t| t.contains("Không đọc được cài đặt")));
        app.on_devices(Ok(vec![]));
        run_until(&mut app, |s| s.restored);
        app.handle(UiAction::LibraryAsList(true));
        app.handle(UiAction::Player(Command::SetShuffle(false)));
        run_until(&mut app, |s| !s.queue.shuffle);
        exit(app);
        assert!(path.is_dir());
        let session = fs::read_to_string(desk.paths().session_files().session).expect("đọc");
        assert!(
            session.contains(r#""order":null"#),
            "phiên thì vẫn lưu: {session}"
        );
    }

    fn songs(desk: &Desk, names: &[&str]) -> Vec<Song> {
        let lib = crate::library::model::Library::default();
        let paths = desk.music(names);
        paths.iter().map(|p| Song::find(&lib, p)).collect()
    }

    fn create(desk: &Desk, name: &str, names: &[&str]) -> UiAction {
        UiAction::Playlist(PlaylistCmd::Create {
            name: name.into(),
            songs: songs(desk, names),
        })
    }

    /// Mở app và chờ playlist đọc xong.
    fn launch_ready(desk: &Desk) -> TMediaApp {
        let mut app = desk.launch(&[]);
        app.on_devices(Ok(vec![]));
        while app.shelf.view().loading {
            run_until(&mut app, |_| true);
        }
        app
    }

    fn look(app: &TMediaApp) -> Vec<(String, Vec<String>)> {
        let titles = |p: &crate::playlist::model::Playlist| {
            let all = p.entries.iter();
            all.map(|e| e.song.title.to_string()).collect()
        };
        let lists = app.shelf.lists().lists().iter();
        lists.map(|p| (p.name.clone(), titles(p))).collect()
    }

    /// Một nhịp của eframe khi người dùng bấm nút đóng cửa sổ; trả các lệnh gửi cho cửa sổ.
    fn ask_to_close(app: &mut TMediaApp) -> Vec<egui::ViewportCommand> {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        let window = input.viewports.entry(egui::ViewportId::ROOT).or_default();
        window.events.push(egui::ViewportEvent::Close);
        window.minimized = Some(true);
        let out = ctx.run_logic(&input, |ctx| app.tick(ctx));
        let mut commands = out.viewport_commands;
        commands.remove(&egui::ViewportId::ROOT).unwrap_or_default()
    }

    /// Một nhịp `logic()` lúc `now`; trả các lệnh gửi cho cửa sổ.
    fn refusal_tick(app: &mut TMediaApp, minimized: bool, now: Instant) -> Vec<V> {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        let window = input.viewports.entry(egui::ViewportId::ROOT).or_default();
        window.minimized = Some(minimized);
        let out = ctx.run_logic(&input, |ctx| app.show_refusal(ctx, now));
        let mut commands = out.viewport_commands;
        commands.remove(&egui::ViewportId::ROOT).unwrap_or_default()
    }

    /// Bấm phím Phát trên bàn phím và chờ player từ chối.
    fn refuse(app: &mut TMediaApp) {
        let before = app.player.status().refusals;
        app.player.remote().send(RemoteCmd::Play);
        let deadline = Instant::now() + Duration::from_secs(30);
        while app.player.status().refusals == before {
            assert!(Instant::now() < deadline, "không bị từ chối");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_refused_media_key_brings_the_window_up_once() {
        let desk = Desk::new();
        desk.save_session();
        let mut app = desk.launch(&[]);
        app.fullscreen = || false;
        let t = Instant::now();
        assert_eq!(refusal_tick(&mut app, true, t), []);
        refuse(&mut app);
        let up = [V::Minimized(false), V::Focus];
        assert_eq!(refusal_tick(&mut app, true, t), up);
        assert_eq!(refusal_tick(&mut app, true, t), [], "đã xử lý");
        // Bấm liên tục, kể cả kéo dài: không hiện lại dù người dùng vừa thu nhỏ.
        let step = REFUSAL_GAP * 4 / 5;
        for i in 1..=4 {
            refuse(&mut app);
            assert_eq!(refusal_tick(&mut app, true, t + step * i), [], "lần {i}");
        }
        // Lát sau bấm lại thì hiện lại. Không thu nhỏ thì không đụng kích thước cửa sổ.
        refuse(&mut app);
        let later = t + step * 4 + REFUSAL_GAP;
        assert_eq!(refusal_tick(&mut app, false, later), [V::Focus]);

        // Đang chơi game toàn màn hình: chỉ nhấp nháy, cũng một lần.
        app.fullscreen = || true;
        let blink = egui::UserAttentionType::Informational;
        let later = later + REFUSAL_GAP;
        for want in [vec![V::RequestUserAttention(blink)], vec![]] {
            refuse(&mut app);
            assert_eq!(refusal_tick(&mut app, true, later), want);
        }
        assert!(desk.opened().is_empty(), "không mở file nào");
        exit(app);
    }

    /// Lệnh Phát từ ngoài chỉ được nhận khi phím Space cũng được, và đã có danh sách thiết bị.
    #[test]
    fn media_play_is_held_until_devices_are_known() {
        let desk = Desk::new();
        desk.save_session();
        desk.save_settings(|s| {
            (s.output_device_id, s.output_device_name) = (Some("dac".into()), Some("DAC".into()));
        });
        let mut app = desk.launch(&[]);
        run_until(&mut app, |_| true);
        assert!(app.remote_held, "chưa có danh sách");
        app.on_devices(Err("lỗi".into()));
        run_until(&mut app, |s| s.restored);
        assert!(app.remote_held, "không liệt kê được");
        app.on_devices(Ok(vec![]));
        run_until(&mut app, |_| true);
        assert!(app.remote_held, "thiết bị đã lưu chưa cắm");
        refuse(&mut app);
        assert!(desk.opened().is_empty());

        app.on_devices(Ok(vec![dac()]));
        run_until(&mut app, |_| true);
        assert!(!app.remote_held);
        app.handle(UiAction::TestDop);
        run_until(&mut app, |_| true);
        assert!(app.remote_held, "đang thử DoP");
        refuse(&mut app);
        assert!(desk.opened().is_empty());
        app.dop_test = None;
        run_until(&mut app, |_| true);

        app.player.remote().send(RemoteCmd::Play);
        let deadline = Instant::now() + Duration::from_secs(30);
        while desk.opened().is_empty() {
            assert!(Instant::now() < deadline, "phím Phát phải có tác dụng");
            thread::sleep(Duration::from_millis(2));
        }
        exit(app);
    }

    /// Các test khác chờ lâu hơn; app thật thì không được đổi.
    #[test]
    fn the_real_app_waits_only_briefly_when_closing() {
        let desk = Desk::new();
        let startup = Startup::read(&desk.paths(), desk.entry(&[]));
        let mut app = TMediaApp::new(startup, desk.backends());
        assert_eq!(app.last_save, Duration::from_millis(1500));
        assert_eq!(*app.shelf.last_write(), Duration::from_secs(5));
        let session = app.saver.as_ref().map(|s| s.last_write);
        assert_eq!(session, Some(Duration::from_secs(2)));
        exit(app);
    }

    /// Việc ghi treo hẳn, không báo lỗi: hết giờ thì giữ cửa sổ lại, ghi xong thì tự đóng.
    #[test]
    fn a_write_that_hangs_keeps_the_window_open() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        app.handle(create(&desk, "A", &["a.flac"]));
        assert!(app.shelf.wait_saved(PATIENT));
        let (_picked, picking) = mpsc::channel();
        let id = app.ui.playlists.selected.expect("có");
        let mut export = app.export_of(id, false, picking).expect("có");
        let (written, writing) = mpsc::channel();
        export.step = ExportStep::Writing(desk.dir.path().join("x.m3u8"), writing);
        app.export = Some(export);

        app.last_save = Duration::from_millis(50);
        let start = Instant::now();
        let got = ask_to_close(&mut app);
        assert_eq!(got, [V::CancelClose, V::Minimized(false), V::Focus]);
        assert!(start.elapsed() >= app.last_save && app.closing);

        written.send(Ok(export::Report::default())).expect("gửi");
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        out.textures_delta.clear();
        let commands = &out.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(commands.contains(&V::Close), "{commands:?}");
        assert_eq!(ask_to_close(&mut app), []);
        exit(app);
    }

    #[test]
    fn closing_right_after_editing_a_playlist_loses_nothing() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        app.handle(create(&desk, "A", &["a.flac", "b.flac", "a.flac"]));
        let id = app.ui.playlists.selected.expect("chọn playlist vừa tạo");
        assert_eq!(ask_to_close(&mut app), [], "ghi kịp thì đóng luôn");
        assert!(app.shelf.is_saved());
        app.handle(UiAction::Playlist(PlaylistCmd::Rename(id, "B".into())));
        // Kể cả khi eframe đóng mà không hỏi trước.
        exit(app);
        let app = launch_ready(&desk);
        let want = ["a", "b", "a"].map(String::from).to_vec();
        assert_eq!(look(&app), [("B".to_string(), want)]);
        exit(app);
        assert!(desk.opened().is_empty(), "không mở file nào");
    }

    #[test]
    fn a_playlist_that_cannot_be_saved_keeps_the_window_open() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        app.handle(create(&desk, "A", &["a.flac"]));
        assert_eq!(ask_to_close(&mut app), []);
        let blocker = desk.paths().playlists_dir().join("pl-1.json.tmp");
        fs::create_dir(&blocker).expect("mkdir");
        let id = app.ui.playlists.selected.expect("có");
        app.handle(UiAction::Playlist(PlaylistCmd::Rename(id, "B".into())));
        let got = ask_to_close(&mut app);
        assert_eq!(got, [V::CancelClose, V::Minimized(false), V::Focus]);
        assert!(app.closing);
        let error = app.shelf.view().error.expect("có báo");
        assert!(error.contains("\"B\""), "{error}");

        // Ghi được rồi thì tự đóng, không phải bấm lại.
        fs::remove_dir(&blocker).expect("rmdir");
        app.shelf.retry();
        assert!(app.shelf.wait_saved(PATIENT));
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        out.textures_delta.clear();
        let commands = &out.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(commands.contains(&V::Close), "{commands:?}");
        assert_eq!(ask_to_close(&mut app), []);

        // Người dùng chọn bỏ thay đổi thì đóng thật.
        fs::create_dir(&blocker).expect("mkdir");
        app.handle(UiAction::Playlist(PlaylistCmd::Rename(id, "C".into())));
        assert!(ask_to_close(&mut app).contains(&V::CancelClose));
        app.discard = true;
        assert_eq!(ask_to_close(&mut app), []);
        exit(app);
        fs::remove_dir(&blocker).expect("rmdir");
        let app = launch_ready(&desk);
        assert_eq!(look(&app)[0].0, "B");
        exit(app);
    }

    #[test]
    fn viewing_a_playlist_opens_no_file_and_plays_the_right_entry() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        let names = ["mat.flac", "a.flac", "b.flac", "a.flac"];
        app.handle(create(&desk, "A", &names));
        app.ui.tab = Tab::Playlists;
        run_until(&mut app, |_| true);
        while app.shelf.is_checking() {
            thread::sleep(Duration::from_millis(2));
        }
        let missing = app.shelf.view().missing;
        assert_eq!(missing.len(), 1, "file không có");
        assert!(desk.opened().is_empty(), "xem thì không mở file nào");

        desk.stall.store(true, Ordering::SeqCst);
        let list = app.shelf.lists().lists()[0].clone();
        let (paths, start) = list
            .playable(&missing, Some(list.entries[3].id))
            .expect("phát được");
        app.handle(UiAction::PlayPaths { paths, start });
        let s = run_until(&mut app, |s| s.opening);
        assert_eq!(names_at(&s), (vec!["a.flac", "b.flac", "a.flac"], 2));
        exit(app);
        desk.stall.store(false, Ordering::SeqCst);
    }

    /// Tên các bài trong hàng đợi, và chỗ của bài hiện tại.
    fn names_at(s: &PlayerStatus) -> (Vec<&str>, usize) {
        let all = s.queue.items.iter();
        let names = all.filter_map(|i| i.path.file_name()?.to_str()).collect();
        let at = s
            .queue
            .items
            .iter()
            .position(|i| Some(i.id) == s.queue.current);
        (names, at.expect("có bài hiện tại"))
    }

    #[test]
    fn files_dropped_on_a_playlist_go_into_it() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        app.handle(create(&desk, "A", &["a.flac"]));
        let id = app.ui.playlists.selected.expect("có");
        app.ui.tab = Tab::Playlists;
        app.drop_on_playlist(desk.music(&["c.flac", "b.flac"]));
        while app.shelf.lists().get(id).expect("có").entries.len() < 3 {
            run_until(&mut app, |_| true);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(look(&app)[0].1, ["a", "b", "c"]);
        assert!(
            app.player.status().queue.items.is_empty(),
            "không đụng hàng đợi"
        );
        // Thả rồi đóng ngay, chưa kịp quét: vẫn không mất.
        app.drop_on_playlist(desk.music(&["d.flac"]));
        let other = desk.music(&["e.flac"]);
        app.scan(other, Dest::Replace { start: None }, Origin::Drop);
        assert_eq!(
            app.scans.len(),
            2,
            "mở danh sách khác không huỷ việc thêm bài"
        );
        assert_eq!(ask_to_close(&mut app), []);
        assert_eq!(look(&app)[0].1, ["a", "b", "c", "d"]);
        assert!(app.shelf.is_saved());
        app.ui.playlists.selected = None;
        app.drop_on_playlist(desk.music(&["c.flac"]));
        assert!(app.notice.is_some() && !app.is_adding());
        exit(app);
    }

    /// Một khung hình trong cửa sổ cỡ `size`; trả các lệnh gửi cho cửa sổ.
    fn frame(
        app: &mut TMediaApp,
        ctx: &egui::Context,
        size: egui::Vec2,
        maximized: bool,
        edit: impl FnOnce(&mut egui::RawInput),
    ) -> Vec<V> {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        let mut input = egui::RawInput {
            screen_rect: Some(rect),
            ..Default::default()
        };
        let window = input.viewports.entry(egui::ViewportId::ROOT).or_default();
        window.inner_rect = Some(rect);
        window.maximized = Some(maximized);
        edit(&mut input);
        let mut out = ctx.run_ui(input, |ui| app.draw(ui));
        out.textures_delta.clear();
        let root = out.viewport_output.remove(&egui::ViewportId::ROOT);
        root.map(|v| v.commands).unwrap_or_default()
    }

    const BIG: egui::Vec2 = egui::vec2(1000.0, 700.0);
    const SMALL: egui::Vec2 = egui::vec2(400.0, 160.0);

    fn size_of_large(s: &Settings) -> egui::Vec2 {
        egui::vec2(s.window_width, s.window_height)
    }

    /// Sang mini rồi vẽ vài khung hình ở cỡ nhỏ.
    fn go_mini(app: &mut TMediaApp, ctx: &egui::Context) {
        app.show_mini(ctx, true);
        assert!(app.shape.is_mini());
        for _ in 0..10 {
            frame(app, ctx, SMALL, false, |_| {});
        }
    }

    #[test]
    fn the_large_size_survives_the_mini_player() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        let ctx = egui::Context::default();
        frame(&mut app, &ctx, BIG, false, |_| {});
        go_mini(&mut app, &ctx);
        // Như khi app bị tắt ngang lúc này: đĩa đã có đúng cỡ lớn.
        assert_eq!(size_of_large(&desk.settings()), BIG);
        assert_eq!(size_of_large(&app.settings), BIG);

        // Về cửa sổ lớn: các khung hình đầu cửa sổ vẫn còn nhỏ.
        app.show_mini(&ctx, false);
        let back = frame(&mut app, &ctx, SMALL, false, |_| {});
        assert!(!app.shape.is_large());
        assert!(back.contains(&V::InnerSize(BIG)), "{back:?}");
        let level = egui::WindowLevel::Normal;
        assert!(back.contains(&V::WindowLevel(level)), "{back:?}");
        assert_eq!(size_of_large(&app.settings), BIG);
        while !app.shape.is_large() {
            frame(&mut app, &ctx, SMALL, false, |_| {});
            assert_eq!(size_of_large(&app.settings), BIG);
        }
        let now = egui::vec2(1200.0, 800.0);
        frame(&mut app, &ctx, now, false, |_| {});
        assert_eq!(size_of_large(&app.settings), now);
        go_mini(&mut app, &ctx);
        exit(app);
        assert_eq!(size_of_large(&desk.settings()), now, "đóng khi đang ở mini");
        let app = desk.launch(&[]);
        assert!(app.shape.is_large(), "mở lại luôn ở cửa sổ lớn");
        exit(app);
    }

    #[test]
    fn a_maximized_window_comes_back_maximized_and_keeps_its_normal_size() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        let ctx = egui::Context::default();
        frame(&mut app, &ctx, BIG, false, |_| {});
        let full = egui::vec2(1920.0, 1000.0);
        frame(&mut app, &ctx, full, true, |_| {});
        assert_eq!(size_of_large(&app.settings), BIG);
        // Bấm nút trong khung hình phóng to thì lệnh đi cùng khung hình đó.
        let mini = frame(&mut app, &ctx, full, true, |_| {});
        assert_eq!(mini, []);
        app.show_mini(&ctx, true);
        let sent = frame(&mut app, &ctx, SMALL, false, |_| {});
        let top = V::WindowLevel(egui::WindowLevel::AlwaysOnTop);
        assert!(sent.contains(&V::Maximized(false)) && sent.contains(&top));
        app.show_mini(&ctx, false);
        let sent = frame(&mut app, &ctx, SMALL, false, |_| {});
        assert!(sent.contains(&V::Maximized(true)), "{sent:?}");
        for _ in 0..10 {
            frame(&mut app, &ctx, full, true, |_| {});
        }
        assert!(app.shape.is_large());
        assert_eq!(size_of_large(&app.settings), BIG);
        exit(app);
    }

    #[test]
    fn questions_are_only_asked_in_the_large_window() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        let ctx = egui::Context::default();
        type Ask = fn(&mut TMediaApp, bool);
        let asks: [(Ask, &str); 3] = [
            (|a, on| a.closing = on, "đóng app"),
            (
                |a, on| a.dop_test = on.then(|| DopTest::new(dac(), 64)),
                "thử DoP",
            ),
            (
                |a, on| {
                    a.export = on.then(|| Export {
                        name: "x".into(),
                        songs: Vec::new(),
                        absolute: false,
                        step: ExportStep::Asking("x.m3u8".into()),
                    });
                },
                "ghi đè",
            ),
        ];
        for (ask, what) in asks {
            ask(&mut app, true);
            app.show_mini(&ctx, true);
            assert!(app.shape.is_large(), "{what}: không cho vào mini");
            ask(&mut app, false);
            go_mini(&mut app, &ctx);
            ask(&mut app, true);
            frame(&mut app, &ctx, SMALL, false, |_| {});
            assert!(!app.shape.is_mini(), "{what}: phải về cửa sổ lớn");
            ask(&mut app, false);
            while !app.shape.is_large() {
                frame(&mut app, &ctx, BIG, false, |_| {});
            }
        }
        // Hộp chọn file của Windows đang mở thì cũng chờ.
        let (_tx, rx) = mpsc::channel();
        app.dialog = Some(Picker {
            target: PickFor::Open,
            rx,
        });
        app.show_mini(&ctx, true);
        assert!(app.shape.is_large());
        exit(app);
    }

    /// Mini đứng yên thì không đòi vẽ liên tục, dù vẫn mở suốt buổi nghe.
    #[test]
    fn the_mini_player_rests_between_frames() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        let deadline = Instant::now() + Duration::from_secs(30);
        let ctx = egui::Context::default();
        go_mini(&mut app, &ctx);
        loop {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
            out.textures_delta.clear();
            let wait = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            if wait >= Duration::from_millis(200) {
                break;
            }
            // Thư viện còn đang mở.
            assert!(Instant::now() < deadline, "{wait:?}");
            thread::sleep(Duration::from_millis(5));
        }
        exit(app);
    }

    /// Đóng app ở mini khi playlist chưa ghi được: hộp hỏi chỉ hiện khi đã về cửa sổ lớn, và đóng
    /// luôn được khi ghi xong.
    #[test]
    fn closing_from_the_mini_player_still_works() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        let ctx = egui::Context::default();
        go_mini(&mut app, &ctx);
        assert_eq!(ask_to_close(&mut app), [], "không có gì phải hỏi");
        app.closing = true;
        let mut sent = Vec::new();
        for _ in 0..20 {
            sent.extend(frame(&mut app, &ctx, BIG, false, |_| {}));
        }
        assert!(sent.contains(&V::Close), "{sent:?}");
        exit(app);
    }

    /// Nút, Space, thả file và phím media bị từ chối đều dùng được ở mini, và đổi qua lại không
    /// đụng tới player.
    #[test]
    fn the_mini_player_works_like_the_playing_tab() {
        let desk = Desk::new();
        desk.save_session();
        desk.stall.store(true, Ordering::SeqCst);
        let mut app = launch_ready(&desk);
        app.fullscreen = || false;
        run_until(&mut app, |s| s.restored);
        app.ui.tab = Tab::Playlists;
        let ctx = egui::Context::default();
        app.settings.output_device_id = Some("dac".into());
        app.edit_profile(|p| p.set_exclusive(true));
        run_until(&mut app, |s| s.awaiting_play);
        go_mini(&mut app, &ctx);

        refuse(&mut app);
        let up = refusal_tick(&mut app, true, Instant::now());
        assert_eq!(up, [V::Minimized(false), V::Focus]);
        send(&mut app, desk.music(&["y.flac"]));
        let deadline = Instant::now() + Duration::from_secs(30);
        while names(&app.player.status()) != ["y.flac"] {
            frame(&mut app, &ctx, SMALL, false, |_| {});
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(app.shape.is_mini(), "giữ mini");
        let s = app.player.status();
        assert!(s.awaiting_play && s.state != PlayState::Playing);

        for _ in 0..3 {
            app.show_mini(&ctx, false);
            while !app.shape.is_large() {
                frame(&mut app, &ctx, BIG, false, |_| {});
            }
            go_mini(&mut app, &ctx);
        }
        let after = app.player.status();
        assert_eq!((after.state, after.awaiting_play), (s.state, true));
        assert_eq!((after.volume, after.underruns), (s.volume, s.underruns));
        assert_eq!(names(&after), ["y.flac"]);
        assert!(app.shape.is_mini());

        // Space là bấm Phát trong app.
        let space = |pressed| egui::Event::Key {
            key: egui::Key::Space,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut app, &ctx, SMALL, false, |i| {
            i.events = vec![space(true)]
        });
        while app.player.status().awaiting_play {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        exit(app);
    }

    /// Chỉ các nhịp `logic()`, như khi cửa sổ thu nhỏ: eframe không gọi `ui()`.
    fn tick_until(app: &mut TMediaApp, done: impl Fn(&PlayerStatus) -> bool) -> PlayerStatus {
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let _ = ctx.run_logic(&egui::RawInput::default(), |ctx| app.tick(ctx));
            let s = app.player.status();
            if done(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "quá lâu: {s:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Mở từ ngoài một danh sách mới khi app đang chạy.
    fn send(app: &mut TMediaApp, paths: Vec<PathBuf>) {
        app.inbox = Inbox::local(paths);
        app.opened_group = None;
    }

    #[test]
    fn files_from_outside_are_opened_while_minimized() {
        let desk = Desk::new();
        desk.save_session();
        desk.stall.store(true, Ordering::SeqCst);
        let mut app = launch_ready(&desk);
        run_until(&mut app, |s| s.restored);
        send(&mut app, desk.music(&["z.flac", "y.flac"]));
        let s = tick_until(&mut app, |s| s.opening);
        assert_eq!(names(&s), ["z.flac", "y.flac"]);
        assert!(s.state == PlayState::Playing && s.queue.can_restore);
        // Hộp hỏi đang mở cũng không chặn.
        app.closing = true;
        send(&mut app, desk.music(&["a.flac"]));
        tick_until(&mut app, |s| names(s) == ["a.flac"]);
        app.closing = false;
        desk.stall.store(false, Ordering::SeqCst);
        exit(app);
    }

    /// Đã gặp thật: danh sách phát chứa "TMedia.exe".
    #[test]
    fn things_that_are_not_music_never_replace_the_list() {
        let desk = Desk::new();
        desk.save_session();
        let mut app = launch_ready(&desk);
        run_until(&mut app, |s| s.restored);
        for name in ["TMedia.exe", "bia.jpg", "x.cue"] {
            fs::write(desk.dir.path().join(name), "x").expect("ghi");
        }
        let settle = |app: &mut TMediaApp| {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(600) || !app.scans.is_empty() {
                tick_until(app, |_| true);
            }
        };
        send(&mut app, desk.music(&["TMedia.exe"]));
        settle(&mut app);
        assert_eq!(app.notice, None, "file exe của app thì không nhắc gì");
        send(&mut app, desk.music(&["TMedia.exe", "bia.jpg", "x.cue"]));
        settle(&mut app);
        let notice = app.notice.clone().expect("có báo");
        assert!(notice.contains("Đã bỏ 2 file không phải nhạc"), "{notice}");
        assert_eq!(names(&app.player.status()), ["a.flac", "b.flac", "c.flac"]);
        send(&mut app, desk.music(&["bia.jpg", "y.flac", "TMedia.exe"]));
        tick_until(&mut app, |s| names(s) == ["y.flac"]);
        assert_eq!(app.notice.as_deref(), Some("Đã bỏ 1 file không phải nhạc"));
        exit(app);
    }

    /// Phiên do bản cũ lưu có thể còn mục như vậy.
    #[test]
    fn a_saved_list_with_the_exe_in_it_still_opens() {
        let desk = Desk::new();
        desk.save_session();
        let file = desk.paths().session_files().session;
        let text = fs::read_to_string(&file).expect("đọc");
        assert!(text.contains("b.flac"));
        fs::write(&file, text.replace("b.flac", "TMedia.exe")).expect("ghi");
        let mut app = launch_ready(&desk);
        let s = run_until(&mut app, |s| s.restored);
        assert_eq!(names(&s), ["a.flac", "TMedia.exe", "c.flac"]);
        app.handle(UiAction::Player(Command::Play));
        let s = run_until(&mut app, |s| s.notice.is_some());
        assert!(s.state != PlayState::Playing);
        exit(app);
    }

    /// Đóng cửa sổ khi file vừa tới: không được nhận rồi bỏ.
    #[test]
    fn closing_takes_nothing_more() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        assert_eq!(ask_to_close(&mut app), []);
        send(&mut app, desk.music(&["y.flac"]));
        app.inbox.close();
        assert_eq!(app.inbox.collect(Instant::now() + PATIENT), []);
        exit(app);
    }

    /// Mở file rồi máy ngủ ngay khi còn đang quét: quét xong thì nạp bài mà không tự phát.
    #[test]
    fn a_scan_that_spans_a_sleep_does_not_start_playing() {
        let desk = Desk::new();
        desk.stall.store(true, Ordering::SeqCst);
        let mut app = launch_ready(&desk);
        for (slept, state) in [(true, PlayState::Stopped), (false, PlayState::Playing)] {
            let files = desk.music(&["y.flac"]);
            app.scan(files, Dest::Replace { start: None }, Origin::Drop);
            if slept {
                app.player.sleep_bell().sleeping();
            }
            run_until(&mut app, |s| !s.queue.items.is_empty() && s.opening);
            while !app.scans.is_empty() {
                run_until(&mut app, |_| true);
            }
            run_until(&mut app, |s| s.opening && s.state == state);
        }
        desk.stall.store(false, Ordering::SeqCst);
        exit(app);
    }

    #[test]
    fn playing_something_else_does_not_lose_files_dropped_on_a_playlist() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        app.handle(create(&desk, "A", &["a.flac"]));
        app.drop_on_playlist(desk.music(&["b.flac"]));
        let other = desk.music(&["y.flac"]);
        app.scan(other, Dest::Append, Origin::Drop);
        app.handle(UiAction::PlayPaths {
            paths: desk.music(&["z.flac"]),
            start: None,
        });
        assert_eq!(
            app.scans.len(),
            1,
            "chỉ bỏ lần quét cho danh sách đang phát"
        );
        let s = run_until(&mut app, |s| !s.queue.items.is_empty());
        while app.is_adding() {
            run_until(&mut app, |_| true);
        }
        assert_eq!(look(&app)[0].1, ["a", "b"]);
        assert_eq!(names(&s), ["z.flac"]);
        exit(app);
    }

    #[test]
    fn cancelling_a_scan_says_which_playlist_got_nothing() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        app.scan(desk.music(&["y.flac"]), Dest::Append, Origin::Drop);
        app.handle(UiAction::CancelScan);
        assert_eq!((app.scans.len(), app.notice.take()), (0, None));

        app.handle(create(&desk, "A", &["a.flac"]));
        app.drop_on_playlist(desk.music(&["b.flac"]));
        app.drop_on_playlist(desk.music(&["c.flac"]));
        app.scan(desk.music(&["y.flac"]), Dest::Append, Origin::Drop);
        app.handle(UiAction::CancelScan);
        assert!(app.scans.is_empty());
        let notice = app.notice.take().expect("phải báo");
        assert!(
            notice.ends_with("chưa được thêm vào playlist \"A\"."),
            "{notice}"
        );
        run_until(&mut app, |_| true);
        assert_eq!(look(&app)[0].1, ["a"]);

        // Playlist bị xoá trong lúc quét.
        let id = app.ui.playlists.selected.expect("có");
        app.drop_on_playlist(desk.music(&["b.flac"]));
        app.handle(UiAction::Playlist(PlaylistCmd::Delete(id)));
        while app.is_adding() {
            run_until(&mut app, |_| true);
        }
        let notice = app.notice.take().expect("phải báo");
        assert!(notice.contains("1 bài vừa thả chưa được thêm"), "{notice}");
        exit(app);
    }

    #[test]
    fn the_second_window_only_looks_at_playlists() {
        let desk = Desk::new();
        let mut first = launch_ready(&desk);
        first.handle(create(&desk, "A", &["a.flac", "b.flac"]));
        assert!(first.shelf.wait_saved(PATIENT));
        let file = desk.paths().playlists_dir().join("pl-1.json");
        let before = fs::read(&file).expect("đọc");

        let mut second = launch_ready(&desk);
        assert_eq!(look(&second).len(), 1);
        assert_eq!(second.shelf.locked(), Some(LISTS_LOCKED));
        let id = second.shelf.lists().lists()[0].id;
        for cmd in [
            PlaylistCmd::Rename(id, "B".into()),
            PlaylistCmd::Delete(id),
            PlaylistCmd::Duplicate(id),
            PlaylistCmd::Add(id, songs(&desk, &["c.flac"])),
        ] {
            second.notice = None;
            second.handle(UiAction::Playlist(cmd));
            assert_eq!(second.notice.as_deref(), Some(LISTS_LOCKED));
        }
        assert_eq!(look(&second)[0].0, "A");
        assert_eq!(ask_to_close(&mut second), []);
        exit(second);
        assert_eq!(fs::read(&file).expect("đọc"), before);
        exit(first);
    }

    /// Ghi một file M3U trong thư mục nhạc, trả đường dẫn.
    fn m3u(desk: &Desk, name: &str, text: &str) -> Vec<PathBuf> {
        let path = desk.dir.path().join(name);
        fs::write(&path, text).expect("ghi");
        vec![path]
    }

    #[test]
    fn m3u_on_the_playing_tab_is_added_like_music() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        desk.stall.store(true, Ordering::SeqCst);
        let list = m3u(
            &desk,
            "x.m3u8",
            "b.flac\nmất.flac\nhttp://x/a.mp3\na.flac\nb.flac",
        );
        app.scan(list.clone(), Dest::Append, Origin::Drop);
        let s = run_until(&mut app, |s| s.opening);
        assert_eq!(names(&s), ["b.flac", "a.flac", "b.flac"]);
        assert_eq!(s.state, PlayState::Playing, "danh sách trống thì phát luôn");
        assert_eq!(s.path, desk.music(&["b.flac"]).pop());
        let notice = app.notice.take().expect("phải báo");
        assert!(notice.contains("1 dòng không tìm thấy file"), "{notice}");
        assert!(notice.contains("1 địa chỉ mạng"), "{notice}");

        // Đang có danh sách: vào cuối, không đổi bài.
        app.scan(m3u(&desk, "y.M3U", "c.flac"), Dest::Append, Origin::Drop);
        let s = run_until(&mut app, |s| s.queue.items.len() == 4);
        assert_eq!(names(&s), ["b.flac", "a.flac", "b.flac", "c.flac"]);
        assert_eq!(s.path, desk.music(&["b.flac"]).pop());
        // "Mở file…" thì thay danh sách.
        let open = Dest::Replace { start: None };
        app.scan(m3u(&desk, "y.m3u", "z.flac"), open, Origin::Dialog);
        let s = run_until(&mut app, |s| s.queue.items.len() == 1);
        assert!(names(&s) == ["z.flac"] && s.queue.can_restore);
        // Không có bài nào mở được, hoặc file hỏng: danh sách đang phát còn nguyên.
        for text in ["mất.flac", "\0", ""] {
            app.scan(m3u(&desk, "hỏng.m3u", text), open, Origin::Dialog);
            run_until(&mut app, |_| true);
            while !app.scans.is_empty() {
                run_until(&mut app, |_| true);
            }
            assert!(app.notice.take().is_some(), "{text:?}");
        }
        // Thả cả album: file M3U nằm trong đó không làm mỗi bài vào hai lần.
        let both = [list, desk.music(&["y.flac"])].concat();
        app.scan(both, Dest::Append, Origin::Drop);
        let s = run_until(&mut app, |s| s.queue.items.len() > 1);
        assert_eq!(names(&s), ["z.flac", "y.flac"]);
        assert!(app.notice.take().is_some_and(|n| n.contains("1 file M3U")));
        assert!(app.shelf.lists().lists().is_empty());
        desk.stall.store(false, Ordering::SeqCst);
        exit(app);
    }

    #[test]
    fn m3u_on_the_command_line_replaces_the_session() {
        let desk = Desk::new();
        desk.save_session();
        desk.stall.store(true, Ordering::SeqCst);
        m3u(&desk, "x.m3u", "z.flac\ny.flac");
        let mut app = desk.launch(&["x.m3u"]);
        app.on_devices(Ok(vec![]));
        let s = run_until(&mut app, |s| s.opening);
        assert_eq!(names(&s), ["z.flac", "y.flac"]);
        assert_eq!(
            s.path,
            desk.music(&["z.flac"]).pop(),
            "bài đầu, dù đang trộn"
        );
        assert!(s.queue.can_restore);
        desk.stall.store(false, Ordering::SeqCst);
        exit(app);
    }

    #[test]
    fn m3u_on_the_playlist_tab_becomes_new_playlists() {
        let desk = Desk::new();
        let mut app = launch_ready(&desk);
        app.ui.tab = Tab::Playlists;
        let text = "#PLAYLIST:Lái xe\n#EXTINF:5,Ai - Bài A\na.flac\nmất.flac\na.flac";
        let one = m3u(&desk, "1.m3u8", text);
        app.drop_on_playlist(one.clone());
        // Đóng ngay, chưa đọc xong: vẫn không mất.
        assert_eq!(ask_to_close(&mut app), []);
        let songs = ["Bài A", "mất", "a"].map(String::from).to_vec();
        assert_eq!(look(&app), [("Lái xe".to_string(), songs)]);
        let notice = app.notice.take().expect("phải báo");
        assert!(
            notice.starts_with("Đã nhập 3 bài thành playlist \"Lái xe\". 1 dòng không tìm thấy"),
            "{notice}"
        );

        // Đang xem một playlist: vẫn thành playlist mới, không thêm vào playlist đó.
        assert!(app.ui.playlists.selected.is_some());
        app.drop_on_playlist([one, m3u(&desk, "2.m3u", "b.flac")].concat());
        while app.is_adding() {
            run_until(&mut app, |_| true);
        }
        let titles: Vec<_> = look(&app).into_iter().map(|(n, s)| (n, s.len())).collect();
        let want = [("2", 1), ("Lái xe", 3), ("Lái xe (2)", 3)];
        assert_eq!(titles, want.map(|(n, c)| (n.to_string(), c)));

        app.drop_on_playlist(m3u(&desk, "3.m3u", "\0"));
        while app.is_adding() {
            run_until(&mut app, |_| true);
        }
        let notice = app.notice.take().expect("phải báo");
        assert!(
            notice.contains("\"3.m3u\": không phải file văn bản"),
            "{notice}"
        );
        app.drop_on_playlist(m3u(&desk, "4.m3u", "a.flac"));
        app.handle(UiAction::CancelScan);
        assert!(
            app.notice
                .take()
                .is_some_and(|n| n.contains("M3U chưa được nhập"))
        );
        assert_eq!(app.shelf.lists().lists().len(), 3);
        assert!(app.player.status().queue.items.is_empty());
        exit(app);
        assert!(desk.opened().is_empty(), "không mở file nhạc nào");
    }

    /// Xuất như khi người dùng chọn `to` trong hộp thoại, chờ tới lúc xong hoặc phải hỏi.
    fn export_as(app: &mut TMediaApp, to: Option<PathBuf>) {
        let (tx, rx) = mpsc::channel();
        let id = app.shelf.lists().lists()[0].id;
        app.export = app.export_of(id, false, rx);
        assert!(app.export.is_some());
        tx.send(to).expect("gửi");
        app.poll_export();
        while app.is_exporting() {
            run_until(app, |_| true);
        }
    }

    #[test]
    fn exporting_writes_only_m3u8_and_asks_before_replacing() {
        let desk = Desk::new();
        let mut first = launch_ready(&desk);
        first.handle(create(&desk, "A", &["a.flac", "b.flac", "a.flac"]));
        assert!(first.shelf.wait_saved(PATIENT));
        // Cửa sổ thứ hai cũng xuất được.
        let mut app = launch_ready(&desk);
        assert!(app.shelf.locked().is_some());
        let music = desk.dir.path().join("a.flac");
        let before = fs::read(&music).expect("đọc");

        export_as(&mut app, None);
        assert!(app.export.is_none() && app.notice.is_none(), "bấm Huỷ");
        // Chọn trúng file nhạc: thành a.flac.m3u8.
        export_as(&mut app, Some(music.clone()));
        let out = desk.dir.path().join("a.flac.m3u8");
        let text = fs::read_to_string(&out).expect("đọc");
        let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(lines, ["a.flac", "b.flac", "a.flac"]);
        assert!(
            app.notice
                .take()
                .is_some_and(|n| n.starts_with("Đã xuất 3 bài"))
        );

        // Lần nữa: file đó có rồi mà Windows chưa hỏi, nên app phải hỏi.
        fs::write(&out, "cũ").expect("ghi");
        export_as(&mut app, Some(music.clone()));
        assert!(app.asks_export());
        assert_eq!(fs::read_to_string(&out).expect("đọc"), "cũ");
        app.write_export(out.clone(), true);
        // Đóng app khi đang ghi thì chờ ghi xong.
        assert_eq!(ask_to_close(&mut app), []);
        assert_eq!(fs::read_to_string(&out).expect("đọc"), text);
        // Chính tên này đã được hộp thoại hỏi rồi.
        fs::write(&out, "cũ").expect("ghi");
        export_as(&mut app, Some(out.clone()));
        assert!(app.export.is_none());
        assert_eq!(fs::read_to_string(&out).expect("đọc"), text);

        export_as(
            &mut app,
            Some(desk.dir.path().join("không có").join("x.m3u8")),
        );
        let notice = app.notice.take().expect("phải báo");
        assert!(notice.starts_with("Không xuất được"), "{notice}");
        assert_eq!(fs::read(&music).expect("đọc"), before);
        exit(app);
        exit(first);
        assert!(desk.opened().is_empty());
    }

    #[test]
    fn a_resting_track_leaves_the_device_free_for_the_dop_test() {
        let resting = PlayerStatus {
            state: PlayState::Paused,
            resume: Some(AT),
            ..Default::default()
        };
        assert!(device_free(&PlayerStatus::default()));
        assert!(
            device_free(&resting),
            "không cần Stop, vì Stop làm mất chỗ nghe dở"
        );
        for busy in [
            PlayerStatus {
                opening: true,
                ..resting
            },
            PlayerStatus {
                state: PlayState::Paused,
                ..Default::default()
            },
            PlayerStatus {
                state: PlayState::Playing,
                ..Default::default()
            },
        ] {
            assert!(!device_free(&busy), "{busy:?}");
        }
    }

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

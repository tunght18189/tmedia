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
use crate::engine::player::{
    Backends, Command, OutputConfig, PlayState, Player, PlayerError, PlayerStatus, Session,
};
use crate::library::covers;
use crate::library::scan::{AUDIO_EXTS, Found, Origin, Scan};
use crate::library::worker::{Access, LibraryCmd, LibraryHandle, LibraryState};
use crate::paths::AppPaths;
use crate::playlist::Shelf;
use crate::playlist::check::Probe;
use crate::playlist::model::{PlaylistCmd, PlaylistId, Song};
use crate::session;
use crate::settings::{DeviceProfile, LibraryFolder, Settings};
use crate::store::{self, Claim};
use crate::ui::about::{self, About};
use crate::ui::devices::{DeviceLoader, DeviceSel, resolve};
use crate::ui::dop_dialog::{self, DopDialogAction, DopTest};
use crate::ui::library_view::LibraryView;
use crate::ui::{Tab, UiAction, UiState, UiView, slider_to_gain};

/// Icon cửa sổ và thanh tác vụ (icon của file exe do `build.rs` nhúng).
const WINDOW_ICON: &[u8] = include_bytes!("../assets/tmedia-256.png");

/// Cửa sổ nhỏ nhất vẫn còn chỗ cho vài dòng của danh sách.
const MIN_SIZE: [f32; 2] = [560.0, 520.0];

/// Độ dài sin của hộp "Thử DoP".
const TONE_SECS: f64 = 4.0;

/// Chờ chừng này sau khung hình đầu tiên rồi mới tự quét thư viện.
const STARTUP_SCAN_DELAY: Duration = Duration::from_secs(2);

/// Thanh âm lượng đứng yên chừng này thì lưu.
const VOLUME_DELAY: Duration = Duration::from_secs(2);

/// Đóng app rồi mở lại ngay: chờ cửa sổ cũ nhường quyền ghi không quá chừng này.
const CLOSING_WINDOW: Duration = Duration::from_millis(500);

const SECOND_WINDOW: &str =
    "TMedia đang mở ở cửa sổ khác: cửa sổ này không lưu cài đặt và danh sách phát.";
const LISTS_LOCKED: &str =
    "TMedia đang mở ở cửa sổ khác: ở cửa sổ này playlist chỉ xem và phát, không sửa được.";

/// Đóng app mà playlist chưa ghi xong thì chờ chừng này rồi mới hỏi người dùng.
const LAST_SAVE: Duration = Duration::from_millis(1500);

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
    /// File trên dòng lệnh.
    files: Vec<PathBuf>,
}

impl Startup {
    pub fn read(paths: &AppPaths, files: Vec<PathBuf>) -> Self {
        let claim = store::claim(&paths.lock_file(), CLOSING_WINDOW);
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
            files,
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
    /// Thêm vào cuối.
    Append,
    /// Thêm vào cuối một playlist.
    Playlist(PlaylistId),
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
    claim: Option<Claim>,
    settings: Settings,
    /// `None`: không được ghi cài đặt.
    settings_path: Option<PathBuf>,
    not_saving: Option<String>,
    /// Lần chỉnh âm lượng gần nhất, nếu chưa lưu.
    volume_moved: Option<Instant>,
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
    /// Các lần quét đang chạy; gửi player theo đúng thứ tự.
    scans: VecDeque<(Dest, Scan)>,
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
    shelf: Shelf,
    /// Cửa sổ đang được chọn ở khung hình trước.
    was_focused: bool,
    /// Người dùng muốn đóng app nhưng playlist chưa ghi xong.
    closing: bool,
    /// Đã đồng ý đóng và bỏ những thay đổi chưa ghi được.
    discard: bool,
    /// Phiên bản thư viện đã đối chiếu với cài đặt.
    library_seen: u64,
    startup_scan: StartupScan,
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
            files,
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
        ui.library = LibraryView::new(covers_dir, settings.library_as_list);
        let mut app = Self {
            claim,
            not_saving,
            volume_moved: None,
            session: Some(session.session),
            saver,
            library,
            shelf,
            was_focused: true,
            closing: false,
            discard: false,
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
            notice: None,
            was_device_lost: false,
            sent: (device_id, config),
            dop_test: None,
            about: None,
            tone: None,
        };
        if !files.is_empty() {
            // Kể cả khi đang trộn bài: người dùng vừa chỉ đích danh file này.
            let dest = Dest::Replace { start: Some(0) };
            app.scan(files, dest, Origin::CommandLine);
        }
        app.notice = app.notice.or(session.notice);
        app
    }

    fn save_settings(&self) {
        if let Some(path) = &self.settings_path {
            let _ = self.settings.save(path);
        }
    }

    /// Lưu âm lượng khi thanh trượt đã đứng yên, để app bị tắt ngang thì lần sau không quay về
    /// mức to hơn. Trả thời gian còn phải chờ.
    fn save_volume(&mut self, now: Instant) -> Option<Duration> {
        let wait = VOLUME_DELAY.saturating_sub(now.duration_since(self.volume_moved?));
        if wait.is_zero() {
            self.volume_moved = None;
            self.save_settings();
        }
        (!wait.is_zero()).then_some(wait)
    }

    /// Ghi nốt cài đặt, playlist và phiên, rồi nhường quyền ghi cho cửa sổ mở sau.
    fn close(&mut self) {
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
        self.notice = None;
        if matches!(dest, Dest::Replace { .. }) {
            self.drop_player_scans();
        }
        match Scan::spawn(inputs, origin) {
            Ok(s) => self.scans.push_back((dest, s)),
            Err(e) => self.notice = Some(format!("Không quét được: {e}")),
        }
    }

    /// Bỏ các lần quét dành cho danh sách đang phát, vì người dùng vừa chọn danh sách khác. Bài
    /// đang thêm vào playlist thì vẫn phải tới nơi.
    fn drop_player_scans(&mut self) {
        self.scans
            .retain(|(dest, _)| matches!(dest, Dest::Playlist(_)));
    }

    /// Người dùng bấm "Huỷ quét": bỏ hết, và nói rõ playlist nào chưa nhận được bài.
    fn cancel_scans(&mut self) {
        let mut names: Vec<String> = Vec::new();
        for (dest, _) in self.scans.drain(..) {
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
            self.notice = Some(format!(
                "Đã huỷ quét: các file vừa thả chưa được thêm vào playlist {}.",
                names.join(", ")
            ));
        }
    }

    /// Gửi player các lần quét đã xong, theo thứ tự người dùng yêu cầu.
    fn poll_scans(&mut self) {
        while self.devices_ready
            && let Some((dest, scan)) = self.scans.front()
            && let Some(found) = scan.poll()
        {
            let dest = *dest;
            self.scans.pop_front();
            if let Some(n) = scan_notice(&found) {
                self.notice = Some(n);
            }
            if found.files.is_empty() {
                continue;
            }
            let (paths, autoplay) = (found.files, self.autoplay());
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
                Dest::Append | Dest::Playlist(_) => Command::Enqueue { paths, autoplay },
                Dest::Replace { start } => Command::Open {
                    paths,
                    start,
                    autoplay,
                },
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

    /// Thả file vào thẻ Playlist: thêm vào playlist đang xem.
    fn drop_on_playlist(&mut self, paths: Vec<PathBuf>) {
        let shown = self.ui.playlists.selected;
        let shown = shown.filter(|id| self.shelf.lists().get(*id).is_some());
        self.notice = match (self.shelf.locked(), shown) {
            (Some(why), _) => Some(why.to_string()),
            (None, None) => Some("Mở một playlist rồi mới thả file vào.".to_string()),
            (None, Some(id)) => return self.scan(paths, Dest::Playlist(id), Origin::Drop),
        };
    }

    /// Gọi khi cửa sổ sắp đóng: có được đóng luôn không. Playlist chưa ghi xong thì chờ một chút.
    fn may_close(&mut self) -> bool {
        if self.discard {
            return true;
        }
        let until = Instant::now() + LAST_SAVE;
        while self.is_adding() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
            self.poll_scans();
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
        scans.any(|(dest, _)| matches!(dest, Dest::Playlist(_)))
    }

    /// Mọi thay đổi của playlist đã nằm trên đĩa.
    fn is_settled(&self) -> bool {
        self.shelf.is_saved() && !self.is_adding()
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

    /// Việc phải chạy cả khi cửa sổ thu nhỏ.
    fn tick(&mut self, ctx: &egui::Context) {
        if let Some(wait) = self.save_volume(Instant::now()) {
            ctx.request_repaint_after(wait);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.may_close() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            // Đang thu nhỏ thì hộp hỏi không hiện ra được.
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.request_repaint();
        }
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
                    self.scan(paths, Dest::Append, Origin::CommandLine);
                }
            }
            UiAction::Playlist(cmd) => self.edit_playlist(cmd),
            UiAction::AskNewPlaylist { name, songs } => self.ui.playlists.ask_new(name, songs),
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
                self.volume_moved = Some(Instant::now());
                self.player.send(Command::SetVolume(slider_to_gain(v)));
            }
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Lưu lúc đóng app, mà lúc đó có thể đang thu nhỏ nên không còn hỏi được nữa.
        if let Some(r) = ctx.input(|i| i.viewport().inner_rect) {
            self.settings.window_width = r.width();
            self.settings.window_height = r.height();
        }

        // Space: phát/tạm dừng, trừ khi đang gõ trong ô nhập chữ; bỏ qua lặp khi giữ phím.
        // Lấy phím trước để nút đang focus không nhận thêm lần nữa.
        if !ctx.text_edit_focused()
            && ctx.input_mut(|i| crate::ui::take_space_press(&mut i.events))
            && self.autoplay()
            && self.about.is_none()
            && !self.ui.queue.is_asking()
            && !self.ui.library.is_asking()
            && !self.ui.playlists.is_asking()
            && !self.closing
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
            if self.ui.tab == Tab::Playlists {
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

        if let Some(r) = self.loader.poll() {
            self.on_devices(r);
        }
        self.poll_scans();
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
                .then(|| self.scans.iter().map(|(_, s)| s.count()).sum()),
            notice: self.notice.as_deref(),
            not_saving: self.not_saving.as_deref().or(save_error.as_deref()),
            dialog_open: self.dop_test.is_some() || self.about.is_some() || self.closing,
            library: &library,
            shelf: self.shelf.view(),
            library_can_play: self.library_can_play(),
        };
        let actions = crate::ui::draw_main(ui, &mut self.ui, &view);
        for a in actions {
            self.handle(a);
        }

        self.closing_dialog(&ctx);
        self.dop_dialog(&ctx, device_free(&status));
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

pub fn run(startup: Startup) -> anyhow::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("TMedia")
        // Kích thước đã lưu có thể nhỏ hơn mức tối thiểu của bản này.
        .with_inner_size([
            startup.settings.window_width.max(MIN_SIZE[0]),
            startup.settings.window_height.max(MIN_SIZE[1]),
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
            Ok(Box::new(TMediaApp::new(startup, Backends::real())))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::sync::Mutex;

    use crate::engine::decode::DecodeError;
    use crate::engine::output::OutputError;
    use crate::engine::player::Spot;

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

        /// Mở app như `main`, `files` là dòng lệnh. Danh sách thiết bị do test đưa vào.
        fn launch(&self, files: &[&str]) -> TMediaApp {
            let startup = Startup::read(&self.paths(), self.music(files));
            let mut app = TMediaApp::new(startup, self.backends());
            app.loader = DeviceLoader::default();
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
        assert_eq!(second.save_volume(Instant::now() + VOLUME_DELAY), None);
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

    #[test]
    fn volume_is_saved_once_the_slider_rests() {
        let desk = Desk::new();
        let mut app = desk.launch(&[]);
        assert_eq!(app.save_volume(Instant::now()), None);
        app.handle(UiAction::Volume(0.9));
        app.handle(UiAction::Volume(0.1));
        let moved = app.volume_moved.expect("chưa lưu");
        let wait = app.save_volume(moved + VOLUME_DELAY / 4);
        assert_eq!(wait, Some(VOLUME_DELAY / 4 * 3));
        assert_eq!(
            desk.settings(),
            Settings::default(),
            "đang kéo thì chưa ghi"
        );
        assert_eq!(app.save_volume(moved + VOLUME_DELAY), None);
        assert_eq!(desk.settings().volume, 0.1);
        assert_eq!(app.volume_moved, None, "chỉ một lần");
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
        use egui::ViewportCommand as V;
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
        assert!(app.shelf.wait_saved(Duration::from_secs(20)));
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
        assert!(first.shelf.wait_saved(Duration::from_secs(20)));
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

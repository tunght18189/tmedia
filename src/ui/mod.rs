//! Giao diện egui. Chỉ vẽ và trả về [`UiAction`]; app gửi lệnh vào player sau khi vẽ xong.
//! Không chứa logic âm thanh, không gọi engine trong lúc vẽ.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::engine::decode::{StreamInfo, StreamKind, dsd_multiple};
use crate::engine::output::{DeviceInfo, ShareMode};
use crate::engine::player::position::{format_time, fraction_of};
use crate::engine::player::{Command, ItemId, PlayState, PlayerStatus, QueueItem, Repeat, Spot};
use crate::settings::{DOP_LEVELS, DeviceProfile};

pub mod about;
pub mod covers;
pub mod devices;
pub mod dop_dialog;
pub mod library_view;
mod list;
pub mod mini;
pub mod playlist_view;
pub mod queue_view;

use crate::library::worker::{LibraryCmd, LibraryState};
use crate::playlist::ShelfView;
use crate::playlist::model::{PlaylistCmd, PlaylistId, Song};
use library_view::LibraryView;
use playlist_view::PlaylistView;
use queue_view::QueueView;

const KEY_HINT: &str =
    "Space: phát/tạm dừng · Enter: phát bài đang chọn · Delete: xoá khỏi danh sách";

const PLAYLIST_KEYS: &str = "Space: phát/tạm dừng · Enter: phát từ bài đang chọn · \
     Delete: xoá khỏi playlist · Kéo: đổi thứ tự";

const TO_MINI: &str = "Mini player";

const OPENING: &str = "Đang mở…";
const RESTORE: &str = "Khôi phục danh sách trước";

/// Màu cảnh báo.
pub(crate) const WARN: egui::Color32 = egui::Color32::from_rgb(230, 160, 60);

/// Phiên bản hiện ở góc cửa sổ, vd. "v0.1.0".
const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Việc UI muốn app làm.
#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    Player(Command),
    /// Mở hộp chọn file hoặc thư mục.
    Pick {
        folder: bool,
        /// Thêm vào cuối danh sách, thay vì thay cả danh sách.
        add: bool,
    },
    CancelScan,
    Library(LibraryCmd),
    /// Thay danh sách phát bằng các bài này; `start`: bài phát trước tiên.
    PlayPaths {
        paths: Vec<PathBuf>,
        start: Option<usize>,
    },
    AddPaths(Vec<PathBuf>),
    Playlist(PlaylistCmd),
    /// Hỏi tên rồi tạo playlist gồm các bài này. `name`: tên gợi ý.
    AskNewPlaylist {
        name: String,
        songs: Vec<Song>,
    },
    /// Mở hộp chọn file M3U để nhập thành playlist mới.
    ImportM3u,
    /// Xuất playlist ra file .m3u8, hỏi chỗ lưu.
    ExportM3u {
        id: PlaylistId,
        /// Ghi đường dẫn đầy đủ thay vì tính từ chỗ đặt file.
        absolute: bool,
    },
    /// Hỏi lại đĩa xem các bài của playlist đang xem còn đó không.
    RecheckPlaylist,
    /// Đổi giữa danh sách chữ và lưới bìa.
    LibraryAsList(bool),
    /// Huỷ lần quét thư viện hoặc tạo ảnh bìa đang chạy.
    CancelLibrary,
    /// Mở hộp chọn thư mục để thêm vào thư viện.
    PickLibraryFolder,
    /// Phát đích danh một bài trong danh sách.
    Jump(ItemId),
    RefreshDevices,
    /// `None`: mặc định của Windows.
    SelectDevice(Option<DeviceInfo>),
    /// Bật/tắt WASAPI Exclusive cho thiết bị đang chọn.
    Exclusive(bool),
    /// Bật/tắt DoP cho thiết bị đang chọn.
    Dop(bool),
    /// Mức DSD tối đa qua DoP (64, 128, 256).
    DopMax(u32),
    /// Mở hộp "Thử DoP".
    TestDop,
    /// Mở hộp "Giới thiệu".
    About,
    /// Sang mini player (true) hoặc về cửa sổ lớn.
    Mini(bool),
    /// Vị trí thanh âm lượng mới (0..=1, chưa qua đường cong).
    Volume(f32),
}

/// Đường cong âm lượng: bình phương, nên 50% thanh trượt = 25% biên độ (khoảng -12 dB).
pub fn slider_to_gain(p: f32) -> f32 {
    let p = if p.is_nan() { 0.0 } else { p.clamp(0.0, 1.0) };
    p * p
}

/// Lấy mọi sự kiện của phím `wanted` không kèm phím bổ trợ ra khỏi `events` (để nút đang focus
/// không nhận thêm), và trả true nếu có một lần nhấn mới. Sự kiện lặp khi giữ phím bị bỏ qua.
pub fn take_key_press(events: &mut Vec<egui::Event>, wanted: egui::Key) -> bool {
    let mut fresh = false;
    events.retain(|e| match e {
        egui::Event::Key {
            key,
            pressed,
            repeat,
            modifiers,
            ..
        } if *key == wanted && modifiers.is_none() => {
            if *pressed && !*repeat {
                fresh = true;
            }
            false
        }
        _ => true,
    });
    fresh
}

pub fn take_space_press(events: &mut Vec<egui::Event>) -> bool {
    take_key_press(events, egui::Key::Space)
}

/// Giữ giá trị thanh seek ổn định: đang kéo thì không nhảy theo vị trí phát; vừa thả thì giữ
/// giá trị đã chọn tới khi player tới đó (hoặc quá [`SeekBar::HOLD`]).
#[derive(Debug, Default)]
pub struct SeekBar {
    drag: Option<f64>,
    hold: Option<(f64, Instant)>,
}

impl SeekBar {
    pub const HOLD: Duration = Duration::from_millis(1000);

    pub fn shown(&mut self, actual: f64, now: Instant) -> f64 {
        if let Some(d) = self.drag {
            return d;
        }
        if let Some((v, t)) = self.hold {
            if (actual - v).abs() < 0.005 || now.duration_since(t) > Self::HOLD {
                self.hold = None;
            } else {
                return v;
            }
        }
        actual
    }

    pub fn dragging(&mut self, v: f64) {
        self.drag = Some(v);
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Thả chuột (hoặc bấm một điểm): trả giá trị cần seek tới.
    pub fn release(&mut self, v: f64, now: Instant) -> f64 {
        self.drag = None;
        self.hold = Some((v, now));
        v
    }
}

/// "DSD64", "DSD128"...; họ 48k ghi thêm để phân biệt: "DSD64 (48k)".
fn dsd_name(rate: u32) -> String {
    match dsd_multiple(rate) {
        Some((mult, 48_000)) => format!("DSD{mult} (48k)"),
        Some((mult, _)) => format!("DSD{mult}"),
        None => format!("DSD {rate} Hz"),
    }
}

fn source_format(info: &StreamInfo) -> String {
    let codec = info.codec.to_uppercase();
    let format = match info.dsd_rate {
        Some(rate) => {
            let to = if info.kind == StreamKind::Dop {
                "DoP"
            } else {
                "PCM"
            };
            format!("{} → {to} {} Hz", dsd_name(rate), info.sample_rate)
        }
        None => format!(
            "{} Hz · {}",
            info.sample_rate,
            info.bits_per_sample
                .map_or("nén".to_string(), |b| format!("{b} bit"))
        ),
    };
    format!("{codec} · {format} · {} kênh", info.channels)
}

/// Dòng định dạng: nguồn, đầu ra thực tế, và số underrun (tạm thời, để đo khi nghe thử).
pub fn format_line(s: &PlayerStatus) -> String {
    let Some(info) = &s.info else {
        return String::new();
    };
    let mut line = source_format(info);
    if let Some(n) = &s.negotiated {
        line.push_str(&format!(
            "  →  {} ({} {} Hz {})",
            n.device_name,
            match n.mode {
                ShareMode::Shared => "Shared",
                ShareMode::Exclusive => "Exclusive",
            },
            n.sample_rate,
            n.layout,
        ));
        if s.bit_perfect() {
            line.push_str(" · bit-perfect");
        }
        if n.mixer_rate != 0 && n.mixer_rate != n.sample_rate {
            line.push_str(&format!(", Windows đổi sang {} Hz", n.mixer_rate));
        }
    }
    if let Some(reason) = &s.fallback {
        line.push_str(&format!("  ·  {reason}"));
    }
    line.push_str(&format!("  ·  underrun: {}", s.underruns));
    if s.config.exclusive {
        line.push_str(&format!(" · trễ: {}", s.late_wakes));
    }
    line
}

/// Lời nhắc khi player đang chờ người dùng bấm Phát sau khi đổi cấu hình đầu ra.
pub fn hold_notice(s: &PlayerStatus) -> Option<&'static str> {
    if !s.awaiting_play {
        None
    } else if s.config.locks_gain() {
        Some(
            "DoP đang bật: app phát ở mức tối đa cho mọi bài và không giảm được âm lượng. \
             Vặn nhỏ DAC/ampli rồi bấm Phát.",
        )
    } else {
        Some(
            "Đã đổi chế độ đầu ra: âm lượng có thể khác hẳn. \
             Kiểm tra âm lượng app và DAC/ampli rồi bấm Phát.",
        )
    }
}

/// Danh sách mở từ Explorer đã nạp mà chưa phát. Đang có [`hold_notice`] thì thôi.
pub fn open_held_notice(s: &PlayerStatus) -> Option<&'static str> {
    (s.open_held && !s.awaiting_play).then_some(
        "Đã nạp danh sách nhưng chưa phát, vì máy vừa ngủ hoặc thiết bị vừa bị ngắt. \
         Kiểm tra thiết bị và âm lượng rồi bấm Phát.",
    )
}

/// Lời nhắc sau khi máy ngủ. Đang có [`hold_notice`] hoặc [`open_held_notice`] thì thôi.
pub fn slept_notice(s: &PlayerStatus) -> Option<&'static str> {
    (s.slept && !s.awaiting_play && !s.open_held)
        .then_some("Đã tạm dừng vì máy vừa ngủ. Kiểm tra âm lượng rồi bấm Phát.")
}

/// Lời nhắc khi phím Phát trên bàn phím hoặc trong bảng của Windows vừa bị bỏ qua. Đang có
/// [`hold_notice`] hoặc [`slept_notice`] thì thôi: các câu đó nói rõ hơn.
pub fn refused_notice(s: &PlayerStatus) -> Option<&'static str> {
    (s.remote_refused && !s.awaiting_play && !s.slept && !s.open_held).then_some(
        "Phím Phát trên bàn phím vừa được bỏ qua để tránh phát ra âm lượng bất ngờ. \
         Kiểm tra thiết bị và âm lượng rồi bấm Phát ở đây.",
    )
}

/// Màn hình đang xem.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Playing,
    Playlists,
    Library,
}

/// Trạng thái riêng của giao diện giữa các khung hình.
#[derive(Debug)]
pub struct UiState {
    pub seek: SeekBar,
    /// Vị trí thanh âm lượng 0..=1.
    pub volume: f32,
    pub queue: QueueView,
    pub library: LibraryView,
    pub playlists: PlaylistView,
    pub tab: Tab,
}

impl UiState {
    pub fn new(volume: f32) -> Self {
        Self {
            seek: SeekBar::default(),
            volume: volume.clamp(0.0, 1.0),
            queue: QueueView::default(),
            library: LibraryView::default(),
            playlists: PlaylistView::default(),
            tab: Tab::default(),
        }
    }
}

/// Dữ liệu chỉ đọc để vẽ một khung hình.
pub struct UiView<'a> {
    pub status: &'a PlayerStatus,
    pub devices: &'a [DeviceInfo],
    pub devices_loading: bool,
    pub device_list_error: Option<&'a str>,
    /// Thiết bị đã lưu chưa kết nối (tên).
    pub device_missing: Option<&'a str>,
    /// ID đang chọn (`None` = mặc định).
    pub selected_id: Option<&'a str>,
    /// Cấu hình đã lưu của thiết bị đang chọn.
    pub profile: DeviceProfile,
    /// Đang quét thư mục: số file đã thấy.
    pub scanning: Option<usize>,
    /// Báo nhẹ về lần quét vừa xong hoặc về phiên trước.
    pub notice: Option<&'a str>,
    /// Vì sao cài đặt hoặc phiên không được lưu (cửa sổ thứ hai, đĩa đầy...).
    pub not_saving: Option<&'a str>,
    /// Có hộp thoại của app đang mở: danh sách không nhận phím.
    pub dialog_open: bool,
    pub library: &'a LibraryState,
    pub shelf: ShelfView<'a>,
    /// Phát được từ thư viện: đã có danh sách thiết bị và không đang thử DoP.
    pub library_can_play: bool,
    /// Sang mini player được: không có hộp hỏi hay hộp chọn file nào đang mở.
    pub can_mini: bool,
}

/// Màn hình chính.
pub fn draw_main(ui: &mut egui::Ui, state: &mut UiState, view: &UiView) -> Vec<UiAction> {
    let mut actions = Vec::new();
    // Phiên bản ở góc phải dưới; vẽ trước CentralPanel để luôn có chỗ khi cửa sổ thấp.
    egui::Panel::bottom("phien-ban")
        .show_separator_line(false)
        .show(ui, |ui| {
            // Nút phiên bản trước, để dòng gợi ý dài không đẩy mất nó.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let text = egui::RichText::new(APP_VERSION).weak();
                let button = egui::Button::new(text).frame(false);
                if ui.add(button).on_hover_text("Giới thiệu").clicked() {
                    actions.push(UiAction::About);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let text = egui::RichText::new(match state.tab {
                        Tab::Playing => KEY_HINT,
                        Tab::Playlists => PLAYLIST_KEYS,
                        Tab::Library => "Space: phát/tạm dừng",
                    })
                    .weak();
                    ui.add(egui::Label::new(text).truncate());
                });
            });
        });
    egui::CentralPanel::default().show(ui, |ui| {
        let s = view.status;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut state.tab, Tab::Playing, "Đang phát");
            ui.selectable_value(&mut state.tab, Tab::Playlists, "Playlist");
            ui.selectable_value(&mut state.tab, Tab::Library, "Thư viện");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mini = ui
                    .add_enabled(view.can_mini, egui::Button::new(TO_MINI))
                    .on_hover_text("Cửa sổ nhỏ, luôn nằm trên các cửa sổ khác")
                    .on_disabled_hover_text("Đóng hộp đang mở trước");
                if mini.clicked() {
                    actions.push(UiAction::Mini(true));
                }
            });
        });
        ui.separator();
        ui.heading(
            s.path
                .as_ref()
                .and_then(|p| p.file_name())
                .map_or("Chưa mở bài nào".to_string(), |n| {
                    n.to_string_lossy().into_owned()
                }),
        );
        if let Some(p) = &s.path {
            ui.weak(p.display().to_string());
        }
        if s.opening {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(OPENING);
            });
        }
        ui.add_space(6.0);

        for n in notices(view) {
            ui.colored_label(WARN, n);
        }
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            transport(ui, view, &mut actions);
            ui.separator();
            if ui.selectable_label(s.queue.shuffle, "Trộn bài").clicked() {
                actions.push(UiAction::Player(Command::SetShuffle(!s.queue.shuffle)));
            }
            let (label, next) = repeat_button(s.queue.repeat);
            if ui
                .selectable_label(s.queue.repeat != Repeat::Off, label)
                .clicked()
            {
                actions.push(UiAction::Player(Command::SetRepeat(next)));
            }
            if s.queue.can_restore {
                ui.separator();
                let hint = "Lấy lại danh sách vừa bị thay. Bài đang nghe vẫn phát nốt.";
                if ui.button(RESTORE).on_hover_text(hint).clicked() {
                    actions.push(UiAction::Player(Command::RestoreQueue));
                }
            }
        });
        ui.add_space(6.0);

        seek_bar(ui, state, view, &mut actions);
        volume_bar(ui, state, view, 200.0, &mut actions);

        match state.tab {
            Tab::Playing => {}
            Tab::Playlists => {
                ui.separator();
                if view.scanning.is_some() {
                    ui.horizontal(|ui| draw_scanning(ui, view, &mut actions));
                }
                let cx = playlist_view::Cx {
                    shelf: &view.shelf,
                    library: &view.library.library,
                    library_version: view.library.version,
                    can_play: view.library_can_play,
                    keys: !view.dialog_open,
                };
                return state.playlists.draw(ui, &cx, &mut actions);
            }
            Tab::Library => {
                ui.separator();
                return state.library.draw(
                    ui,
                    view.library,
                    view.library_can_play,
                    &view.shelf,
                    &mut actions,
                );
            }
        }

        // Thiết bị.
        ui.horizontal(|ui| {
            ui.label("Thiết bị");
            let selected = match (view.selected_id, view.device_missing) {
                (_, Some(name)) => format!("{name} (chưa kết nối)"),
                (None, None) => "Mặc định của Windows".to_string(),
                (Some(id), None) => view
                    .devices
                    .iter()
                    .find(|d| d.id == id)
                    .map_or_else(|| id.to_string(), |d| d.name.clone()),
            };
            egui::ComboBox::from_id_salt("thiet-bi")
                .width(320.0)
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    let is_default = view.selected_id.is_none() && view.device_missing.is_none();
                    if ui
                        .selectable_label(is_default, "Mặc định của Windows")
                        .clicked()
                        && !is_default
                    {
                        actions.push(UiAction::SelectDevice(None));
                    }
                    for d in view.devices {
                        let sel = view.selected_id == Some(d.id.as_str())
                            && view.device_missing.is_none();
                        let text = if d.is_default {
                            format!("{} (mặc định)", d.name)
                        } else {
                            d.name.clone()
                        };
                        if ui.selectable_label(sel, text).clicked() && !sel {
                            actions.push(UiAction::SelectDevice(Some(d.clone())));
                        }
                    }
                });
            let refresh = ui.add_enabled(!view.devices_loading, egui::Button::new("Làm mới"));
            if refresh.clicked() {
                actions.push(UiAction::RefreshDevices);
            }
            if view.devices_loading {
                ui.spinner();
            }
        });
        let can = view.selected_id.is_some() && view.device_missing.is_none();
        draw_output_options(ui, &view.profile, can, &mut actions);
        ui.add_space(8.0);
        ui.small(format_line(s));
        ui.separator();
        draw_queue(ui, state, view, &mut actions);
    });
    state.playlists.dialogs(ui.ctx(), &view.shelf, &mut actions);
    actions
}

/// Mọi điều phải báo cho người dùng, theo thứ tự hiện. Cửa sổ lớn và mini player cùng lấy ở đây để
/// không chế độ nào sót một câu.
fn notices(view: &UiView) -> Vec<String> {
    let s = view.status;
    let missing = view.device_missing.map(|name| {
        format!(
            "Thiết bị \"{name}\" chưa kết nối. Cắm lại rồi bấm Làm mới, hoặc chọn thiết bị khác."
        )
    });
    let devices = view.device_list_error;
    let volume = hold_notice(s)
        .or(open_held_notice(s))
        .or(slept_notice(s))
        .or(refused_notice(s));
    [
        missing,
        devices.map(|e| format!("Không liệt kê được thiết bị: {e}")),
        s.error.as_ref().map(|e| e.to_string()),
        s.notice.clone(),
        view.notice.map(str::to_string),
        view.not_saving.map(str::to_string),
        view.shelf.error.as_deref().map(str::to_string),
        volume.map(str::to_string),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Có bài để điều khiển. Đang mở thì vẫn dừng hay đổi bài được; bài của phiên trước thì chưa mở file.
fn has_track(s: &PlayerStatus) -> bool {
    s.info.is_some() || s.opening || s.resume.is_some()
}

/// Trước, Phát/Tạm dừng, Dừng, Kế.
fn transport(ui: &mut egui::Ui, view: &UiView, actions: &mut Vec<UiAction>) {
    let s = view.status;
    let has_track = has_track(s);
    let has_items = !s.queue.items.is_empty();
    let can_play = (has_track || has_items) && view.device_missing.is_none();
    let playing = s.state == PlayState::Playing;
    let can_stop = has_track && s.state != PlayState::Stopped;
    for (label, on, cmd) in [
        ("Trước", has_track, Command::Previous),
        (
            if playing { "Tạm dừng" } else { "Phát" },
            can_play,
            Command::TogglePause,
        ),
        ("Dừng", can_stop, Command::Stop),
        ("Kế", has_items, Command::Next),
    ] {
        if ui.add_enabled(on, egui::Button::new(label)).clicked() {
            actions.push(UiAction::Player(cmd));
        }
    }
}

fn seek_bar(ui: &mut egui::Ui, state: &mut UiState, view: &UiView, actions: &mut Vec<UiAction>) {
    let s = view.status;
    let spot = s.spot().unwrap_or(Spot::START);
    let dur = spot.total_secs().unwrap_or(0.0);
    let now = Instant::now();
    let mut v = state.seek.shown(fraction_of(spot.frame, spot.total), now);
    ui.horizontal(|ui| {
        ui.spacing_mut().slider_width = (ui.available_width() - 130.0).max(100.0);
        let resp = ui.add_enabled(
            has_track(s) && dur > 0.0,
            egui::Slider::new(&mut v, 0.0..=1.0).show_value(false),
        );
        if resp.dragged() {
            state.seek.dragging(v);
        }
        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
            let target = state.seek.release(v, now);
            actions.push(UiAction::Player(Command::Seek(target * dur)));
        }
        let shown_secs = if state.seek.is_dragging() {
            v * dur
        } else {
            spot.secs()
        };
        ui.label(format!(
            "{} / {}",
            format_time(shown_secs),
            format_time(dur)
        ));
    });
}

fn volume_bar(
    ui: &mut egui::Ui,
    state: &mut UiState,
    view: &UiView,
    width: f32,
    actions: &mut Vec<UiAction>,
) {
    ui.horizontal(|ui| {
        ui.label("Âm lượng");
        ui.spacing_mut().slider_width = width;
        // DoP bật: khoá ở mức tối đa cho mọi bài, không đụng tới giá trị đã lưu.
        let locked = view.status.config.locks_gain();
        let mut vol = if locked { 1.0 } else { state.volume };
        let slider = egui::Slider::new(&mut vol, 0.0..=1.0).show_value(false);
        let resp = ui.add_enabled(!locked, slider);
        if locked {
            ui.label("Chỉnh âm lượng trên DAC");
            return;
        }
        ui.label(format!("{:.0}%", vol * 100.0));
        if resp.changed() {
            state.volume = vol;
            actions.push(UiAction::Volume(vol));
        }
    });
}

/// Nhãn nút lặp, và chế độ kế tiếp khi bấm.
fn repeat_button(r: Repeat) -> (&'static str, Repeat) {
    match r {
        Repeat::Off => ("Lặp: tắt", Repeat::All),
        Repeat::All => ("Lặp: tất cả", Repeat::One),
        Repeat::One => ("Lặp: một bài", Repeat::Off),
    }
}

/// Hàng nút mở/thêm/xoá và danh sách đang phát.
fn draw_queue(ui: &mut egui::Ui, state: &mut UiState, view: &UiView, actions: &mut Vec<UiAction>) {
    let q = &view.status.queue;
    ui.horizontal_wrapped(|ui| {
        for (label, folder, add) in [
            ("Mở file…", false, false),
            ("Mở thư mục…", true, false),
            ("Thêm file…", false, true),
            ("Thêm thư mục…", true, true),
        ] {
            if ui.button(label).clicked() {
                actions.push(UiAction::Pick { folder, add });
            }
        }
        let clear = egui::Button::new("Xoá hết");
        if ui.add_enabled(!q.items.is_empty(), clear).clicked() {
            state.queue.clear_pressed(q, actions);
        }
        let mut text = format!("{} bài", q.items.len());
        if state.queue.selected() > 0 {
            text.push_str(&format!(" · chọn {}", state.queue.selected()));
        }
        ui.weak(text);
        if !q.items.is_empty() {
            let lib = &view.library.library;
            let find = |i: &QueueItem| Song::find(lib, &i.path);
            if state.queue.selected() > 0 {
                let chosen = || {
                    let on = q.items.iter().filter(|i| state.queue.is_selected(i.id));
                    on.map(find).collect()
                };
                playlist_view::add_menu(ui, &view.shelf, "", chosen, actions);
            }
            if playlist_view::edit_button(ui, &view.shelf, "Lưu thành playlist…", true) {
                actions.push(UiAction::AskNewPlaylist {
                    name: "Danh sách đang phát".into(),
                    songs: q.items.iter().map(find).collect(),
                });
            }
        }
        draw_scanning(ui, view, actions);
    });
    let keys = !view.dialog_open && !state.playlists.is_asking();
    state.queue.draw(ui, q, keys, actions);
}

/// Đang quét các file vừa thả hay vừa chọn.
fn draw_scanning(ui: &mut egui::Ui, view: &UiView, actions: &mut Vec<UiAction>) {
    let Some(n) = view.scanning else { return };
    ui.spinner();
    ui.label(format!("Đang quét: {n} file"));
    if ui.button("Huỷ quét").clicked() {
        actions.push(UiAction::CancelScan);
    }
}

/// Exclusive và DoP của thiết bị đang chọn. `can` = false khi dùng "mặc định của Windows" hoặc
/// thiết bị chưa kết nối.
fn draw_output_options(
    ui: &mut egui::Ui,
    p: &DeviceProfile,
    can: bool,
    actions: &mut Vec<UiAction>,
) {
    const PICK: &str = "Chọn đích danh một thiết bị để dùng";
    ui.horizontal_wrapped(|ui| {
        let mut on = p.exclusive;
        let resp = ui
            .add_enabled(can, egui::Checkbox::new(&mut on, "WASAPI Exclusive"))
            .on_disabled_hover_text(PICK);
        if resp.changed() {
            actions.push(UiAction::Exclusive(on));
        }
        ui.weak("Ứng dụng khác sẽ mất tiếng khi đang phát; trình duyệt có thể phải tải lại trang");
    });
    ui.horizontal_wrapped(|ui| {
        let allowed = p.dop_allowed();
        let mut on = p.dop && allowed;
        let resp = ui
            .add_enabled(can && allowed, egui::Checkbox::new(&mut on, "DoP tới"))
            .on_disabled_hover_text(if can {
                "Thử DoP ở mức này trước"
            } else {
                PICK
            });
        if resp.changed() {
            actions.push(UiAction::Dop(on));
        }
        ui.add_enabled_ui(can, |ui| {
            egui::ComboBox::from_id_salt("dop-max")
                .width(80.0)
                .selected_text(format!("DSD{}", p.dop_max))
                .show_ui(ui, |ui| {
                    for level in DOP_LEVELS {
                        let sel = level == p.dop_max;
                        if ui.selectable_label(sel, format!("DSD{level}")).clicked() && !sel {
                            actions.push(UiAction::DopMax(level));
                        }
                    }
                });
            if ui.button("Thử DoP…").clicked() {
                actions.push(UiAction::TestDop);
            }
        });
        if can && !allowed {
            ui.weak(format!("DSD{} chưa được thử trên thiết bị này", p.dop_max));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::output::{NegotiatedFormat, SampleLayout, WireFormat};
    use crate::playlist::model::Playlists;

    /// Kệ playlist trống, sửa được.
    pub(super) fn shelf() -> ShelfView<'static> {
        static LISTS: std::sync::LazyLock<Playlists> = std::sync::LazyLock::new(Playlists::default);
        ShelfView {
            lists: &LISTS,
            loading: false,
            locked: None,
            notices: &[],
            missing: Default::default(),
            checking: false,
            error: None,
        }
    }

    fn view_of(status: &PlayerStatus) -> UiView<'_> {
        static LIBRARY: std::sync::LazyLock<LibraryState> =
            std::sync::LazyLock::new(LibraryState::default);
        UiView {
            library: &LIBRARY,
            shelf: shelf(),
            library_can_play: true,
            can_mini: true,
            status,
            devices: &[],
            devices_loading: false,
            device_list_error: None,
            device_missing: None,
            selected_id: None,
            profile: DeviceProfile::default(),
            scanning: None,
            notice: None,
            not_saving: None,
            dialog_open: false,
        }
    }

    /// Mọi dòng chữ trên màn hình chính, kèm chỗ của nó.
    fn texts(out: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        let text = |s: &egui::epaint::ClippedShape| match &s.shape {
            egui::Shape::Text(t) => {
                Some((t.galley.text().to_string(), t.pos + t.galley.size() / 2.0))
            }
            _ => None,
        };
        out.shapes.iter().filter_map(text).collect()
    }

    #[test]
    fn repeat_button_cycles_through_all_modes() {
        let mut r = Repeat::Off;
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(r);
            r = repeat_button(r).1;
        }
        assert_eq!(seen, [Repeat::Off, Repeat::All, Repeat::One]);
        assert_eq!(r, Repeat::Off);
    }

    #[test]
    fn volume_curve_is_square_and_clamped() {
        assert_eq!(slider_to_gain(0.0), 0.0);
        assert_eq!(slider_to_gain(0.5), 0.25);
        assert_eq!(slider_to_gain(1.0), 1.0);
        assert_eq!(slider_to_gain(1.5), 1.0);
        assert_eq!(slider_to_gain(-1.0), 0.0);
        assert_eq!(slider_to_gain(f32::NAN), 0.0);
    }

    #[test]
    fn seek_bar_ignores_playback_while_dragging() {
        let t0 = Instant::now();
        let mut b = SeekBar::default();
        assert_eq!(b.shown(0.1, t0), 0.1);
        b.dragging(0.7);
        assert_eq!(
            b.shown(0.2, t0),
            0.7,
            "đang kéo: không nhảy theo vị trí phát"
        );
        assert_eq!(b.shown(0.3, t0), 0.7);
        assert_eq!(b.release(0.72, t0), 0.72);
        // Vừa thả: giữ giá trị đã chọn tới khi player tới nơi.
        assert_eq!(b.shown(0.3, t0 + Duration::from_millis(50)), 0.72);
        assert_eq!(b.shown(0.721, t0 + Duration::from_millis(80)), 0.721);
        assert_eq!(b.shown(0.75, t0 + Duration::from_millis(90)), 0.75);
    }

    fn space(pressed: bool, repeat: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Space,
            physical_key: None,
            pressed,
            repeat,
            modifiers,
        }
    }

    #[test]
    fn space_ignores_key_repeat() {
        let none = egui::Modifiers::NONE;
        let mut ev = vec![space(true, false, none)];
        assert!(take_space_press(&mut ev));
        assert!(ev.is_empty());
        // Giữ phím: chỉ sự kiện lặp, không toggle; vẫn lấy khỏi hàng đợi.
        let mut ev = vec![space(true, true, none), space(true, true, none)];
        assert!(!take_space_press(&mut ev));
        assert!(ev.is_empty());
        let mut ev = vec![space(false, false, none)];
        assert!(!take_space_press(&mut ev));
        // Có phím bổ trợ (vd. Ctrl+Space): không đụng tới.
        let mut ev = vec![space(true, false, egui::Modifiers::CTRL)];
        assert!(!take_space_press(&mut ev));
        assert_eq!(ev.len(), 1);
    }

    #[test]
    fn seek_bar_hold_expires() {
        let t0 = Instant::now();
        let mut b = SeekBar::default();
        b.release(0.9, t0);
        assert_eq!(b.shown(0.1, t0 + Duration::from_millis(500)), 0.9);
        assert_eq!(
            b.shown(0.1, t0 + SeekBar::HOLD + Duration::from_millis(1)),
            0.1
        );
    }

    #[test]
    fn format_line_shows_dsd_conversion() {
        let mut s = PlayerStatus::default();
        for (dsd, pcm, want) in [
            (2_822_400, 88_200, "DSF · DSD64 → PCM 88200 Hz · 2 kênh"),
            (11_289_600, 88_200, "DSF · DSD256 → PCM 88200 Hz · 2 kênh"),
            (
                3_072_000,
                96_000,
                "DSF · DSD64 (48k) → PCM 96000 Hz · 2 kênh",
            ),
        ] {
            s.info = Some(StreamInfo {
                kind: StreamKind::Pcm,
                sample_rate: pcm,
                channels: 2,
                bits_per_sample: Some(1),
                total_frames: Some(1),
                codec: "dsf".into(),
                dsd_rate: Some(dsd),
            });
            let l = format_line(&s);
            assert!(l.starts_with(want), "{l}");
        }
    }

    #[test]
    fn hold_notice_matches_config() {
        let mut s = PlayerStatus::default();
        assert_eq!(hold_notice(&s), None);
        s.awaiting_play = true;
        assert!(hold_notice(&s).is_some_and(|t| t.starts_with("Đã đổi chế độ")));
        s.config.exclusive = true;
        s.config.dop_max = Some(64);
        assert!(hold_notice(&s).is_some_and(|t| t.contains("mức tối đa")));
    }

    #[test]
    fn main_screen_draws_in_every_output_state() {
        let ctx = egui::Context::default();
        for (selected, dop) in [(None, false), (Some("dac"), false), (Some("dac"), true)] {
            let mut profile = DeviceProfile::default();
            profile.confirm(64);
            profile.set_dop(dop);
            let status = PlayerStatus {
                config: profile.config(),
                awaiting_play: dop,
                ..Default::default()
            };
            let mut state = UiState::new(0.3);
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let view = UiView {
                    selected_id: selected,
                    profile: profile.clone(),
                    ..view_of(&status)
                };
                assert_eq!(draw_main(ui, &mut state, &view), []);
            });
            out.textures_delta.clear();
            assert!(
                out.shapes.iter().any(|s| matches!(
                    &s.shape,
                    egui::Shape::Text(t) if t.galley.text() == APP_VERSION
                )),
                "phải hiện phiên bản app"
            );
            assert_eq!(state.volume, 0.3, "khoá không đổi giá trị thanh trượt");
        }
    }

    /// Vẽ mini tới khi cửa sổ cao bằng nội dung, rồi trả lệnh, chữ và chiều cao.
    fn draw_mini(
        ctx: &egui::Context,
        state: &mut UiState,
        view: &UiView,
        events: Vec<egui::Event>,
    ) -> (Vec<UiAction>, Vec<(String, egui::Pos2)>, f32) {
        let mut height = 150.0;
        let mut last = Default::default();
        for i in 0..4 {
            let size = egui::vec2(crate::shape::MINI_WIDTH[0], height);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events: if i == 3 { events.clone() } else { Vec::new() },
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut out = ctx.run_ui(input, |ui| {
                // `run_ui` có thể vẽ lại khung hình khi cỡ chữ đổi.
                (actions, height) = mini::draw(ui, state, view);
            });
            out.textures_delta.clear();
            for s in &out.shapes {
                if let egui::Shape::Text(t) = &s.shape
                    && i == 3
                    && !t.galley.text().is_empty()
                {
                    let r = t.visual_bounding_rect();
                    assert!(
                        s.clip_rect.expand(1.0).contains_rect(r),
                        "bị cắt: {:?}",
                        t.galley.text()
                    );
                }
            }
            last = (actions, texts(&out), height);
        }
        last
    }

    /// Mọi lời báo của cửa sổ lớn đều có ở mini, đủ chữ, và mini cao thêm cho vừa.
    #[test]
    fn mini_shows_every_notice_in_full() {
        let ctx = egui::Context::default();
        let quiet = PlayerStatus::default();
        let plain = draw_mini(&ctx, &mut UiState::new(0.3), &view_of(&quiet), vec![]).2;
        let mut dop = DeviceProfile::default();
        dop.confirm(64);
        dop.set_dop(true);
        let held = [
            PlayerStatus {
                awaiting_play: true,
                config: dop.config(),
                ..Default::default()
            },
            PlayerStatus {
                awaiting_play: true,
                ..Default::default()
            },
            PlayerStatus {
                open_held: true,
                ..Default::default()
            },
            PlayerStatus {
                slept: true,
                ..Default::default()
            },
            PlayerStatus {
                remote_refused: true,
                error: Some(crate::engine::player::PlayerError::DeviceLost),
                notice: Some("Không mở được \"x.flac\": file hỏng".into()),
                ..Default::default()
            },
        ];
        for status in &held {
            let view = UiView {
                device_missing: Some("Loa phòng khách có tên rất dài"),
                device_list_error: Some("lỗi liệt kê"),
                notice: Some("Đã bỏ 2 file không phải nhạc"),
                not_saving: Some("Không lưu được cài đặt: đĩa đầy"),
                ..view_of(status)
            };
            let want = notices(&view);
            assert!(want.len() >= 5, "{want:?}");
            let mut state = UiState::new(0.3);
            let (_, seen, height) = draw_mini(&ctx, &mut state, &view, vec![]);
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                draw_main(ui, &mut state, &view);
            });
            out.textures_delta.clear();
            let large = texts(&out);
            for n in want {
                assert!(seen.iter().any(|(t, _)| *t == n), "mini thiếu: {n}");
                assert!(large.iter().any(|(t, _)| *t == n), "cửa sổ lớn thiếu: {n}");
            }
            assert!(height > plain + 50.0, "{height} so với {plain}");
        }
    }

    #[test]
    fn mini_buttons_send_the_same_actions() {
        let ctx = egui::Context::default();
        let status = PlayerStatus {
            path: Some("D:/Nhạc/Diễm xưa.dsf".into()),
            state: PlayState::Paused,
            resume: Some(Spot {
                frame: 83 * 88_200,
                rate: 88_200,
                total: Some(296 * 88_200),
            }),
            ..Default::default()
        };
        let mut state = UiState::new(0.3);
        let view = view_of(&status);
        let seen = draw_mini(&ctx, &mut state, &view, vec![]).1;
        let find = |want: &str| seen.iter().find(|(t, _)| t == want).expect("có chữ").1;
        find("Diễm xưa");
        find("1:23 / 4:56");
        find("30%");
        let mut click = |view: &UiView, pos| {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            draw_mini(&ctx, &mut state, view, vec![egui::Event::PointerMoved(pos)]);
            draw_mini(&ctx, &mut state, view, vec![button(true)]);
            draw_mini(&ctx, &mut state, view, vec![button(false)]).0
        };
        for (label, want) in [
            ("Phát", UiAction::Player(Command::TogglePause)),
            ("Trước", UiAction::Player(Command::Previous)),
            ("Dừng", UiAction::Player(Command::Stop)),
            ("Mở lớn", UiAction::Mini(false)),
        ] {
            assert_eq!(click(&view, find(label)), [want], "{label}");
        }
        // Thiết bị chưa cắm: không phát được, như cửa sổ lớn.
        let missing = UiView {
            device_missing: Some("DAC"),
            ..view_of(&status)
        };
        assert_eq!(click(&missing, find("Phát")), []);
    }

    #[test]
    fn mini_locks_the_volume_with_dop() {
        let ctx = egui::Context::default();
        let mut p = DeviceProfile::default();
        p.confirm(64);
        p.set_dop(true);
        let status = PlayerStatus {
            config: p.config(),
            ..Default::default()
        };
        let mut state = UiState::new(0.3);
        let (actions, seen, _) = draw_mini(&ctx, &mut state, &view_of(&status), vec![]);
        assert_eq!(actions, []);
        assert!(seen.iter().any(|(t, _)| t == "Chỉnh âm lượng trên DAC"));
        assert!(!seen.iter().any(|(t, _)| t.ends_with('%')));
        assert_eq!(state.volume, 0.3, "khoá không đổi giá trị thanh trượt");
    }

    /// Lời nhắc vặn nhỏ âm lượng phải thấy được ở mọi thẻ.
    #[test]
    fn hold_notice_is_shown_on_every_tab() {
        let ctx = egui::Context::default();
        let waiting = PlayerStatus {
            awaiting_play: true,
            remote_refused: true,
            ..Default::default()
        };
        assert_eq!(refused_notice(&waiting), None, "một lời nhắc là đủ");
        let refused = PlayerStatus {
            remote_refused: true,
            ..Default::default()
        };
        let slept = PlayerStatus {
            slept: true,
            ..refused.clone()
        };
        assert_eq!(refused_notice(&slept), None, "một lời nhắc là đủ");
        let held = PlayerStatus {
            open_held: true,
            ..slept.clone()
        };
        assert_eq!((slept_notice(&held), refused_notice(&held)), (None, None));
        let cases = [
            (&waiting, hold_notice(&waiting)),
            (&slept, slept_notice(&slept)),
            (&held, open_held_notice(&held)),
            (&refused, refused_notice(&refused)),
        ];
        let tabs = [Tab::Playing, Tab::Playlists, Tab::Library];
        for (tab, (status, notice)) in tabs.into_iter().flat_map(|t| cases.map(|c| (t, c))) {
            let notice = notice.expect("có lời nhắc");
            let mut state = UiState::new(0.3);
            state.tab = tab;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                assert_eq!(draw_main(ui, &mut state, &view_of(status)), []);
            });
            out.textures_delta.clear();
            let seen = out
                .shapes
                .iter()
                .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == notice));
            assert!(seen, "{tab:?}");
        }
    }

    /// Cửa sổ thứ hai không lưu cài đặt và phiên: người dùng phải biết dù đang xem thẻ nào.
    #[test]
    fn not_saving_is_shown_on_every_tab() {
        let ctx = egui::Context::default();
        let status = PlayerStatus::default();
        for tab in [Tab::Playing, Tab::Playlists, Tab::Library] {
            let mut state = UiState::new(0.3);
            state.tab = tab;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let view = UiView {
                    notice: Some("phiên trước bị hỏng"),
                    not_saving: Some("cửa sổ khác đang mở"),
                    ..view_of(&status)
                };
                assert_eq!(draw_main(ui, &mut state, &view), []);
            });
            out.textures_delta.clear();
            let seen = texts(&out);
            for want in ["phiên trước bị hỏng", "cửa sổ khác đang mở"] {
                assert!(seen.iter().any(|(t, _)| t == want), "{tab:?}: {want}");
            }
        }
    }

    /// Vừa mở lại app, chưa mở file nào: thấy tên bài và chỗ đang nghe dở, bấm Phát được, tua
    /// được.
    #[test]
    fn a_track_of_the_last_session_shows_where_it_will_continue() {
        let ctx = egui::Context::default();
        let status = PlayerStatus {
            path: Some("D:/Nhạc/Diễm xưa.dsf".into()),
            state: PlayState::Paused,
            resume: Some(Spot {
                frame: 83 * 88_200,
                rate: 88_200,
                total: Some(296 * 88_200),
            }),
            ..Default::default()
        };
        let mut state = UiState::new(0.3);
        let mut frame = |events| {
            let size = egui::vec2(900.0, 600.0);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut out = ctx.run_ui(input, |ui| {
                actions.extend(draw_main(ui, &mut state, &view_of(&status)));
            });
            out.textures_delta.clear();
            (actions, texts(&out))
        };
        frame(vec![]);
        let seen = frame(vec![]).1;
        let find = |want: &str| {
            let found = seen.iter().find(|(t, _)| t == want);
            found
                .unwrap_or_else(|| panic!("thiếu {want:?}: {seen:?}"))
                .1
        };
        find("Diễm xưa.dsf");
        let time = find("1:23 / 4:56");
        let mut click = |pos| {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(vec![egui::Event::PointerMoved(pos)]);
            let mut actions = frame(vec![button(true)]).0;
            actions.extend(frame(vec![button(false)]).0);
            actions
        };
        assert_eq!(
            click(find("Phát")),
            [UiAction::Player(Command::TogglePause)]
        );
        assert_eq!(click(find("Trước")), [UiAction::Player(Command::Previous)]);
        // Thanh thời gian nằm ngay bên trái dòng giờ.
        let actions = click(egui::pos2(300.0, time.y));
        assert!(
            matches!(actions[..], [UiAction::Player(Command::Seek(secs))] if secs > 0.0),
            "{actions:?}"
        );
    }

    #[test]
    fn restore_button_shows_on_every_tab_only_when_possible() {
        let ctx = egui::Context::default();
        for (tab, can_restore) in [
            (Tab::Playing, true),
            (Tab::Library, true),
            (Tab::Playing, false),
            (Tab::Library, false),
        ] {
            let mut status = PlayerStatus::default();
            std::sync::Arc::make_mut(&mut status.queue).can_restore = can_restore;
            let mut state = UiState::new(0.3);
            state.tab = tab;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                draw_main(ui, &mut state, &view_of(&status));
            });
            out.textures_delta.clear();
            let seen = out
                .shapes
                .iter()
                .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == RESTORE));
            assert_eq!(seen, can_restore, "{tab:?}");
        }
    }

    #[test]
    fn opening_a_slow_file_is_shown_on_every_tab() {
        let ctx = egui::Context::default();
        for (tab, opening) in [
            (Tab::Playing, true),
            (Tab::Library, true),
            (Tab::Playing, false),
        ] {
            let status = PlayerStatus {
                opening,
                path: Some("a.dsf".into()),
                ..Default::default()
            };
            let mut state = UiState::new(0.3);
            state.tab = tab;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                draw_main(ui, &mut state, &view_of(&status));
            });
            out.textures_delta.clear();
            let seen = out
                .shapes
                .iter()
                .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == OPENING));
            assert_eq!(seen, opening, "{tab:?}");
        }
    }

    #[test]
    fn clicking_version_opens_about() {
        let ctx = egui::Context::default();
        let status = PlayerStatus::default();
        let mut state = UiState::new(0.3);
        let size = egui::vec2(900.0, 600.0);
        let mut frame = |events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut out = ctx.run_ui(input, |ui| {
                actions.extend(draw_main(ui, &mut state, &view_of(&status)));
            });
            out.textures_delta.clear();
            let version = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == APP_VERSION => {
                    Some(t.pos + t.galley.size() / 2.0)
                }
                _ => None,
            });
            (actions, version)
        };
        frame(vec![]);
        let pos = frame(vec![]).1.expect("có chữ phiên bản");
        assert!(pos.x > size.x - 80.0 && pos.y > size.y - 40.0, "{pos:?}");
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(pos)]);
        assert_eq!(frame(vec![button(true)]).0, []);
        assert_eq!(frame(vec![button(false)]).0, [UiAction::About]);
    }

    #[test]
    fn format_line_shows_dop() {
        let s = PlayerStatus {
            info: Some(StreamInfo {
                kind: StreamKind::Dop,
                sample_rate: 352_800,
                channels: 2,
                bits_per_sample: Some(1),
                total_frames: Some(1),
                codec: "dsf".into(),
                dsd_rate: Some(5_644_800),
            }),
            ..Default::default()
        };
        let l = format_line(&s);
        assert!(
            l.starts_with("DSF · DSD128 → DoP 352800 Hz · 2 kênh"),
            "{l}"
        );
    }

    #[test]
    fn format_line_shows_source_output_and_underruns() {
        let mut s = PlayerStatus::default();
        assert_eq!(format_line(&s), "");
        s.info = Some(StreamInfo {
            kind: StreamKind::Pcm,
            sample_rate: 96_000,
            channels: 2,
            bits_per_sample: Some(24),
            total_frames: Some(1),
            codec: "flac".into(),
            dsd_rate: None,
        });
        s.underruns = 3;
        let l = format_line(&s);
        assert!(l.starts_with("FLAC · 96000 Hz · 24 bit · 2 kênh"));
        assert!(l.ends_with("underrun: 3"));
        s.negotiated = Some(NegotiatedFormat {
            device_id: "x".into(),
            device_name: "Tai nghe".into(),
            mode: ShareMode::Shared,
            wire: WireFormat::Pcm,
            sample_rate: 96_000,
            channels: 2,
            layout: SampleLayout::F32,
            mixer_rate: 48_000,
            buffer_frames: 4800,
        });
        let l = format_line(&s);
        assert!(l.contains("Tai nghe (Shared 96000 Hz 32 bit float)"));
        assert!(l.contains("Windows đổi sang 48000 Hz"));
        assert!(!l.contains("bit-perfect") && !l.contains("trễ"));

        s.config.exclusive = true;
        s.fallback = Some("Exclusive: lý do; đang dùng Shared".into());
        assert!(format_line(&s).contains("Exclusive: lý do; đang dùng Shared"));

        s.fallback = None;
        s.volume = 1.0;
        s.late_wakes = 2;
        if let Some(n) = &mut s.negotiated {
            n.mode = ShareMode::Exclusive;
            n.layout = SampleLayout::I24In32;
            n.mixer_rate = 0;
        }
        let l = format_line(&s);
        assert!(l.contains("(Exclusive 96000 Hz 24 bit trong 32) · bit-perfect"));
        assert!(l.ends_with("underrun: 3 · trễ: 2"));
    }
}

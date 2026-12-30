//! Thẻ "Thư viện": xem theo album, nghệ sĩ, thể loại, bài; tìm; thư mục gốc và tiến độ quét.
//! Chỉ vẽ và trả lệnh, không chạm đĩa.

use std::path::PathBuf;
use std::rc::Rc;

use eframe::egui;
use egui::{Color32, Rect, Sense, TextWrapMode, pos2, vec2};

use super::covers::Covers;
use super::playlist_view::add_menu;
use super::{UiAction, WARN};
use crate::engine::player::position::format_time;
use crate::library::db::{RootRow, TagState};
use crate::library::drive::DriveKind;
use crate::library::fold::Query;
use crate::library::model::{Album, Cover, Library, Track, Unread};
use crate::library::worker::{LibraryCmd, LibraryState};
use crate::playlist::ShelfView;
use crate::playlist::model::Song;

const VIRTUAL_WHY: &str = "Đây là ổ ảo (đám mây) hoặc TMedia không chắc là ổ thật. Đọc thẻ ở đây \
     có thể tải cả file nhạc về máy, nên chỉ dùng tên file và thư mục.";

/// Việc đang chờ người dùng xác nhận.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
    RemoveRoot(i64),
    ReadTags(i64),
    RereadAll,
    RemoveMissing,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Mode {
    #[default]
    Albums,
    Artists,
    Genres,
    Tracks,
}

/// Kết quả của ô tìm.
#[derive(Debug)]
struct Hits {
    version: u64,
    search: String,
    tracks: Vec<usize>,
    /// Album nào có bài khớp, theo chỉ số album.
    albums: Vec<bool>,
}

/// Dữ liệu của một khung hình.
struct Cx<'a> {
    state: &'a LibraryState,
    lib: &'a Library,
    can_play: bool,
    shelf: &'a ShelfView<'a>,
}

/// Một dòng trong danh sách bài.
enum Line {
    Disc(u32),
    Track(usize),
}

/// Rộng từ đây thì danh sách nghệ sĩ/thể loại nằm cạnh danh sách album.
pub(super) const TWO_COLUMNS: f32 = 720.0;
pub(super) const GROUP_WIDTH: f32 = 230.0;

/// Cạnh nhỏ nhất của bìa trong lưới, và khoảng cách giữa các ô.
const TILE: f32 = 150.0;
const GAP: f32 = 12.0;
/// Ít hơn số ảnh giữ trong bộ nhớ, để không phải nạp lại mỗi khung hình.
const MAX_TILES: usize = 110;
/// Cạnh bìa ở trang album.
const PAGE_COVER: f32 = 96.0;

const NO_TAGS_KEPT: &str = "Một thư mục cũ đang đặt \"Không đọc thẻ\", nên thư mục này cũng sẽ \
     không đọc thẻ.";
const GONE: &str = "Không truy cập được file. Kiểm tra ổ đĩa rồi quét lại.";
const GET_COVER: &str = "Lấy ảnh bìa album này";
const CHECKING: &str = "Đang kiểm tra lại ổ… Khi bài hết mờ thì nhấp đúp lại để phát.";
pub(super) const WAIT: &str = "Chưa phát được lúc này: đang tìm thiết bị hoặc đang thử DoP.";

#[derive(Debug, Default)]
pub struct LibraryView {
    mode: Mode,
    search: String,
    hits: Option<Rc<Hits>>,
    /// Nghệ sĩ hoặc thể loại đang chọn.
    group: Option<String>,
    /// ID một bài của album đang xem.
    open: Option<i64>,
    /// ID bài đang chọn.
    selected: Option<i64>,
    /// Vì sao cú nhấp đúp vừa rồi không phát.
    notice: Option<&'static str>,
    folders_open: bool,
    confirm: Option<Confirm>,
    /// Các câu hỏi (gỡ bài, gộp thư mục) người dùng đã trả lời không.
    kept: Vec<u64>,
    /// Đang hỏi có gộp thư mục không.
    merging: bool,
    /// Đã nhờ kiểm tra lại một thư mục gốc: `LibraryState::rechecks` lúc đó.
    rechecking: Option<u64>,
    /// Album dạng danh sách chữ thay vì lưới bìa.
    as_list: bool,
    covers: Covers,
}

/// "1,2 GB", "35 MB".
pub fn format_size(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0).replace('.', ",")
    } else {
        format!("{} MB", (mb.ceil() as u64).max(1))
    }
}

/// "DSD64", "FLAC 96 kHz/24", hoặc đuôi file khi chưa đọc thẻ.
pub(super) fn format_name(t: &Track) -> String {
    let mut s = t.format();
    if t.tags.dsd_rate.is_some() {
        return s;
    }
    if let Some(rate) = t.tags.sample_rate {
        let khz = (f64::from(rate) / 1000.0).to_string().replace('.', ",");
        s.push_str(&format!(" {khz} kHz"));
    }
    if let Some(bits) = t.tags.bits {
        s.push_str(&format!("/{bits}"));
    }
    s
}

fn state_name(t: &Track) -> &'static str {
    match t.state {
        _ if t.missing => "không truy cập được",
        _ if t.cloud => "chưa tải về",
        TagState::Pending => "chưa đọc thẻ",
        TagState::Damaged => "file có lỗi",
        TagState::Read => "",
    }
}

fn read_album_label(u: Unread) -> String {
    format!(
        "Đọc thẻ album này ({} bài, có thể tải tới {})",
        u.count,
        format_size(u.bytes)
    )
}

/// Bấm nút, bỏ qua cú thứ hai của một lần nhấp đúp: nhấp đúp vào album mở trang album, và cú thứ
/// hai rơi vào nút vừa hiện ra dưới con trỏ.
pub(super) fn pressed(resp: &egui::Response) -> bool {
    resp.clicked() && !resp.double_clicked() && !resp.triple_clicked()
}

fn read_album_button(ui: &mut egui::Ui, cx: &Cx, t: &Track, actions: &mut Vec<UiAction>) {
    let same = |o: &Track| o.root == t.root && o.folder == t.folder;
    let unread = cx.lib.unread(same);
    let label = if unread.count > 0 {
        read_album_label(unread)
    } else {
        // Đọc thẻ trước khi có tính năng bìa, hoặc lần trước bị huỷ giữa chừng.
        let quiet = cx.lib.roots.iter().any(|r| r.id == t.root && r.no_tags);
        let mut albums = cx.lib.albums.iter();
        let bare = |a: &Album| {
            let first = a.tracks.first().map(|&i| &cx.lib.tracks[i]);
            a.cover == Cover::Unknown && !a.gone && first.is_some_and(same)
        };
        if !quiet || !albums.any(bare) {
            return;
        }
        GET_COVER.to_string()
    };
    let button = egui::Button::new(label);
    let resp = ui
        .add_enabled(cx.state.progress.is_none(), button)
        .on_disabled_hover_text("Đang quét: chờ xong hoặc bấm Huỷ trước");
    if pressed(&resp) {
        actions.push(UiAction::Library(LibraryCmd::ReadAlbum {
            root: t.root,
            folder: t.folder.clone(),
        }));
    }
}

/// Danh sách cuộn, chỉ vẽ các dòng đang thấy.
pub(super) fn rows(
    ui: &mut egui::Ui,
    salt: impl egui::AsIdSalt,
    count: usize,
    mut draw: impl FnMut(&mut egui::Ui, usize, Rect, &egui::Response),
) {
    ui.scope(|ui| {
        let height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical()
            .id_salt(salt)
            .auto_shrink(false)
            .show_rows(ui, height, count, |ui, range| {
                for i in range {
                    let size = vec2(ui.available_width(), height);
                    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                    draw(ui, i, rect, &resp);
                }
            });
    });
}

/// Lưới album: số cột, cạnh ô bìa, chiều cao cả ô.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Tiles {
    columns: usize,
    side: f32,
    height: f32,
}

/// Bìa rộng ít nhất [`TILE`]; cửa sổ lớn thì to dần để số ô nhìn thấy không quá [`MAX_TILES`].
fn tiles(area: egui::Vec2, text: f32) -> Tiles {
    let mut want = TILE;
    loop {
        let columns = (((area.x + GAP) / (want + GAP)) as usize).max(1);
        let side = ((area.x + GAP) / columns as f32 - GAP).max(1.0);
        let height = side + text + GAP;
        // Một dòng ô có thể hiện dở ở cả hai đầu.
        let rows = (area.y / height).ceil() as usize + 1;
        if columns * rows <= MAX_TILES || columns == 1 {
            return Tiles {
                columns,
                side,
                height,
            };
        }
        want += 10.0;
    }
}

/// Vẽ bìa trong ô vuông, giữ tỉ lệ. `false`: chưa có ảnh.
fn paint_cover(ui: &egui::Ui, covers: &mut Covers, a: &Album, square: Rect) -> bool {
    let Cover::File(name) = &a.cover else {
        return false;
    };
    let Some(texture) = covers.get(name) else {
        return false;
    };
    let size = texture.resolution_vec2();
    let rect = Rect::from_center_size(
        square.center(),
        size * (square.width() / size.max_elem().max(1.0)),
    );
    let tint = if a.gone {
        Color32::from_white_alpha(90)
    } else {
        Color32::WHITE
    };
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    ui.painter().image(texture.id(), rect, uv, tint);
    true
}

impl LibraryView {
    pub fn new(covers_dir: PathBuf, as_list: bool) -> Self {
        Self {
            as_list,
            covers: Covers::new(covers_dir),
            ..Default::default()
        }
    }

    /// Đang mở hộp thoại: phím tắt của cửa sổ phải nghỉ.
    pub fn is_asking(&self) -> bool {
        self.folders_open || self.confirm.is_some() || self.merging
    }

    /// Một ảnh trong `covers/` cho mini player, dùng chung chỗ giữ ảnh với lưới bìa. Gọi thay cho
    /// [`Self::draw`], không phải thêm vào.
    pub fn cover(
        &mut self,
        ctx: &egui::Context,
        version: u64,
        name: &str,
    ) -> Option<egui::TextureHandle> {
        self.covers.begin(ctx, version);
        let texture = self.covers.get(name).cloned();
        self.covers.end(ctx);
        texture
    }

    /// `can_play`: đã có danh sách thiết bị và không đang thử DoP.
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        s: &LibraryState,
        can_play: bool,
        shelf: &ShelfView,
        actions: &mut Vec<UiAction>,
    ) {
        if let Some(why) = &s.disabled {
            ui.colored_label(WARN, format!("Không dùng được thư viện: {why}"));
            ui.label("Mở file và thư mục ở thẻ Đang phát vẫn bình thường.");
            return;
        }
        if !s.ready {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Đang mở thư viện…");
            });
            return;
        }
        let lib = &s.library;
        if self.rechecking.is_some_and(|n| s.rechecks > n) {
            self.rechecking = None;
            self.notice.take_if(|n| *n == CHECKING);
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button("Thư mục…").clicked() {
                self.folders_open = true;
            }
            let can_scan = s.progress.is_none() && !lib.roots.is_empty();
            if ui
                .add_enabled(can_scan, egui::Button::new("Quét lại"))
                .clicked()
            {
                actions.push(UiAction::Library(LibraryCmd::Scan));
            }
            if ui
                .add_enabled(can_scan, egui::Button::new("Đọc lại toàn bộ thẻ…"))
                .clicked()
            {
                self.confirm = Some(Confirm::RereadAll);
            }
            let gone = lib.missing().len();
            if gone > 0 {
                let label = format!("Gỡ các bài không truy cập được ({gone})…");
                let resp = ui
                    .add_enabled(s.progress.is_none(), egui::Button::new(label))
                    .on_disabled_hover_text("Đang quét: chờ xong hoặc bấm Huỷ trước");
                if resp.clicked() {
                    self.confirm = Some(Confirm::RemoveMissing);
                }
            }
            ui.weak(format!("{} bài", lib.tracks.len()));
            if let Some(p) = &s.progress {
                ui.spinner();
                ui.label(match p.total {
                    Some(n) => format!("Đang đọc thẻ: {}/{n}", p.done),
                    None => format!("Đang duyệt thư mục: {} file", p.done),
                });
            }
            if let Some((done, total)) = s.covers {
                ui.weak(format!("Đang tạo ảnh bìa: {done}/{total}"));
            }
            if (s.progress.is_some() || s.covers.is_some()) && ui.button("Huỷ").clicked() {
                actions.push(UiAction::CancelLibrary);
            }
        });
        if let Some(p) = &s.progress {
            let text = egui::RichText::new(&p.current).weak().small();
            ui.add(egui::Label::new(text).truncate());
        }
        for n in s.notices.iter() {
            ui.colored_label(WARN, n);
        }

        self.removals(ui, s, actions);
        self.search_bar(ui, actions);
        ui.separator();
        let cx = Cx {
            state: s,
            lib,
            can_play,
            shelf,
        };
        self.details(ui, &cx, actions);
        self.covers.begin(ui.ctx(), s.version);
        self.content(ui, &cx, actions);
        self.covers.end(ui.ctx());
        self.folders(ui.ctx(), s, actions);
        self.confirmation(ui.ctx(), lib, actions);
        self.merge_question(ui.ctx(), s, actions);
    }

    /// Lần quét thấy quá nhiều bài biến mất: hỏi trước khi gỡ.
    fn removals(&mut self, ui: &mut egui::Ui, s: &LibraryState, actions: &mut Vec<UiAction>) {
        for r in s.removals.iter() {
            if self.kept.contains(&r.number) {
                continue;
            }
            ui.horizontal_wrapped(|ui| {
                let n = r.ids.len();
                let text = format!(
                    "{}: {n}/{} bài không còn trên đĩa. Gỡ khỏi thư viện?",
                    r.path.display(),
                    r.total
                );
                ui.colored_label(WARN, text);
                let idle = s.progress.is_none();
                let remove = egui::Button::new(format!("Gỡ {n} bài"));
                if ui.add_enabled(idle, remove).clicked() {
                    let cmd = LibraryCmd::RemoveMissing(r.ids.clone());
                    actions.push(UiAction::Library(cmd));
                }
                if ui.button("Giữ lại").clicked() {
                    self.kept.push(r.number);
                }
            });
        }
    }

    /// Thư mục vừa thêm chứa các thư mục đã có.
    fn merge_question(
        &mut self,
        ctx: &egui::Context,
        s: &LibraryState,
        actions: &mut Vec<UiAction>,
    ) {
        let ask = s.merges.iter().find(|m| !self.kept.contains(&m.number));
        self.merging = ask.is_some();
        let Some(m) = ask else { return };
        let modal = egui::Modal::new(egui::Id::unique("gop-thu-muc")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading("Gộp vào thư mục này?");
            ui.label(m.path.display().to_string());
            ui.add_space(4.0);
            ui.label("Thư viện đã có các thư mục nằm trong đó:");
            for p in m.inside.iter().take(8) {
                ui.weak(p.display().to_string());
            }
            if m.inside.len() > 8 {
                ui.weak(format!("… và {} thư mục nữa", m.inside.len() - 8));
            }
            ui.label("Gộp thì các bài cũ giữ nguyên thẻ đã đọc và không bị nhân đôi.");
            if m.no_tags {
                ui.colored_label(WARN, NO_TAGS_KEPT);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| (ui.button("Gộp").clicked(), ui.button("Không").clicked()))
                .inner
        });
        let (yes, no) = modal.inner;
        if yes {
            let cmd = LibraryCmd::MergeRoots(m.path.clone());
            actions.push(UiAction::Library(cmd));
        }
        if yes || no || modal.should_close() {
            self.kept.push(m.number);
            self.merging = false;
        }
    }

    fn search_bar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<UiAction>) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Tìm");
            let edit = egui::TextEdit::singleline(&mut self.search)
                .hint_text("tên bài, nghệ sĩ, album…")
                .desired_width(200.0);
            let mut changed = ui.add(edit).changed();
            let clear = egui::Button::new("Xoá chữ");
            if ui.add_enabled(!self.search.is_empty(), clear).clicked() {
                self.search.clear();
                changed = true;
            }
            ui.separator();
            for (mode, label) in [
                (Mode::Albums, "Album"),
                (Mode::Artists, "Nghệ sĩ"),
                (Mode::Genres, "Thể loại"),
                (Mode::Tracks, "Bài"),
            ] {
                if ui.selectable_label(self.mode == mode, label).clicked() {
                    self.mode = mode;
                    self.group = None;
                    changed = true;
                }
            }
            if self.mode != Mode::Tracks {
                ui.separator();
                for (as_list, label) in [(false, "Lưới"), (true, "Danh sách")] {
                    let on = self.as_list == as_list;
                    if ui.selectable_label(on, label).clicked() && !on {
                        self.as_list = as_list;
                        actions.push(UiAction::LibraryAsList(as_list));
                    }
                }
            }
            if changed {
                // Đang xem một album thì quay ra để thấy kết quả.
                self.open = None;
                self.selected = None;
                self.notice = None;
            }
        });
    }

    /// Kết quả lọc theo ô tìm; chỉ tính lại khi thư viện hoặc chữ cần tìm đổi.
    fn hits(&mut self, s: &LibraryState) -> Rc<Hits> {
        if let Some(h) = &self.hits
            && h.version == s.version
            && h.search == self.search
        {
            return h.clone();
        }
        let lib = &s.library;
        let tracks = lib.find(&Query::new(&self.search));
        let mut albums = vec![false; lib.albums.len()];
        for &i in &tracks {
            albums[lib.album_of[i]] = true;
        }
        let h = Rc::new(Hits {
            version: s.version,
            search: self.search.clone(),
            tracks,
            albums,
        });
        self.hits = Some(h.clone());
        h
    }

    fn content(&mut self, ui: &mut egui::Ui, cx: &Cx, actions: &mut Vec<UiAction>) {
        let lib = cx.lib;
        if lib.tracks.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.weak(if lib.roots.is_empty() {
                    "Thư viện trống. Bấm \"Thư mục…\" để thêm thư mục nhạc."
                } else {
                    "Chưa có bài nào."
                });
            });
            return;
        }
        // Nhớ album qua một bài của nó: chỉ số album đổi mỗi khi thư viện đổi.
        if let Some(id) = self.open {
            match lib.tracks.iter().position(|t| t.id == id) {
                Some(i) => return self.album_page(ui, cx, lib.album_of[i], actions),
                None => self.open = None,
            }
        }
        let hits = self.hits(cx.state);
        if hits.tracks.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| ui.weak("Không tìm thấy bài nào."));
            return;
        }
        let shown = |list: &[usize]| -> Vec<usize> {
            let keep = list.iter().copied().filter(|&a| hits.albums[a]);
            keep.collect()
        };
        let groups = match self.mode {
            Mode::Tracks => {
                let line = |&i: &usize| Line::Track(i);
                return self.track_list(ui, cx, "bai", hits.tracks.iter().map(line), actions);
            }
            Mode::Albums => {
                let all: Vec<usize> = (0..lib.albums.len()).collect();
                return self.albums(ui, lib, &shown(&all));
            }
            Mode::Artists => &lib.artists,
            Mode::Genres => &lib.genres,
        };
        let groups: Vec<(&str, Vec<usize>)> = groups
            .iter()
            .map(|g| (g.name.as_str(), shown(&g.albums)))
            .filter(|(_, albums)| !albums.is_empty())
            .collect();
        let chosen = self.group.as_ref();
        let chosen = groups.iter().find(|(n, _)| chosen.is_some_and(|c| c == n));
        if ui.available_width() >= TWO_COLUMNS {
            egui::Panel::left("nhom-thu-vien")
                .resizable(false)
                .exact_size(GROUP_WIDTH)
                .show(ui, |ui| self.group_list(ui, &groups));
            match chosen {
                Some((_, albums)) => self.albums(ui, lib, albums),
                None => {
                    ui.weak("Chọn một mục bên trái để xem album.");
                }
            }
        } else if let Some((name, albums)) = chosen {
            ui.horizontal(|ui| {
                if pressed(&ui.button("← Quay lại")) {
                    self.group = None;
                }
                ui.add(egui::Label::new(egui::RichText::new(*name).strong()).truncate());
            });
            self.albums(ui, lib, albums);
        } else {
            self.group_list(ui, &groups);
        }
    }

    fn group_list(&mut self, ui: &mut egui::Ui, groups: &[(&str, Vec<usize>)]) {
        rows(
            ui,
            ("nhom", self.mode),
            groups.len(),
            |ui, i, rect, resp| {
                let (name, albums) = &groups[i];
                let on = self.group.as_deref() == Some(*name);
                if resp.clicked() {
                    self.group = Some(name.to_string());
                }
                let v = ui.visuals();
                let count = albums.len().to_string();
                let columns = [
                    (name.to_string(), 0.82, v.text_color()),
                    (count, 0.18, faded(v, on)),
                ];
                draw_columns(ui, rect, on, &columns);
            },
        );
    }

    fn albums(&mut self, ui: &mut egui::Ui, lib: &Library, albums: &[usize]) {
        if self.as_list {
            self.album_list(ui, lib, albums);
        } else {
            self.album_grid(ui, lib, albums);
        }
    }

    fn open_album(&mut self, lib: &Library, a: &Album) {
        self.open = a.tracks.first().map(|&t| lib.tracks[t].id);
        self.selected = None;
        self.notice = None;
    }

    /// Lưới bìa, chỉ vẽ các ô đang thấy.
    fn album_grid(&mut self, ui: &mut egui::Ui, lib: &Library, albums: &[usize]) {
        let salt = ("luoi", self.mode, self.group.clone());
        ui.scope(|ui| {
            ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let line = ui.text_style_height(&egui::TextStyle::Body) + 2.0;
            let mut area = ui.available_size();
            area.x -= ui.spacing().scroll.allocated_width();
            let t = tiles(area, line * 3.0 + 4.0);
            let rows = albums.len().div_ceil(t.columns);
            egui::ScrollArea::vertical()
                .id_salt(salt)
                .auto_shrink(false)
                .show_rows(ui, t.height, rows, |ui, range| {
                    for row in range {
                        ui.horizontal(|ui| {
                            let from = row * t.columns;
                            let to = albums.len().min(from + t.columns);
                            for &i in &albums[from..to] {
                                self.tile(ui, lib, &lib.albums[i], t, line);
                                ui.add_space(GAP);
                            }
                        });
                    }
                });
        });
    }

    fn tile(&mut self, ui: &mut egui::Ui, lib: &Library, a: &Album, t: Tiles, line: f32) {
        let (rect, resp) = ui.allocate_exact_size(vec2(t.side, t.height), Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &a.title)
        });
        if resp.clicked() {
            self.open_album(lib, a);
        }
        let v = ui.visuals();
        let (mut main, mut weak) = (v.text_color(), v.weak_text_color());
        if a.gone {
            (main, weak) = (weak.gamma_multiply(0.7), weak.gamma_multiply(0.7));
        }
        let (blank, hovered) = (v.faint_bg_color, v.widgets.hovered.weak_bg_fill);
        let border = v.widgets.noninteractive.bg_stroke;
        if resp.hovered() {
            ui.painter().rect_filled(rect.expand(3.0), 4.0, hovered);
        }
        let square = Rect::from_min_size(rect.min, vec2(t.side, t.side));
        if !paint_cover(ui, &mut self.covers, a, square) {
            // Chưa có hoặc không có bìa: ô trống mang tên album.
            ui.painter()
                .rect(square, 2.0, blank, border, egui::StrokeKind::Inside);
            let inner = square.shrink(10.0);
            let mut job = egui::text::LayoutJob::simple(
                a.title.clone(),
                egui::TextStyle::Body.resolve(ui.style()),
                main,
                inner.width(),
            );
            job.halign = egui::Align::Center;
            job.wrap.max_rows = (inner.height() / line) as usize;
            let galley = ui.painter().layout_job(job);
            let top = inner.center().y - galley.size().y / 2.0;
            ui.painter()
                .galley(pos2(inner.center().x, top), galley, main);
        }
        // Dòng cuối: chỗ để file nếu trùng tên, không thì năm và định dạng.
        let about = a.place.clone().unwrap_or_else(|| {
            let year = a.year.map(|y| y.to_string());
            let parts: Vec<String> = year.into_iter().chain(a.formats.iter().cloned()).collect();
            parts.join(" · ")
        });
        let mut y = square.bottom() + 4.0;
        for (text, color) in [(a.title.clone(), main), (a.artist(), weak), (about, weak)] {
            let galley = egui::WidgetText::from(text).into_galley(
                ui,
                Some(TextWrapMode::Truncate),
                t.side,
                egui::TextStyle::Body,
            );
            ui.painter()
                .galley_with_override_text_color(pos2(rect.left(), y), galley, color);
            y += line;
        }
        resp.on_hover_text(a.folder.display().to_string());
    }

    fn album_list(&mut self, ui: &mut egui::Ui, lib: &Library, albums: &[usize]) {
        // Mỗi nghệ sĩ hay thể loại nhớ chỗ cuộn riêng.
        let salt = ("album", self.mode, self.group.clone());
        rows(ui, salt, albums.len(), |ui, i, rect, resp| {
            let a = &lib.albums[albums[i]];
            if resp.clicked() {
                self.open_album(lib, a);
            }
            if resp.hovered() {
                let fill = ui.visuals().widgets.hovered.weak_bg_fill;
                ui.painter().rect_filled(rect, 0.0, fill);
            }
            resp.clone().on_hover_text(a.folder.display().to_string());
            let mut weak = ui.visuals().weak_text_color();
            let mut main = ui.visuals().text_color();
            if a.gone {
                (main, weak) = (weak.gamma_multiply(0.7), weak.gamma_multiply(0.7));
            }
            let year = a.year.map_or(String::new(), |y| y.to_string());
            // Album trùng tên: nhường một phần cột tên cho chỗ để file.
            let title = if a.place.is_some() { 0.20 } else { 0.38 };
            let columns = [
                (a.title.clone(), title, main),
                (a.place.clone().unwrap_or_default(), 0.38 - title, weak),
                (a.artist(), 0.28, main),
                (year, 0.08, weak),
                (format!("{} bài", a.tracks.len()), 0.10, weak),
                (a.formats.join(", "), 0.16, weak),
            ];
            draw_columns(ui, rect, false, &columns);
        });
    }

    fn album_page(
        &mut self,
        ui: &mut egui::Ui,
        cx: &Cx,
        index: usize,
        actions: &mut Vec<UiAction>,
    ) {
        let lib = cx.lib;
        let a = &lib.albums[index];
        ui.horizontal_wrapped(|ui| {
            if pressed(&ui.button("← Quay lại")) {
                self.open = None;
                self.selected = None;
                self.notice = None;
            }
            let ready = lib.playable(index, None);
            let on = cx.can_play && ready.is_some();
            let play = ui.add_enabled(on, egui::Button::new("Phát album"));
            let add = ui.add_enabled(on, egui::Button::new("Thêm album vào danh sách phát"));
            let why = if cx.can_play { GONE } else { WAIT };
            let play = play.on_disabled_hover_text(why);
            let add = add.on_disabled_hover_text(why);
            if let Some((paths, start)) = ready {
                if pressed(&play) {
                    actions.push(UiAction::PlayPaths { paths, start });
                } else if pressed(&add) {
                    actions.push(UiAction::AddPaths(paths));
                }
            }
            // Cả bài đang không truy cập được: ổ chưa cắm không có nghĩa là bài không thuộc album.
            let all = || a.tracks.iter().map(|&i| Song::of(&lib.tracks[i])).collect();
            add_menu(ui, cx.shelf, &a.title, all, actions);
            if let Some(&t) = a.tracks.first() {
                read_album_button(ui, cx, &lib.tracks[t], actions);
            }
        });
        let mut about = vec![a.artist()];
        about.extend(a.year.map(|y| y.to_string()));
        about.extend(a.genres.iter().cloned());
        about.push(a.formats.join(", "));
        about.push(format!("{} bài", a.tracks.len()));
        ui.horizontal(|ui| {
            // Giữ chỗ từ lúc ảnh chưa nạp xong, để danh sách bài không nhảy.
            if matches!(a.cover, Cover::File(_)) {
                let size = vec2(PAGE_COVER, PAGE_COVER);
                let (square, _) = ui.allocate_exact_size(size, Sense::hover());
                paint_cover(ui, &mut self.covers, a, square);
            }
            ui.vertical(|ui| {
                let title = egui::RichText::new(&a.title).strong().size(17.0);
                ui.add(egui::Label::new(title).truncate());
                let about = egui::RichText::new(about.join(" · ")).weak();
                ui.add(egui::Label::new(about).truncate());
            });
        });

        let mut lines = Vec::with_capacity(a.tracks.len());
        let mut disc = None;
        for &i in &a.tracks {
            let d = lib.tracks[i].disc_no.unwrap_or(1);
            if a.multi_disc && disc != Some(d) {
                disc = Some(d);
                lines.push(Line::Disc(d));
            }
            lines.push(Line::Track(i));
        }
        self.track_list(
            ui,
            cx,
            ("trang-album", self.open),
            lines.into_iter(),
            actions,
        );
    }

    /// Nhấp chọn, nhấp đúp phát cả album chứa bài đó, bắt đầu từ chính nó.
    fn track_list(
        &mut self,
        ui: &mut egui::Ui,
        cx: &Cx,
        salt: impl egui::AsIdSalt,
        lines: impl ExactSizeIterator<Item = Line>,
        actions: &mut Vec<UiAction>,
    ) {
        let lib = cx.lib;
        let lines: Vec<Line> = lines.collect();
        rows(ui, salt, lines.len(), |ui, n, rect, resp| {
            let i = match lines[n] {
                Line::Track(i) => i,
                Line::Disc(d) => {
                    let color = ui.visuals().strong_text_color();
                    let columns = [(format!("Đĩa {d}"), 1.0, color)];
                    return draw_columns(ui, rect, false, &columns);
                }
            };
            let t = &lib.tracks[i];
            if resp.clicked() {
                self.notice = None;
                // Cú nhấp đầu phải trúng đúng bài này: nhấp đúp để mở album, hay danh sách vừa
                // xê dịch vì đang quét, thì không được phát nhầm bài nằm dưới con trỏ.
                if resp.double_clicked() && self.selected == Some(t.id) {
                    let mut roots = lib.roots.iter();
                    if t.missing && roots.any(|r| r.id == t.root && !r.online) {
                        // Ổ vừa được cắm lại thì quét là hết. Không tự phát khi xong.
                        self.notice = Some(CHECKING);
                        if self.rechecking.is_none() {
                            self.rechecking = Some(cx.state.rechecks);
                            actions.push(UiAction::Library(LibraryCmd::Recheck(t.root)));
                        }
                    } else if !cx.can_play {
                        self.notice = Some(WAIT);
                    } else if let Some((paths, start)) = lib.playable(lib.album_of[i], Some(i)) {
                        actions.push(UiAction::PlayPaths { paths, start });
                    } else {
                        self.notice = Some(GONE);
                    }
                }
                self.selected = Some(t.id);
            }
            draw_row(ui, rect, t, self.selected == Some(t.id));
        });
    }

    /// Bài đang chọn: đường dẫn, lỗi, và việc làm được với nó.
    fn details(&mut self, ui: &mut egui::Ui, cx: &Cx, actions: &mut Vec<UiAction>) {
        let lib = cx.lib;
        let Some(t) = lib.tracks.iter().find(|t| Some(t.id) == self.selected) else {
            return;
        };
        egui::Panel::bottom("bai-dang-chon").show(ui, |ui| {
            let path = egui::RichText::new(t.path.display().to_string()).weak();
            ui.add(egui::Label::new(path).truncate());
            if let Some(e) = &t.error {
                ui.colored_label(WARN, e);
            }
            if let Some(n) = self.notice {
                ui.colored_label(WARN, n);
            }
            ui.horizontal_wrapped(|ui| {
                let add = egui::Button::new("Thêm bài này vào danh sách phát");
                let add = ui
                    .add_enabled(cx.can_play && !t.missing, add)
                    .on_disabled_hover_text(if t.missing { GONE } else { WAIT });
                if pressed(&add) {
                    actions.push(UiAction::AddPaths(vec![t.path.clone()]));
                }
                add_menu(ui, cx.shelf, "", || vec![Song::of(t)], actions);
                if self.open.is_none() {
                    if pressed(&ui.button("Xem album")) {
                        self.open = Some(t.id);
                    }
                    read_album_button(ui, cx, t, actions);
                }
            });
        });
    }

    fn folders(&mut self, ctx: &egui::Context, s: &LibraryState, actions: &mut Vec<UiAction>) {
        if !self.folders_open {
            return;
        }
        let idle = s.progress.is_none();
        let modal = egui::Modal::new(egui::Id::unique("thu-muc-thu-vien")).show(ctx, |ui| {
            ui.set_width(500.0);
            ui.heading("Thư mục của thư viện");
            ui.weak("TMedia chỉ đọc, không sửa hay xoá file nhạc.");
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    for r in &s.library.roots {
                        self.folder_row(ui, r, idle, actions);
                        ui.separator();
                    }
                });
            if !idle {
                ui.weak("Đang quét: chờ xong hoặc bấm Huỷ rồi mới đổi được.");
            }
            ui.horizontal(|ui| {
                if ui.button("Thêm thư mục…").clicked() {
                    actions.push(UiAction::PickLibraryFolder);
                }
                ui.button("Đóng").clicked()
            })
            .inner
        });
        if self.confirm.is_none() && !self.merging && (modal.inner || modal.should_close()) {
            self.folders_open = false;
        }
    }

    fn folder_row(
        &mut self,
        ui: &mut egui::Ui,
        r: &RootRow,
        idle: bool,
        actions: &mut Vec<UiAction>,
    ) {
        ui.label(r.path.display().to_string());
        if !r.online {
            ui.colored_label(WARN, "Không truy cập được");
        }
        ui.horizontal_wrapped(|ui| {
            let mut on = r.no_tags;
            if ui
                .add_enabled(idle, egui::Checkbox::new(&mut on, "Không đọc thẻ"))
                .changed()
            {
                if on {
                    actions.push(UiAction::Library(LibraryCmd::SetNoTags(r.id, true)));
                } else {
                    self.confirm = Some(Confirm::ReadTags(r.id));
                }
            }
            if ui
                .add_enabled(idle, egui::Button::new("Gỡ khỏi thư viện"))
                .clicked()
            {
                self.confirm = Some(Confirm::RemoveRoot(r.id));
            }
        });
        if r.kind == DriveKind::Virtual {
            ui.weak(VIRTUAL_WHY);
        }
    }

    fn confirmation(&mut self, ctx: &egui::Context, lib: &Library, actions: &mut Vec<UiAction>) {
        let Some(confirm) = self.confirm else { return };
        let id = match confirm {
            Confirm::RemoveRoot(id) | Confirm::ReadTags(id) => Some(id),
            Confirm::RereadAll | Confirm::RemoveMissing => None,
        };
        let root = lib.roots.iter().find(|r| Some(r.id) == id);
        if id.is_some() && root.is_none() {
            self.confirm = None;
            return;
        }
        let (title, text, button, cmd) = match confirm {
            Confirm::RemoveMissing => {
                let ids = lib.missing();
                let mut text = format!(
                    "Gỡ {} bài khỏi thư viện. File nhạc không bị xoá, nhưng muốn có lại các bài này \
                     thì phải quét lại.",
                    ids.len()
                );
                for r in &lib.roots {
                    let gone = lib.tracks.iter().filter(|t| t.missing && t.root == r.id);
                    let n = gone.count();
                    if n > 0 {
                        text.push_str(&format!("\n\n{}: {n} bài", r.path.display()));
                        if !r.online {
                            text.push_str(
                                ". Cả thư mục đang không truy cập được: nếu chỉ là ổ chưa cắm thì \
                                 cắm lại rồi quét, không cần gỡ.",
                            );
                        }
                    }
                }
                (
                    "Gỡ các bài không truy cập được?",
                    text,
                    "Gỡ",
                    LibraryCmd::RemoveMissing(ids),
                )
            }
            Confirm::RereadAll => {
                let quiet = |id| lib.roots.iter().any(|r| r.id == id && r.no_tags);
                let ready = |t: &&Track| !t.missing && !t.cloud && !quiet(t.root);
                let n = lib.tracks.iter().filter(ready).count();
                (
                    "Đọc lại toàn bộ thẻ?",
                    format!(
                        "TMedia sẽ mở lại {n} file, có thể mất nhiều phút. Bỏ qua thư mục \
                         \"Không đọc thẻ\" và file chưa tải về. Thẻ cũ được giữ tới khi đọc xong \
                         thẻ mới."
                    ),
                    "Đọc lại",
                    LibraryCmd::RereadTags,
                )
            }
            Confirm::RemoveRoot(id) => (
                "Gỡ thư mục khỏi thư viện?",
                "Các bài của thư mục này biến khỏi thư viện. File nhạc trên đĩa không bị xoá."
                    .to_string(),
                "Gỡ",
                LibraryCmd::RemoveRoot(id),
            ),
            Confirm::ReadTags(id) => {
                let u = lib.unread(|t| t.root == id);
                (
                    "Cho phép đọc thẻ?",
                    format!(
                        "TMedia sẽ mở {} file chưa đọc. Nếu đây là ổ đám mây, Windows có thể tải \
                         nhiều file về máy, tới {}. Muốn đọc ít hơn, chọn một bài rồi bấm \
                         \"Đọc thẻ album này\".",
                        u.count,
                        format_size(u.bytes)
                    ),
                    "Cho phép đọc",
                    LibraryCmd::SetNoTags(id, false),
                )
            }
        };
        let modal = egui::Modal::new(egui::Id::unique("xac-nhan-thu-vien")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(title);
            if let Some(r) = root {
                ui.label(r.path.display().to_string());
            }
            ui.add_space(4.0);
            ui.label(text);
            ui.add_space(8.0);
            ui.horizontal(|ui| (ui.button(button).clicked(), ui.button("Huỷ").clicked()))
                .inner
        });
        let (yes, no) = modal.inner;
        if yes {
            actions.push(UiAction::Library(cmd));
        }
        if yes || no || modal.should_close() {
            self.confirm = None;
        }
    }
}

fn draw_row(ui: &egui::Ui, rect: Rect, t: &Track, selected: bool) {
    let visuals = ui.visuals();
    let weak = faded(visuals, selected);
    let main = if t.missing {
        weak
    } else {
        visuals.text_color()
    };
    let number = match (t.disc_no, t.track_no) {
        (Some(d), Some(n)) => format!("{d}-{n:02}"),
        (None, Some(n)) => n.to_string(),
        _ => String::new(),
    };
    let time = t.tags.duration_ms.map(|ms| format_time(ms as f64 / 1000.0));
    let state = state_name(t);
    let state_color = if t.state == TagState::Damaged && !t.missing {
        WARN
    } else {
        weak
    };
    let columns = [
        (number, 0.06, weak),
        (t.title.clone(), 0.27, main),
        (t.artist.clone(), 0.18, main),
        (t.album.clone(), 0.18, weak),
        (time.unwrap_or_default(), 0.06, weak),
        (format_name(t), 0.12, weak),
        (state.to_string(), 0.13, state_color),
    ];
    draw_columns(ui, rect, selected, &columns);
}

/// Chữ phụ; trên nền chọn thì dùng màu thường cho đủ tương phản.
pub(super) fn faded(visuals: &egui::Visuals, selected: bool) -> Color32 {
    if selected {
        visuals.text_color()
    } else {
        visuals.weak_text_color()
    }
}

/// Các cột: chữ, bề rộng theo phần của dòng, màu.
pub(super) fn draw_columns(
    ui: &egui::Ui,
    rect: Rect,
    selected: bool,
    columns: &[(String, f32, Color32)],
) {
    if selected {
        let fill = ui.visuals().selection.bg_fill;
        ui.painter().rect_filled(rect, 0.0, fill);
    }
    let mut x = rect.left() + 6.0;
    let full = rect.width() - 12.0;
    for (text, part, color) in columns {
        let galley = egui::WidgetText::from(text.as_str()).into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            (full * part - 8.0).max(0.0),
            egui::TextStyle::Body,
        );
        let y = rect.center().y - galley.size().y / 2.0;
        ui.painter()
            .galley_with_override_text_color(pos2(x, y), galley, *color);
        x += full * part;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::TrackRow;
    use crate::library::worker::{Merge, Progress, Removal};
    use std::sync::Arc;

    fn state(n: usize) -> LibraryState {
        let root = RootRow {
            id: 1,
            path: "H:\\Nhạc".into(),
            no_tags: true,
            online: true,
            ..Default::default()
        };
        let row = |i: usize| TrackRow {
            id: i as i64,
            root_id: 1,
            rel: format!("A\\{i:04} x.dsf"),
            size: 100 << 20,
            ..Default::default()
        };
        LibraryState {
            ready: true,
            library: Arc::new(Library::build(vec![root], (0..n).map(row).collect())),
            ..Default::default()
        }
    }

    struct Screen {
        ctx: egui::Context,
        width: f32,
        can_play: bool,
        time: f64,
        view: LibraryView,
        state: LibraryState,
    }

    impl Screen {
        fn frame(&mut self, events: Vec<egui::Event>) -> (Vec<UiAction>, Vec<(String, Rect)>) {
            let size = vec2(self.width, 600.0);
            self.time += 0.02;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                time: Some(self.time),
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut out = self.ctx.run_ui(input, |ui| {
                let shelf = super::super::tests::shelf();
                self.view
                    .draw(ui, &self.state, self.can_play, &shelf, &mut actions);
            });
            out.textures_delta.clear();
            let texts = out.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => {
                    let r = Rect::from_min_size(t.pos, t.galley.size());
                    Some((t.galley.text().to_string(), r))
                }
                _ => None,
            });
            (actions, texts.collect())
        }
        fn click(&mut self, label: &str) -> Vec<UiAction> {
            self.click_if(label, |t| t.starts_with(label))
        }
        fn click_exact(&mut self, label: &str) -> Vec<UiAction> {
            self.click_if(label, |t| t == label)
        }
        fn click_if(&mut self, label: &str, is: impl Fn(&str) -> bool) -> Vec<UiAction> {
            self.frame(vec![]);
            let texts = self.frame(vec![]).1;
            let found = texts.iter().rev().find(|(t, _)| is(t));
            let (_, rect) = found.unwrap_or_else(|| panic!("không thấy {label}: {texts:?}"));
            let pos = rect.center();
            // Cách lần bấm trước đủ lâu để không thành nhấp đúp.
            self.time += 2.0;
            self.press(pos)
        }
        fn double(&mut self, label: &str) -> Vec<UiAction> {
            let mut all = self.click_exact(label);
            let pos = self.ctx.input(|i| i.pointer.latest_pos()).expect("con trỏ");
            all.extend(self.press(pos));
            all
        }
        fn has(&mut self, label: &str) -> bool {
            self.frame(vec![]);
            self.frame(vec![]).1.iter().any(|(t, _)| t == label)
        }
        fn press(&mut self, pos: egui::Pos2) -> Vec<UiAction> {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            self.frame(vec![button(true)]);
            self.frame(vec![button(false)]).0
        }
    }

    fn screen(state: LibraryState) -> Screen {
        Screen {
            ctx: egui::Context::default(),
            width: 900.0,
            can_play: true,
            time: 0.0,
            view: LibraryView {
                as_list: true,
                ..Default::default()
            },
            state,
        }
    }

    fn tracks_screen(state: LibraryState) -> Screen {
        let mut s = screen(state);
        s.view.mode = Mode::Tracks;
        s
    }

    /// Hai album hai đĩa/một đĩa, có thẻ.
    fn tagged() -> LibraryState {
        let rows = [
            (
                "Ca\\CD1\\01.flac",
                "Diễm xưa",
                "Ca khúc",
                "Khánh Ly",
                "Nhạc Trịnh",
            ),
            (
                "Ca\\CD2\\01.flac",
                "Hạ trắng",
                "Ca khúc",
                "Khánh Ly",
                "Nhạc Trịnh",
            ),
            (
                "Ca\\CD2\\02.flac",
                "Biển nhớ",
                "Ca khúc",
                "Khánh Ly",
                "Nhạc Trịnh",
            ),
            (
                "Live\\1.dsf",
                "So What",
                "Kind of Blue",
                "Miles Davis",
                "Jazz",
            ),
        ];
        let row = |(i, r): (usize, &(&str, &str, &str, &str, &str))| {
            let mut t = TrackRow {
                id: i as i64 + 1,
                root_id: 1,
                rel: r.0.into(),
                state: TagState::Read,
                ..Default::default()
            };
            t.tags.title = Some(r.1.into());
            t.tags.album = Some(r.2.into());
            t.tags.artists = vec![r.3.into()];
            t.tags.genres = vec![r.4.into()];
            t
        };
        let root = RootRow {
            id: 1,
            path: "D:\\Nhạc".into(),
            online: true,
            ..Default::default()
        };
        let rows = rows.iter().enumerate().map(row).collect();
        LibraryState {
            ready: true,
            library: Arc::new(Library::build(vec![root], rows)),
            ..Default::default()
        }
    }
    fn path(rel: &str) -> std::path::PathBuf {
        std::path::Path::new("D:\\Nhạc").join(rel)
    }
    fn ca(start: Option<usize>) -> UiAction {
        let rels = ["Ca\\CD1\\01.flac", "Ca\\CD2\\01.flac", "Ca\\CD2\\02.flac"];
        UiAction::PlayPaths {
            paths: rels.map(path).to_vec(),
            start,
        }
    }

    #[test]
    fn double_click_plays_the_whole_album_even_in_search_results() {
        let mut s = tracks_screen(tagged());
        assert_eq!(s.double("Biển nhớ"), [ca(Some(2))]);
        s.view.search = "HA TRANG".into();
        assert!(s.has("Hạ trắng") && !s.has("Biển nhớ"));
        assert_eq!(s.double("Hạ trắng"), [ca(Some(1))]);
        s.can_play = false;
        assert_eq!(s.double("Hạ trắng"), []);
        assert!(s.has(WAIT));
    }

    #[test]
    fn double_click_on_an_album_only_opens_it() {
        let mut s = screen(tagged());
        // Dời con trỏ khắp hàng: chỗ nào cũng không được kích hoạt nút hay bài hiện ra bên dưới.
        s.frame(vec![]);
        let texts = s.frame(vec![]).1;
        let row = texts.iter().find(|(t, _)| t == "Ca khúc").expect("album").1;
        for x in (8..880).step_by(24) {
            s.view.open = None;
            s.time += 2.0;
            s.frame(vec![]);
            let pos = pos2(x as f32, row.center().y);
            let mut all = s.press(pos);
            all.extend(s.press(pos));
            assert_eq!(all, [], "x = {x}");
            assert!(s.view.open.is_some(), "x = {x}");
        }
    }

    #[test]
    fn album_page_shows_discs_plays_and_enqueues() {
        let mut s = screen(tagged());
        s.click_exact("Ca khúc");
        assert!(s.has("Đĩa 1") && s.has("Đĩa 2"));
        assert_eq!(s.click("Phát album"), [ca(None)]);
        let UiAction::PlayPaths { paths, .. } = ca(None) else {
            unreachable!()
        };
        let add = s.click("Thêm album vào danh sách phát");
        assert_eq!(add, [UiAction::AddPaths(paths)]);
        assert_eq!(s.double("Hạ trắng"), [ca(Some(1))]);
        let add = s.click("Thêm bài này");
        let one = vec![path("Ca\\CD2\\01.flac")];
        assert_eq!(add, [UiAction::AddPaths(one)]);
        s.can_play = false;
        assert_eq!(s.click("Phát album"), []);
        s.click("← Quay lại");
        assert!(s.has("Kind of Blue"));
    }

    #[test]
    fn missing_tracks_do_not_play() {
        let mut state = tagged();
        let mut lib = Library::clone(&state.library);
        for t in &mut lib.tracks {
            t.missing = t.title == "Hạ trắng";
        }
        state.library = Arc::new(lib);
        let mut s = tracks_screen(state);
        assert_eq!(s.double("Hạ trắng"), []);
        assert!(s.has(GONE));
        let want = UiAction::PlayPaths {
            paths: vec![path("Ca\\CD1\\01.flac"), path("Ca\\CD2\\02.flac")],
            start: Some(1),
        };
        assert_eq!(s.double("Biển nhớ"), [want]);
        assert!(!s.has(GONE));
    }

    #[test]
    fn double_click_on_an_offline_root_rechecks_it_once_and_never_plays() {
        let online = tagged();
        let mut state = online.clone();
        let mut lib = Library::clone(&state.library);
        lib.roots[0].online = false;
        lib.tracks.iter_mut().for_each(|t| t.missing = true);
        state.library = Arc::new(lib);
        let mut s = tracks_screen(state);
        let want = UiAction::Library(LibraryCmd::Recheck(1));
        assert_eq!(s.double("Hạ trắng"), std::slice::from_ref(&want));
        assert!(s.has(CHECKING));
        assert_eq!(s.double("Biển nhớ"), [], "đang kiểm tra thì không gửi thêm");
        // Vẫn chưa có ổ: hết báo, và lần sau được kiểm tra lại.
        s.state.rechecks = 1;
        assert!(!s.has(CHECKING));
        assert_eq!(s.double("Hạ trắng"), [want]);
        // Ổ trở lại: không tự phát gì.
        s.state = LibraryState {
            rechecks: 2,
            ..online
        };
        assert!(!s.has(CHECKING));
        assert_eq!(s.frame(vec![]).0, []);
    }

    #[test]
    fn merging_folders_asks_first() {
        let mut state = tagged();
        state.merges = Arc::new(vec![Merge {
            number: 1,
            path: "D:\\Music".into(),
            inside: vec!["D:\\Music\\CD01".into(), "D:\\Music\\CD02".into()],
            no_tags: true,
        }]);
        let mut s = screen(state);
        assert!(s.has("Gộp vào thư mục này?") && s.has("D:\\Music\\CD02"));
        assert!(s.has(NO_TAGS_KEPT) && s.view.is_asking());
        let want = UiAction::Library(LibraryCmd::MergeRoots("D:\\Music".into()));
        assert_eq!(s.click_exact("Gộp"), [want]);
        assert!(!s.has("Gộp vào thư mục này?") && !s.view.is_asking());
        // Hỏi lần khác, trả lời không.
        let mut again = s.state.merges[0].clone();
        again.number = 2;
        s.state.merges = Arc::new(vec![again]);
        assert_eq!(s.click_exact("Không"), []);
        assert!(!s.has("Gộp vào thư mục này?"));
    }

    #[test]
    fn twin_albums_show_their_place_in_the_list() {
        let mut state = tagged();
        let mut lib = Library::clone(&state.library);
        lib.albums[0].place = Some("D:\\…\\DSD".into());
        state.library = Arc::new(lib);
        let mut s = screen(state);
        assert!(s.has("D:\\…\\DSD"));
    }

    fn grid(state: LibraryState) -> Screen {
        let mut s = screen(state);
        s.view.as_list = false;
        s
    }

    #[test]
    fn grid_and_list_can_be_switched() {
        let mut s = screen(tagged());
        assert_eq!(s.click_exact("Lưới"), [UiAction::LibraryAsList(false)]);
        // Đang chọn sẵn thì không báo lại.
        assert_eq!(s.click_exact("Lưới"), []);
        assert_eq!(s.click_exact("Danh sách"), [UiAction::LibraryAsList(true)]);
        s.view.mode = Mode::Tracks;
        assert!(!s.has("Lưới"));
    }

    #[test]
    fn grid_works_before_any_cover_exists() {
        let mut state = tagged();
        let mut lib = Library::clone(&state.library);
        lib.albums[0].place = Some("D:\\…\\DSD".into());
        lib.albums[0].gone = true;
        state.library = Arc::new(lib);
        let mut s = grid(state);
        s.frame(vec![]);
        let texts = s.frame(vec![]).1;
        // Tên trong ô trống và tên bên dưới.
        let named = texts.iter().filter(|(t, _)| t == "Ca khúc").count();
        assert_eq!(named, 2);
        assert!(s.has("D:\\…\\DSD") && s.has("Khánh Ly"));
        // Nhấp đúp vào ô chỉ mở album, không phát.
        assert_eq!(s.double("Kind of Blue"), []);
        assert!(s.has("So What") && !s.has("Khánh Ly"));
    }

    #[test]
    fn grid_never_shows_more_tiles_than_covers_kept() {
        const { assert!(MAX_TILES < super::super::covers::MAX_TEXTURES) };
        for (w, h) in [
            (300.0, 200.0),
            (880.0, 500.0),
            (2540.0, 1300.0),
            (7680.0, 4200.0),
        ] {
            let t = tiles(vec2(w, h), 60.0);
            assert!(t.side >= TILE.min(w), "{t:?}");
            let rows = (h / t.height).ceil() as usize + 1;
            assert!(t.columns * rows <= MAX_TILES, "{w}x{h}: {t:?}");
            let used = t.columns as f32 * (t.side + GAP) - GAP;
            assert!((used - w).abs() < 1.0, "{w}: {used}");
        }
        // 3000 album: chỉ vẽ các ô đang thấy.
        let mut state = state(3000);
        let mut lib = Library::clone(&state.library);
        let one = lib.albums[0].clone();
        lib.albums = vec![one; 3000];
        state.library = Arc::new(lib);
        let mut s = grid(state);
        s.frame(vec![]);
        let texts = s.frame(vec![]).1.len();
        assert!(texts < MAX_TILES * 4 + 40, "{texts}");
    }

    #[test]
    fn covers_show_progress_and_can_be_fetched_later() {
        let mut state = tagged();
        state.covers = Some((3, 40));
        let mut s = screen(state);
        assert!(s.has("Đang tạo ảnh bìa: 3/40"));
        assert_eq!(s.click_exact("Huỷ"), [UiAction::CancelLibrary]);
        // Đang tạo bìa thì vẫn quét lại được.
        assert_eq!(
            s.click_exact("Quét lại"),
            [UiAction::Library(LibraryCmd::Scan)]
        );
        // Album đã đọc thẻ nhưng chưa từng tìm bìa: chỉ hỏi ở thư mục "Không đọc thẻ".
        s.click_exact("Kind of Blue");
        assert!(!s.has(GET_COVER));
        let mut lib = Library::clone(&s.state.library);
        lib.roots[0].no_tags = true;
        s.state.library = Arc::new(lib.clone());
        let want = LibraryCmd::ReadAlbum {
            root: 1,
            folder: "Live".into(),
        };
        assert_eq!(s.click_exact(GET_COVER), [UiAction::Library(want)]);
        for a in &mut lib.albums {
            a.cover = Cover::None;
        }
        s.state.library = Arc::new(lib);
        assert!(!s.has(GET_COVER));
    }

    #[test]
    fn groups_use_two_columns_only_when_wide() {
        for (width, mode, name, album) in [
            (900.0, Mode::Artists, "Miles Davis", "Kind of Blue"),
            (560.0, Mode::Artists, "Khánh Ly", "Ca khúc"),
            (560.0, Mode::Genres, "Jazz", "Kind of Blue"),
        ] {
            let mut s = screen(tagged());
            s.width = width;
            s.view.mode = mode;
            assert!(!s.has(album));
            s.click_exact(name);
            assert!(s.has(album), "{width} {name}");
            let wide = width >= TWO_COLUMNS;
            assert_eq!(s.has("← Quay lại"), !wide);
            // Lọc hết album của nhóm đang chọn thì nhóm cũng biến mất.
            s.view.search = "khong co gi".into();
            assert!(!s.has(album) && s.has("Không tìm thấy bài nào."));
        }
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(format_size(0), "1 MB");
        assert_eq!(format_size(35 << 20), "35 MB");
        assert_eq!(format_size(1_288_490_189), "1,2 GB");
    }

    #[test]
    fn draws_only_visible_rows() {
        let mut s = tracks_screen(state(5000));
        s.frame(vec![]);
        let rows = s.frame(vec![]).1;
        let rows = rows.iter().filter(|(t, _)| t.ends_with(" x")).count();
        assert!((5..60).contains(&rows), "{rows}");
    }

    #[test]
    fn reading_an_album_shows_size_and_needs_a_click() {
        let mut s = tracks_screen(state(12));
        assert_eq!(s.click("0003 x"), []);
        let want = UiAction::Library(LibraryCmd::ReadAlbum {
            root: 1,
            folder: "A".into(),
        });
        let label = "Đọc thẻ album này (12 bài, có thể tải tới 1,2 GB)";
        assert_eq!(s.click(label), [want]);
        s.state.progress = Some(Progress::default());
        assert_eq!(s.click(label), [], "đang quét thì chưa cho bấm");
    }

    #[test]
    fn turning_tag_reading_on_asks_first() {
        let mut s = screen(state(12));
        s.click("Thư mục…");
        assert!(s.view.is_asking());
        assert_eq!(
            s.click("Không đọc thẻ"),
            [],
            "chưa làm gì khi chưa xác nhận"
        );
        let texts = s.frame(vec![]).1;
        assert!(
            texts
                .iter()
                .any(|(t, _)| t.contains("12 file") && t.contains("1,2 GB"))
        );
        let want = UiAction::Library(LibraryCmd::SetNoTags(1, false));
        assert_eq!(s.click("Cho phép đọc"), [want]);
        assert!(s.view.confirm.is_none());
    }

    #[test]
    fn rereading_all_tags_asks_first() {
        let mut s = screen(state(12));
        assert_eq!(s.click("Đọc lại toàn bộ thẻ…"), []);
        // Thư mục này đặt "Không đọc thẻ" nên không file nào được mở.
        let texts = s.frame(vec![]).1;
        assert!(texts.iter().any(|(t, _)| t.contains("mở lại 0 file")));
        assert_eq!(s.click("Huỷ"), []);
        s.click("Đọc lại toàn bộ thẻ…");
        let want = UiAction::Library(LibraryCmd::RereadTags);
        // Nút trong hộp có đúng chữ này; nút trên thanh dài hơn.
        assert_eq!(s.click_exact("Đọc lại"), [want]);
    }

    #[test]
    fn removing_missing_asks_with_the_exact_count() {
        let mut state = tagged();
        assert!(!screen(state.clone()).has("Gỡ các bài không truy cập được (2)…"));
        let mut lib = Library::clone(&state.library);
        lib.tracks[0].missing = true;
        lib.tracks[2].missing = true;
        lib.roots[0].online = false;
        let ids = vec![lib.tracks[0].id, lib.tracks[2].id];
        state.library = Arc::new(lib);
        let mut s = screen(state);
        assert_eq!(s.click("Gỡ các bài không truy cập được (2)…"), []);
        let texts = s.frame(vec![]).1;
        let said = |w: &str| texts.iter().any(|(t, _)| t.contains(w));
        assert!(said("Gỡ 2 bài khỏi thư viện") && said("ổ chưa cắm"));
        assert_eq!(s.click_exact("Huỷ"), []);
        s.click("Gỡ các bài không truy cập được (2)…");
        let want = UiAction::Library(LibraryCmd::RemoveMissing(ids));
        assert_eq!(s.click_exact("Gỡ"), [want]);
    }

    #[test]
    fn large_removal_can_be_accepted_or_put_off() {
        let ask = |number| Removal {
            number,
            root: 1,
            path: "D:\\Nhạc".into(),
            ids: vec![1, 2, 3],
            total: 4,
        };
        let mut state = tagged();
        state.removals = Arc::new(vec![ask(1)]);
        let mut s = screen(state);
        assert!(s.has("D:\\Nhạc: 3/4 bài không còn trên đĩa. Gỡ khỏi thư viện?"));
        let want = UiAction::Library(LibraryCmd::RemoveMissing(vec![1, 2, 3]));
        assert_eq!(s.click_exact("Gỡ 3 bài"), [want]);
        assert_eq!(s.click_exact("Giữ lại"), []);
        assert!(!s.has("Gỡ 3 bài"));
        // Lần quét sau vẫn thấy vậy thì hỏi lại.
        s.state.removals = Arc::new(vec![ask(2)]);
        assert!(s.has("Gỡ 3 bài"));
    }

    #[test]
    fn disabled_library_explains_why() {
        let mut s = screen(LibraryState {
            disabled: Some("đang bị khoá".into()),
            ..Default::default()
        });
        let texts = s.frame(vec![]).1;
        assert!(texts.iter().any(|(t, _)| t.contains("đang bị khoá")));
    }
}

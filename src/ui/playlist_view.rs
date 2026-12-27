//! Thẻ "Playlist": danh sách playlist bên trái, các bài của playlist đang chọn bên phải, và các hộp
//! hỏi tên, hỏi xoá. Chỉ vẽ và trả lệnh, không chạm đĩa.

use std::path::Path;
use std::sync::Arc;

use eframe::egui;
use egui::Rect;
use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;

use super::library_view::{
    GROUP_WIDTH, TWO_COLUMNS, WAIT, draw_columns, faded, format_name, pressed, rows,
};
use super::list::{ListArgs, ListEvent, ListView, Row};
use super::{UiAction, WARN};
use crate::engine::player::position::format_time;
use crate::library::model::Library;
use crate::playlist::ShelfView;
use crate::playlist::model::{Entry, EntryId, Missing, Playlist, PlaylistCmd, PlaylistId, Song};

const GONE: &str = "Không truy cập được file. Kiểm tra ổ đĩa rồi nhấp đúp lại.";
const CHECKING: &str = "Đang kiểm tra lại file…";
const BACK: &str = "Bài đã truy cập được: nhấp đúp lại để phát.";
const NOTHING: &str = "Không có bài nào phát được.";

impl Row for Entry {
    type Id = EntryId;
    fn id(&self) -> EntryId {
        self.id
    }
}

/// Hộp đang mở.
#[derive(Debug)]
enum Ask {
    /// `rename` = None: tạo playlist mới gồm `songs`.
    Name {
        rename: Option<PlaylistId>,
        text: String,
        songs: Vec<Song>,
        /// Vừa mở: đưa con trỏ vào ô nhập.
        fresh: bool,
    },
    Delete(PlaylistId),
    /// Xuất với đường dẫn kiểu nào.
    Export(PlaylistId),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Summary {
    missing: usize,
    ms: u64,
    /// Số bài chưa rõ độ dài.
    unknown: usize,
}

/// Bảng tổng của một playlist chỉ tính lại khi một trong các thứ này đổi.
type SummaryKey = (u64, u64, Arc<Missing>);

#[derive(Debug, Default)]
pub struct PlaylistView {
    pub selected: Option<PlaylistId>,
    /// Playlist mà `list` đang nhớ vùng chọn.
    listed: Option<PlaylistId>,
    list: ListView<EntryId>,
    ask: Option<Ask>,
    /// Kiểu đường dẫn chọn ở lần xuất trước.
    absolute: bool,
    notice: Option<&'static str>,
    /// Vừa nhấp đúp một bài mờ: đang hỏi lại đĩa.
    rechecking: Option<EntryId>,
    summary: Option<(SummaryKey, Summary)>,
}

/// Dữ liệu của một khung hình.
pub struct Cx<'a> {
    pub shelf: &'a ShelfView<'a>,
    pub library: &'a Library,
    pub library_version: u64,
    /// Đã có danh sách thiết bị và không đang thử DoP.
    pub can_play: bool,
    /// Không có hộp thoại nào khác đang mở.
    pub keys: bool,
}

/// Nút sửa: bị khoá thì trỏ vào thấy lý do.
pub fn edit_button(ui: &mut egui::Ui, cx: &ShelfView, label: &str, on: bool) -> bool {
    let button = ui.add_enabled(on && cx.locked.is_none(), egui::Button::new(label));
    let button = match cx.locked {
        Some(why) => button.on_disabled_hover_text(why),
        None => button,
    };
    pressed(&button)
}

/// Nút mở danh sách playlist để thêm `songs` vào. `name`: tên gợi ý cho playlist mới.
pub fn add_menu(
    ui: &mut egui::Ui,
    shelf: &ShelfView,
    name: &str,
    songs: impl FnOnce() -> Vec<Song>,
    actions: &mut Vec<UiAction>,
) {
    const LABEL: &str = "Thêm vào playlist…";
    if shelf.locked.is_some() {
        edit_button(ui, shelf, LABEL, true);
        return;
    }
    ui.menu_button(LABEL, |ui| {
        let mut pick = None;
        if ui.button("Playlist mới…").clicked() {
            pick = Some(None);
        }
        if !shelf.lists.lists().is_empty() {
            ui.separator();
        }
        egui::ScrollArea::vertical()
            .max_height(320.0)
            .show(ui, |ui| {
                for p in shelf.lists.lists() {
                    if ui.button(&p.name).clicked() {
                        pick = Some(Some(p.id));
                    }
                }
            });
        let Some(to) = pick else { return };
        actions.push(match to {
            Some(id) => UiAction::Playlist(PlaylistCmd::Add(id, songs())),
            None => UiAction::AskNewPlaylist {
                name: name.to_string(),
                songs: songs(),
            },
        });
        ui.close();
    });
}

fn summarize(p: &Playlist, lib: &Library, missing: &Missing) -> Summary {
    let mut s = Summary::default();
    for e in p.entries.iter() {
        s.missing += usize::from(missing.contains(&e.song.path));
        let track = lib.track_at(&e.song.path);
        match track.and_then(|t| t.tags.duration_ms).or(e.song.ms) {
            Some(ms) => s.ms += ms,
            None => s.unknown += 1,
        }
    }
    s
}

impl PlaylistView {
    /// Đang mở hộp thoại: phím tắt của cửa sổ phải nghỉ.
    pub fn is_asking(&self) -> bool {
        self.ask.is_some()
    }

    /// Hỏi tên để tạo playlist gồm `songs`.
    pub fn ask_new(&mut self, name: String, songs: Vec<Song>) {
        self.ask = Some(Ask::Name {
            rename: None,
            text: name,
            songs,
            fresh: true,
        });
    }

    pub fn draw(&mut self, ui: &mut egui::Ui, cx: &Cx, actions: &mut Vec<UiAction>) {
        let shelf = cx.shelf;
        ui.horizontal_wrapped(|ui| {
            if edit_button(ui, shelf, "Playlist mới…", true) {
                self.ask_new(String::new(), Vec::new());
            }
            if edit_button(ui, shelf, "Nhập M3U…", true) {
                actions.push(UiAction::ImportM3u);
            }
            let steps = shelf.lists.undoable();
            let mut undo = None;
            if let Some((id, label)) = steps.first()
                && edit_button(ui, shelf, &format!("Hoàn tác: {label}"), true)
            {
                undo = Some(*id);
            }
            if steps.len() > 1 {
                ui.menu_button("Hoàn tác việc khác…", |ui| {
                    for (id, label) in &steps[1..] {
                        if ui.button(label).clicked() {
                            undo = Some(*id);
                            ui.close();
                        }
                    }
                });
            }
            if let Some(id) = undo {
                actions.push(UiAction::Playlist(PlaylistCmd::Undo(id)));
            }
            if shelf.loading {
                ui.spinner();
            }
        });
        if let Some(why) = shelf.locked {
            ui.weak(why);
        }
        for n in shelf.notices {
            ui.colored_label(WARN, n);
        }
        ui.separator();

        let selected = self.selected.and_then(|id| shelf.lists.get(id));
        if self.listed != selected.map(|p| p.id) {
            self.listed = selected.map(|p| p.id);
            self.list = ListView::default();
            self.notice = None;
            self.rechecking = None;
        }
        if ui.available_width() >= TWO_COLUMNS {
            egui::Panel::left("cac-playlist")
                .resizable(false)
                .exact_size(GROUP_WIDTH)
                .show(ui, |ui| self.names(ui, shelf));
            match selected {
                Some(p) => self.page(ui, cx, p, actions),
                None if !shelf.lists.lists().is_empty() => {
                    ui.weak("Chọn một playlist bên trái.");
                }
                None => {}
            }
        } else if let Some(p) = selected {
            if pressed(&ui.button("← Quay lại")) {
                self.selected = None;
            }
            self.page(ui, cx, p, actions);
        } else {
            self.names(ui, shelf);
        }
    }

    fn names(&mut self, ui: &mut egui::Ui, shelf: &ShelfView) {
        let lists = shelf.lists.lists();
        if lists.is_empty() && !shelf.loading {
            ui.weak("Chưa có playlist nào.");
            return;
        }
        rows(ui, "ten-playlist", lists.len(), |ui, i, rect, resp| {
            let p = &lists[i];
            if resp.clicked() {
                self.selected = Some(p.id);
            }
            let on = self.selected == Some(p.id);
            let v = ui.visuals();
            let columns = [
                (p.name.clone(), 0.78, v.text_color()),
                (p.entries.len().to_string(), 0.22, faded(v, on)),
            ];
            draw_columns(ui, rect, on, &columns);
        });
    }

    fn summary(&mut self, cx: &Cx, p: &Playlist) -> Summary {
        let missing = &cx.shelf.missing;
        if let Some(((list, lib, seen), s)) = &self.summary
            && (*list, *lib) == (p.version, cx.library_version)
            && Arc::ptr_eq(seen, missing)
        {
            return *s;
        }
        let s = summarize(p, cx.library, missing);
        let key = (p.version, cx.library_version, missing.clone());
        self.summary = Some((key, s));
        s
    }

    fn page(&mut self, ui: &mut egui::Ui, cx: &Cx, p: &Playlist, actions: &mut Vec<UiAction>) {
        let shelf = cx.shelf;
        let sum = self.summary(cx, p);
        let mut about = format!("{} bài", p.entries.len());
        if sum.ms > 0 {
            about.push_str(&format!(" · {}", format_time(sum.ms as f64 / 1000.0)));
            if sum.unknown > 0 {
                about.push_str(&format!(", chưa kể {} bài chưa rõ độ dài", sum.unknown));
            }
        }
        if sum.missing > 0 {
            about.push_str(&format!(" · {} bài không truy cập được", sum.missing));
        }
        if shelf.checking {
            about.push_str(" · đang kiểm tra file…");
        }
        let title = egui::RichText::new(&p.name).strong().size(17.0);
        ui.add(egui::Label::new(title).truncate());
        ui.weak(about);
        ui.horizontal_wrapped(|ui| {
            let ready = sum.missing < p.entries.len();
            let why = if cx.can_play { NOTHING } else { WAIT };
            let mut button = |label| {
                let b = ui.add_enabled(cx.can_play && ready, egui::Button::new(label));
                pressed(&b.on_disabled_hover_text(why))
            };
            let (play, add) = (button("Phát"), button("Thêm vào danh sách phát"));
            if (play || add)
                && let Some((paths, start)) = p.playable(&shelf.missing, None)
            {
                actions.push(if play {
                    UiAction::PlayPaths { paths, start }
                } else {
                    UiAction::AddPaths(paths)
                });
            }
            if edit_button(ui, shelf, "Đổi tên…", true) {
                self.ask = Some(Ask::Name {
                    rename: Some(p.id),
                    text: p.name.clone(),
                    songs: Vec::new(),
                    fresh: true,
                });
            }
            if edit_button(ui, shelf, "Nhân bản", true) {
                actions.push(UiAction::Playlist(PlaylistCmd::Duplicate(p.id)));
            }
            // Chỉ đọc playlist, nên cửa sổ thứ hai cũng xuất được.
            let export = egui::Button::new("Xuất M3U8…");
            if pressed(&ui.add_enabled(!p.entries.is_empty(), export)) {
                self.ask = Some(Ask::Export(p.id));
            }
            if edit_button(ui, shelf, "Xoá playlist…", true) {
                self.ask = Some(Ask::Delete(p.id));
            }
            let check = egui::Button::new("Kiểm tra lại file");
            if ui.add_enabled(!shelf.checking, check).clicked() {
                actions.push(UiAction::RecheckPlaylist);
            }
        });
        self.follow_recheck(shelf, p);
        self.details(ui, cx, p, actions);

        let args = ListArgs {
            id: egui::Id::unique("bai-cua-playlist"),
            scroll: egui::Id::unique(("cuon-playlist", p.id)),
            items: p.entries.as_slice(),
            version: p.version,
            current: None,
            keys: cx.keys && self.ask.is_none(),
            editable: shelf.locked.is_none(),
            empty: "Playlist trống. Kéo thả file hoặc thư mục nhạc vào đây, hoặc thêm từ thẻ Thư viện.",
        };
        let row = |ui: &egui::Ui, rect, i, e: &Entry, on| draw_row(ui, rect, i, e, on, cx);
        let events = self.list.show(ui, args, row, |ui, e| {
            ui.label(e.song.path.display().to_string());
            if shelf.missing.contains(&e.song.path) {
                ui.colored_label(WARN, GONE);
            }
        });
        for event in events {
            match event {
                ListEvent::Open(id) => self.play_from(cx, p, id, actions),
                ListEvent::Remove(ids) => {
                    actions.push(UiAction::Playlist(PlaylistCmd::Remove(p.id, ids)));
                }
                ListEvent::Move { ids, before } => {
                    actions.push(UiAction::Playlist(PlaylistCmd::Move(p.id, ids, before)));
                }
            }
        }
    }

    /// Phát cả playlist từ mục `id`. Mục đang mờ thì hỏi lại đĩa, và không tự phát khi có lại.
    fn play_from(&mut self, cx: &Cx, p: &Playlist, id: EntryId, actions: &mut Vec<UiAction>) {
        self.notice = None;
        self.rechecking = None;
        if !cx.can_play {
            self.notice = Some(WAIT);
        } else if let Some((paths, start)) = p.playable(&cx.shelf.missing, Some(id)) {
            actions.push(UiAction::PlayPaths { paths, start });
        } else {
            self.notice = Some(CHECKING);
            self.rechecking = Some(id);
            actions.push(UiAction::RecheckPlaylist);
        }
    }

    fn follow_recheck(&mut self, shelf: &ShelfView, p: &Playlist) {
        let Some(id) = self.rechecking.filter(|_| !shelf.checking) else {
            return;
        };
        self.rechecking = None;
        let entry = p.entries.iter().find(|e| e.id == id);
        self.notice = entry.map(|e| match shelf.missing.contains(&e.song.path) {
            true => GONE,
            false => BACK,
        });
    }

    /// Các mục đang chọn và việc làm được với chúng.
    fn details(&mut self, ui: &mut egui::Ui, cx: &Cx, p: &Playlist, actions: &mut Vec<UiAction>) {
        let n = self.list.count();
        if n == 0 && self.notice.is_none() {
            return;
        }
        egui::Panel::bottom("muc-dang-chon").show(ui, |ui| {
            if let Some(path) = self.selected_path(p) {
                let path = egui::RichText::new(path.display().to_string()).weak();
                ui.add(egui::Label::new(path).truncate());
            }
            if let Some(n) = self.notice {
                ui.colored_label(WARN, n);
            }
            if n == 0 {
                return;
            }
            let chosen = |list: &ListView<EntryId>| -> Vec<Song> {
                let on = |e: &&Entry| list.is_selected(e.id);
                let all = p.entries.iter().filter(on);
                all.map(|e| e.song.clone()).collect()
            };
            ui.horizontal_wrapped(|ui| {
                ui.weak(format!("Chọn {n} bài"));
                let add = egui::Button::new("Thêm bài chọn vào danh sách phát");
                let add = ui.add_enabled(cx.can_play, add);
                if pressed(&add.on_disabled_hover_text(WAIT)) {
                    let ready = chosen(&self.list).into_iter();
                    let paths: Vec<_> = ready
                        .filter(|s| !cx.shelf.missing.contains(&s.path))
                        .map(|s| s.path.to_path_buf())
                        .collect();
                    if paths.is_empty() {
                        self.notice = Some(GONE);
                    } else {
                        actions.push(UiAction::AddPaths(paths));
                    }
                }
                add_menu(ui, cx.shelf, &p.name, || chosen(&self.list), actions);
                if edit_button(ui, cx.shelf, "Xoá khỏi playlist", true) {
                    let ids = self.list.take_selected(&p.entries);
                    actions.push(UiAction::Playlist(PlaylistCmd::Remove(p.id, ids)));
                }
            });
        });
    }

    fn selected_path<'a>(&self, p: &'a Playlist) -> Option<&'a Path> {
        let id = self.list.target(&p.entries)?;
        let entry = p.entries.iter().find(|e| e.id == id);
        entry.map(|e| &*e.song.path)
    }

    /// Các hộp hỏi; vẽ ở mọi thẻ, vì hỏi tên playlist mới được mở từ cả ba thẻ.
    pub fn dialogs(&mut self, ctx: &egui::Context, shelf: &ShelfView, actions: &mut Vec<UiAction>) {
        let Some(ask) = &mut self.ask else { return };
        let done = match ask {
            Ask::Name {
                rename,
                text,
                songs,
                fresh,
            } => {
                let modal =
                    egui::Modal::new(egui::Id::unique("ten-playlist-moi")).show(ctx, |ui| {
                        ui.set_width(360.0);
                        ui.heading(if rename.is_some() {
                            "Đổi tên playlist"
                        } else {
                            "Playlist mới"
                        });
                        if !songs.is_empty() {
                            ui.weak(format!("Gồm {} bài", songs.len()));
                        }
                        let edit = egui::TextEdit::singleline(text)
                            .hint_text("Tên playlist")
                            .char_limit(200)
                            .desired_width(f32::INFINITY);
                        let edit = ui.add(edit);
                        if std::mem::take(fresh) {
                            edit.request_focus();
                            // Con trỏ của lần hỏi trước còn trong egui: chọn sẵn cả tên.
                            let mut state =
                                TextEditState::load(ui.ctx(), edit.id).unwrap_or_default();
                            let all = CCursorRange::two(
                                CCursor::new(0),
                                CCursor::new(text.chars().count()),
                            );
                            state.cursor.set_char_range(Some(all));
                            state.store(ui.ctx(), edit.id);
                        }
                        let enter =
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if enter && text.trim().is_empty() {
                            edit.request_focus(); // Enter làm ô nhập mất con trỏ
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let label = if rename.is_some() {
                                "Đổi tên"
                            } else {
                                "Tạo"
                            };
                            let named = !text.trim().is_empty();
                            let ok = ui.add_enabled(named, egui::Button::new(label)).clicked();
                            (ok || (enter && named), ui.button("Huỷ").clicked())
                        })
                        .inner
                    });
                let (ok, cancel) = modal.inner;
                if ok {
                    let name = std::mem::take(text);
                    let cmd = match rename {
                        Some(id) => PlaylistCmd::Rename(*id, name),
                        None => PlaylistCmd::Create {
                            name,
                            songs: std::mem::take(songs),
                        },
                    };
                    actions.push(UiAction::Playlist(cmd));
                }
                ok || cancel || modal.should_close()
            }
            Ask::Delete(id) => {
                let Some(p) = shelf.lists.get(*id) else {
                    self.ask = None;
                    return;
                };
                let modal = egui::Modal::new(egui::Id::unique("xoa-playlist")).show(ctx, |ui| {
                    ui.set_width(360.0);
                    ui.heading("Xoá playlist?");
                    ui.label(format!(
                        "\"{}\" có {} bài. File nhạc trên đĩa không bị xoá. Lấy lại được bằng nút \
                         Hoàn tác cho tới khi đóng app.",
                        p.name,
                        p.entries.len()
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| (ui.button("Xoá").clicked(), ui.button("Huỷ").clicked()))
                        .inner
                });
                let (delete, cancel) = modal.inner;
                if delete {
                    actions.push(UiAction::Playlist(PlaylistCmd::Delete(*id)));
                }
                delete || cancel || modal.should_close()
            }
            Ask::Export(id) => {
                let absolute = &mut self.absolute;
                let modal = egui::Modal::new(egui::Id::unique("xuat-m3u8")).show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.heading("Xuất ra file M3U8");
                    ui.radio_value(absolute, false, "Đường dẫn tương đối");
                    ui.weak("Tính từ chỗ đặt file. Chép file cùng thư mục nhạc đi nơi khác vẫn dùng được.");
                    ui.radio_value(absolute, true, "Đường dẫn đầy đủ");
                    ui.weak("Đặt file ở đâu cũng được, nhưng nhạc phải ở nguyên chỗ cũ.");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let ok = ui.button("Chọn chỗ lưu…").clicked();
                        (ok, ui.button("Huỷ").clicked())
                    })
                    .inner
                });
                let (ok, cancel) = modal.inner;
                if ok {
                    actions.push(UiAction::ExportM3u {
                        id: *id,
                        absolute: self.absolute,
                    });
                }
                ok || cancel || modal.should_close()
            }
        };
        if done {
            self.ask = None;
        }
    }
}

/// Bài còn trong thư viện thì theo thẻ của thư viện, không thì theo những gì playlist giữ sẵn.
fn draw_row(ui: &egui::Ui, rect: Rect, i: usize, e: &Entry, on: bool, cx: &Cx) {
    let v = ui.visuals();
    let gone = cx.shelf.missing.contains(&e.song.path);
    let weak = faded(v, on);
    let main = if gone { weak } else { v.text_color() };
    let track = cx.library.track_at(&e.song.path);
    let song = track.map_or_else(|| e.song.clone(), Song::of);
    let time = song.ms.or(e.song.ms);
    let time = time.map_or(String::new(), |ms| format_time(ms as f64 / 1000.0));
    let last = match track {
        _ if gone => "không truy cập được".to_string(),
        Some(t) => format_name(t),
        None => {
            let ext = song.path.extension().unwrap_or_default();
            ext.to_string_lossy().to_uppercase()
        }
    };
    let columns = [
        ((i + 1).to_string(), 0.07, weak),
        (song.title.to_string(), 0.32, main),
        (song.artist.to_string(), 0.20, main),
        (song.album.to_string(), 0.17, weak),
        (time, 0.07, weak),
        (last, 0.17, weak),
    ];
    draw_columns(ui, rect, on, &columns);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playlist::model::Playlists;
    use egui::{Key, Modifiers, PointerButton, Pos2, vec2};

    fn song(name: &str) -> Song {
        Song::find(
            &Library::default(),
            Path::new(&format!("D:\\nhac\\{name}.flac")),
        )
    }

    /// Thẻ Playlist trong một cửa sổ giả; lệnh sửa được áp vào mô hình thật.
    struct Bench {
        ctx: egui::Context,
        width: f32,
        view: PlaylistView,
        lists: Playlists,
        missing: Arc<Missing>,
        checking: bool,
        locked: Option<&'static str>,
        can_play: bool,
        time: f64,
    }

    impl Bench {
        fn new(names: &str) -> Self {
            let mut lists = Playlists::default();
            let cmd = PlaylistCmd::Create {
                name: "Nhạc Trịnh".into(),
                songs: names.split_whitespace().map(song).collect(),
            };
            let id = lists.apply(cmd);
            Self {
                ctx: egui::Context::default(),
                width: 1000.0,
                view: PlaylistView {
                    selected: id,
                    ..Default::default()
                },
                lists,
                missing: Arc::default(),
                checking: false,
                locked: None,
                can_play: true,
                time: 0.0,
            }
        }
        fn frame(&mut self, events: Vec<egui::Event>) -> (Vec<UiAction>, Vec<(String, Pos2)>) {
            self.time += 0.05;
            let size = vec2(self.width, 600.0);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let shelf = ShelfView {
                lists: &self.lists,
                loading: false,
                locked: self.locked,
                notices: &[],
                missing: self.missing.clone(),
                checking: self.checking,
                error: None,
            };
            let cx = Cx {
                shelf: &shelf,
                library: &Library::default(),
                library_version: 0,
                can_play: self.can_play,
                keys: true,
            };
            let mut actions = Vec::new();
            let view = &mut self.view;
            let mut out = self.ctx.run_ui(input, |ui| {
                view.draw(ui, &cx, &mut actions);
                view.dialogs(ui.ctx(), &shelf, &mut actions);
            });
            out.textures_delta.clear();
            let texts = out.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => {
                    Some((t.galley.text().to_string(), t.pos + t.galley.size() / 2.0))
                }
                _ => None,
            });
            let texts = texts.collect();
            for a in &actions {
                if let UiAction::Playlist(cmd) = a {
                    assert!(self.locked.is_none(), "đang khoá mà vẫn gửi lệnh sửa");
                    self.lists.apply(cmd.clone());
                }
            }
            (actions, texts)
        }
        /// Chỗ thứ `nth` có chữ `label`, từ trên xuống.
        fn find(&mut self, label: &str, nth: usize) -> Pos2 {
            self.frame(vec![]);
            let texts = self.frame(vec![]).1;
            let mut hits = texts.iter().filter(|(t, _)| t == label);
            let hit = hits.nth(nth);
            hit.unwrap_or_else(|| panic!("không thấy {label}: {texts:?}"))
                .1
        }
        fn has(&mut self, part: &str) -> bool {
            self.frame(vec![]);
            self.frame(vec![]).1.iter().any(|(t, _)| t.contains(part))
        }
        fn button(pos: Pos2, pressed: bool) -> egui::Event {
            egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }
        }
        fn press(&mut self, pos: Pos2) -> Vec<UiAction> {
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            let mut a = self.frame(vec![Self::button(pos, true)]).0;
            a.extend(self.frame(vec![Self::button(pos, false)]).0);
            a
        }
        fn click(&mut self, label: &str, nth: usize) -> Vec<UiAction> {
            let pos = self.find(label, nth);
            self.time += 2.0;
            self.press(pos)
        }
        fn double(&mut self, label: &str, nth: usize) -> Vec<UiAction> {
            let mut a = self.click(label, nth);
            let pos = self.ctx.input(|i| i.pointer.latest_pos()).expect("chuột");
            a.extend(self.press(pos));
            a
        }
        fn key(&mut self, key: Key) -> Vec<UiAction> {
            let ev = |pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            let mut a = self.frame(vec![ev(true)]).0;
            a.extend(self.frame(vec![ev(false)]).0);
            a
        }
        fn titles(&self) -> String {
            let p = &self.lists.lists()[0];
            let t: Vec<&str> = p.entries.iter().map(|e| &*e.song.title).collect();
            t.join(" ")
        }
        fn paths(names: &str) -> Vec<std::path::PathBuf> {
            let all = names.split_whitespace();
            all.map(|n| song(n).path.to_path_buf()).collect()
        }
    }

    #[test]
    fn double_click_plays_from_that_very_entry() {
        let mut b = Bench::new("mat x y x");
        b.missing = Arc::new(Missing::from([song("mat").path]));
        let want = |start| UiAction::PlayPaths {
            paths: Bench::paths("x y x"),
            start,
        };
        assert_eq!(
            b.double("x", 1),
            [want(Some(2))],
            "lần thứ hai của cùng một bài"
        );
        assert_eq!(b.double("x", 0), [want(Some(0))]);
        assert_eq!(b.key(Key::Enter), [want(Some(0))]);
        assert_eq!(b.click("Phát", 0), [want(None)]);
        assert_eq!(
            b.click("Thêm vào danh sách phát", 0),
            [UiAction::AddPaths(Bench::paths("x y x"))]
        );
        assert!(b.has("1 bài không truy cập được") && b.has("4 bài"));
        b.can_play = false;
        assert_eq!(b.double("y", 0), []);
        assert!(b.has(WAIT));
    }

    #[test]
    fn a_dimmed_song_is_checked_again_and_never_plays_by_itself() {
        let mut b = Bench::new("mat x");
        b.missing = Arc::new(Missing::from([song("mat").path]));
        assert_eq!(b.double("mat", 0), [UiAction::RecheckPlaylist]);
        b.checking = true;
        assert!(b.has(CHECKING));
        b.checking = false;
        assert!(b.has(GONE));
        b.double("mat", 0);
        b.checking = true;
        b.frame(vec![]);
        (b.checking, b.missing) = (false, Arc::default());
        assert_eq!(b.frame(vec![]).0, []);
        assert!(b.has(BACK));
        assert!(matches!(
            b.double("mat", 0)[..],
            [UiAction::PlayPaths { .. }]
        ));
    }

    #[test]
    fn delete_removes_one_of_two_equal_songs_and_undo_restores() {
        let mut b = Bench::new("x y x z");
        b.click("x", 1);
        b.key(Key::Delete);
        assert_eq!(b.titles(), "x y z");
        b.click("Hoàn tác: xoá 1 bài khỏi \"Nhạc Trịnh\"", 0);
        assert_eq!(b.titles(), "x y x z");
        b.click("z", 0);
        b.click("Xoá khỏi playlist", 0);
        assert_eq!(b.titles(), "x y x");
    }

    #[test]
    fn dragging_reorders() {
        let mut b = Bench::new("x y x z");
        let (from, to) = (b.find("z", 0), b.find("x", 0));
        b.time += 2.0;
        b.frame(vec![egui::Event::PointerMoved(from)]);
        b.frame(vec![Bench::button(from, true)]);
        b.frame(vec![egui::Event::PointerMoved(from - vec2(0.0, 12.0))]);
        let to = to - vec2(0.0, 6.0);
        b.frame(vec![egui::Event::PointerMoved(to)]);
        b.frame(vec![Bench::button(to, false)]);
        assert_eq!(b.titles(), "z x y x");
    }

    #[test]
    fn names_are_asked_and_deleting_is_confirmed() {
        let mut b = Bench::new("x");
        assert_eq!(b.click("Nhập M3U…", 0), [UiAction::ImportM3u]);
        b.click("Playlist mới…", 0);
        assert!(b.view.is_asking());
        assert_eq!(b.key(Key::Enter), [], "chưa có tên thì chưa tạo");
        b.frame(vec![egui::Event::Text("Lái xe".into())]);
        b.click("Tạo", 0);
        assert!(!b.view.is_asking());
        assert_eq!(b.lists.lists().len(), 2);

        b.click("Đổi tên…", 0);
        // Tên cũ được chọn sẵn, gõ là thay.
        b.frame(vec![egui::Event::Text("Trịnh".into())]);
        b.key(Key::Enter);
        assert_eq!(b.lists.lists()[1].name, "Trịnh");

        b.click("Xoá playlist…", 0);
        b.click("Huỷ", 0);
        assert_eq!(b.lists.lists().len(), 2);
        b.click("Xoá playlist…", 0);
        b.click("Xoá", 0);
        assert_eq!(b.lists.lists().len(), 1);
        assert!(!b.view.is_asking());
        b.click("Hoàn tác: xoá playlist \"Trịnh\"", 0);
        assert_eq!(b.lists.lists().len(), 2);
    }

    #[test]
    fn a_locked_shelf_shows_why_and_edits_nothing() {
        let mut b = Bench::new("x y x");
        b.locked = Some("cửa sổ khác");
        assert!(b.has("cửa sổ khác"));
        b.click("y", 0);
        assert_eq!(b.key(Key::Delete), []);
        for label in [
            "Playlist mới…",
            "Đổi tên…",
            "Nhân bản",
            "Xoá playlist…",
            "Thêm vào playlist…",
            "Xoá khỏi playlist",
        ] {
            assert_eq!(b.click(label, 0), [], "{label}");
            assert!(!b.view.is_asking(), "{label}");
        }
        assert_eq!(b.click("Nhập M3U…", 0), [], "nhập là tạo playlist");
        // Xuất thì chỉ đọc playlist nên vẫn được.
        let id = b.view.selected.expect("có");
        b.click("Xuất M3U8…", 0);
        assert!(b.view.is_asking());
        let relative = b.click("Chọn chỗ lưu…", 0);
        let absolute = false;
        assert_eq!(relative, [UiAction::ExportM3u { id, absolute }]);
        b.click("Xuất M3U8…", 0);
        b.click("Đường dẫn đầy đủ", 0);
        let absolute = true;
        let full = b.click("Chọn chỗ lưu…", 0);
        assert_eq!(full, [UiAction::ExportM3u { id, absolute }]);
        b.click("Xuất M3U8…", 0);
        assert_eq!(b.click("Huỷ", 0), []);
        assert!(!b.view.is_asking());
        // Kéo cũng không đổi thứ tự.
        let from = b.find("y", 0);
        b.time += 2.0;
        b.frame(vec![egui::Event::PointerMoved(from)]);
        b.frame(vec![Bench::button(from, true)]);
        b.frame(vec![egui::Event::PointerMoved(from + vec2(0.0, 60.0))]);
        let to = from + vec2(0.0, 60.0);
        assert_eq!(b.frame(vec![Bench::button(to, false)]).0, []);
        // Phát thì vẫn được.
        assert!(matches!(b.double("y", 0)[..], [UiAction::PlayPaths { .. }]));
    }

    #[test]
    fn songs_are_added_through_the_menu() {
        let mut b = Bench::new("x y");
        b.click("y", 0);
        b.click("Thêm vào playlist…", 0);
        let a = b.click("Playlist mới…", 1);
        assert_eq!(
            a,
            [UiAction::AskNewPlaylist {
                name: "Nhạc Trịnh".into(),
                songs: vec![song("y")]
            }]
        );
        b.click("Thêm vào playlist…", 0);
        // Tên bên trái, tên đầu trang, rồi mới tới mục trong menu.
        b.click("Nhạc Trịnh", 2);
        assert_eq!(b.titles(), "x y y");
    }

    #[test]
    fn a_narrow_window_shows_one_column() {
        let mut b = Bench::new("x y");
        b.width = 600.0;
        assert!(b.has("← Quay lại") && b.has("Phát"));
        b.click("← Quay lại", 0);
        assert_eq!(b.view.selected, None);
        assert!(!b.has("Phát"));
        b.click("Nhạc Trịnh", 0);
        assert!(b.view.selected.is_some());
    }
}

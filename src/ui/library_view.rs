//! Thẻ "Thư viện": danh sách phẳng các bài, thư mục gốc, tiến độ quét. Chỉ vẽ và trả lệnh.

use eframe::egui;
use egui::{Color32, Rect, Sense, TextWrapMode, pos2, vec2};

use super::{UiAction, WARN};
use crate::engine::decode::dsd_multiple;
use crate::engine::player::position::format_time;
use crate::library::db::{RootRow, TagState};
use crate::library::drive::DriveKind;
use crate::library::model::{Library, Track, Unread};
use crate::library::worker::{LibraryCmd, LibraryState};

const VIRTUAL_WHY: &str = "Đây là ổ ảo (đám mây) hoặc TMedia không chắc là ổ thật. Đọc thẻ ở đây \
     có thể tải cả file nhạc về máy, nên chỉ dùng tên file và thư mục.";

/// Việc đang chờ người dùng xác nhận.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
    RemoveRoot(i64),
    ReadTags(i64),
    RereadAll,
}

#[derive(Debug, Default)]
pub struct LibraryView {
    selected: Option<i64>,
    folders_open: bool,
    confirm: Option<Confirm>,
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
fn format_name(t: &Track) -> String {
    if let Some((mult, _)) = t.tags.dsd_rate.and_then(dsd_multiple) {
        return format!("DSD{mult}");
    }
    let ext = || t.path.extension().map(|e| e.to_string_lossy().into_owned());
    let mut s = t.tags.codec.clone().or_else(ext).unwrap_or_default();
    s = s.to_uppercase();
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

impl LibraryView {
    /// Đang mở hộp thoại: phím tắt của cửa sổ phải nghỉ.
    pub fn is_asking(&self) -> bool {
        self.folders_open || self.confirm.is_some()
    }

    pub fn draw(&mut self, ui: &mut egui::Ui, s: &LibraryState, actions: &mut Vec<UiAction>) {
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
            ui.weak(format!("{} bài", lib.tracks.len()));
            if let Some(p) = &s.progress {
                ui.spinner();
                ui.label(match p.total {
                    Some(n) => format!("Đang đọc thẻ: {}/{n}", p.done),
                    None => format!("Đang duyệt thư mục: {} file", p.done),
                });
                if ui.button("Huỷ").clicked() {
                    actions.push(UiAction::CancelLibrary);
                }
            }
        });
        if let Some(p) = &s.progress {
            let text = egui::RichText::new(&p.current).weak().small();
            ui.add(egui::Label::new(text).truncate());
        }
        for n in s.notices.iter() {
            ui.colored_label(WARN, n);
        }

        self.details(ui, s, actions);
        self.list(ui, lib);
        self.folders(ui.ctx(), s, actions);
        self.confirmation(ui.ctx(), lib, actions);
    }

    /// Bài đang chọn: đường dẫn, lỗi, và nút đọc thẻ của album.
    fn details(&self, ui: &mut egui::Ui, s: &LibraryState, actions: &mut Vec<UiAction>) {
        let lib = &s.library;
        let Some(t) = lib.tracks.iter().find(|t| Some(t.id) == self.selected) else {
            return;
        };
        egui::Panel::bottom("bai-dang-chon").show(ui, |ui| {
            let path = egui::RichText::new(t.path.display().to_string()).weak();
            ui.add(egui::Label::new(path).truncate());
            if let Some(e) = &t.error {
                ui.colored_label(WARN, e);
            }
            let unread = lib.unread(|o| o.root == t.root && o.folder == t.folder);
            if unread.count > 0 {
                let button = egui::Button::new(read_album_label(unread));
                let resp = ui
                    .add_enabled(s.progress.is_none(), button)
                    .on_disabled_hover_text("Đang quét: chờ xong hoặc bấm Huỷ trước");
                if resp.clicked() {
                    actions.push(UiAction::Library(LibraryCmd::ReadAlbum {
                        root: t.root,
                        folder: t.folder.clone(),
                    }));
                }
            }
        });
    }

    /// Chỉ vẽ các dòng đang thấy.
    fn list(&mut self, ui: &mut egui::Ui, lib: &Library) {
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
        let row = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical()
            .id_salt("cuon-thu-vien")
            .auto_shrink(false)
            .show_rows(ui, row, lib.tracks.len(), |ui, range| {
                for t in &lib.tracks[range] {
                    let size = vec2(ui.available_width(), row);
                    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                    if resp.clicked() {
                        self.selected = Some(t.id);
                    }
                    draw_row(ui, rect, t, self.selected == Some(t.id));
                }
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
        if self.confirm.is_none() && (modal.inner || modal.should_close()) {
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
            Confirm::RereadAll => None,
        };
        let root = lib.roots.iter().find(|r| Some(r.id) == id);
        if id.is_some() && root.is_none() {
            self.confirm = None;
            return;
        }
        let (title, text, button, cmd) = match confirm {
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
    if selected {
        let fill = visuals.selection.bg_fill;
        ui.painter().rect_filled(rect, 0.0, fill);
    }
    let weak = if selected {
        visuals.text_color()
    } else {
        visuals.weak_text_color()
    };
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
    // Bề rộng theo phần của dòng.
    let columns: [(String, f32, Color32); 7] = [
        (number, 0.06, weak),
        (t.title.clone(), 0.27, main),
        (t.artist.clone(), 0.18, main),
        (t.album.clone(), 0.18, weak),
        (time.unwrap_or_default(), 0.06, weak),
        (format_name(t), 0.12, weak),
        (state.to_string(), 0.13, state_color),
    ];
    let mut x = rect.left() + 6.0;
    let full = rect.width() - 12.0;
    for (text, part, color) in columns {
        let galley = egui::WidgetText::from(text).into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            (full * part - 8.0).max(0.0),
            egui::TextStyle::Body,
        );
        let y = rect.center().y - galley.size().y / 2.0;
        ui.painter()
            .galley_with_override_text_color(pos2(x, y), galley, color);
        x += full * part;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::TrackRow;
    use crate::library::worker::Progress;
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
        view: LibraryView,
        state: LibraryState,
    }

    impl Screen {
        fn frame(&mut self, events: Vec<egui::Event>) -> (Vec<UiAction>, Vec<(String, Rect)>) {
            let size = vec2(900.0, 600.0);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut out = self.ctx.run_ui(input, |ui| {
                self.view.draw(ui, &self.state, &mut actions);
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
            view: LibraryView::default(),
            state,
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
        let mut s = screen(state(5000));
        s.frame(vec![]);
        let rows = s.frame(vec![]).1;
        let rows = rows.iter().filter(|(t, _)| t.ends_with(" x")).count();
        assert!((5..60).contains(&rows), "{rows}");
    }

    #[test]
    fn reading_an_album_shows_size_and_needs_a_click() {
        let mut s = screen(state(12));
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
    fn disabled_library_explains_why() {
        let mut s = screen(LibraryState {
            disabled: Some("đang bị khoá".into()),
            ..Default::default()
        });
        let texts = s.frame(vec![]).1;
        assert!(texts.iter().any(|(t, _)| t.contains("đang bị khoá")));
    }
}

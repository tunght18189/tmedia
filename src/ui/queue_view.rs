//! Danh sách đang phát. Phần chọn, xoá, kéo đổi chỗ nằm ở [`super::list`].

#[cfg(test)]
use std::collections::HashSet;

use eframe::egui;
#[cfg(test)]
use egui::{Key, Modifiers, PointerButton, Pos2};
use egui::{Rect, TextWrapMode, pos2, vec2};

#[cfg(test)]
use super::list::{EDGE_SPEED, Selection, drop_changes, drop_index, edge_speed};
use super::list::{ListArgs, ListEvent, ListView, Row};
use super::{UiAction, WARN};
use crate::engine::player::{Command, ItemId, QueueItem, QueueSnapshot};

/// Xoá hết danh sách dài hơn chừng này bài thì hỏi lại.
const CONFIRM_ABOVE: usize = 20;

impl Row for QueueItem {
    type Id = ItemId;
    fn id(&self) -> ItemId {
        self.id
    }
}

/// Trạng thái của danh sách giữa các khung hình.
#[derive(Debug, Default)]
pub struct QueueView {
    sel: ListView<ItemId>,
    confirm_clear: bool,
}

impl QueueView {
    /// Đang mở hộp hỏi: phím tắt của cửa sổ phải nghỉ.
    pub fn is_asking(&self) -> bool {
        self.confirm_clear
    }

    pub fn selected(&self) -> usize {
        self.sel.count()
    }

    pub fn is_selected(&self, id: ItemId) -> bool {
        self.sel.is_selected(id)
    }

    /// Bấm "Xoá hết".
    pub fn clear_pressed(&mut self, q: &QueueSnapshot, actions: &mut Vec<UiAction>) {
        if q.items.len() > CONFIRM_ABOVE {
            self.confirm_clear = true;
        } else {
            actions.push(UiAction::Player(Command::ClearQueue));
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context, n: usize, actions: &mut Vec<UiAction>) {
        if !self.confirm_clear {
            return;
        }
        let modal = egui::Modal::new(egui::Id::unique("xoa-het")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.heading("Xoá hết danh sách?");
            ui.label(format!(
                "Danh sách có {n} bài. File nhạc trên đĩa không bị xoá."
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let clear = ui.button("Xoá hết").clicked();
                (clear, ui.button("Huỷ").clicked())
            })
            .inner
        });
        let (clear, cancel) = modal.inner;
        if clear {
            actions.push(UiAction::Player(Command::ClearQueue));
        }
        if clear || cancel || modal.should_close() {
            self.confirm_clear = false;
        }
    }

    /// Vẽ danh sách trong phần còn lại của `ui`. `keys`: không có hộp thoại nào đang mở.
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        q: &QueueSnapshot,
        keys: bool,
        actions: &mut Vec<UiAction>,
    ) {
        self.confirm_dialog(ui.ctx(), q.items.len(), actions);
        let args = ListArgs {
            id: egui::Id::unique("danh-sach-phat"),
            scroll: egui::Id::unique("cuon-danh-sach"),
            items: q.items.as_slice(),
            version: q.version,
            current: q.current,
            keys: keys && !self.confirm_clear,
            editable: true,
            empty: "Danh sách trống. Kéo thả file hoặc thư mục nhạc vào đây.",
        };
        let row = |ui: &egui::Ui, rect, i, item: &QueueItem, on| {
            draw_row(ui, rect, i, item, on, q.current == Some(item.id));
        };
        let events = self.sel.show(ui, args, row, |ui, item| {
            ui.label(item.path.display().to_string());
            if item.failed {
                ui.colored_label(WARN, "Lần phát gần nhất bị lỗi");
            }
        });
        actions.extend(events.into_iter().map(|e| match e {
            ListEvent::Open(id) => UiAction::Jump(id),
            ListEvent::Remove(ids) => UiAction::Player(Command::Remove(ids)),
            ListEvent::Move { ids, before } => {
                UiAction::Player(Command::MoveBefore { ids, before })
            }
        }));
    }
}

fn draw_row(ui: &egui::Ui, rect: Rect, i: usize, item: &QueueItem, selected: bool, current: bool) {
    let visuals = ui.visuals();
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, 0.0, visuals.selection.bg_fill);
    }
    let strong = visuals.strong_text_color();
    let weak = if selected {
        visuals.text_color()
    } else {
        visuals.weak_text_color()
    };
    let color = if item.failed {
        WARN
    } else if current || selected {
        strong
    } else {
        visuals.text_color()
    };

    let text = |s: String, x: f32, width: f32, color, bold: bool| {
        let mut t = egui::RichText::new(s);
        if bold {
            t = t.strong();
        }
        let galley = egui::WidgetText::from(t).into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            width.max(0.0),
            egui::TextStyle::Body,
        );
        let y = rect.center().y - galley.size().y / 2.0;
        painter.galley_with_override_text_color(pos2(x, y), galley, color);
    };

    // Dấu bài đang phát, số thứ tự, tên file, thư mục cha.
    if current {
        let c = pos2(rect.left() + 9.0, rect.center().y);
        let points = vec![
            c + vec2(-3.0, -5.0),
            c + vec2(5.0, 0.0),
            c + vec2(-3.0, 5.0),
        ];
        painter.add(egui::Shape::convex_polygon(
            points,
            strong,
            egui::Stroke::NONE,
        ));
    }
    text(format!("{}", i + 1), rect.left() + 20.0, 48.0, weak, false);
    let left = rect.left() + 72.0;
    let width = rect.right() - left - 8.0;
    let name_width = width * 0.65;
    let name = item.path.file_name().unwrap_or(item.path.as_os_str());
    text(
        name.to_string_lossy().into_owned(),
        left,
        name_width - 12.0,
        color,
        current,
    );
    if let Some(parent) = item.path.parent() {
        let folder = parent.file_name().unwrap_or(parent.as_os_str());
        text(
            folder.to_string_lossy().into_owned(),
            left + name_width,
            width - name_width,
            weak,
            false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::player::Queue;
    use std::path::PathBuf;

    fn snapshot(n: usize) -> QueueSnapshot {
        let mut q = Queue::new(1);
        q.append(
            (0..n)
                .map(|i| PathBuf::from(format!("D:/nhac/album/bai-{i}.flac")))
                .collect(),
        );
        q.snapshot()
    }
    fn ids(q: &QueueSnapshot, idx: &[usize]) -> Vec<ItemId> {
        idx.iter().map(|&i| q.items[i].id).collect()
    }

    /// Chạy danh sách trong một cửa sổ giả.
    struct Bench {
        ctx: egui::Context,
        view: QueueView,
        q: QueueSnapshot,
        mods: Modifiers,
        time: f64,
    }

    impl Bench {
        fn new(n: usize) -> Self {
            let mut b = Self {
                ctx: egui::Context::default(),
                view: QueueView::default(),
                q: snapshot(n),
                mods: Modifiers::NONE,
                time: 0.0,
            };
            b.frame(vec![]);
            b.frame(vec![]);
            b
        }
        fn frame(&mut self, mut events: Vec<egui::Event>) -> (Vec<UiAction>, Vec<(String, Pos2)>) {
            self.time += 0.05;
            events.insert(0, egui::Event::ModifiersChanged(self.mods));
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 400.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut out = self.ctx.run_ui(input, |ui| {
                self.view.draw(ui, &self.q, true, &mut actions);
            });
            out.textures_delta.clear();
            let texts = out.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => {
                    Some((t.galley.job.text.clone(), t.pos + t.galley.size() / 2.0))
                }
                _ => None,
            });
            (actions, texts.collect())
        }
        fn pos(&mut self, i: usize) -> Pos2 {
            let want = format!("bai-{i}.flac");
            let texts = self.frame(vec![]).1;
            let hit = texts.iter().find(|(t, _)| *t == want);
            hit.unwrap_or_else(|| panic!("không thấy {want}")).1
        }
        fn button(&self, pos: Pos2, pressed: bool) -> egui::Event {
            egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: self.mods,
            }
        }
        fn click(&mut self, i: usize) -> Vec<UiAction> {
            let pos = self.pos(i);
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            let mut a = self.frame(vec![self.button(pos, true)]).0;
            a.extend(self.frame(vec![self.button(pos, false)]).0);
            a
        }
        fn single(&mut self, i: usize) -> Vec<UiAction> {
            // Đủ lâu để không thành nhấp đúp với lần bấm trước.
            self.time += 2.0;
            self.click(i)
        }
        fn key(&mut self, key: Key) -> Vec<UiAction> {
            let modifiers = self.mods;
            let ev = |pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            };
            let mut a = self.frame(vec![ev(true)]).0;
            a.extend(self.frame(vec![ev(false)]).0);
            a
        }
        fn selected(&self) -> Vec<ItemId> {
            self.view.sel.ordered(&self.q.items)
        }
    }

    #[test]
    fn click_ctrl_and_shift_select() {
        let q = snapshot(10);
        let mut s = Selection::default();
        s.click(&q.items, 2, Modifiers::NONE);
        s.click(&q.items, 5, Modifiers::SHIFT);
        assert_eq!(s.ordered(&q.items), ids(&q, &[2, 3, 4, 5]));
        s.click(&q.items, 0, Modifiers::SHIFT);
        assert_eq!(
            s.ordered(&q.items),
            ids(&q, &[0, 1, 2]),
            "đầu cố định giữ nguyên"
        );
        s.click(&q.items, 7, Modifiers::COMMAND);
        s.click(&q.items, 1, Modifiers::COMMAND);
        assert_eq!(s.ordered(&q.items), ids(&q, &[0, 2, 7]));
        s.click(&q.items, 4, Modifiers::NONE);
        assert_eq!(s.ordered(&q.items), ids(&q, &[4]));
    }

    #[test]
    fn removal_moves_selection_to_neighbour() {
        let q = snapshot(5);
        let mut s = Selection::default();
        s.click(&q.items, 1, Modifiers::NONE);
        s.click(&q.items, 2, Modifiers::SHIFT);
        assert_eq!(s.take_for_removal(&q.items), ids(&q, &[1, 2]));
        assert_eq!(s.ordered(&q.items), ids(&q, &[3]));
        s.click(&q.items, 4, Modifiers::NONE);
        s.take_for_removal(&q.items);
        assert_eq!(s.ordered(&q.items), ids(&q, &[3]), "xoá bài cuối: lùi lên");
        s.all(&q.items);
        assert_eq!(s.take_for_removal(&q.items).len(), 5);
        assert!(s.ids.is_empty() && s.cursor.is_none());
        s.only(q.items[0].id);
        s.retain(&q.items[1..]);
        assert!(s.ids.is_empty() && s.cursor.is_none() && s.anchor.is_none());
    }

    #[test]
    fn drop_slots() {
        assert_eq!(drop_index(-5.0, 20.0, 3), 0);
        assert_eq!(drop_index(9.0, 20.0, 3), 0);
        assert_eq!(drop_index(11.0, 20.0, 3), 1);
        assert_eq!(drop_index(500.0, 20.0, 3), 3);
        let q = snapshot(6);
        let set = |v: &[usize]| ids(&q, v).into_iter().collect::<HashSet<_>>();
        let changes = |v: &[usize]| {
            (0..=6)
                .filter(|&at| drop_changes(&q.items, &set(v), at))
                .collect::<Vec<_>>()
        };
        assert_eq!(changes(&[2, 3]), [0, 1, 5, 6]);
        assert_eq!(
            changes(&[1, 3]),
            [0, 1, 2, 3, 4, 5, 6],
            "chọn rời: luôn gom lại"
        );
        assert!(changes(&[]).is_empty());
        assert!(edge_speed(5.0, 0.0, 200.0) < 0.0);
        assert_eq!(edge_speed(100.0, 0.0, 200.0), 0.0);
        assert_eq!(edge_speed(900.0, 0.0, 200.0), EDGE_SPEED);
    }

    #[test]
    fn draws_only_visible_rows_of_a_huge_list() {
        let mut b = Bench::new(10_000);
        let names = |t: &[(String, Pos2)]| t.iter().filter(|x| x.0.starts_with("bai-")).count();
        let (_, texts) = b.frame(vec![]);
        assert!((10..40).contains(&names(&texts)), "{}", names(&texts));
        // Chuyển bài: cuộn tới bài mới ở tận cuối.
        b.q.current = Some(b.q.items[9_990].id);
        b.q.version += 1;
        for _ in 0..30 {
            b.frame(vec![]);
        }
        let (_, texts) = b.frame(vec![]);
        assert!(texts.iter().any(|x| x.0 == "bai-9990.flac"));
        assert!((10..40).contains(&names(&texts)));
        assert!(texts.iter().any(|x| x.0 == "album"), "hiện thư mục cha");
    }

    /// Mở lại app: danh sách hiện ra khi bài nghe dở đã được chọn sẵn ở giữa.
    #[test]
    fn a_restored_list_opens_at_the_waiting_track() {
        let mut b = Bench::new(0);
        b.q = snapshot(10_000);
        b.q.current = Some(b.q.items[5_000].id);
        for _ in 0..30 {
            b.frame(vec![]);
        }
        let y = b.pos(5_000).y;
        assert!((100.0..300.0).contains(&y), "{y}");
        assert!(b.selected().is_empty(), "chỉ cuộn tới, không chọn hộ");
    }

    #[test]
    fn keyboard_works_only_with_focus() {
        let mut b = Bench::new(30);
        assert_eq!(b.key(Key::Enter), []);
        assert_eq!(b.key(Key::Delete), []);
        assert!(b.selected().is_empty());

        assert_eq!(b.single(2), []);
        assert_eq!(b.selected(), ids(&b.q, &[2]));
        b.key(Key::ArrowDown);
        b.key(Key::ArrowDown);
        b.key(Key::ArrowUp);
        assert_eq!(b.selected(), ids(&b.q, &[3]));
        assert_eq!(b.key(Key::Enter), [UiAction::Jump(b.q.items[3].id)]);
        b.mods = Modifiers::SHIFT;
        b.key(Key::ArrowDown);
        assert_eq!(b.selected(), ids(&b.q, &[3, 4]));
        b.mods = Modifiers::COMMAND;
        b.key(Key::A);
        assert_eq!(b.selected().len(), 30);
        b.mods = Modifiers::NONE;
        let all = b.selected();
        assert_eq!(b.key(Key::Delete), [UiAction::Player(Command::Remove(all))]);
    }

    #[test]
    fn arrows_scroll_to_the_selected_row() {
        let mut b = Bench::new(200);
        b.single(0);
        for _ in 0..60 {
            b.key(Key::ArrowDown);
        }
        for _ in 0..20 {
            b.frame(vec![]);
        }
        assert_eq!(b.selected(), ids(&b.q, &[60]));
        b.pos(60);
    }

    #[test]
    fn double_click_plays_once() {
        let mut b = Bench::new(5);
        let mut a = b.single(1);
        a.extend(b.click(1));
        assert_eq!(a, [UiAction::Jump(b.q.items[1].id)]);
    }

    fn drag(b: &mut Bench, from: usize, to: usize, keys: &[Key]) -> Vec<UiAction> {
        b.time += 2.0;
        let (p, t) = (b.pos(from), b.pos(to));
        // Nửa dưới của dòng đích: thả vào ngay sau nó.
        let t = t + vec2(0.0, 6.0);
        b.frame(vec![egui::Event::PointerMoved(p)]);
        b.frame(vec![b.button(p, true)]);
        let mut a = b
            .frame(vec![egui::Event::PointerMoved(p + vec2(0.0, 12.0))])
            .0;
        a.extend(b.frame(vec![egui::Event::PointerMoved(t)]).0);
        for &k in keys {
            a.extend(b.key(k));
        }
        a.extend(b.frame(vec![b.button(t, false)]).0);
        a
    }

    #[test]
    fn dragging_moves_rows() {
        let mut b = Bench::new(8);
        let got = drag(&mut b, 1, 4, &[]);
        let want = Command::MoveBefore {
            ids: ids(&b.q, &[1]),
            before: Some(b.q.items[5].id),
        };
        assert_eq!(got, [UiAction::Player(want)]);
        // Kéo một bài trong nhóm đang chọn: đi cả nhóm; thả sau bài cuối.
        b.single(0);
        b.mods = Modifiers::COMMAND;
        b.single(2);
        b.mods = Modifiers::NONE;
        let got = drag(&mut b, 2, 7, &[]);
        let want = Command::MoveBefore {
            ids: ids(&b.q, &[0, 2]),
            before: None,
        };
        assert_eq!(got, [UiAction::Player(want)]);
        assert_eq!(drag(&mut b, 1, 4, &[Key::Escape]), [], "Esc thì huỷ kéo");
    }

    #[test]
    fn keys_while_dragging_never_change_what_is_dragged() {
        let mut b = Bench::new(8);
        // Delete: chỉ huỷ kéo, không xoá, vùng chọn đứng yên.
        assert_eq!(drag(&mut b, 1, 4, &[Key::Delete]), []);
        assert_eq!(b.selected(), ids(&b.q, &[1]));
        // Huỷ kéo rồi thì Delete lại xoá như thường.
        let removed = Command::Remove(ids(&b.q, &[1]));
        assert_eq!(b.key(Key::Delete), [UiAction::Player(removed)]);

        let got = drag(&mut b, 1, 4, &[Key::ArrowDown, Key::Enter]);
        let want = Command::MoveBefore {
            ids: ids(&b.q, &[1]),
            before: Some(b.q.items[5].id),
        };
        assert_eq!(got, [UiAction::Player(want)]);
    }

    #[test]
    fn clearing_asks_only_above_twenty() {
        let clear = UiAction::Player(Command::ClearQueue);
        for (n, asks) in [(20, false), (21, true)] {
            let mut b = Bench::new(n);
            let mut a = Vec::new();
            b.view.clear_pressed(&b.q, &mut a);
            assert_eq!(b.view.is_asking(), asks);
            assert_eq!(a, if asks { vec![] } else { vec![clear.clone()] });
        }
        for (label, want) in [("Huỷ", vec![]), ("Xoá hết", vec![clear])] {
            let mut b = Bench::new(21);
            b.view.clear_pressed(&b.q, &mut Vec::new());
            b.frame(vec![]);
            let texts = b.frame(vec![]).1;
            let pos = texts.iter().find(|x| x.0 == label).expect("có nút").1;
            b.frame(vec![egui::Event::PointerMoved(pos)]);
            b.frame(vec![b.button(pos, true)]);
            let got = b.frame(vec![b.button(pos, false)]).0;
            assert_eq!(got, want);
            assert!(!b.view.is_asking());
        }
    }
}

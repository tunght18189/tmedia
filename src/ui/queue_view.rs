//! Danh sách đang phát: chỉ vẽ các dòng đang thấy, chọn, xoá, kéo đổi chỗ.
//!
//! Cả danh sách là một widget duy nhất, dòng tính từ toạ độ chuột: kéo tới đâu cũng không mất
//! dấu khi dòng gốc đã cuộn khỏi màn hình, và focus bàn phím thuộc về danh sách.

use std::collections::HashSet;

use eframe::egui;
use egui::{Key, Modifiers, PointerButton, Pos2, Rect, Sense, TextWrapMode, pos2, vec2};

use super::{UiAction, WARN, take_key_press};
use crate::engine::player::{Command, ItemId, QueueItem, QueueSnapshot};

/// Xoá hết danh sách dài hơn chừng này bài thì hỏi lại.
const CONFIRM_ABOVE: usize = 20;
/// Kéo tới gần mép chừng này điểm thì tự cuộn.
const EDGE: f32 = 28.0;
/// Tốc độ tự cuộn tối đa (điểm mỗi giây).
const EDGE_SPEED: f32 = 900.0;

fn index_of(items: &[QueueItem], id: Option<ItemId>) -> Option<usize> {
    let id = id?;
    items.iter().position(|x| x.id == id)
}

/// Các bài đang chọn, theo ID nên vẫn đúng khi danh sách đổi.
#[derive(Debug, Default)]
struct Selection {
    ids: HashSet<ItemId>,
    /// Đầu cố định của vùng chọn bằng Shift.
    anchor: Option<ItemId>,
    /// Dòng bàn phím đang đứng.
    cursor: Option<ItemId>,
}

impl Selection {
    fn only(&mut self, id: ItemId) {
        self.ids = HashSet::from([id]);
        self.anchor = Some(id);
        self.cursor = Some(id);
    }

    /// Bỏ các bài không còn trong danh sách.
    fn retain(&mut self, items: &[QueueItem]) {
        let known: HashSet<ItemId> = items.iter().map(|x| x.id).collect();
        self.ids.retain(|x| known.contains(x));
        self.anchor = self.anchor.filter(|x| known.contains(x));
        self.cursor = self.cursor.filter(|x| known.contains(x));
    }

    fn click(&mut self, items: &[QueueItem], i: usize, m: Modifiers) {
        let Some(id) = items.get(i).map(|x| x.id) else {
            return;
        };
        if m.shift {
            self.extend_to(items, i, m.command);
        } else if m.command {
            if !self.ids.remove(&id) {
                self.ids.insert(id);
            }
            self.anchor = Some(id);
            self.cursor = Some(id);
        } else {
            self.only(id);
        }
    }

    /// Chọn từ đầu cố định tới dòng `i`. `keep`: giữ cả những bài đã chọn trước.
    fn extend_to(&mut self, items: &[QueueItem], i: usize, keep: bool) {
        let from = index_of(items, self.anchor).unwrap_or(i);
        if !keep {
            self.ids.clear();
        }
        let range = &items[from.min(i)..=from.max(i)];
        self.ids.extend(range.iter().map(|x| x.id));
        self.anchor = Some(items[from].id);
        self.cursor = Some(items[i].id);
    }

    /// Mũi tên lên/xuống. Chưa đứng ở đâu thì bắt đầu từ dòng `start`. Trả dòng mới.
    fn step(
        &mut self,
        items: &[QueueItem],
        down: bool,
        extend: bool,
        start: usize,
    ) -> Option<usize> {
        let last = items.len().checked_sub(1)?;
        let i = match index_of(items, self.cursor) {
            Some(i) if down => (i + 1).min(last),
            Some(i) => i.saturating_sub(1),
            None => start.min(last),
        };
        if extend {
            self.extend_to(items, i, false);
        } else {
            self.only(items[i].id);
        }
        Some(i)
    }

    fn all(&mut self, items: &[QueueItem]) {
        self.ids = items.iter().map(|x| x.id).collect();
    }

    /// Các bài đang chọn theo thứ tự danh sách.
    fn ordered(&self, items: &[QueueItem]) -> Vec<ItemId> {
        let ids = items.iter().map(|x| x.id);
        ids.filter(|x| self.ids.contains(x)).collect()
    }

    /// Bài để Enter phát: dòng đang đứng nếu nó được chọn, không thì bài chọn đầu tiên.
    fn target(&self, items: &[QueueItem]) -> Option<ItemId> {
        self.cursor
            .filter(|x| self.ids.contains(x))
            .or_else(|| self.ordered(items).first().copied())
    }

    /// Lấy các bài đang chọn để xoá, và chuyển sang chọn bài đứng ngay sau (hoặc ngay trước).
    fn take_for_removal(&mut self, items: &[QueueItem]) -> Vec<ItemId> {
        let ids = self.ordered(items);
        let at = index_of(items, self.target(items)).unwrap_or(0);
        let keep = |x: &&QueueItem| !self.ids.contains(&x.id);
        let next = items[at..].iter().find(keep);
        let next = next.or_else(|| items[..at].iter().rev().find(keep));
        match next.map(|x| x.id) {
            Some(id) => self.only(id),
            None => *self = Self::default(),
        }
        ids
    }
}

/// Khe để thả (0 = trước bài đầu, `n` = sau bài cuối) khi chuột cách đỉnh danh sách `y`.
fn drop_index(y: f32, row: f32, n: usize) -> usize {
    ((y / row).round().max(0.0) as usize).min(n)
}

/// Thả vào khe `at` thì danh sách có đổi không.
fn drop_changes(items: &[QueueItem], ids: &HashSet<ItemId>, at: usize) -> bool {
    let picked = |x: &QueueItem| ids.contains(&x.id);
    let (Some(first), Some(last)) = (
        items.iter().position(picked),
        items.iter().rposition(picked),
    ) else {
        return false;
    };
    let contiguous = items[first..=last].iter().all(picked);
    !(contiguous && (first..=last + 1).contains(&at))
}

/// Tốc độ tự cuộn khi đang kéo (dương = xuống), từ khoảng cách tới hai mép.
fn edge_speed(y: f32, top: f32, bottom: f32) -> f32 {
    let into = |d: f32| ((EDGE - d) / EDGE).clamp(0.0, 1.0);
    (into(bottom - y) - into(y - top)) * EDGE_SPEED
}

/// Trạng thái của danh sách giữa các khung hình.
#[derive(Debug, Default)]
pub struct QueueView {
    sel: Selection,
    /// Đang kéo các bài đã chọn.
    dragging: bool,
    seen_version: u64,
    seen_current: Option<ItemId>,
    confirm_clear: bool,
}

impl QueueView {
    /// Đang mở hộp hỏi: phím tắt của cửa sổ phải nghỉ.
    pub fn is_asking(&self) -> bool {
        self.confirm_clear
    }

    pub fn selected(&self) -> usize {
        self.sel.ids.len()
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

    /// Phím khi danh sách có focus. Trả dòng cần cuộn tới.
    fn keys(
        &mut self,
        ui: &egui::Ui,
        q: &QueueSnapshot,
        actions: &mut Vec<UiAction>,
    ) -> Option<usize> {
        let items = q.items.as_slice();
        let (enter, all, delete, up, down, extend) = ui.input_mut(|i| {
            // Shift+mũi tên phải xét trước: `count_and_consume_key` bỏ qua Shift thừa.
            let extend = i.modifiers.shift;
            let m = if extend {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            };
            (
                take_key_press(&mut i.events, Key::Enter),
                i.consume_key(Modifiers::COMMAND, Key::A),
                i.consume_key(Modifiers::NONE, Key::Delete),
                i.count_and_consume_key(m, Key::ArrowUp),
                i.count_and_consume_key(m, Key::ArrowDown),
                extend,
            )
        });
        // Đang kéo thì vùng chọn chính là các bài đang kéo: không phím nào được đổi nó.
        if self.dragging {
            self.dragging = !delete;
            return None;
        }
        if all {
            self.sel.all(items);
        }
        if delete && !self.sel.ids.is_empty() {
            let ids = self.sel.take_for_removal(items);
            actions.push(UiAction::Player(Command::Remove(ids)));
        }
        let mut go = None;
        let start = index_of(items, q.current).unwrap_or(0);
        for (n, is_down) in [(up, false), (down, true)] {
            for _ in 0..n {
                go = self.sel.step(items, is_down, extend, start);
            }
        }
        if enter && let Some(id) = self.sel.target(items) {
            actions.push(UiAction::Jump(id));
        }
        go
    }

    /// Vẽ danh sách trong phần còn lại của `ui`. `keys`: không có hộp thoại nào đang mở.
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        q: &QueueSnapshot,
        keys: bool,
        actions: &mut Vec<UiAction>,
    ) {
        let items = q.items.as_slice();
        if self.seen_version != q.version {
            self.seen_version = q.version;
            self.sel.retain(items);
        }
        let changed_track = self.seen_current != q.current;
        self.seen_current = q.current;
        self.confirm_dialog(ui.ctx(), items.len(), actions);

        let id = egui::Id::unique("danh-sach-phat");
        // Lấy phím trước khi đăng ký widget, để egui không coi Enter là một cú bấm chuột.
        let focused = ui.memory(|m| m.has_focus(id));
        let mut go = None;
        if focused && keys && !self.confirm_clear {
            go = self.keys(ui, q, actions);
        }

        let row = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        egui::ScrollArea::vertical()
            .id_salt("cuon-danh-sach")
            .auto_shrink(false)
            .show_viewport(ui, |ui, viewport| {
                ui.set_height(row * items.len() as f32);
                let origin = ui.max_rect().left_top();
                let width = ui.max_rect().width();
                let seen = Rect::from_min_size(
                    origin + vec2(0.0, viewport.min.y),
                    vec2(width, viewport.height()),
                );
                let row_rect = |i: usize| {
                    Rect::from_min_size(origin + vec2(0.0, i as f32 * row), vec2(width, row))
                };
                let row_at = |p: Pos2| {
                    let i = ((p.y - origin.y) / row).floor();
                    (i >= 0.0 && (i as usize) < items.len()).then_some(i as usize)
                };

                let resp = ui.interact(seen, id, Sense::click_and_drag());
                self.mouse(ui, &resp, q, row_at, actions);
                let drop_at = self.drag(ui, &resp, items, seen, origin.y, row, actions);

                // Mũi tên: vừa đủ để thấy dòng. Chuyển bài: đưa vào giữa nếu đang khuất.
                if let Some(i) = go {
                    ui.scroll_to_rect(row_rect(i), None);
                } else if changed_track
                    && !self.dragging
                    && let Some(i) = index_of(items, q.current)
                    && !seen.contains_rect(row_rect(i))
                {
                    ui.scroll_to_rect(row_rect(i), Some(egui::Align::Center));
                }

                let first = (viewport.min.y / row).floor().max(0.0) as usize;
                let last = ((viewport.max.y / row).ceil().max(0.0) as usize).min(items.len());
                for (i, item) in items.iter().enumerate().take(last).skip(first) {
                    let on = self.sel.ids.contains(&item.id);
                    draw_row(ui, row_rect(i), i, item, on, q.current == Some(item.id));
                }
                if items.is_empty() {
                    ui.painter().text(
                        seen.center(),
                        egui::Align2::CENTER_CENTER,
                        "Danh sách trống. Kéo thả file hoặc thư mục nhạc vào đây.",
                        egui::TextStyle::Body.resolve(ui.style()),
                        ui.visuals().weak_text_color(),
                    );
                }
                if let Some(at) = drop_at {
                    let y = origin.y + at as f32 * row;
                    let y = y.clamp(seen.top() + 1.0, seen.bottom() - 1.0);
                    let stroke = egui::Stroke::new(2.0, ui.visuals().hyperlink_color);
                    ui.painter().hline(seen.x_range(), y, stroke);
                }
                if resp.has_focus() {
                    ui.painter().rect_stroke(
                        seen,
                        0.0,
                        ui.visuals().selection.stroke,
                        egui::StrokeKind::Inside,
                    );
                }

                if !self.dragging
                    && let Some(item) = resp.hover_pos().and_then(row_at).map(|i| &items[i])
                {
                    resp.on_hover_ui_at_pointer(|ui| {
                        ui.set_max_width(700.0);
                        ui.label(item.path.display().to_string());
                        if item.failed {
                            ui.colored_label(WARN, "Lần phát gần nhất bị lỗi");
                        }
                    });
                }
            });
    }

    fn mouse(
        &mut self,
        ui: &egui::Ui,
        resp: &egui::Response,
        q: &QueueSnapshot,
        row_at: impl Fn(Pos2) -> Option<usize>,
        actions: &mut Vec<UiAction>,
    ) {
        let items = q.items.as_slice();
        let (pressed, press_origin, modifiers) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.press_origin(),
                i.modifiers,
            )
        });
        if resp.is_pointer_button_down_on() && pressed {
            resp.request_focus();
        }
        // Để mũi tên đổi bài chọn, thay vì chuyển focus sang nút khác.
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                resp.id,
                egui::EventFilter {
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        if resp.clicked_by(PointerButton::Primary)
            && let Some(pos) = resp.interact_pointer_pos()
        {
            match row_at(pos) {
                Some(i) => {
                    self.sel.click(items, i, modifiers);
                    if resp.double_clicked_by(PointerButton::Primary) && modifiers.is_none() {
                        actions.push(UiAction::Jump(items[i].id));
                    }
                }
                None => self.sel = Selection::default(),
            }
        }
        // Kéo một bài chưa chọn: chỉ kéo bài đó. Kéo một bài đã chọn: kéo cả nhóm.
        if resp.drag_started_by(PointerButton::Primary)
            && let Some(i) = press_origin.and_then(row_at)
        {
            if !self.sel.ids.contains(&items[i].id) {
                self.sel.only(items[i].id);
            }
            self.dragging = true;
        }
    }

    /// Đang kéo thì trả khe sẽ thả vào; vừa thả thì gửi lệnh đổi chỗ.
    #[allow(clippy::too_many_arguments)]
    fn drag(
        &mut self,
        ui: &egui::Ui,
        resp: &egui::Response,
        items: &[QueueItem],
        seen: Rect,
        top: f32,
        row: f32,
        actions: &mut Vec<UiAction>,
    ) -> Option<usize> {
        if ui.input(|i| i.key_pressed(Key::Escape)) || self.sel.ids.is_empty() {
            self.dragging = false;
        }
        if !self.dragging {
            return None;
        }
        let pos = ui.input(|i| i.pointer.latest_pos());
        let at = pos.map(|p| {
            let y = p.y.clamp(seen.top(), seen.bottom());
            drop_index(y - top, row, items.len())
        });
        if resp.dragged_by(PointerButton::Primary) {
            if let Some(p) = pos {
                let speed = edge_speed(p.y, seen.top(), seen.bottom());
                if speed != 0.0 {
                    let dt = ui.input(|i| i.stable_dt).min(0.05);
                    ui.scroll_with_delta_animation(
                        vec2(0.0, -speed * dt),
                        egui::style::ScrollAnimation::none(),
                    );
                    ui.ctx().request_repaint();
                }
            }
            return at.filter(|&at| drop_changes(items, &self.sel.ids, at));
        }
        self.dragging = false;
        if let Some(at) = at
            && drop_changes(items, &self.sel.ids, at)
        {
            actions.push(UiAction::Player(Command::MoveBefore {
                ids: self.sel.ordered(items),
                before: items.get(at).map(|x| x.id),
            }));
        }
        None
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

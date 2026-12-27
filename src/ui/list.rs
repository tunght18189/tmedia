//! Danh sách dài dùng chung cho hàng đợi và playlist: chỉ vẽ các dòng đang thấy, chọn, xoá, kéo
//! đổi chỗ. Không biết dòng là gì ngoài ID của nó; trả [`ListEvent`] cho nơi dùng.
//!
//! Cả danh sách là một widget duy nhất, dòng tính từ toạ độ chuột: kéo tới đâu cũng không mất
//! dấu khi dòng gốc đã cuộn khỏi màn hình, và focus bàn phím thuộc về danh sách.

use std::collections::HashSet;
use std::hash::Hash;

use eframe::egui;
use egui::{Key, Modifiers, PointerButton, Pos2, Rect, Sense, vec2};

use super::take_key_press;

/// Kéo tới gần mép chừng này điểm thì tự cuộn.
const EDGE: f32 = 28.0;
/// Tốc độ tự cuộn tối đa (điểm mỗi giây).
pub(super) const EDGE_SPEED: f32 = 900.0;

/// Một dòng: ID không đổi khi danh sách đổi, và khác nhau kể cả khi hai dòng là cùng một bài.
pub trait Row {
    type Id: Copy + Eq + Hash;
    fn id(&self) -> Self::Id;
}

/// Việc người dùng vừa làm với danh sách.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListEvent<I> {
    /// Nhấp đúp hoặc Enter.
    Open(I),
    Remove(Vec<I>),
    /// Dời các dòng tới ngay trước `before`; `None`: xuống cuối.
    Move {
        ids: Vec<I>,
        before: Option<I>,
    },
}

/// Cách hiện một danh sách.
pub struct ListArgs<'a, R: Row> {
    pub id: egui::Id,
    /// Mỗi danh sách nhớ chỗ cuộn riêng.
    pub scroll: egui::Id,
    pub items: &'a [R],
    /// Đổi mỗi khi `items` đổi.
    pub version: u64,
    /// Dòng hiện tại: khi nó đổi thì cuộn tới.
    pub current: Option<R::Id>,
    /// Không có hộp thoại nào đang mở.
    pub keys: bool,
    /// `false`: chỉ xem, không xoá và không đổi chỗ được.
    pub editable: bool,
    /// Câu hiện khi danh sách trống.
    pub empty: &'a str,
}

fn index_of<R: Row>(items: &[R], id: Option<R::Id>) -> Option<usize> {
    let id = id?;
    items.iter().position(|x| x.id() == id)
}

/// Các bài đang chọn, theo ID nên vẫn đúng khi danh sách đổi.
#[derive(Debug)]
pub(super) struct Selection<I> {
    pub(super) ids: HashSet<I>,
    /// Đầu cố định của vùng chọn bằng Shift.
    pub(super) anchor: Option<I>,
    /// Dòng bàn phím đang đứng.
    pub(super) cursor: Option<I>,
}

impl<I> Default for Selection<I> {
    fn default() -> Self {
        Self {
            ids: HashSet::new(),
            anchor: None,
            cursor: None,
        }
    }
}

impl<I: Copy + Eq + Hash> Selection<I> {
    pub(super) fn only(&mut self, id: I) {
        self.ids = HashSet::from([id]);
        self.anchor = Some(id);
        self.cursor = Some(id);
    }

    /// Bỏ các bài không còn trong danh sách.
    pub(super) fn retain(&mut self, items: &[impl Row<Id = I>]) {
        let known: HashSet<I> = items.iter().map(Row::id).collect();
        self.ids.retain(|x| known.contains(x));
        self.anchor = self.anchor.filter(|x| known.contains(x));
        self.cursor = self.cursor.filter(|x| known.contains(x));
    }

    pub(super) fn click(&mut self, items: &[impl Row<Id = I>], i: usize, m: Modifiers) {
        let Some(id) = items.get(i).map(Row::id) else {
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
    pub(super) fn extend_to(&mut self, items: &[impl Row<Id = I>], i: usize, keep: bool) {
        let from = index_of(items, self.anchor).unwrap_or(i);
        if !keep {
            self.ids.clear();
        }
        let range = &items[from.min(i)..=from.max(i)];
        self.ids.extend(range.iter().map(Row::id));
        self.anchor = Some(items[from].id());
        self.cursor = Some(items[i].id());
    }

    /// Mũi tên lên/xuống. Chưa đứng ở đâu thì bắt đầu từ dòng `start`. Trả dòng mới.
    pub(super) fn step(
        &mut self,
        items: &[impl Row<Id = I>],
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
            self.only(items[i].id());
        }
        Some(i)
    }

    pub(super) fn all(&mut self, items: &[impl Row<Id = I>]) {
        self.ids = items.iter().map(Row::id).collect();
    }

    /// Các bài đang chọn theo thứ tự danh sách.
    pub(super) fn ordered(&self, items: &[impl Row<Id = I>]) -> Vec<I> {
        let ids = items.iter().map(Row::id);
        ids.filter(|x| self.ids.contains(x)).collect()
    }

    /// Bài để Enter phát: dòng đang đứng nếu nó được chọn, không thì bài chọn đầu tiên.
    pub(super) fn target(&self, items: &[impl Row<Id = I>]) -> Option<I> {
        self.cursor
            .filter(|x| self.ids.contains(x))
            .or_else(|| self.ordered(items).first().copied())
    }

    /// Lấy các bài đang chọn để xoá, và chuyển sang chọn bài đứng ngay sau (hoặc ngay trước).
    pub(super) fn take_for_removal(&mut self, items: &[impl Row<Id = I>]) -> Vec<I> {
        let ids = self.ordered(items);
        let at = index_of(items, self.target(items)).unwrap_or(0);
        let mut ids_left = items[at..]
            .iter()
            .chain(items[..at].iter().rev())
            .map(Row::id);
        match ids_left.find(|x| !self.ids.contains(x)) {
            Some(id) => self.only(id),
            None => *self = Self::default(),
        }
        ids
    }
}

/// Khe để thả (0 = trước bài đầu, `n` = sau bài cuối) khi chuột cách đỉnh danh sách `y`.
pub(super) fn drop_index(y: f32, row: f32, n: usize) -> usize {
    ((y / row).round().max(0.0) as usize).min(n)
}

/// Thả vào khe `at` thì danh sách có đổi không.
pub(super) fn drop_changes<R: Row>(items: &[R], ids: &HashSet<R::Id>, at: usize) -> bool {
    let picked = |x: &R| ids.contains(&x.id());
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
pub(super) fn edge_speed(y: f32, top: f32, bottom: f32) -> f32 {
    let into = |d: f32| ((EDGE - d) / EDGE).clamp(0.0, 1.0);
    (into(bottom - y) - into(y - top)) * EDGE_SPEED
}

/// Trạng thái của một danh sách giữa các khung hình.
#[derive(Debug)]
pub struct ListView<I> {
    sel: Selection<I>,
    /// Đang kéo các dòng đã chọn.
    dragging: bool,
    seen_version: u64,
    seen_current: Option<I>,
}

impl<I> Default for ListView<I> {
    fn default() -> Self {
        Self {
            sel: Selection::default(),
            dragging: false,
            seen_version: 0,
            seen_current: None,
        }
    }
}

impl<I: Copy + Eq + Hash> ListView<I> {
    /// Số dòng đang chọn.
    pub fn count(&self) -> usize {
        self.sel.ids.len()
    }

    /// Các dòng đang chọn theo thứ tự danh sách.
    #[cfg(test)]
    pub fn ordered(&self, items: &[impl Row<Id = I>]) -> Vec<I> {
        self.sel.ordered(items)
    }

    pub fn is_selected(&self, id: I) -> bool {
        self.sel.ids.contains(&id)
    }

    /// Dòng mà Enter sẽ mở.
    pub fn target(&self, items: &[impl Row<Id = I>]) -> Option<I> {
        self.sel.target(items)
    }

    /// Lấy các dòng đang chọn để xoá, chuyển vùng chọn sang dòng bên cạnh.
    pub fn take_selected(&mut self, items: &[impl Row<Id = I>]) -> Vec<I> {
        self.sel.take_for_removal(items)
    }

    /// Phím khi danh sách có focus. Trả dòng cần cuộn tới.
    fn keys(
        &mut self,
        ui: &egui::Ui,
        items: &[impl Row<Id = I>],
        start: usize,
        editable: bool,
        events: &mut Vec<ListEvent<I>>,
    ) -> Option<usize> {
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
        if delete && editable && !self.sel.ids.is_empty() {
            let ids = self.sel.take_for_removal(items);
            events.push(ListEvent::Remove(ids));
        }
        let mut go = None;
        for (n, is_down) in [(up, false), (down, true)] {
            for _ in 0..n {
                go = self.sel.step(items, is_down, extend, start);
            }
        }
        if enter && let Some(id) = self.sel.target(items) {
            events.push(ListEvent::Open(id));
        }
        go
    }

    /// Vẽ danh sách trong phần còn lại của `ui`. `row`: vẽ một dòng (khung, thứ tự, dòng, đang
    /// chọn). `hover`: khung nhỏ khi trỏ vào một dòng.
    pub fn show<R: Row<Id = I>>(
        &mut self,
        ui: &mut egui::Ui,
        args: ListArgs<R>,
        draw_row: impl Fn(&egui::Ui, Rect, usize, &R, bool),
        hover: impl FnOnce(&mut egui::Ui, &R),
    ) -> Vec<ListEvent<I>> {
        let mut events = Vec::new();
        let items = args.items;
        if self.seen_version != args.version {
            self.seen_version = args.version;
            self.sel.retain(items);
        }
        let changed_track = self.seen_current != args.current;
        self.seen_current = args.current;

        // Lấy phím trước khi đăng ký widget, để egui không coi Enter là một cú bấm chuột.
        let focused = ui.memory(|m| m.has_focus(args.id));
        let mut go = None;
        if focused && args.keys {
            let start = index_of(items, args.current).unwrap_or(0);
            go = self.keys(ui, items, start, args.editable, &mut events);
        }

        let row = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        egui::ScrollArea::vertical()
            .id_salt(args.scroll)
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

                let resp = ui.interact(seen, args.id, Sense::click_and_drag());
                self.mouse(ui, &resp, items, args.editable, row_at, &mut events);
                let drop_at = self.drag(ui, &resp, items, seen, origin.y, row, &mut events);

                // Mũi tên: vừa đủ để thấy dòng. Chuyển bài: đưa vào giữa nếu đang khuất.
                if let Some(i) = go {
                    ui.scroll_to_rect(row_rect(i), None);
                } else if changed_track
                    && !self.dragging
                    && let Some(i) = index_of(items, args.current)
                    && !seen.contains_rect(row_rect(i))
                {
                    ui.scroll_to_rect(row_rect(i), Some(egui::Align::Center));
                }

                let first = (viewport.min.y / row).floor().max(0.0) as usize;
                let last = ((viewport.max.y / row).ceil().max(0.0) as usize).min(items.len());
                for (i, item) in items.iter().enumerate().take(last).skip(first) {
                    let on = self.sel.ids.contains(&item.id());
                    draw_row(ui, row_rect(i), i, item, on);
                }
                if items.is_empty() {
                    ui.painter().text(
                        seen.center(),
                        egui::Align2::CENTER_CENTER,
                        args.empty,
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
                        hover(ui, item);
                    });
                }
            });
        events
    }

    fn mouse(
        &mut self,
        ui: &egui::Ui,
        resp: &egui::Response,
        items: &[impl Row<Id = I>],
        editable: bool,
        row_at: impl Fn(Pos2) -> Option<usize>,
        events: &mut Vec<ListEvent<I>>,
    ) {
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
                        events.push(ListEvent::Open(items[i].id()));
                    }
                }
                None => self.sel = Selection::default(),
            }
        }
        // Kéo một bài chưa chọn: chỉ kéo bài đó. Kéo một bài đã chọn: kéo cả nhóm.
        if editable
            && resp.drag_started_by(PointerButton::Primary)
            && let Some(i) = press_origin.and_then(row_at)
        {
            if !self.sel.ids.contains(&items[i].id()) {
                self.sel.only(items[i].id());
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
        items: &[impl Row<Id = I>],
        seen: Rect,
        top: f32,
        row: f32,
        events: &mut Vec<ListEvent<I>>,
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
            events.push(ListEvent::Move {
                ids: self.sel.ordered(items),
                before: items.get(at).map(Row::id),
            });
        }
        None
    }
}

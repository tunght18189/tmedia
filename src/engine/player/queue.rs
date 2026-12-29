//! Hàng đợi phát, thuần: không I/O, không luồng.
//!
//! Lệnh từ UI trỏ tới bài bằng [`ItemId`], không bằng chỉ số: UI có thể đang cầm bản chụp cũ.
//! Mọi "vòng" (`order`, `prev_order`, `next_order`) luôn là một hoán vị của `items`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::library::scan::natural_cmp;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId(u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off,
    /// Phát lại một bài khi nó hết tự nhiên. Bấm Kế vẫn sang bài khác.
    One,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueItem {
    pub id: ItemId,
    pub path: Arc<Path>,
    /// Lần phát gần nhất bị lỗi.
    pub failed: bool,
}

/// Bản chụp cho UI và cho việc lưu phiên. Chỉ tạo lại khi `version` đổi.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub version: u64,
    pub items: Arc<Vec<QueueItem>>,
    /// `None`: chưa chọn bài nào, hoặc bài đang phát đã bị xoá khỏi hàng đợi.
    pub current: Option<ItemId>,
    pub repeat: Repeat,
    pub shuffle: bool,
    /// Có danh sách trước để khôi phục.
    pub can_restore: bool,
    /// Thứ tự phát khi đang trộn. `None`: theo danh sách.
    pub order: Option<Arc<[ItemId]>>,
    /// Chỗ đang đứng trong thứ tự phát.
    pub cursor: Cursor,
    pub replaced: Option<Arc<Replaced>>,
}

impl QueueSnapshot {
    /// Những gì cần lưu để lần mở app sau dựng lại đúng hàng đợi này bằng [`Queue::load`].
    pub fn to_saved(&self) -> SavedQueue {
        let previous = self.replaced.as_ref();
        SavedQueue {
            list: export(&self.items, self.order.as_deref(), self.cursor),
            previous: previous.map(|r| export(&r.items, r.shuffle.then_some(&r.order), r.cursor)),
            repeat: self.repeat,
        }
    }
}

fn export(items: &[QueueItem], order: Option<&[ItemId]>, cursor: Cursor) -> SavedList {
    let order = order.map(|order| {
        let index: HashMap<ItemId, usize> = items.iter().map(|x| x.id).zip(0..).collect();
        // Không bỏ sót bài nào: `order` luôn là một hoán vị của `items`.
        order.iter().filter_map(|x| index.get(x).copied()).collect()
    });
    SavedList {
        paths: items.iter().map(|x| x.path.clone()).collect(),
        order,
        cursor,
    }
}

/// Một danh sách phát để lưu ra đĩa. Không có [`ItemId`]: ID chỉ có nghĩa trong một lần chạy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedList {
    pub paths: Vec<Arc<Path>>,
    /// Thứ tự phát khi đang trộn, là các chỉ số trong `paths`. `None`: theo danh sách.
    pub order: Option<Vec<usize>>,
    /// Vị trí trong thứ tự phát.
    pub cursor: Cursor,
}

/// Hàng đợi để lưu ra đĩa.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedQueue {
    pub list: SavedList,
    /// Danh sách vừa bị thay, lấy lại được bằng [`Queue::restore`].
    pub previous: Option<SavedList>,
    pub repeat: Repeat,
}

/// PRNG nhỏ (splitmix64), chỉ để trộn bài.
#[derive(Clone, Debug)]
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Số trong `0..n` (`n` = 0 thì trả 0).
    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i + 1));
        }
    }
}

/// Vị trí trong thứ tự phát.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    At(usize),
    /// Đứng ngay trước chỉ số này: chưa phát bài nào, hoặc bài đang phát đã bị xoá.
    Gap(usize),
}

impl Default for Cursor {
    fn default() -> Self {
        Cursor::Gap(0)
    }
}

impl Cursor {
    fn next_index(self) -> usize {
        match self {
            Cursor::At(i) => i + 1,
            Cursor::Gap(i) => i,
        }
    }
}

/// Hàng đợi vừa bị thay, giữ nguyên thứ tự phát và chỗ đang đứng.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replaced {
    items: Arc<Vec<QueueItem>>,
    order: Vec<ItemId>,
    cursor: Cursor,
    prev_order: Option<Vec<ItemId>>,
    next_order: Option<Vec<ItemId>>,
    shuffle: bool,
}

#[derive(Clone, Debug)]
pub struct Queue {
    items: Arc<Vec<QueueItem>>,
    /// Thứ tự phát của vòng hiện tại; không shuffle thì trùng thứ tự danh sách.
    order: Vec<ItemId>,
    cursor: Cursor,
    /// Vòng vừa xong, để lùi lại đúng thứ tự (chỉ khi shuffle và repeat tất cả).
    prev_order: Option<Vec<ItemId>>,
    /// Vòng đã đi qua rồi lùi lại.
    next_order: Option<Vec<ItemId>>,
    repeat: Repeat,
    shuffle: bool,
    version: u64,
    next_id: u64,
    rng: Rng,
    /// Danh sách bị thay gần nhất, tới khi danh sách hiện tại bị sửa.
    replaced: Option<Arc<Replaced>>,
    /// Danh sách mở từ Explorer và chưa ai sửa: file tới muộn chèn vào đúng chỗ.
    from_outside: bool,
}

/// Nhiều hơn chừng này file tới muộn (thả cả thư mục) thì nối vào cuối: chèn từng file sẽ chậm.
const MAX_SORTED: usize = 500;

fn index_of(order: &[ItemId], id: ItemId) -> Option<usize> {
    order.iter().position(|&o| o == id)
}

/// `order` là một hoán vị của `0..n`.
fn is_permutation(order: &[usize], n: usize) -> bool {
    let mut seen = vec![false; n];
    let mut new = |i: usize| {
        let seen = seen.get_mut(i);
        seen.is_some_and(|s| !std::mem::replace(s, true))
    };
    order.len() == n && order.iter().all(|&i| new(i))
}

impl Queue {
    pub fn new(seed: u64) -> Self {
        Self {
            items: Arc::default(),
            order: Vec::new(),
            cursor: Cursor::Gap(0),
            prev_order: None,
            next_order: None,
            repeat: Repeat::Off,
            shuffle: false,
            version: 0,
            next_id: 0,
            rng: Rng::new(seed),
            replaced: None,
            from_outside: false,
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn current(&self) -> Option<ItemId> {
        match self.cursor {
            Cursor::At(i) => self.order.get(i).copied(),
            Cursor::Gap(_) => None,
        }
    }

    pub fn current_path(&self) -> Option<Arc<Path>> {
        self.path_of(self.current()?)
    }

    pub fn snapshot(&self) -> QueueSnapshot {
        QueueSnapshot {
            version: self.version,
            items: self.items.clone(),
            current: self.current(),
            repeat: self.repeat,
            shuffle: self.shuffle,
            can_restore: self.replaced.is_some(),
            order: self.shuffle.then(|| self.order.clone().into()),
            cursor: self.cursor,
            replaced: self.replaced.clone(),
        }
    }

    // ---------- phiên trước ----------

    /// Nạp hàng đợi của lần chạy trước, thay mọi thứ đang có. Dữ liệu đọc từ file có thể sai: thứ
    /// tự trộn không hợp lệ thì trộn lại, vẫn đứng ở đúng bài nếu biết.
    pub fn load(&mut self, saved: SavedQueue) {
        self.clear();
        let shuffle = saved.list.order.is_some();
        let list = self.import(saved.list);
        self.items = list.items;
        self.order = list.order;
        self.cursor = list.cursor;
        self.shuffle = list.shuffle;
        self.set_shuffle(shuffle);
        self.repeat = saved.repeat;
        let previous = saved.previous.filter(|l| !l.paths.is_empty());
        self.replaced = previous.map(|l| Arc::new(self.import(l)));
        self.version += 1;
    }

    fn import(&mut self, list: SavedList) -> Replaced {
        let (first, n) = (self.next_id, list.paths.len());
        self.next_id += n as u64;
        let id = |i: usize| ItemId(first + i as u64);
        let (order, cursor) = match list.order {
            Some(o) if !is_permutation(&o, n) => match list.cursor {
                Cursor::At(i) => (None, o.get(i).map_or(Cursor::Gap(0), |&i| Cursor::At(i))),
                Cursor::Gap(_) => (None, Cursor::Gap(0)),
            },
            o => (o, list.cursor),
        };
        let items = list.paths.into_iter().zip(0..).map(|(path, i)| QueueItem {
            id: id(i),
            path,
            failed: false,
        });
        Replaced {
            items: Arc::new(items.collect()),
            shuffle: order.is_some(),
            order: match order {
                Some(o) => o.into_iter().map(id).collect(),
                None => (0..n).map(id).collect(),
            },
            cursor: match cursor {
                Cursor::At(i) if i < n => cursor,
                Cursor::Gap(i) if i <= n => cursor,
                _ => Cursor::Gap(0),
            },
            prev_order: None,
            next_order: None,
        }
    }

    // ---------- sửa danh sách ----------

    /// Thay cả danh sách và đứng ở bài `start`; `None` là bài đầu của vòng (shuffle thì là bài
    /// ngẫu nhiên). Danh sách cũ, nếu có bài, được giữ để [`Self::restore`].
    pub fn replace(&mut self, paths: Vec<PathBuf>, start: Option<usize>) {
        let replaced = (!self.is_empty()).then(|| {
            Arc::new(Replaced {
                items: self.items.clone(),
                order: std::mem::take(&mut self.order),
                cursor: self.cursor,
                prev_order: self.prev_order.take(),
                next_order: self.next_order.take(),
                shuffle: self.shuffle,
            })
        });
        self.clear();
        self.append(paths);
        self.replaced = replaced;
        match start.and_then(|i| self.items.get(i)).map(|x| x.id) {
            Some(id) => self.jump(id),
            None => self.advance(false),
        };
    }

    /// Như [`Self::replace`] từ bài đầu, cho file mở từ ngoài app.
    pub fn replace_from_outside(&mut self, paths: Vec<PathBuf>) {
        self.replace(paths, Some(0));
        self.from_outside = true;
    }

    /// File tới muộn của lần mở từ ngoài vừa rồi: vào đúng chỗ theo tên, và danh sách trước vẫn
    /// lấy lại được. Danh sách đã bị sửa hay thay thì chỉ nối vào cuối.
    pub fn join_from_outside(&mut self, paths: Vec<PathBuf>) {
        if !self.from_outside || paths.len() > MAX_SORTED {
            return self.append(paths);
        }
        let replaced = self.replaced.take();
        for path in paths {
            let name = path.to_string_lossy().into_owned();
            let after = |x: &&QueueItem| natural_cmp(&x.path.to_string_lossy(), &name).is_gt();
            let before = self.items.iter().find(after).map(|x| x.id);
            self.append(vec![path]);
            if let (Some(_), Some(new)) = (before, self.items.last().map(|x| x.id)) {
                self.move_before(&[new], before);
            }
        }
        self.replaced = replaced;
        self.from_outside = true;
    }

    /// Lấy lại danh sách trước. Bài đang nghe không thuộc danh sách đó nên không còn là bài hiện
    /// tại; hết nó thì tới bài từng bị ngắt. Trộn và lặp theo chế độ đang bật.
    pub fn restore(&mut self) -> bool {
        let Some(old) = self.replaced.take() else {
            return false;
        };
        self.from_outside = false;
        let old = Arc::unwrap_or_clone(old);
        let mode = self.shuffle;
        self.items = old.items;
        self.order = old.order;
        self.cursor = old.cursor;
        self.prev_order = old.prev_order;
        self.next_order = old.next_order;
        self.shuffle = old.shuffle;
        if self.repeat != Repeat::All {
            self.forget_rounds();
        }
        // Đổi chế độ khi còn đứng ở bài bị ngắt, để nó vẫn là bài tới đầu tiên.
        self.set_shuffle(mode);
        if let Cursor::At(i) = self.cursor {
            self.cursor = Cursor::Gap(i);
        }
        self.version += 1;
        true
    }

    pub fn clear(&mut self) {
        self.replaced = None;
        self.from_outside = false;
        self.items = Arc::default();
        self.order.clear();
        self.cursor = Cursor::Gap(0);
        self.forget_rounds();
        self.version += 1;
    }

    /// Nối vào cuối danh sách. Shuffle thì bài mới vào chỗ ngẫu nhiên trong phần chưa phát.
    pub fn append(&mut self, paths: Vec<PathBuf>) {
        self.replaced = None;
        self.from_outside = false;
        let items = Arc::make_mut(&mut self.items);
        for path in paths {
            let id = ItemId(self.next_id);
            self.next_id += 1;
            items.push(QueueItem {
                id,
                path: path.into(),
                failed: false,
            });
            if !self.shuffle {
                self.order.push(id);
                continue;
            }
            let from = self.cursor.next_index();
            let at = from + self.rng.below(self.order.len() - from + 1);
            self.order.insert(at, id);
            if let Some(next) = &mut self.next_order {
                next.insert(self.rng.below(next.len() + 1), id);
            }
            if let Some(prev) = &mut self.prev_order {
                prev.insert(0, id);
            }
        }
        self.version += 1;
    }

    /// Xoá các bài. Xoá bài đang phát thì bài kế vẫn là bài từng đứng ngay sau nó.
    pub fn remove(&mut self, ids: &[ItemId]) {
        self.replaced = None;
        self.from_outside = false;
        let ids: HashSet<ItemId> = ids.iter().copied().collect();
        let (Cursor::At(i) | Cursor::Gap(i)) = self.cursor;
        let before = self.order[..i].iter().filter(|x| ids.contains(x)).count();
        self.cursor = match (self.cursor, self.current()) {
            (Cursor::At(_), Some(c)) if !ids.contains(&c) => Cursor::At(i - before),
            _ => Cursor::Gap(i - before),
        };
        Arc::make_mut(&mut self.items).retain(|x| !ids.contains(&x.id));
        for order in [
            Some(&mut self.order),
            self.prev_order.as_mut(),
            self.next_order.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            order.retain(|x| !ids.contains(x));
        }
        self.version += 1;
    }

    /// Chuyển các bài (giữ thứ tự tương đối) tới ngay trước `before`; `None` là cuối danh sách.
    /// Khi shuffle, thứ tự phát của vòng hiện tại không đổi.
    pub fn move_before(&mut self, ids: &[ItemId], before: Option<ItemId>) {
        let ids: HashSet<ItemId> = ids.iter().copied().collect();
        // Thả lên một bài cũng đang được chuyển: lấy bài đứng yên đầu tiên sau nó.
        let target = match before {
            None => None,
            Some(b) => match self.items.iter().position(|x| x.id == b) {
                Some(i) => self.items[i..]
                    .iter()
                    .find(|x| !ids.contains(&x.id))
                    .map(|x| x.id),
                // Bài đích vừa bị xoá.
                None => return,
            },
        };
        self.replaced = None;
        self.from_outside = false;
        let current = self.current();
        // Bài đang phát đã bị xoá: giữ chỗ theo bài đứng yên kế tiếp.
        let anchor = self.order[self.cursor.next_index().min(self.order.len())..]
            .iter()
            .find(|x| !ids.contains(x))
            .copied();

        let items = Arc::make_mut(&mut self.items);
        let (moved, mut rest): (Vec<_>, Vec<_>) = std::mem::take(items)
            .into_iter()
            .partition(|x| ids.contains(&x.id));
        let at = target
            .and_then(|t| rest.iter().position(|x| x.id == t))
            .unwrap_or(rest.len());
        rest.splice(at..at, moved);
        *items = rest;

        if !self.shuffle {
            self.order = self.items.iter().map(|x| x.id).collect();
            self.cursor = self.locate(current, anchor);
        }
        self.version += 1;
    }

    fn locate(&self, current: Option<ItemId>, anchor: Option<ItemId>) -> Cursor {
        let find = |id: Option<ItemId>| id.and_then(|id| index_of(&self.order, id));
        match find(current) {
            Some(i) => Cursor::At(i),
            None => Cursor::Gap(find(anchor).unwrap_or(self.order.len())),
        }
    }

    pub fn mark_failed(&mut self, id: ItemId, failed: bool) {
        let at = self.items.iter().position(|x| x.id == id);
        if let Some(i) = at
            && self.items[i].failed != failed
        {
            Arc::make_mut(&mut self.items)[i].failed = failed;
            self.version += 1;
        }
    }

    // ---------- chế độ ----------

    pub fn set_repeat(&mut self, repeat: Repeat) {
        self.repeat = repeat;
        if repeat != Repeat::All {
            self.forget_rounds();
        }
        self.version += 1;
    }

    /// Bật: bài đang phát đứng đầu vòng mới. Tắt: đi tiếp theo danh sách từ bài đang phát.
    pub fn set_shuffle(&mut self, on: bool) {
        if on == self.shuffle {
            return;
        }
        let current = self.current();
        let anchor = self.order.get(self.cursor.next_index()).copied();
        self.shuffle = on;
        self.forget_rounds();
        self.order = self.items.iter().map(|x| x.id).collect();
        if on {
            self.rng.shuffle(&mut self.order);
            self.cursor = Cursor::Gap(0);
            if let Some(i) = current.and_then(|c| index_of(&self.order, c)) {
                self.order.swap(0, i);
                self.cursor = Cursor::At(0);
            }
        } else {
            self.cursor = self.locate(current, anchor);
        }
        self.version += 1;
    }

    fn forget_rounds(&mut self) {
        self.prev_order = None;
        self.next_order = None;
    }

    // ---------- chuyển bài ----------

    /// Về trước bài đầu tiên của vòng.
    pub fn rewind(&mut self) {
        self.cursor = Cursor::Gap(0);
        self.version += 1;
    }

    /// Sang bài kế. `natural`: bài vừa hết tự nhiên, nên repeat một bài có tác dụng.
    /// Trả false (không đổi gì) khi hết hàng đợi.
    pub fn advance(&mut self, natural: bool) -> bool {
        if natural && self.repeat == Repeat::One && self.current().is_some() {
            return true;
        }
        let next = self.cursor.next_index();
        if next < self.order.len() {
            self.cursor = Cursor::At(next);
        } else if self.repeat == Repeat::All && !self.order.is_empty() {
            if self.shuffle {
                let new = self.next_order.take().unwrap_or_else(|| self.new_round());
                self.prev_order = Some(std::mem::replace(&mut self.order, new));
            }
            self.cursor = Cursor::At(0);
        } else {
            return false;
        }
        self.version += 1;
        true
    }

    /// Bài sẽ tới sau `n` lần hết bài tự nhiên (`n` >= 1), không đổi con trỏ. Vòng shuffle kế
    /// được trộn sẵn và giữ lại cho [`Self::advance`]. `None`: hết hàng đợi, hoặc xa hơn vòng kế.
    pub fn peek(&mut self, n: usize) -> Option<ItemId> {
        if self.repeat == Repeat::One {
            let next = || self.order.get(self.cursor.next_index()).copied();
            return self.current().or_else(next);
        }
        let i = self.cursor.next_index() + n.checked_sub(1)?;
        if let Some(id) = self.order.get(i) {
            return Some(*id);
        }
        let (k, len) = (i - self.order.len(), self.order.len());
        if self.repeat != Repeat::All || len == 0 {
            None
        } else if !self.shuffle {
            self.order.get(k % len).copied()
        } else {
            if self.next_order.is_none() {
                self.next_order = Some(self.new_round());
            }
            self.next_order.as_ref()?.get(k).copied()
        }
    }

    /// Bài `id` vừa thành bài đang nghe, sau `n` lần chuyển bài tự nhiên. Danh sách có thể vừa bị
    /// sửa mà output không dừng kịp: khi đó đi theo bài đang nghe.
    pub fn enter(&mut self, id: ItemId, n: usize) {
        if self.peek(n) == Some(id) {
            for _ in 0..n {
                self.advance(true);
            }
        } else if !self.jump(id) {
            // Bài đang nghe không còn trong danh sách: đứng ngay sau bài trước nó.
            self.cursor = Cursor::Gap(self.cursor.next_index());
            self.version += 1;
        }
    }

    pub fn path_of(&self, id: ItemId) -> Option<Arc<Path>> {
        let item = self.items.iter().find(|x| x.id == id)?;
        Some(item.path.clone())
    }

    /// Hoán vị mới, bài đầu khác bài cuối của vòng hiện tại.
    fn new_round(&mut self) -> Vec<ItemId> {
        let mut new = self.order.clone();
        self.rng.shuffle(&mut new);
        if new.len() > 1 && new.first() == self.order.last() {
            let i = 1 + self.rng.below(new.len() - 1);
            new.swap(0, i);
        }
        new
    }

    /// Về bài trước. Trả false (không đổi gì) khi không còn bài nào phía trước.
    pub fn back(&mut self) -> bool {
        let (Cursor::At(i) | Cursor::Gap(i)) = self.cursor;
        if i > 0 {
            self.cursor = Cursor::At(i - 1);
        } else if self.repeat != Repeat::All || self.order.is_empty() {
            return false;
        } else {
            if self.shuffle {
                let Some(prev) = self.prev_order.take() else {
                    return false;
                };
                self.next_order = Some(std::mem::replace(&mut self.order, prev));
            }
            self.cursor = Cursor::At(self.order.len() - 1);
        }
        self.version += 1;
        true
    }

    /// Chọn đích danh một bài. Khi shuffle, bài đó được dời tới ngay sau bài đang phát: "bài
    /// trước" vẫn đúng, và các bài chưa phát không bị bỏ sót trong vòng.
    pub fn jump(&mut self, id: ItemId) -> bool {
        let Some(i) = index_of(&self.order, id) else {
            return false;
        };
        if self.shuffle && self.cursor != Cursor::At(i) {
            self.order.remove(i);
            let next = self.cursor.next_index();
            let at = next - usize::from(i < next);
            self.order.insert(at, id);
            self.cursor = Cursor::At(at);
        } else {
            self.cursor = Cursor::At(i);
        }
        self.version += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::player::tests::random_seed;

    fn queue(n: usize) -> (Queue, Vec<ItemId>) {
        let mut q = Queue::new(7);
        q.append(paths(n));
        let ids = list(&q);
        (q, ids)
    }
    fn paths(n: usize) -> Vec<PathBuf> {
        (0..n).map(|i| format!("{i}.flac").into()).collect()
    }
    fn list(q: &Queue) -> Vec<ItemId> {
        q.items.iter().map(|x| x.id).collect()
    }
    /// Đi tới khi hết hàng đợi, trả các bài đã qua.
    fn drain(q: &mut Queue) -> Vec<ItemId> {
        std::iter::from_fn(|| q.advance(true).then(|| q.current()).flatten()).collect()
    }
    fn sorted(mut v: Vec<ItemId>) -> Vec<ItemId> {
        v.sort();
        v
    }

    #[test]
    fn peek_foretells_natural_advance() {
        let mut rng = Rng::new(random_seed());
        for _ in 0..500 {
            let (mut q, ids) = queue(1 + rng.below(6));
            q.set_shuffle(rng.below(2) == 0);
            q.set_repeat([Repeat::Off, Repeat::One, Repeat::All][rng.below(3)]);
            for _ in 0..rng.below(9) {
                q.advance(false);
            }
            if rng.below(3) == 0 {
                q.remove(&[ids[rng.below(ids.len())]]);
            }
            let before = (q.version(), q.current());
            let seen: Vec<_> = (1..5).map(|n| q.peek(n)).collect();
            assert_eq!((q.version(), q.current()), before);
            let mut real = q.clone();
            for (i, want) in seen.iter().enumerate() {
                let ok = real.advance(true);
                match want {
                    Some(id) => {
                        assert_eq!(real.current(), Some(*id), "{q:?}");
                        let mut e = q.clone();
                        e.enter(*id, i + 1);
                        assert_eq!((e.current(), e.order), (Some(*id), real.order.clone()));
                    }
                    // Chỉ được "không biết" khi hết hàng đợi hoặc đã qua trọn vòng kế.
                    None => {
                        assert!(!ok || q.shuffle && i >= q.len());
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn entering_a_track_that_is_no_longer_next() {
        let (mut q, ids) = queue(5);
        q.advance(false);
        // Bài 1 bị dời xuống cuối nhưng đã lỡ được nghe: đứng ở đó.
        q.move_before(&ids[1..2], None);
        q.enter(ids[1], 1);
        assert_eq!((q.current(), q.peek(1)), (Some(ids[1]), None));
        // Bị xoá hẳn: bài kế vẫn là bài sau bài trước nó.
        let (mut q, ids) = queue(5);
        q.advance(false);
        q.remove(&ids[1..2]);
        q.enter(ids[1], 1);
        assert_eq!((q.current(), q.peek(1)), (None, Some(ids[2])));
        assert!(q.back() && q.current() == Some(ids[0]));
    }

    #[test]
    fn plays_in_list_order_then_ends_and_goes_back() {
        let (mut q, ids) = queue(3);
        assert_eq!(q.current(), None);
        assert_eq!(drain(&mut q), ids);
        assert!(!q.advance(false));
        assert_eq!(
            q.current(),
            Some(ids[2]),
            "hết hàng đợi thì đứng ở bài cuối"
        );
        assert!(q.back() && q.back());
        assert_eq!(q.current(), Some(ids[0]));
        assert!(!q.back());
        let mut empty = Queue::new(1);
        empty.set_repeat(Repeat::All);
        assert!(!empty.advance(true) && !empty.back());
    }

    #[test]
    fn repeat_one_only_for_natural_end() {
        let (mut q, ids) = queue(2);
        q.set_repeat(Repeat::One);
        q.advance(true);
        assert!(q.advance(true));
        assert_eq!(q.current(), Some(ids[0]));
        assert!(q.advance(false));
        assert_eq!(q.current(), Some(ids[1]));
        assert!(!q.advance(false));
        // Bài đang phát đã bị xoá: không có gì để lặp, sang bài kế.
        q.jump(ids[0]);
        q.remove(&[ids[0]]);
        assert!(q.advance(true));
        assert_eq!(q.current(), Some(ids[1]));
    }

    #[test]
    fn repeat_all_wraps_both_ways() {
        let (mut q, ids) = queue(3);
        q.set_repeat(Repeat::All);
        q.jump(ids[2]);
        assert!(q.advance(true));
        assert_eq!(q.current(), Some(ids[0]));
        assert!(q.back());
        assert_eq!(q.current(), Some(ids[2]));
    }

    #[test]
    fn removing_keeps_place() {
        let (mut q, ids) = queue(5);
        q.jump(ids[2]);
        q.remove(&[ids[0], ids[4]]);
        assert_eq!(q.current(), Some(ids[2]));
        // Xoá bài đang phát: kế là bài sau nó, trước là bài trước nó.
        q.remove(&[ids[2]]);
        assert_eq!(q.current(), None);
        assert!(q.advance(true));
        assert_eq!(q.current(), Some(ids[3]));
        assert!(q.back());
        assert_eq!(q.current(), Some(ids[1]));
        // Xoá hết khi đang phát rồi thêm: bài mới là bài kế.
        q.remove(&[ids[1], ids[3]]);
        assert!(!q.advance(true));
        q.append(paths(1));
        assert!(q.advance(true));
        assert_eq!(q.current(), Some(list(&q)[0]));
    }

    #[test]
    fn moving_keeps_current_and_relative_order() {
        let (mut q, i) = queue(5);
        q.jump(i[1]);
        q.move_before(&[i[3], i[0]], Some(i[2]));
        assert_eq!(list(&q), [i[1], i[0], i[3], i[2], i[4]]);
        assert_eq!(q.current(), Some(i[1]));
        assert!(q.advance(true));
        assert_eq!(q.current(), Some(i[0]));
        q.move_before(&[i[0]], None);
        assert_eq!(list(&q), [i[1], i[3], i[2], i[4], i[0]]);
        assert_eq!(q.current(), Some(i[0]));
        // Thả lên chính nó hoặc lên bài đã xoá: danh sách không đổi.
        q.move_before(&[i[3], i[2]], Some(i[3]));
        assert_eq!(list(&q), [i[1], i[3], i[2], i[4], i[0]]);
        q.remove(&[i[4]]);
        q.move_before(&[i[1]], Some(i[4]));
        assert_eq!(list(&q), [i[1], i[3], i[2], i[0]]);
        // Bài đang phát đã bị xoá: chỗ của nó giữ theo bài đứng yên kế tiếp.
        q.jump(i[3]);
        q.remove(&[i[3]]);
        q.move_before(&[i[0]], Some(i[1]));
        assert!(q.advance(true));
        assert_eq!(q.current(), Some(i[2]));
    }

    #[test]
    fn shuffle_plays_each_once_and_goes_back_in_order() {
        let (mut q, ids) = queue(50);
        q.jump(ids[20]);
        q.set_shuffle(true);
        assert_eq!(q.current(), Some(ids[20]));
        let mut seen = vec![ids[20]];
        seen.extend(drain(&mut q));
        assert_ne!(seen, ids);
        assert_eq!(sorted(seen.clone()), ids);
        for want in seen.iter().rev().skip(1) {
            assert!(q.back());
            assert_eq!(q.current(), Some(*want));
        }
        assert!(!q.back());
        // Tắt: đi tiếp theo danh sách từ bài đang phát.
        q.set_shuffle(false);
        assert_eq!(drain(&mut q), ids[21..]);
    }

    #[test]
    fn shuffle_rounds_differ_and_back_crosses_rounds() {
        let (mut q, ids) = queue(8);
        q.set_shuffle(true);
        q.set_repeat(Repeat::All);
        let mut seen = Vec::new();
        for _ in 0..24 {
            assert!(q.advance(true));
            seen.extend(q.current());
        }
        for round in seen.chunks(8) {
            assert_eq!(sorted(round.to_vec()), ids);
        }
        assert_ne!(seen[7], seen[8]);
        assert_ne!(seen[15], seen[16]);
        // Lùi hết vòng ba, qua cả vòng hai, rồi tiến lại y như cũ.
        for i in (8..23).rev() {
            assert!(q.back());
            assert_eq!(q.current(), Some(seen[i]));
        }
        assert!(!q.back());
        for want in &seen[9..] {
            assert!(q.advance(true));
            assert_eq!(q.current(), Some(*want));
        }
    }

    #[test]
    fn shuffle_open_is_random_but_jump_is_exact() {
        let mut firsts = HashSet::new();
        let mut q = Queue::new(3);
        q.set_shuffle(true);
        for _ in 0..50 {
            q.replace(paths(10), None);
            firsts.extend(q.current_path());
        }
        assert!(firsts.len() > 3, "luôn bắt đầu bằng cùng một bài");

        let ids = list(&q);
        let first = q.current();
        let pick = ids.iter().copied().rfind(|x| Some(*x) != first);
        q.jump(pick.expect("có bài khác"));
        assert_eq!(q.current(), pick);
        // Không bỏ sót bài nào, và lùi lại đúng bài trước đó.
        let rest = drain(&mut q);
        assert_eq!(rest.len(), 8);
        for _ in 0..9 {
            assert!(q.back());
        }
        assert_eq!(q.current(), first);
    }

    #[test]
    fn appending_in_shuffle_only_touches_unplayed_part() {
        let (mut q, _) = queue(20);
        q.set_shuffle(true);
        for _ in 0..10 {
            q.advance(true);
        }
        let played = q.order[..10].to_vec();
        q.append(paths(30));
        assert_eq!(q.order[..10], played);
        assert_eq!(drain(&mut q).len(), 40);
    }

    #[test]
    fn snapshot_shares_items_and_version_tracks_changes() {
        let (mut q, ids) = queue(3);
        let a = q.snapshot();
        q.advance(true);
        let b = q.snapshot();
        assert!(
            Arc::ptr_eq(&a.items, &b.items),
            "đổi bài không chép danh sách"
        );
        assert!(b.version > a.version);
        q.mark_failed(ids[0], true);
        assert!(q.snapshot().items[0].failed && !a.items[0].failed);
        let v = q.version();
        q.mark_failed(ids[0], true);
        assert_eq!(q.version(), v);
    }

    #[test]
    fn random_edits_keep_invariants() {
        let mut r = Rng::new(random_seed());
        let mut q = Queue::new(r.next());
        for step in 0..20_000 {
            let ids = list(&q);
            let current = q.current();
            let pick = |r: &mut Rng| -> Vec<ItemId> {
                let n = r.below(4);
                (0..n)
                    .filter_map(|_| ids.get(r.below(ids.len())).copied())
                    .collect()
            };
            let mut keeps_current = true;
            // Giữ danh sách ngắn: chạy nhanh và hay gặp trường hợp biên.
            match if ids.len() > 30 { 2 } else { r.below(12) } {
                0 | 1 => q.append(paths(r.below(5))),
                2 | 3 => {
                    let x = pick(&mut r);
                    keeps_current = current.is_none_or(|c| !x.contains(&c));
                    q.remove(&x);
                }
                4 | 5 => {
                    let x = pick(&mut r);
                    let before = pick(&mut r).first().copied();
                    q.move_before(&x, before);
                }
                6 => q.set_shuffle(r.below(2) == 0),
                7 => q.set_repeat([Repeat::Off, Repeat::One, Repeat::All][r.below(3)]),
                8 => {
                    if let Some(x) = pick(&mut r).first() {
                        assert!(q.jump(*x));
                        assert_eq!(q.current(), Some(*x));
                    }
                    keeps_current = false;
                }
                9 => {
                    // Lùi rồi tiến là về đúng chỗ cũ. Bài đang phát đã bị xoá thì không có chỗ cũ.
                    if q.back() && current.is_some() {
                        assert!(q.advance(false));
                        assert_eq!(q.current(), current);
                    }
                    keeps_current = current.is_some();
                }
                _ => {
                    q.advance(r.below(2) == 0);
                    keeps_current = false;
                }
            }
            if keeps_current {
                assert_eq!(q.current(), current, "bước {step}: lạc bài đang phát");
            }
            let all = sorted(list(&q));
            for o in [Some(&q.order), q.prev_order.as_ref(), q.next_order.as_ref()]
                .into_iter()
                .flatten()
            {
                assert_eq!(sorted(o.clone()), all, "bước {step}: không còn là hoán vị");
            }
            if !q.shuffle {
                assert_eq!(q.order, list(&q), "bước {step}");
            }
            match q.cursor {
                Cursor::At(i) => assert!(i < q.order.len(), "bước {step}"),
                Cursor::Gap(i) => assert!(i <= q.order.len(), "bước {step}"),
            }
        }
    }

    fn names(q: &Queue, ids: &[ItemId]) -> Vec<String> {
        let name = |id: &ItemId| q.path_of(*id).expect("có bài").display().to_string();
        ids.iter().map(name).collect()
    }

    #[test]
    fn replace_can_start_at_any_track_even_when_shuffled() {
        for shuffle in [false, true] {
            for start in 0..5 {
                let mut q = Queue::new(start as u64);
                q.set_shuffle(shuffle);
                q.replace(paths(5), Some(start));
                let all = list(&q);
                assert_eq!(q.current(), Some(all[start]));
                let rest = drain(&mut q);
                if shuffle {
                    // Đủ mọi bài còn lại, không bài nào hai lần.
                    assert_eq!(rest.len(), 4);
                    assert_eq!(sorted([rest, vec![all[start]]].concat()), all);
                } else {
                    assert_eq!(rest, all[start + 1..]);
                }
            }
        }
        let mut q = Queue::new(1);
        q.replace(paths(3), Some(99));
        assert_eq!(q.current(), Some(list(&q)[0]), "chỉ số sai thì từ đầu");
    }

    #[test]
    fn restore_returns_to_the_interrupted_track() {
        let (mut q, old) = queue(5);
        q.jump(old[2]);
        q.replace(vec!["x".into(), "y".into()], Some(1));
        assert!(q.snapshot().can_restore);
        // Chuyển bài, đổi lặp không phải là sửa.
        q.back();
        q.set_repeat(Repeat::All);
        q.set_repeat(Repeat::Off);
        assert!(q.restore());
        assert_eq!((list(&q), q.current()), (old.clone(), None));
        assert_eq!(drain(&mut q), old[2..]);
        assert!(!q.snapshot().can_restore && !q.restore());
    }

    #[test]
    fn late_files_find_their_place_and_keep_the_previous_list() {
        for shuffle in [false, true] {
            let (mut q, old) = queue(3);
            q.set_shuffle(shuffle);
            q.replace_from_outside(["2", "4", "10"].map(PathBuf::from).to_vec());
            let playing = q.current();
            q.join_from_outside(["3", "1", "11"].map(PathBuf::from).to_vec());
            let all = list_names(&q);
            assert_eq!(all, ["1", "2", "3", "4", "10", "11"]);
            assert_eq!(q.current(), playing, "không ngắt bài đang phát");
            let left = drain(&mut q).len();
            assert_eq!(left, if shuffle { 5 } else { 4 });
            assert!(q.restore());
            assert_eq!(list(&q), old);
        }
        // Người dùng đã sửa hoặc đã mở danh sách khác: chỉ nối vào cuối.
        for replace in [false, true] {
            let (mut q, _) = queue(1);
            q.replace_from_outside(vec!["5".into()]);
            if replace {
                q.replace(vec!["6".into()], None);
            } else {
                q.append(vec!["6".into()]);
            }
            q.join_from_outside(vec!["1".into()]);
            assert_eq!(list_names(&q).last().map(String::as_str), Some("1"));
        }
    }

    fn list_names(q: &Queue) -> Vec<String> {
        names(q, &list(q))
    }

    #[test]
    fn restore_follows_the_current_shuffle_mode() {
        for (before, after) in [(false, true), (true, false), (true, true)] {
            let (mut q, old) = queue(6);
            q.set_shuffle(before);
            q.jump(old[3]);
            q.advance(false);
            let interrupted = q.current().expect("có bài");
            let left = {
                let mut copy = q.clone();
                drain(&mut copy)
            };
            q.replace(paths(2), None);
            q.set_shuffle(after);
            assert!(q.restore());
            assert_eq!(q.snapshot().shuffle, after);
            let next = drain(&mut q);
            assert_eq!(next[0], interrupted);
            if before == after {
                assert_eq!(next[1..], left);
            } else if after {
                assert_eq!(sorted(next), old, "trộn mới: đủ mọi bài");
            }
        }
    }

    #[test]
    fn any_edit_forgets_the_previous_list() {
        let edits: [fn(&mut Queue); 4] = [
            |q| q.append(vec!["z".into()]),
            |q| q.remove(&[q.items[0].id]),
            |q| q.move_before(&[q.items[0].id], None),
            |q| q.clear(),
        ];
        for edit in edits {
            let (mut q, _) = queue(3);
            q.replace(paths(2), None);
            edit(&mut q);
            assert!(!q.snapshot().can_restore && !q.restore());
        }
        // Thay hai lần: chỉ nhớ bản gần nhất. Danh sách trống thì không có gì để nhớ.
        let mut q = Queue::new(1);
        q.replace(vec!["a".into()], None);
        assert!(!q.snapshot().can_restore);
        q.replace(vec!["b".into()], None);
        q.replace(vec!["c".into()], None);
        assert!(q.restore());
        let ids = list(&q);
        assert_eq!(names(&q, &ids), ["b"]);
    }

    /// Lưu, đóng app, mở lại rồi nạp phải ra đúng hàng đợi đó: thứ tự, chỗ đang đứng, trộn, lặp,
    /// danh sách trước, kể cả khi một bài có mặt nhiều lần.
    #[test]
    fn saved_queue_comes_back_the_same() {
        let mut r = Rng::new(random_seed());
        for _ in 0..500 {
            let mut q = Queue::new(r.next());
            for _ in 0..r.below(14) {
                let ids = list(&q);
                let some = ids.get(r.below(ids.len())).copied();
                match r.below(9) {
                    0 | 1 => q.append(paths(r.below(5))),
                    2 | 3 => q.replace(paths(1 + r.below(5)), None),
                    4 => q.remove(some.as_slice()),
                    5 => q.move_before(some.as_slice(), ids.first().copied()),
                    6 => q.set_shuffle(r.below(2) == 0),
                    7 => q.set_repeat([Repeat::Off, Repeat::One, Repeat::All][r.below(3)]),
                    _ => {
                        q.advance(false);
                    }
                }
            }
            let before = q.snapshot();
            let mut new = Queue::new(r.next());
            new.load(before.to_saved());
            let after = new.snapshot();
            assert_eq!(after.to_saved(), before.to_saved(), "{q:?}");
            assert_eq!(new.current_path(), q.current_path());
            assert_eq!(
                (after.shuffle, after.repeat, after.can_restore),
                (before.shuffle, before.repeat, before.can_restore)
            );
            // Đi tiếp tới hết qua đúng những bài đó.
            let rest = |q: &mut Queue| {
                q.set_repeat(Repeat::Off);
                let ids = drain(q);
                names(q, &ids)
            };
            assert_eq!(rest(&mut new), rest(&mut q));
            // Danh sách trước cũng lấy lại được như cũ. Khác chế độ trộn thì nó được trộn mới.
            let same_mode = before.replaced.is_some_and(|p| p.shuffle == before.shuffle);
            assert_eq!(new.restore(), q.restore());
            if same_mode {
                assert_eq!(new.snapshot().to_saved(), q.snapshot().to_saved());
                assert_eq!(rest(&mut new), rest(&mut q));
            }
        }
    }

    #[test]
    fn damaged_saved_queue_still_loads() {
        let load = |order: Option<Vec<usize>>, cursor| {
            let mut q = Queue::new(5);
            let paths = paths(4).into_iter().map(Into::into).collect();
            q.load(SavedQueue {
                list: SavedList {
                    paths,
                    order,
                    cursor,
                },
                ..Default::default()
            });
            assert_eq!(sorted(q.order.clone()), list(&q));
            q
        };
        let track = |q: &Queue| q.current().map(|id| names(q, &[id]).remove(0));
        for (order, cursor, want) in [
            (vec![2, 0, 1, 3], Cursor::At(0), Some("2.flac")),
            // Trùng, thiếu, thừa, ngoài danh sách: trộn lại, đứng ở bài đó nếu biết là bài nào.
            (vec![2, 2, 1, 3], Cursor::At(2), Some("1.flac")),
            (vec![2, 0, 1], Cursor::At(1), Some("0.flac")),
            (vec![2, 0, 1, 3, 0], Cursor::At(4), Some("0.flac")),
            (vec![2, 0, 1, 9], Cursor::At(3), None),
            (vec![], Cursor::Gap(2), None),
            (vec![2, 0, 1, 3], Cursor::At(4), None),
        ] {
            let mut q = load(Some(order.clone()), cursor);
            assert!(q.shuffle);
            assert_eq!(track(&q).as_deref(), want, "{order:?} {cursor:?}");
            let left = drain(&mut q).len();
            assert_eq!(left, 4 - usize::from(want.is_some()), "{order:?}");
        }
        for (cursor, want) in [
            (Cursor::At(3), Cursor::At(3)),
            (Cursor::Gap(4), Cursor::Gap(4)),
            (Cursor::At(4), Cursor::Gap(0)),
            (Cursor::Gap(5), Cursor::Gap(0)),
        ] {
            assert_eq!(load(None, cursor).cursor, want);
        }
    }

    #[test]
    fn rewinding_starts_the_list_over() {
        let (mut q, ids) = queue(3);
        drain(&mut q);
        q.remove(&ids[2..]);
        assert!(!q.advance(false));
        q.rewind();
        assert_eq!(q.current(), None);
        assert_eq!(drain(&mut q), ids[..2]);
    }
}

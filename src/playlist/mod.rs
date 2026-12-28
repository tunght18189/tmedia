//! Playlist: mô hình và hoàn tác, lưu trên đĩa, kiểm tra bài còn truy cập được không. [`Shelf`]
//! gộp cả ba cho app; không đụng tới âm thanh.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub mod check;
pub mod export;
pub mod m3u;
pub mod model;
pub mod store;

use check::{Checker, Probe};
use model::{Missing, PlaylistCmd, PlaylistId, Playlists};
use store::Store;

const LOADING: &str = "Đang đọc playlist…";

pub struct Shelf {
    lists: Playlists,
    store: Store,
    checker: Checker,
    loaded: bool,
    /// Vì sao playlist chỉ xem được.
    locked: Option<String>,
    notices: Vec<String>,
    /// Playlist đang hiện và phiên bản đã kiểm tra.
    shown: Option<(PlaylistId, u64)>,
}

/// Dữ liệu chỉ đọc để vẽ một khung hình.
pub struct ShelfView<'a> {
    pub lists: &'a Playlists,
    pub loading: bool,
    /// Không sửa được, và vì sao.
    pub locked: Option<&'a str>,
    pub notices: &'a [String],
    pub missing: Arc<Missing>,
    pub checking: bool,
    /// Có thay đổi chưa ghi được.
    pub error: Option<String>,
}

impl Shelf {
    /// `locked`: vì sao lần chạy này không được ghi (cửa sổ thứ hai).
    pub fn open(dir: PathBuf, locked: Option<String>, probe: Probe) -> Self {
        Self {
            lists: Playlists::default(),
            store: Store::spawn(dir, locked.is_some()),
            checker: Checker::new(probe),
            loaded: false,
            locked,
            notices: Vec::new(),
            shown: None,
        }
    }

    /// Nhận các playlist khi luồng nền đã đọc xong.
    pub fn poll(&mut self) {
        if self.loaded {
            return;
        }
        if let Some(l) = self.store.take_loaded() {
            self.lists = Playlists::new(l.lists, l.next);
            self.notices = l.notices;
            self.locked = self.locked.take().or(l.blocked);
            self.loaded = true;
        }
    }

    pub fn locked(&self) -> Option<&str> {
        let loading = (!self.loaded).then_some(LOADING);
        self.locked.as_deref().or(loading)
    }

    pub fn lists(&self) -> &Playlists {
        &self.lists
    }

    /// Sửa và gửi đi ghi ngay. Trả playlist vừa đổi; `None`: không có gì đổi hoặc chỉ được xem.
    pub fn apply(&mut self, cmd: PlaylistCmd) -> Option<PlaylistId> {
        if self.locked().is_some() {
            return None;
        }
        let id = self.lists.apply(cmd);
        for change in self.lists.take_changes() {
            self.store.send(change);
        }
        id
    }

    /// Playlist đang hiện trên màn hình. Mới mở, hoặc `refresh`, thì hỏi lại mọi file; vừa sửa thì
    /// chỉ hỏi file mới.
    pub fn show(&mut self, shown: Option<PlaylistId>, refresh: bool) {
        let Some(list) = shown.and_then(|id| self.lists.get(id)) else {
            self.shown = None;
            return;
        };
        let now = (list.id, list.version);
        let same = self.shown.is_some_and(|(id, _)| id == list.id);
        // Lần kiểm tra trước chưa xong (NAS đang treo) thì không chồng thêm lần nữa.
        let again = refresh && !self.checker.is_busy();
        if self.shown != Some(now) || again {
            self.checker.check(list.entries.clone(), !same || again);
            self.shown = Some(now);
        }
    }

    pub fn view(&self) -> ShelfView<'_> {
        ShelfView {
            lists: &self.lists,
            loading: !self.loaded,
            locked: self.locked(),
            notices: &self.notices,
            missing: self.checker.missing(),
            checking: self.checker.is_busy(),
            error: self.store.error(),
        }
    }

    /// Đóng app: ghi nốt, sau đó không ghi gì nữa.
    pub fn close(&mut self) {
        self.store.finish();
    }

    /// Thời gian [`Self::close`] chờ ghi nốt.
    pub fn last_write(&mut self) -> &mut Duration {
        &mut self.store.last_write
    }

    pub fn is_checking(&self) -> bool {
        self.checker.is_busy()
    }

    pub fn is_saved(&self) -> bool {
        self.store.is_saved()
    }

    pub fn wait_saved(&self, limit: Duration) -> bool {
        self.store.wait_saved(limit)
    }

    pub fn retry(&self) {
        self.store.retry();
    }
}

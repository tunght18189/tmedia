//! Các playlist và mọi thao tác sửa, kèm hoàn tác. Thuần: không đụng đĩa, chỉ kể ra những gì phải
//! ghi ([`Change`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::library::model::{Library, Track};
use crate::library::scan::natural_cmp;

/// Số bước sửa được nhớ để hoàn tác. Các lần xoá playlist được đếm riêng, để sửa nhiều thì vẫn lấy
/// lại được playlist đã xoá.
const MAX_STEPS: usize = 20;
const NEW_NAME: &str = "Playlist mới";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PlaylistId(pub u64);

/// Mỗi mục có ID riêng: một bài có mặt nhiều lần vẫn chọn, kéo, xoá đúng mục.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EntryId(u64);

/// Một bài, kèm những gì cần để hiện nó khi thư viện hỏng hay đã gỡ bài.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Song {
    pub path: Arc<Path>,
    pub title: Arc<str>,
    pub artist: Arc<str>,
    pub album: Arc<str>,
    pub ms: Option<u64>,
}

impl Song {
    /// Bài không có trong thư viện: chỉ biết tên file. Không mở file để đọc thẻ.
    pub fn bare(path: &Path) -> Self {
        let name = path.file_stem().unwrap_or(path.as_os_str());
        Self {
            path: path.into(),
            title: name.to_string_lossy().into(),
            artist: "".into(),
            album: "".into(),
            ms: None,
        }
    }

    pub fn of(t: &Track) -> Self {
        Self {
            path: t.path.as_path().into(),
            title: t.title.as_str().into(),
            artist: t.artist.as_str().into(),
            album: t.album.as_str().into(),
            ms: t.tags.duration_ms,
        }
    }

    pub fn find(library: &Library, path: &Path) -> Self {
        library
            .track_at(path)
            .map_or_else(|| Self::bare(path), Self::of)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: EntryId,
    pub song: Song,
}

#[derive(Clone, Debug)]
pub struct Playlist {
    pub id: PlaylistId,
    pub name: String,
    pub entries: Arc<Vec<Entry>>,
    /// Đổi mỗi khi playlist đổi, không bao giờ lặp lại trong một lần chạy app.
    pub version: u64,
}

/// Các file đang không truy cập được.
pub type Missing = HashSet<Arc<Path>>;

impl Playlist {
    /// Danh sách gửi player, và chỗ bắt đầu nếu nhấp vào mục `clicked`. Bài không truy cập được bị
    /// bỏ TRƯỚC khi tính chỗ bắt đầu, và chỗ đó tính theo mục chứ không theo đường dẫn. `None`:
    /// không có gì để phát, hoặc chính mục được nhấp không truy cập được.
    pub fn playable(
        &self,
        missing: &Missing,
        clicked: Option<EntryId>,
    ) -> Option<(Vec<PathBuf>, Option<usize>)> {
        let ready = || {
            let all = self.entries.iter();
            all.filter(|e| !missing.contains(&e.song.path))
        };
        let start = match clicked {
            Some(id) => Some(ready().position(|e| e.id == id)?),
            None => None,
        };
        let paths: Vec<PathBuf> = ready().map(|e| e.song.path.to_path_buf()).collect();
        (!paths.is_empty()).then_some((paths, start))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlaylistCmd {
    Create {
        name: String,
        songs: Vec<Song>,
    },
    Rename(PlaylistId, String),
    Duplicate(PlaylistId),
    Delete(PlaylistId),
    Add(PlaylistId, Vec<Song>),
    Remove(PlaylistId, Vec<EntryId>),
    /// Dời các mục tới ngay trước mục cuối cùng; `None`: xuống cuối.
    Move(PlaylistId, Vec<EntryId>, Option<EntryId>),
    /// Hoàn tác thao tác gần nhất trên playlist này.
    Undo(PlaylistId),
}

/// Việc phải ghi xuống đĩa.
#[derive(Clone, Debug)]
pub enum Change {
    Save(Arc<Playlist>),
    /// Kèm nội dung cuối cùng, phòng khi lần sửa cuối chưa kịp ghi.
    Delete(Arc<Playlist>),
}

impl Change {
    pub fn playlist(&self) -> &Arc<Playlist> {
        match self {
            Self::Save(p) | Self::Delete(p) => p,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    Rename,
    Add(usize),
    Remove(usize),
    Move,
    Delete,
}

#[derive(Debug)]
struct Step {
    what: What,
    before: Arc<Playlist>,
}

impl Step {
    fn label(&self) -> String {
        let name = &self.before.name;
        match self.what {
            What::Rename => format!("đổi tên \"{name}\""),
            What::Add(n) => format!("thêm {n} bài vào \"{name}\""),
            What::Remove(n) => format!("xoá {n} bài khỏi \"{name}\""),
            What::Move => format!("đổi thứ tự \"{name}\""),
            What::Delete => format!("xoá playlist \"{name}\""),
        }
    }
}

#[derive(Debug, Default)]
pub struct Playlists {
    /// Theo tên.
    lists: Vec<Arc<Playlist>>,
    steps: Vec<Step>,
    changes: Vec<Change>,
    /// Số cho playlist, mục và phiên bản kế tiếp.
    next_list: u64,
    next_entry: u64,
    version: u64,
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// "Lái xe (2)" thành "Lái xe".
fn without_number(name: &str) -> &str {
    let inner = name
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
        .filter(|(base, n)| {
            !base.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        });
    inner.map_or(name, |(base, _)| base)
}

impl Playlists {
    /// `stored`: các playlist trên đĩa. `next_list`: lớn hơn mọi số đã dùng, kể cả của file không
    /// đọc được.
    pub fn new(stored: Vec<(PlaylistId, String, Vec<Song>)>, next_list: u64) -> Self {
        let mut s = Self {
            next_list,
            ..Default::default()
        };
        for (id, name, songs) in stored {
            let entries = s.entries(songs);
            let list = s.make(id, name, entries);
            s.lists.push(list);
        }
        s.sort();
        s
    }

    pub fn lists(&self) -> &[Arc<Playlist>] {
        &self.lists
    }

    pub fn get(&self, id: PlaylistId) -> Option<&Arc<Playlist>> {
        self.lists.iter().find(|p| p.id == id)
    }

    /// Thao tác gần nhất hoàn tác được của từng playlist, mới nhất trước.
    pub fn undoable(&self) -> Vec<(PlaylistId, String)> {
        let mut seen = HashSet::new();
        let last = self.steps.iter().rev();
        last.filter(|s| seen.insert(s.before.id))
            .map(|s| (s.before.id, s.label()))
            .collect()
    }

    pub fn take_changes(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.changes)
    }

    fn entries(&mut self, songs: Vec<Song>) -> Vec<Entry> {
        let numbered = songs.into_iter().zip(self.next_entry..);
        let entries: Vec<Entry> = numbered
            .map(|(song, n)| Entry {
                id: EntryId(n),
                song,
            })
            .collect();
        self.next_entry += entries.len() as u64;
        entries
    }

    fn make(&mut self, id: PlaylistId, name: String, entries: Vec<Entry>) -> Arc<Playlist> {
        self.version += 1;
        Arc::new(Playlist {
            id,
            name,
            entries: Arc::new(entries),
            version: self.version,
        })
    }

    fn sort(&mut self) {
        self.lists
            .sort_by(|a, b| natural_cmp(&a.name, &b.name).then(a.id.cmp(&b.id)));
    }

    /// Tên dùng được cho playlist `id`: không trống, một dòng, không trùng playlist khác.
    fn unique_name(&self, id: PlaylistId, name: &str) -> String {
        let clean: String = name
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let name = match clean.trim() {
            "" => NEW_NAME,
            s => s,
        };
        let taken = |n: &str| {
            let mut others = self.lists.iter().filter(|p| p.id != id);
            others.any(|p| same_name(&p.name, n))
        };
        if !taken(name) {
            return name.to_string();
        }
        let base = without_number(name);
        let mut numbered = (2u64..).map(|n| format!("{base} ({n})"));
        numbered
            .find(|n| !taken(n))
            .unwrap_or_else(|| name.to_string())
    }

    /// Đưa `p` vào thay bản cũ cùng ID (nếu có) và ghi lại.
    fn put(&mut self, p: Arc<Playlist>) {
        self.lists.retain(|x| x.id != p.id);
        self.lists.push(p.clone());
        self.sort();
        self.changes.push(Change::Save(p));
    }

    fn remember(&mut self, what: What, before: Arc<Playlist>) {
        self.steps.push(Step { what, before });
        let is_delete = |s: &Step| s.what == What::Delete;
        let deleting = what == What::Delete;
        let kind = |s: &Step| is_delete(s) == deleting;
        if self.steps.iter().filter(|s| kind(s)).count() <= MAX_STEPS {
            return;
        }
        if let Some(i) = self.steps.iter().position(kind) {
            let old = self.steps.remove(i);
            if deleting {
                // Không lấy lại được playlist nữa thì các bước trước đó của nó cũng vô nghĩa.
                self.steps.retain(|s| s.before.id != old.before.id);
            }
        }
    }

    /// Đổi danh sách bài. `None`: không có gì đổi.
    fn edit(
        &mut self,
        id: PlaylistId,
        what: What,
        f: impl FnOnce(&mut Vec<Entry>),
    ) -> Option<PlaylistId> {
        let before = self.get(id)?.clone();
        let mut entries = before.entries.to_vec();
        f(&mut entries);
        let ids = |v: &[Entry]| v.iter().map(|e| e.id).collect::<Vec<_>>();
        if ids(&entries) == ids(&before.entries) {
            return None;
        }
        let after = self.make(id, before.name.clone(), entries);
        self.remember(what, before);
        self.put(after);
        Some(id)
    }

    /// Trả playlist vừa đổi; `None` nếu không có gì đổi.
    pub fn apply(&mut self, cmd: PlaylistCmd) -> Option<PlaylistId> {
        match cmd {
            PlaylistCmd::Create { name, songs } => {
                let id = PlaylistId(self.next_list);
                self.next_list += 1;
                let name = self.unique_name(id, &name);
                let entries = self.entries(songs);
                let list = self.make(id, name, entries);
                self.put(list);
                Some(id)
            }
            PlaylistCmd::Rename(id, name) => {
                let before = self.get(id)?.clone();
                let name = self.unique_name(id, &name);
                if name == before.name {
                    return None;
                }
                let after = self.make(id, name, before.entries.to_vec());
                self.remember(What::Rename, before);
                self.put(after);
                Some(id)
            }
            PlaylistCmd::Duplicate(id) => {
                let p = self.get(id)?;
                let songs = p.entries.iter().map(|e| e.song.clone()).collect();
                let name = p.name.clone();
                self.apply(PlaylistCmd::Create { name, songs })
            }
            PlaylistCmd::Delete(id) => {
                let old = self.get(id)?.clone();
                self.lists.retain(|p| p.id != id);
                self.remember(What::Delete, old.clone());
                self.changes.push(Change::Delete(old));
                Some(id)
            }
            PlaylistCmd::Add(id, songs) => {
                let new = self.entries(songs);
                self.edit(id, What::Add(new.len()), |e| e.extend(new))
            }
            PlaylistCmd::Remove(id, ids) => {
                let ids: HashSet<EntryId> = ids.into_iter().collect();
                let entries = &self.get(id)?.entries;
                let n = entries.iter().filter(|e| ids.contains(&e.id)).count();
                self.edit(id, What::Remove(n), |e| e.retain(|x| !ids.contains(&x.id)))
            }
            PlaylistCmd::Move(id, ids, before) => {
                let ids: HashSet<EntryId> = ids.into_iter().collect();
                self.edit(id, What::Move, |e| move_before(e, &ids, before))
            }
            PlaylistCmd::Undo(id) => {
                let last = self.steps.iter().rposition(|s| s.before.id == id)?;
                let old = self.steps.remove(last).before;
                // Trong lúc đó có thể đã có playlist khác mang tên này.
                let name = self.unique_name(id, &old.name);
                let list = self.make(id, name, old.entries.to_vec());
                self.put(list);
                Some(id)
            }
        }
    }
}

fn move_before(entries: &mut Vec<Entry>, ids: &HashSet<EntryId>, before: Option<EntryId>) {
    let end = entries.len();
    let at = match before {
        // Mục đích vừa bị xoá: đứng yên còn hơn dời sai chỗ.
        Some(b) => match entries.iter().position(|e| e.id == b) {
            Some(i) => i,
            None => return,
        },
        None => end,
    };
    let skipped = entries[..at].iter().filter(|e| ids.contains(&e.id)).count();
    let (moved, mut rest): (Vec<Entry>, Vec<Entry>) =
        entries.drain(..).partition(|e| ids.contains(&e.id));
    let at = at - skipped;
    rest.splice(at..at, moved);
    *entries = rest;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::player::testing::{Rng, random_seed};
    use std::collections::HashMap;

    fn song(name: &str) -> Song {
        Song::bare(Path::new(&format!("D:\\nhac\\{name}.flac")))
    }

    fn songs(names: &str) -> Vec<Song> {
        names.split_whitespace().map(song).collect()
    }

    fn create(p: &mut Playlists, name: &str, list: &str) -> PlaylistId {
        let cmd = PlaylistCmd::Create {
            name: name.into(),
            songs: songs(list),
        };
        p.apply(cmd).expect("tạo")
    }

    fn titles(p: &Playlists, id: PlaylistId) -> String {
        let list = p.get(id).expect("có playlist");
        let t: Vec<&str> = list.entries.iter().map(|e| &*e.song.title).collect();
        t.join(" ")
    }

    fn ids(p: &Playlists, id: PlaylistId, at: &[usize]) -> Vec<EntryId> {
        let e = &p.get(id).expect("có playlist").entries;
        at.iter().map(|&i| e[i].id).collect()
    }

    fn names(p: &Playlists) -> Vec<&str> {
        p.lists().iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn same_song_twice_is_two_entries() {
        let mut p = Playlists::default();
        let a = create(&mut p, "A", "x y x z x");
        let second = ids(&p, a, &[2]);
        let missing = Missing::from([song("y").path]);
        let list = p.get(a).expect("có").clone();
        let (paths, start) = list.playable(&missing, Some(second[0])).expect("phát được");
        assert_eq!(
            (paths.len(), start),
            (4, Some(1)),
            "lần thứ hai, không phải lần đầu"
        );
        p.apply(PlaylistCmd::Remove(a, second));
        assert_eq!(titles(&p, a), "x y z x");
        let last = ids(&p, a, &[3]);
        let first = ids(&p, a, &[0])[0];
        p.apply(PlaylistCmd::Move(a, last, Some(first)));
        assert_eq!(titles(&p, a), "x x y z");
    }

    #[test]
    fn missing_songs_are_left_out_before_the_start_is_found() {
        let mut p = Playlists::default();
        let a = create(&mut p, "A", "a b c d");
        let list = p.get(a).expect("có").clone();
        let missing = Missing::from([song("a").path, song("c").path]);
        let at = |i: usize| list.playable(&missing, Some(list.entries[i].id));
        let (paths, start) = at(3).expect("phát được");
        assert_eq!(
            paths,
            [song("b").path.to_path_buf(), song("d").path.to_path_buf()]
        );
        assert_eq!(start, Some(1));
        assert_eq!(at(2), None, "chính bài đó không truy cập được");
        assert_eq!(list.playable(&missing, None).expect("còn bài").1, None);
        let all: Missing = list.entries.iter().map(|e| e.song.path.clone()).collect();
        assert_eq!(list.playable(&all, None), None);
    }

    #[test]
    fn names_are_kept_apart_and_sorted() {
        let mut p = Playlists::default();
        for n in ["Lái xe", "lái XE", "  ", "a\nb", "Lái xe (2)"] {
            create(&mut p, n, "x");
        }
        assert_eq!(
            names(&p),
            ["a b", "Lái xe", "lái XE (2)", "Lái xe (3)", NEW_NAME]
        );
        let a = p.lists()[0].id;
        p.apply(PlaylistCmd::Rename(a, "playlist MỚI".into()));
        assert_eq!(p.get(a).expect("có").name, "playlist MỚI (2)");
        assert_eq!(
            p.apply(PlaylistCmd::Rename(a, "playlist MỚI (2)".into())),
            None
        );
        // Chỉ đổi hoa thường của chính nó thì không phải là trùng.
        p.apply(PlaylistCmd::Rename(a, "Playlist mới (2)".into()));
        assert_eq!(p.get(a).expect("có").name, "Playlist mới (2)");
    }

    #[test]
    fn duplicating_gives_an_independent_list() {
        let mut p = Playlists::default();
        let a = create(&mut p, "A", "x y x");
        let b = p.apply(PlaylistCmd::Duplicate(a)).expect("nhân bản");
        assert_eq!(names(&p), ["A", "A (2)"]);
        p.apply(PlaylistCmd::Remove(b, ids(&p, b, &[0])));
        assert_eq!(
            (titles(&p, a), titles(&p, b)),
            ("x y x".into(), "y x".into())
        );
    }

    #[test]
    fn undo_brings_back_order_and_repeated_songs() {
        let mut p = Playlists::default();
        let a = create(&mut p, "A", "x y x z x");
        let before = p.get(a).expect("có").entries.clone();
        p.apply(PlaylistCmd::Remove(a, ids(&p, a, &[0, 2, 3])));
        assert_eq!(titles(&p, a), "y x");
        p.apply(PlaylistCmd::Move(
            a,
            ids(&p, a, &[1]),
            Some(ids(&p, a, &[0])[0]),
        ));
        p.apply(PlaylistCmd::Add(a, songs("x w")));
        p.apply(PlaylistCmd::Rename(a, "B".into()));
        assert_eq!(titles(&p, a), "x y x w");
        let label = |p: &Playlists| p.undoable()[0].1.clone();
        assert_eq!(label(&p), "đổi tên \"A\"");
        for (want, title) in [
            ("thêm 2 bài vào \"A\"", "x y x w"),
            ("đổi thứ tự \"A\"", "x y"),
            ("xoá 3 bài khỏi \"A\"", "y x"),
        ] {
            assert_eq!(p.apply(PlaylistCmd::Undo(a)), Some(a));
            assert_eq!((label(&p).as_str(), titles(&p, a).as_str()), (want, title));
        }
        p.apply(PlaylistCmd::Undo(a));
        let now = p.get(a).expect("có");
        assert_eq!(
            (&now.entries, now.name.as_str()),
            (&before, "A"),
            "đúng cả từng mục"
        );
        assert_eq!(p.apply(PlaylistCmd::Undo(a)), None);
    }

    #[test]
    fn a_deleted_list_comes_back_whole_even_after_editing_another() {
        let mut p = Playlists::default();
        let a = create(&mut p, "A", "x y x");
        let b = create(&mut p, "B", "p q");
        let whole = p.get(a).expect("có").entries.clone();
        p.apply(PlaylistCmd::Remove(a, ids(&p, a, &[0])));
        p.apply(PlaylistCmd::Undo(a));
        p.apply(PlaylistCmd::Delete(a));
        // Sửa playlist khác, nhiều hơn số bước được nhớ.
        for _ in 0..MAX_STEPS * 2 {
            p.apply(PlaylistCmd::Add(b, songs("r")));
        }
        let steps = p.undoable();
        assert_eq!(steps.iter().map(|s| s.0).collect::<Vec<_>>(), [b, a]);
        let edited = titles(&p, b);
        // Tên cũ đã có người dùng.
        create(&mut p, "a", "");
        p.take_changes();
        assert_eq!(p.apply(PlaylistCmd::Undo(a)), Some(a));
        assert_eq!(p.get(a).expect("có").entries, whole);
        assert_eq!(p.get(a).expect("có").name, "A (2)");
        assert_eq!(titles(&p, b), edited, "playlist kia không bị đụng tới");
        assert!(matches!(&p.take_changes()[..], [Change::Save(s)] if s.id == a));
    }

    #[test]
    fn edits_that_change_nothing_are_not_steps() {
        let mut p = Playlists::default();
        let a = create(&mut p, "A", "x y z");
        p.take_changes();
        let gone = ids(&p, a, &[1]);
        let mut q = Playlists::default();
        let other = create(&mut q, "Q", "1 2 3 4 5 6 7 8");
        let foreign = ids(&q, other, &[7]);
        for cmd in [
            PlaylistCmd::Add(a, vec![]),
            PlaylistCmd::Remove(a, vec![]),
            PlaylistCmd::Remove(a, foreign.clone()),
            PlaylistCmd::Move(a, gone.clone(), Some(gone[0])),
            PlaylistCmd::Move(a, gone.clone(), Some(foreign[0])),
            PlaylistCmd::Rename(a, " A ".into()),
            PlaylistCmd::Delete(PlaylistId(99)),
        ] {
            assert_eq!(p.apply(cmd.clone()), None, "{cmd:?}");
        }
        assert!(p.undoable().is_empty() && p.take_changes().is_empty());
        assert_eq!(titles(&p, a), "x y z");
    }

    #[test]
    fn only_recent_steps_are_kept() {
        let mut p = Playlists::default();
        let a = create(&mut p, "A", "");
        for _ in 0..MAX_STEPS + 5 {
            p.apply(PlaylistCmd::Add(a, songs("x")));
        }
        for _ in 0..MAX_STEPS {
            assert!(p.apply(PlaylistCmd::Undo(a)).is_some());
        }
        assert_eq!(p.apply(PlaylistCmd::Undo(a)), None);
        assert_eq!(titles(&p, a), "x x x x x");
        let lists: Vec<_> = (0..MAX_STEPS + 1)
            .map(|n| create(&mut p, &format!("L{n}"), "x"))
            .collect();
        for &l in &lists {
            p.apply(PlaylistCmd::Add(l, songs("y")));
            p.apply(PlaylistCmd::Delete(l));
        }
        assert_eq!(p.apply(PlaylistCmd::Undo(lists[0])), None, "quá cũ");
        assert!(p.apply(PlaylistCmd::Undo(lists[1])).is_some());
    }

    /// Sửa lung tung nhiều playlist rồi hoàn tác hết, theo thứ tự playlist bất kỳ: mọi thứ về đúng
    /// như trước, và các [`Change`] luôn đủ để dựng lại đúng trạng thái đang có.
    #[test]
    fn random_edits_undo_in_any_order() {
        let mut rng = Rng::new(random_seed());
        for _ in 0..200 {
            let mut p = Playlists::default();
            let all: Vec<PlaylistId> = (0..3)
                .map(|n| create(&mut p, &format!("P{n}"), "a b a c d a"))
                .collect();
            let look = |p: &Playlists| -> Vec<(PlaylistId, String, Vec<Entry>)> {
                let one = |l: &Arc<Playlist>| (l.id, l.name.clone(), l.entries.to_vec());
                p.lists().iter().map(one).collect()
            };
            let start = look(&p);
            let mut disk: HashMap<PlaylistId, Vec<Entry>> = HashMap::new();
            let mut sync = |p: &mut Playlists| {
                for c in p.take_changes() {
                    match c {
                        Change::Save(l) => disk.insert(l.id, l.entries.to_vec()),
                        Change::Delete(l) => disk.remove(&l.id),
                    };
                }
                let now = look(p).into_iter().map(|(id, _, e)| (id, e));
                assert_eq!(now.collect::<HashMap<_, _>>(), disk);
            };
            sync(&mut p);
            for _ in 0..rng.below(MAX_STEPS) {
                let id = all[rng.below(3)];
                let Some(list) = p.get(id) else { continue };
                let n = list.entries.len();
                let pick: Vec<EntryId> = (0..rng.below(4))
                    .filter_map(|_| list.entries.get(rng.below(n)).map(|e| e.id))
                    .collect();
                let to = list.entries.get(rng.below(n + 1)).map(|e| e.id);
                p.apply(match rng.below(6) {
                    0 => PlaylistCmd::Delete(id),
                    1 => PlaylistCmd::Rename(id, format!("tên {}", rng.below(9))),
                    2 => PlaylistCmd::Add(id, songs("a e")),
                    3 => PlaylistCmd::Remove(id, pick),
                    _ => PlaylistCmd::Move(id, pick, to),
                });
                sync(&mut p);
            }
            while !p.undoable().is_empty() {
                let steps = p.undoable();
                p.apply(PlaylistCmd::Undo(steps[rng.below(steps.len())].0));
                sync(&mut p);
            }
            let entries = |v: Vec<(PlaylistId, String, Vec<Entry>)>| {
                v.into_iter()
                    .map(|(id, _, e)| (id, e))
                    .collect::<HashMap<_, _>>()
            };
            assert_eq!(entries(look(&p)), entries(start));
        }
    }
}

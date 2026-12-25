//! Bản chụp thư viện cho giao diện, tính từ dữ kiện trong SQLite. Thuần, không I/O.

use std::collections::HashMap;
use std::path::PathBuf;

use super::db::{RootRow, TagState, TrackRow};
use super::names::{album_folder, guess_folder, split_rel};
use super::scan::natural_cmp;
use super::tags::Tags;

/// Một bài để hiện: thẻ trước, thiếu thì suy từ tên file và thư mục.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Track {
    pub id: i64,
    pub root: i64,
    pub path: PathBuf,
    /// Thư mục album tính từ gốc (đã bỏ cấp "CD1").
    pub folder: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub size: u64,
    pub state: TagState,
    pub cloud: bool,
    pub missing: bool,
    pub error: Option<String>,
    pub tags: Tags,
}

#[derive(Clone, Debug, Default)]
pub struct Library {
    pub roots: Vec<RootRow>,
    /// Theo thư mục gốc, thư mục album, đĩa, số bài, tên file.
    pub tracks: Vec<Track>,
}

/// Các bài chưa đọc thẻ của một album: số bài và tổng dung lượng.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unread {
    pub count: usize,
    pub bytes: u64,
}

impl Library {
    pub fn build(roots: Vec<RootRow>, rows: Vec<TrackRow>) -> Self {
        // Đoán theo cả thư mục, nên gom trước.
        let mut dirs: HashMap<(i64, String), Vec<usize>> = HashMap::new();
        for (i, t) in rows.iter().enumerate() {
            let dir = split_rel(&t.rel).0.to_string();
            dirs.entry((t.root_id, dir)).or_default().push(i);
        }
        let mut rows: Vec<Option<TrackRow>> = rows.into_iter().map(Some).collect();
        let mut tracks = Vec::with_capacity(rows.len());
        for ((root_id, dir), members) in dirs {
            let Some(root) = roots.iter().find(|r| r.id == root_id) else {
                continue;
            };
            let (folder, disc) = album_folder(&dir);
            // Bài nằm ngay trong thư mục gốc: album là tên thư mục gốc.
            let album = match split_rel(folder).1 {
                "" => root.path.file_name().map_or_else(
                    || root.path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                ),
                name => name.to_string(),
            };
            let stems: Vec<String> = members
                .iter()
                .map(|&i| {
                    let rel = rows[i].as_ref().map_or("", |t| &t.rel);
                    let name = split_rel(rel).1;
                    name.rsplit_once('.').map_or(name, |(s, _)| s).to_string()
                })
                .collect();
            for (i, guess) in members.into_iter().zip(guess_folder(&stems)) {
                let Some(t) = rows[i].take() else { continue };
                let artist = if t.tags.artists.is_empty() {
                    guess.artist.unwrap_or_default()
                } else {
                    t.tags.artists.join(", ")
                };
                tracks.push(Track {
                    id: t.id,
                    root: root_id,
                    path: root.path.join(&t.rel),
                    folder: folder.to_string(),
                    title: t.tags.title.clone().unwrap_or(guess.title),
                    artist,
                    album: t.tags.album.clone().unwrap_or_else(|| album.clone()),
                    track_no: t.tags.track_no.or(guess.track_no),
                    disc_no: t.tags.disc_no.or(disc),
                    size: t.size,
                    state: t.state,
                    cloud: t.cloud,
                    missing: t.missing,
                    error: t.error,
                    tags: t.tags,
                });
            }
        }
        tracks.sort_by(|a, b| {
            let disc = |t: &Track| t.disc_no.unwrap_or(1);
            let no = |t: &Track| t.track_no.unwrap_or(u32::MAX);
            (a.root.cmp(&b.root))
                .then_with(|| natural_cmp(&a.folder, &b.folder))
                .then_with(|| disc(a).cmp(&disc(b)))
                .then_with(|| no(a).cmp(&no(b)))
                .then_with(|| natural_cmp(&a.path.to_string_lossy(), &b.path.to_string_lossy()))
        });
        Self { roots, tracks }
    }

    /// Các bài còn truy cập được mà chưa đọc thẻ, thoả `pick`.
    pub fn unread(&self, pick: impl Fn(&Track) -> bool) -> Unread {
        let waiting = |t: &&Track| t.state == TagState::Pending && !t.missing && pick(t);
        self.tracks
            .iter()
            .filter(waiting)
            .fold(Unread::default(), |u, t| Unread {
                count: u.count + 1,
                bytes: u.bytes.saturating_add(t.size),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(rels: &[&str]) -> Library {
        let root = RootRow {
            id: 1,
            path: PathBuf::from("D:\\Nhạc"),
            ..Default::default()
        };
        let row = |(i, rel): (usize, &&str)| TrackRow {
            id: i as i64,
            root_id: 1,
            rel: rel.to_string(),
            size: 100,
            ..Default::default()
        };
        Library::build(vec![root], rels.iter().enumerate().map(row).collect())
    }

    #[test]
    fn names_come_from_files_and_folders() {
        let lib = build(&[
            "Ca khúc\\CD2\\01 - Khánh Ly - Hạ Trắng.dsf",
            "Ca khúc\\CD1\\10 - Lệ Thu - Biển Nhớ (Live).dsf",
            "Ca khúc\\CD1\\02 - Khánh Ly - Diễm Xưa.dsf",
            "lẻ.mp3",
        ]);
        let got: Vec<_> = lib
            .tracks
            .iter()
            .map(|t| (t.album.as_str(), t.disc_no, t.track_no, t.title.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("Nhạc", None, None, "lẻ"),
                ("Ca khúc", Some(1), Some(2), "Diễm Xưa"),
                ("Ca khúc", Some(1), Some(10), "Biển Nhớ (Live)"),
                ("Ca khúc", Some(2), Some(1), "Hạ Trắng"),
            ]
        );
        assert_eq!(lib.tracks[2].artist, "Lệ Thu");
        assert_eq!(lib.tracks[1].folder, "Ca khúc");
    }

    #[test]
    fn tags_win_over_names() {
        let mut row = TrackRow {
            root_id: 1,
            rel: "A\\01 - x.flac".into(),
            state: TagState::Read,
            ..Default::default()
        };
        row.tags.title = Some("Thẻ".into());
        row.tags.track_no = Some(7);
        row.tags.artists = vec!["P".into(), "Q".into()];
        let root = RootRow {
            id: 1,
            ..Default::default()
        };
        let lib = Library::build(vec![root], vec![row]);
        let t = &lib.tracks[0];
        assert_eq!((t.title.as_str(), t.track_no), ("Thẻ", Some(7)));
        assert_eq!((t.artist.as_str(), t.album.as_str()), ("P, Q", "A"));
    }

    #[test]
    fn unread_counts_only_reachable_pending_files() {
        let mut lib = build(&["A\\1.dsf", "A\\2.dsf", "A\\3.dsf", "B\\1.dsf"]);
        lib.tracks[0].state = TagState::Read;
        lib.tracks[1].missing = true;
        let want = Unread {
            count: 1,
            bytes: 100,
        };
        assert_eq!(lib.unread(|t| t.folder == "A"), want);
        assert_eq!(lib.unread(|_| true).count, 2);
    }
}

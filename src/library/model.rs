//! Bản chụp thư viện cho giao diện, tính từ dữ kiện trong SQLite. Thuần, không I/O.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use super::db::{CoverRow, RootRow, TagState, TrackRow};
use super::fold::{Query, fold};
use super::names::{album_folder, guess_folder, split_rel};
use super::scan::natural_cmp;
use super::tags::Tags;
use crate::engine::decode::dsd_multiple;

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
    pub mtime: i64,
    pub state: TagState,
    pub cloud: bool,
    pub missing: bool,
    pub error: Option<String>,
    pub tags: Tags,
    /// Chuỗi đã bỏ dấu để tìm: tên bài, nghệ sĩ, album artist, album, tên file.
    pub search: String,
}

/// Tên hiện cho album có nhiều nghệ sĩ mà không có album artist.
pub const VARIOUS: &str = "Nhiều nghệ sĩ";
pub const UNKNOWN_ARTIST: &str = "Không rõ nghệ sĩ";
pub const UNKNOWN_GENRE: &str = "Không rõ thể loại";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Album {
    pub title: String,
    /// Không bao giờ rỗng.
    pub artists: Vec<String>,
    pub genres: Vec<String>,
    pub year: Option<u32>,
    /// "FLAC", "DSD64"...
    pub formats: Vec<String>,
    /// Chỉ số trong [`Library::tracks`], theo đĩa rồi số bài.
    pub tracks: Vec<usize>,
    /// Có bài mang số đĩa khác nhau.
    pub multi_disc: bool,
    /// Đường dẫn đầy đủ của thư mục album.
    pub folder: PathBuf,
    /// Khi có album khác trùng tên và nghệ sĩ: ổ và phần thư mục đủ để phân biệt.
    pub place: Option<String>,
    /// Mọi bài đều không truy cập được.
    pub gone: bool,
    pub cover: Cover,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Cover {
    /// Chưa tìm.
    #[default]
    Unknown,
    /// Đã tìm, không có ảnh nào dùng được.
    None,
    /// Tên file trong `covers/`.
    File(String),
}

impl Album {
    pub fn artist(&self) -> String {
        self.artists.join(", ")
    }

    /// Nhận ra album qua các lần dựng lại thư viện. Theo đường dẫn chứ không theo ID thư mục gốc,
    /// nên không đổi khi gộp gốc.
    pub fn key(&self) -> String {
        let folder = self.folder.to_string_lossy();
        same(&format!("{folder}\n{}\n{}", self.title, self.artist()))
    }
}

/// Một nghệ sĩ hoặc thể loại và các album của nó (chỉ số trong [`Library::albums`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub albums: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Library {
    pub roots: Vec<RootRow>,
    /// Theo thư mục gốc, thư mục album, đĩa, số bài, tên file.
    pub tracks: Vec<Track>,
    /// Theo tên, không phân biệt dấu.
    pub albums: Vec<Album>,
    /// Album chứa từng bài, cùng chỉ số với `tracks`.
    pub album_of: Vec<usize>,
    pub artists: Vec<Group>,
    pub genres: Vec<Group>,
    /// Chỉ số trong `tracks` theo đường dẫn, khoá là [`path_key`].
    by_path: HashMap<String, usize>,
}

/// Khoá tra bài theo đường dẫn: Windows không phân biệt hoa thường.
fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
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
                let name = split_rel(&t.rel).1;
                let title = t.tags.title.clone().unwrap_or(guess.title);
                let album = t.tags.album.clone().unwrap_or_else(|| album.clone());
                let owner = t.tags.album_artists.join(", ");
                let search = fold(&[&title, &artist, &owner, &album, name].join("\n"));
                tracks.push(Track {
                    search,
                    id: t.id,
                    root: root_id,
                    path: root.path.join(&t.rel),
                    folder: folder.to_string(),
                    title,
                    artist,
                    album,
                    track_no: t.tags.track_no.or(guess.track_no),
                    disc_no: t.tags.disc_no.or(disc),
                    size: t.size,
                    mtime: t.mtime,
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
        let (mut albums, album_of) = group_albums(&mut tracks);
        for a in &mut albums {
            let first = &tracks[a.tracks[0]];
            if let Some(root) = roots.iter().find(|r| r.id == first.root) {
                a.folder = match first.folder.as_str() {
                    "" => root.path.clone(),
                    dir => root.path.join(dir),
                };
            }
            a.gone = a.tracks.iter().all(|&i| tracks[i].missing);
        }
        tell_apart(&mut albums);
        let artists = group_by(&albums, |a| a.artists.clone(), true);
        let genres = group_by(
            &albums,
            |a| match a.genres.is_empty() {
                true => vec![UNKNOWN_GENRE.into()],
                false => a.genres.clone(),
            },
            false,
        );
        let keyed = tracks.iter().enumerate();
        let by_path = keyed.map(|(i, t)| (path_key(&t.path), i)).collect();
        Self {
            roots,
            tracks,
            albums,
            album_of,
            artists,
            genres,
            by_path,
        }
    }

    pub fn track_at(&self, path: &Path) -> Option<&Track> {
        self.by_path.get(&path_key(path)).map(|&i| &self.tracks[i])
    }

    /// Bìa của album chứa bài này.
    pub fn cover_at(&self, path: &Path) -> Option<&Cover> {
        let i = *self.by_path.get(&path_key(path))?;
        let album = self.albums.get(*self.album_of.get(i)?)?;
        Some(&album.cover)
    }

    /// `covers`: file ảnh theo [`Album::key`].
    pub fn set_covers(&mut self, covers: &HashMap<String, CoverRow>) {
        for a in &mut self.albums {
            a.cover = match covers.get(&a.key()) {
                Some(c) => c.file.clone().map_or(Cover::None, Cover::File),
                None => Cover::Unknown,
            };
        }
    }

    /// ID các bài đang bị đánh dấu không truy cập được.
    pub fn missing(&self) -> Vec<i64> {
        let gone = self.tracks.iter().filter(|t| t.missing);
        gone.map(|t| t.id).collect()
    }

    /// Các bài khớp `query`, theo thứ tự `tracks`.
    pub fn find(&self, query: &Query) -> Vec<usize> {
        let all = self.tracks.iter().enumerate();
        all.filter(|(_, t)| query.matches(&t.search))
            .map(|(i, _)| i)
            .collect()
    }

    /// Danh sách gửi player để phát một album, và chỗ bắt đầu nếu nhấp vào bài `clicked` (chỉ số
    /// trong `tracks`). Bài không truy cập được bị bỏ TRƯỚC khi tính chỗ bắt đầu. `None`: không
    /// có gì để phát, hoặc chính bài được nhấp không truy cập được.
    pub fn playable(
        &self,
        album: usize,
        clicked: Option<usize>,
    ) -> Option<(Vec<PathBuf>, Option<usize>)> {
        let album = self.albums.get(album)?;
        let ready: Vec<usize> = album
            .tracks
            .iter()
            .copied()
            .filter(|&i| !self.tracks[i].missing)
            .collect();
        let start = match clicked {
            Some(c) => Some(ready.iter().position(|&i| i == c)?),
            None => None,
        };
        let paths: Vec<PathBuf> = ready.iter().map(|&i| self.tracks[i].path.clone()).collect();
        (!paths.is_empty()).then_some((paths, start))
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

/// Khoá so tên: chỉ bỏ qua hoa thường. Khác dấu là khác tên ("Hà Anh" và "Hạ Anh").
fn same(name: &str) -> String {
    name.to_lowercase()
}

/// Gom bài thành album theo (gốc, thư mục album, tên album, album artist). Album nằm ở hai thư mục
/// (vd. bản FLAC và bản DSD) là hai album.
fn group_albums(tracks: &mut [Track]) -> (Vec<Album>, Vec<usize>) {
    // Trong một thư mục, bài chưa có thẻ đi theo album duy nhất mà các bài khác khai.
    let mut folders: BTreeMap<(i64, String), Vec<usize>> = BTreeMap::new();
    for (i, t) in tracks.iter().enumerate() {
        let key = (t.root, t.folder.clone());
        folders.entry(key).or_default().push(i);
    }
    let mut albums: Vec<Album> = Vec::new();
    for members in folders.into_values() {
        let mut names = members.iter().filter_map(|&i| tracks[i].tags.album.clone());
        if let Some(name) = names.next()
            && names.all(|n| same(&n) == same(&name))
        {
            for &i in &members {
                tracks[i].album = name.clone();
            }
        }
        let mut titles: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for i in members {
            titles.entry(same(&tracks[i].album)).or_default().push(i);
        }
        for members in titles.into_values() {
            let owner = |i: &usize| same(&tracks[*i].tags.album_artists.join("\n"));
            let mut owners: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for i in members {
                owners.entry(owner(&i)).or_default().push(i);
            }
            // Thiếu album artist mà cả album chỉ có một: bài đó cũng thuộc album ấy.
            if owners.len() == 2
                && let Some(orphans) = owners.remove("")
                && let Some(all) = owners.values_mut().next()
            {
                all.extend(orphans);
                all.sort_unstable();
            }
            albums.extend(owners.into_values().map(|m| make_album(tracks, m)));
        }
    }
    let key = |a: &Album| {
        let first = a.tracks.first().copied().unwrap_or(0);
        (fold(&a.title), fold(&a.artist()), first)
    };
    let mut keyed: Vec<_> = albums.into_iter().map(|a| (key(&a), a)).collect();
    keyed.sort_by(|(a, _), (b, _)| {
        natural_cmp(&a.0, &b.0)
            .then_with(|| natural_cmp(&a.1, &b.1))
            .then(a.2.cmp(&b.2))
    });
    let albums: Vec<Album> = keyed.into_iter().map(|(_, a)| a).collect();
    let mut album_of = vec![0; tracks.len()];
    for (n, a) in albums.iter().enumerate() {
        for &i in &a.tracks {
            album_of[i] = n;
            // Tên hiện ở danh sách bài cũng phải tìm ra được.
            let name = fold(&tracks[i].album);
            if !tracks[i].search.contains(&name) {
                tracks[i].search.push('\n');
                tracks[i].search.push_str(&name);
            }
        }
    }
    (albums, album_of)
}

/// Các giá trị khác nhau (không kể hoa thường), giữ thứ tự gặp.
fn distinct<'a>(values: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let new = values.filter(|v| !v.is_empty() && seen.insert(same(v)));
    new.cloned().collect()
}

/// Chỗ ngăn giữa nghệ sĩ chính và người hát cùng.
const JOINERS: [&str; 11] = [
    " & ",
    ", ",
    " / ",
    " feat. ",
    " feat ",
    " ft. ",
    " ft ",
    " featuring ",
    " (feat. ",
    " (feat ",
    " (ft. ",
];

/// Tên đầy đủ, rồi các phần đầu ngắn dần khi cắt ở từng chỗ ngăn: "A & B feat. C" cho ra
/// "A & B feat. C", "A & B", "A".
fn leads(name: &str) -> Vec<&str> {
    let cut = |i: &usize| {
        JOINERS.iter().any(|j| {
            let part = name.get(*i..*i + j.len());
            part.is_some_and(|p| p.eq_ignore_ascii_case(j))
        })
    };
    let ends = name.char_indices().map(|(i, _)| i).filter(cut);
    let mut all: Vec<&str> = ends.map(|i| name[..i].trim()).collect();
    all.push(name.trim());
    all.retain(|s| !s.is_empty());
    all.reverse();
    all
}

/// Nghệ sĩ đầu tiên chung của mọi bài. Lấy phần chung DÀI nhất, nên "Simon & Garfunkel" đi với
/// "Simon & Garfunkel feat. X" vẫn là "Simon & Garfunkel".
fn shared_lead<'a>(tracks: impl Iterator<Item = &'a Track>) -> Option<String> {
    let mut names = tracks.map(|t| t.tags.artists.first().unwrap_or(&t.artist));
    let mut common = leads(names.next()?);
    for name in names {
        let other: HashSet<String> = leads(name).into_iter().map(same).collect();
        common.retain(|c| other.contains(&same(c)));
    }
    common.first().map(|s| s.to_string())
}

fn make_album(tracks: &[Track], members: Vec<usize>) -> Album {
    let all = || members.iter().map(|&i| &tracks[i]);
    let mut artists = distinct(all().flat_map(|t| &t.tags.album_artists));
    if artists.is_empty() {
        let singers = distinct(all().map(|t| &t.artist));
        artists = match singers.len() {
            _ if all().any(|t| t.tags.compilation) => vec![VARIOUS.into()],
            // Còn bài chưa rõ ai hát thì không gán ca sĩ của bài khác cho cả album.
            _ if all().any(|t| t.artist.is_empty()) => vec![UNKNOWN_ARTIST.into()],
            1 if all().all(|t| !t.tags.artists.is_empty()) => {
                distinct(all().flat_map(|t| &t.tags.artists))
            }
            1 => singers,
            _ => vec![shared_lead(all()).unwrap_or_else(|| VARIOUS.into())],
        };
    }
    let formats: Vec<String> = all().map(Track::format).collect();
    let discs: HashSet<u32> = all().map(|t| t.disc_no.unwrap_or(1)).collect();
    Album {
        title: all().next().map_or(String::new(), |t| t.album.clone()),
        artists,
        genres: distinct(all().flat_map(|t| &t.tags.genres)),
        year: all().filter_map(|t| t.tags.year).min(),
        formats: distinct(formats.iter()),
        multi_disc: discs.len() > 1,
        tracks: members,
        ..Default::default()
    }
}

/// Ghi [`Album::place`] cho các album trùng tên và nghệ sĩ.
fn tell_apart(albums: &mut [Album]) {
    let mut twins: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (i, a) in albums.iter().enumerate() {
        let key = (same(&a.title), same(&a.artist()));
        twins.entry(key).or_default().push(i);
    }
    for group in twins.into_values().filter(|g| g.len() > 1) {
        let paths: Vec<PathBuf> = group.iter().map(|&i| albums[i].folder.clone()).collect();
        for (i, place) in group.into_iter().zip(short_places(&paths)) {
            albums[i].place = Some(place);
        }
    }
}

/// "D:\\…\\FLAC\\Ca khúc": tên ổ và số thư mục cuối ít nhất đủ để các đường dẫn khác nhau.
fn short_places(paths: &[PathBuf]) -> Vec<String> {
    let parts = |p: &Path| -> Vec<String> {
        let all = p.components().filter(|c| *c != Component::RootDir);
        all.map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let all: Vec<Vec<String>> = paths.iter().map(|p| parts(p)).collect();
    let deepest = all.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = Vec::new();
    for keep in 1..=deepest.max(1) {
        let short = |(p, parts): (&PathBuf, &Vec<String>)| {
            if parts.len() <= keep + 1 {
                return p.display().to_string();
            }
            let tail = parts[parts.len() - keep..].join("\\");
            format!("{}\\…\\{tail}", parts[0])
        };
        out = paths.iter().zip(&all).map(short).collect();
        if out.iter().map(|s| same(s)).collect::<HashSet<_>>().len() == paths.len() {
            break;
        }
    }
    out
}

/// Gom album theo tên; `by_year`: album trong nhóm xếp theo năm.
fn group_by(albums: &[Album], names: impl Fn(&Album) -> Vec<String>, by_year: bool) -> Vec<Group> {
    let mut groups: HashMap<String, Group> = HashMap::new();
    for (i, a) in albums.iter().enumerate() {
        for name in names(a) {
            let g = groups.entry(same(&name)).or_insert_with(|| Group {
                name,
                albums: Vec::new(),
            });
            if g.albums.last() != Some(&i) {
                g.albums.push(i);
            }
        }
    }
    let mut keyed: Vec<_> = groups.into_values().map(|g| (fold(&g.name), g)).collect();
    keyed.sort_by(|(a, x), (b, y)| natural_cmp(a, b).then_with(|| x.name.cmp(&y.name)));
    let mut groups: Vec<Group> = keyed.into_iter().map(|(_, g)| g).collect();
    if by_year {
        for g in &mut groups {
            g.albums
                .sort_by_key(|&i| albums[i].year.unwrap_or(u32::MAX));
        }
    }
    groups
}

impl Track {
    /// "FLAC", "DSD64"; chưa đọc thẻ thì theo đuôi file.
    pub fn format(&self) -> String {
        if let Some((mult, _)) = self.tags.dsd_rate.and_then(dsd_multiple) {
            return format!("DSD{mult}");
        }
        let ext = || self.path.extension().map(|e| e.to_string_lossy().into());
        let name: Option<String> = self.tags.codec.clone().or_else(ext);
        name.unwrap_or_default().to_uppercase()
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

    /// (đường dẫn, album, album artist, nghệ sĩ)
    fn tagged(rows: &[(&str, &str, &str, &str)]) -> Library {
        let root = RootRow {
            id: 1,
            path: PathBuf::from("D:\\Nhạc"),
            ..Default::default()
        };
        let list = |s: &str| -> Vec<String> {
            let parts = s.split(';').filter(|p| !p.is_empty());
            parts.map(Into::into).collect()
        };
        let row = |(i, r): (usize, &(&str, &str, &str, &str))| {
            let mut t = TrackRow {
                id: i as i64,
                root_id: 1,
                rel: r.0.into(),
                state: TagState::Read,
                ..Default::default()
            };
            t.tags.album = (!r.1.is_empty()).then(|| r.1.into());
            t.tags.album_artists = list(r.2);
            t.tags.artists = list(r.3);
            t
        };
        Library::build(vec![root], rows.iter().enumerate().map(row).collect())
    }
    fn albums(lib: &Library) -> Vec<(String, String, usize)> {
        let all = lib.albums.iter();
        all.map(|a| (a.title.clone(), a.artist(), a.tracks.len()))
            .collect()
    }
    fn album(title: &str, artist: &str, n: usize) -> (String, String, usize) {
        (title.into(), artist.into(), n)
    }

    #[test]
    fn discs_join_and_compilations_stay_whole() {
        let lib = tagged(&[
            ("Bộ\\CD1\\01.flac", "Ca khúc", "Khánh Ly", "Khánh Ly"),
            ("Bộ\\CD2\\01.flac", "ca khúc", "Khánh Ly", "Lệ Thu"),
            ("Bộ\\CD2\\02.flac", "Ca khúc", "", "Lệ Thu"),
            ("Tuyển\\1.mp3", "Tình ca", "", "A"),
            ("Tuyển\\2.mp3", "Tình ca", "", "B"),
            ("Riêng\\1.mp3", "Một mình", "", "P;Q"),
            ("Riêng\\2.mp3", "Một mình", "", "P;Q"),
        ]);
        assert_eq!(
            albums(&lib),
            [
                album("Ca khúc", "Khánh Ly", 3),
                album("Một mình", "P, Q", 2),
                album("Tình ca", VARIOUS, 2),
            ]
        );
        assert!(lib.albums[0].multi_disc && !lib.albums[2].multi_disc);
        // Nghệ sĩ theo album artist: ca sĩ từng bài của tuyển tập không thành mục riêng.
        let names: Vec<_> = lib.artists.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["Khánh Ly", VARIOUS, "P", "Q"]);
        assert_eq!(lib.genres[0].name, UNKNOWN_GENRE);
        for (i, &a) in lib.album_of.iter().enumerate() {
            assert!(lib.albums[a].tracks.contains(&i));
        }
    }

    /// `CD01`, `CD02` cùng tên album, không có album artist, ca sĩ khác nhau.
    #[test]
    fn numbered_disc_folders_make_one_two_disc_album() {
        let lib = tagged(&[
            ("CD01\\01.flac", "Tuyển tập", "", "Khánh Ly"),
            ("CD01\\02.flac", "Tuyển tập", "", "Lệ Thu"),
            ("CD02\\01.flac", "Tuyển tập", "", "Khánh Ly"),
        ]);
        assert_eq!(albums(&lib), [album("Tuyển tập", VARIOUS, 3)]);
        assert!(lib.albums[0].multi_disc);
        let discs: Vec<_> = lib.tracks.iter().map(|t| t.disc_no).collect();
        assert_eq!(discs, [Some(1), Some(1), Some(2)]);
    }

    #[test]
    fn twin_albums_show_where_they_are() {
        let lib = tagged(&[
            ("FLAC\\Ca khúc\\1.flac", "Ca khúc", "", "X"),
            ("DSD\\Ca khúc\\1.dsf", "Ca khúc", "", "X"),
            ("Khác\\1.dsf", "Ca khúc", "", "Y"),
        ]);
        let places: Vec<_> = lib.albums.iter().map(|a| a.place.as_deref()).collect();
        assert_eq!(
            places,
            [
                Some("D:\\…\\DSD\\Ca khúc"),
                Some("D:\\…\\FLAC\\Ca khúc"),
                None
            ]
        );
        assert_eq!(
            lib.albums[0].folder,
            PathBuf::from("D:\\Nhạc\\DSD\\Ca khúc")
        );

        let short = |p: &[&str]| short_places(&p.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert_eq!(short(&["D:\\A", "E:\\A"]), ["D:\\A", "E:\\A"]);
        assert_eq!(
            short(&["\\\\nas\\nhac\\x\\Ca", "D:\\x\\y\\Ca"]),
            ["\\\\nas\\nhac\\…\\Ca", "D:\\…\\Ca"]
        );
        assert_eq!(short(&["D:\\A", "D:\\A"]), ["D:\\A", "D:\\A"]);
    }

    #[test]
    fn same_title_is_split_by_folder_and_album_artist() {
        let lib = tagged(&[
            ("FLAC\\1.flac", "Ca khúc", "Khánh Ly", ""),
            ("DSD\\1.dsf", "Ca khúc", "Khánh Ly", ""),
            ("Chung\\1.mp3", "Greatest Hits", "ABBA", ""),
            ("Chung\\2.mp3", "Greatest Hits", "Queen", ""),
            ("Chung\\3.mp3", "Greatest Hits", "", "X"),
        ]);
        assert_eq!(lib.albums.len(), 5);
        assert_eq!(lib.albums[0].formats, ["DSF"]);
        assert_eq!(lib.albums[1].formats, ["FLAC"]);
        // Một nghệ sĩ gom cả hai bản.
        let g = lib.artists.iter().find(|g| g.name == "Khánh Ly");
        assert_eq!(g.map(|g| g.albums.len()), Some(2));
    }

    /// Thư mục thật của người dùng: 8 file DSF, chỉ bài 1 có thẻ, bài 2-4 đã đọc mà không có thẻ,
    /// bài 5-8 chưa tải về.
    #[test]
    fn half_downloaded_folder_is_one_album_of_unknown_artist() {
        let root = RootRow {
            id: 1,
            path: PathBuf::from("G:\\Nhạc"),
            ..Default::default()
        };
        let rel = |n: i64| format!("Chieu cuoi tuan (DSD-128)\\{n:02}. Bai {n}.dsf");
        let row = |n: i64| {
            let mut t = TrackRow {
                id: n,
                root_id: 1,
                rel: rel(n),
                cloud: n >= 5,
                state: if n >= 5 {
                    TagState::Pending
                } else {
                    TagState::Read
                },
                ..Default::default()
            };
            if n == 1 {
                t.tags.album = Some("Chiều Cuối Tuần".into());
                t.tags.artists = vec!["Khánh Ly".into()];
            }
            t
        };
        // Thứ tự trong dữ liệu không được ảnh hưởng thứ tự phát.
        let lib = Library::build(vec![root.clone()], (1..=8).rev().map(row).collect());
        assert_eq!(albums(&lib), [album("Chiều Cuối Tuần", UNKNOWN_ARTIST, 8)]);
        let names: Vec<_> = lib.artists.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, [UNKNOWN_ARTIST]);
        // Vẫn tìm được theo ca sĩ của đúng bài 1, và mọi bài theo tên album.
        assert_eq!(lib.find(&Query::new("khanh ly")), [0]);
        assert_eq!(lib.find(&Query::new("chieu cuoi tuan")).len(), 8);

        let all: Vec<PathBuf> = (1..=8).map(|n| root.path.join(rel(n))).collect();
        assert_eq!(lib.playable(0, None), Some((all.clone(), None)));
        assert_eq!(lib.playable(0, Some(5)), Some((all, Some(5))));
    }

    #[test]
    fn album_artist_is_inferred_only_when_every_track_has_one() {
        for (second, want) in [("X", "X"), ("Y", VARIOUS), ("", UNKNOWN_ARTIST)] {
            let lib = tagged(&[("a\\1.mp3", "A", "", "X"), ("a\\2.mp3", "A", "", second)]);
            assert_eq!(albums(&lib), [album("A", want, 2)]);
        }
        // Đã có hai ca sĩ khác nhau mà còn bài không rõ: vẫn là không rõ.
        let lib = tagged(&[
            ("a\\1.mp3", "A", "", "X"),
            ("a\\2.mp3", "A", "", "Y"),
            ("a\\3.mp3", "A", "", ""),
        ]);
        assert_eq!(albums(&lib), [album("A", UNKNOWN_ARTIST, 3)]);
    }

    #[test]
    fn album_belongs_to_the_shared_first_artist() {
        for (singers, want) in [
            (
                &["Dan Nguyen", "Dan Nguyen & Cat Lynh", "Dan Nguyen feat. X"][..],
                "Dan Nguyen",
            ),
            (&["Dan Nguyen & A", "dan nguyen Ft. B"], "Dan Nguyen"),
            (
                &["Dan Nguyen;Cat Lynh", "Dan Nguyen, X (feat. Y)"],
                "Dan Nguyen",
            ),
            (
                &["Simon & Garfunkel", "Simon & Garfunkel"],
                "Simon & Garfunkel",
            ),
            (
                &["Simon & Garfunkel feat. X", "Simon & Garfunkel"],
                "Simon & Garfunkel",
            ),
            (&["Dan Nguyen", "Dan Nguyen & X", "Cat Lynh"], VARIOUS),
            (&["Dan Nguyen & X", "Cat Lynh & X"], VARIOUS),
            (&["Dan", "Dan Nguyen"], VARIOUS),
            (&["Dan Nguyen", "Dan Nguyen & X", ""], UNKNOWN_ARTIST),
        ] {
            let paths: Vec<String> = (0..singers.len()).map(|i| format!("a\\{i}.mp3")).collect();
            let row = |(p, s): (&'static str, &&'static str)| (p, "A", "", *s);
            let paths = paths.into_iter().map(|p| &*p.leak());
            let rows: Vec<_> = paths.zip(singers).map(row).collect();
            let lib = tagged(&rows);
            assert_eq!(
                albums(&lib),
                [album("A", want, singers.len())],
                "{singers:?}"
            );
            // Tên ca sĩ của từng bài còn nguyên.
            for (t, s) in lib.tracks.iter().zip(singers) {
                assert_eq!(t.artist, s.replace(';', ", "));
            }
        }
    }

    #[test]
    fn albums_and_artists_sort_by_number_and_ignore_marks() {
        let lib = tagged(&[
            ("a\\1.mp3", "Tập 10", "", "Ca sĩ 10"),
            ("b\\1.mp3", "Tập 2", "", "Ca sĩ 2"),
            ("c\\1.mp3", "Đêm", "", "Ánh"),
            ("d\\1.mp3", "Em", "", "Bình"),
        ]);
        let titles: Vec<_> = lib.albums.iter().map(|a| a.title.as_str()).collect();
        assert_eq!(titles, ["Đêm", "Em", "Tập 2", "Tập 10"]);
        let names: Vec<_> = lib.artists.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["Ánh", "Bình", "Ca sĩ 2", "Ca sĩ 10"]);
    }

    #[test]
    fn untagged_tracks_follow_the_only_album_of_their_folder() {
        let lib = tagged(&[
            ("tm\\1.flac", "Ca khúc", "Khánh Ly", "Khánh Ly"),
            ("tm\\2.flac", "", "", ""),
        ]);
        assert_eq!(albums(&lib), [album("Ca khúc", "Khánh Ly", 2)]);
        assert_eq!(lib.find(&Query::new("ca khuc")).len(), 2);
        // Hai album khác nhau trong thư mục: không đoán.
        let lib = tagged(&[
            ("tm\\1.flac", "A", "", "x"),
            ("tm\\2.flac", "B", "", "x"),
            ("tm\\3.flac", "", "", "x"),
        ]);
        assert_eq!(lib.albums.len(), 3);
    }

    #[test]
    fn unreachable_tracks_are_dropped_before_counting_the_start() {
        let mut lib = build(&[
            "A\\01. a.dsf",
            "A\\02. b.dsf",
            "A\\03. c.dsf",
            "A\\04. d.dsf",
        ]);
        lib.tracks[0].missing = true;
        lib.tracks[2].missing = true;
        let names = |p: Vec<PathBuf>| -> Vec<String> {
            let name = |p: &PathBuf| split_rel(&p.to_string_lossy()).1.to_string();
            p.iter().map(name).collect()
        };
        let (paths, start) = lib.playable(0, Some(3)).expect("phát được");
        assert_eq!(names(paths), ["02. b.dsf", "04. d.dsf"]);
        assert_eq!(start, Some(1));
        assert_eq!(lib.playable(0, Some(2)), None, "bài được nhấp đã mất");
        assert_eq!(lib.playable(0, None).map(|p| p.1), Some(None));
        lib.tracks.iter_mut().for_each(|t| t.missing = true);
        assert_eq!(lib.playable(0, None), None);
    }

    #[test]
    fn search_covers_names_artists_album_and_file() {
        let lib = tagged(&[
            (
                "x\\dem-01.flac",
                "Đêm thấy ta",
                "Trịnh Công Sơn",
                "Khánh Ly",
            ),
            ("y\\2.flac", "Khác", "", "Lệ Thu"),
        ]);
        for q in ["trinh cong son", "khanh ly", "dem thay", "đem-01", "SƠN ly"] {
            assert_eq!(lib.find(&Query::new(q)), [0], "{q}");
        }
        assert_eq!(lib.find(&Query::new("")).len(), 2);
        assert_eq!(lib.find(&Query::new("trinh thu")), [] as [usize; 0]);
    }
}

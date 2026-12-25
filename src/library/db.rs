//! `library.db`: chỉ lưu dữ kiện đọc từ file. Album, tên suy từ tên file... tính ở `model.rs`.
//! Chỉ luồng thư viện dùng module này.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};

use super::drive::DriveKind;
use super::tags::{READER_VERSION, ReadTags, Tags};
use super::walk::FileMeta;

/// Mỗi mục nâng schema lên một phiên bản; số phiên bản là `PRAGMA user_version`. Mục đã phát
/// hành thì không sửa, chỉ thêm mục mới.
const MIGRATIONS: &[&str] = &["
CREATE TABLE roots(
  id INTEGER PRIMARY KEY,
  path TEXT NOT NULL UNIQUE,
  kind INTEGER NOT NULL,
  volume_serial INTEGER,
  no_tags INTEGER NOT NULL DEFAULT 0,
  online INTEGER NOT NULL DEFAULT 1,
  last_scan INTEGER);
CREATE TABLE tracks(
  id INTEGER PRIMARY KEY,
  root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
  rel_path TEXT NOT NULL,
  size INTEGER NOT NULL,
  mtime INTEGER NOT NULL,
  state INTEGER NOT NULL,
  cloud INTEGER NOT NULL DEFAULT 0,
  missing INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  reader_version INTEGER NOT NULL DEFAULT 0,
  title TEXT, artists TEXT, album TEXT, album_artists TEXT, genres TEXT,
  track_no INTEGER, disc_no INTEGER, year INTEGER,
  compilation INTEGER NOT NULL DEFAULT 0,
  duration_ms INTEGER, codec TEXT, sample_rate INTEGER, bits INTEGER,
  channels INTEGER, dsd_rate INTEGER,
  added_at INTEGER NOT NULL,
  UNIQUE(root_id, rel_path));
CREATE TABLE covers(
  album_key TEXT PRIMARY KEY,
  source_sig TEXT NOT NULL,
  file TEXT);
"];

/// Đã đọc thẻ của file tới đâu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TagState {
    /// Chưa đọc: mới thấy, chưa tải về, hoặc thư mục đặt "Không đọc thẻ".
    #[default]
    Pending,
    Read,
    /// Đã đọc nhưng file có phần hỏng.
    Damaged,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RootRow {
    pub id: i64,
    pub path: PathBuf,
    pub kind: DriveKind,
    /// Số sê-ri ổ khi thêm thư mục. Ổ ảo thì không có.
    pub serial: Option<u32>,
    /// "Không đọc thẻ": không mở file nào khi quét.
    pub no_tags: bool,
    pub online: bool,
    pub last_scan: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackRow {
    pub id: i64,
    pub root_id: i64,
    pub rel: String,
    pub size: u64,
    pub mtime: i64,
    pub state: TagState,
    pub cloud: bool,
    pub missing: bool,
    pub error: Option<String>,
    pub reader_version: i64,
    pub tags: Tags,
}

/// Bìa của một album.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoverRow {
    pub sig: String,
    /// Tên trong `covers/`; `None`: album không có bìa.
    pub file: Option<String>,
}

#[derive(Debug)]
pub enum OpenError {
    Corrupt,
    /// Do bản TMedia mới hơn tạo.
    Newer(i64),
    Other(String),
}

/// File dữ liệu hỏng (khác với đang bị khoá, hết đĩa...).
pub fn is_corrupt(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

impl From<rusqlite::Error> for OpenError {
    fn from(e: rusqlite::Error) -> Self {
        if is_corrupt(&e) {
            OpenError::Corrupt
        } else {
            OpenError::Other(e.to_string())
        }
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Đổi tên file dữ liệu hỏng để giữ lại, trả tên mới. Nhật ký phải đi trước: để sót lại thì
/// SQLite sẽ áp nó lên file mới.
fn quarantine(path: &Path, stamp: u64) -> io::Result<PathBuf> {
    let kept = (0..100)
        .map(|i| match i {
            0 => with_suffix(path, &format!(".hong-{stamp}")),
            _ => with_suffix(path, &format!(".hong-{stamp}-{i}")),
        })
        .find(|p| !p.exists())
        .ok_or_else(|| io::Error::other("quá nhiều bản hỏng cùng tên"))?;
    for side in ["-journal", "-wal", "-shm"] {
        let from = with_suffix(path, side);
        if from.exists() {
            fs::rename(from, with_suffix(&kept, side))?;
        }
    }
    fs::rename(path, &kept)?;
    Ok(kept)
}

pub struct Db {
    conn: Connection,
}

/// Kết quả mở: `kept` là bản hỏng đã giữ lại, `fresh` là file vừa được tạo.
pub struct Opened {
    pub db: Db,
    pub fresh: bool,
    pub kept: Option<PathBuf>,
}

impl Db {
    /// Mở hoặc tạo mới. File hỏng thì giữ sang tên khác rồi tạo file mới.
    pub fn open_or_recover(path: &Path, stamp: u64) -> Result<Opened, String> {
        let kept = match Self::open(path) {
            Ok((db, fresh)) => {
                return Ok(Opened {
                    db,
                    fresh,
                    kept: None,
                });
            }
            Err(OpenError::Corrupt) => quarantine(path, stamp)
                .map_err(|e| format!("file dữ liệu hỏng và không đổi tên được: {e}"))?,
            Err(OpenError::Newer(v)) => {
                return Err(format!("dữ liệu do bản TMedia mới hơn tạo (phiên bản {v})"));
            }
            Err(OpenError::Other(e)) => return Err(e),
        };
        match Self::open(path) {
            Ok((db, fresh)) => Ok(Opened {
                db,
                fresh,
                kept: Some(kept),
            }),
            Err(_) => Err("không tạo lại được file dữ liệu".into()),
        }
    }

    /// `bool`: file vừa được tạo.
    pub fn open(path: &Path) -> Result<(Self, bool), OpenError> {
        Self::open_with(path, MIGRATIONS)
    }

    fn open_with(path: &Path, migrations: &[&str]) -> Result<(Self, bool), OpenError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
        let mut conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(Duration::from_secs(3))?;
        let mut version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let latest = migrations.len() as i64;
        if version > latest {
            return Err(OpenError::Newer(version));
        }
        let check: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(OpenError::Corrupt);
        }
        let fresh = version == 0;
        if version > 0 && version < latest {
            let backup = with_suffix(path, &format!(".v{version}.bak"));
            fs::copy(path, backup)
                .map_err(|e| OpenError::Other(format!("không sao lưu được trước khi nâng: {e}")))?;
        }
        for sql in &migrations[version.max(0) as usize..] {
            version += 1;
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;
        }
        conn.pragma_update(None, "foreign_keys", true)?;
        Ok((Self { conn }, fresh))
    }

    pub fn roots(&self) -> rusqlite::Result<Vec<RootRow>> {
        let mut st = self.conn.prepare(
            "SELECT id, path, kind, volume_serial, no_tags, online, last_scan
             FROM roots ORDER BY id",
        )?;
        st.query_map([], |r| {
            Ok(RootRow {
                id: r.get(0)?,
                path: PathBuf::from(r.get::<_, String>(1)?),
                kind: DriveKind::from_db(r.get(2)?),
                serial: r.get(3)?,
                no_tags: r.get(4)?,
                online: r.get(5)?,
                last_scan: r.get(6)?,
            })
        })?
        .collect()
    }

    pub fn root(&self, id: i64) -> rusqlite::Result<Option<RootRow>> {
        Ok(self.roots()?.into_iter().find(|r| r.id == id))
    }

    pub fn add_root(
        &self,
        path: &str,
        kind: DriveKind,
        serial: Option<u32>,
        no_tags: bool,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO roots(path, kind, volume_serial, no_tags) VALUES(?1, ?2, ?3, ?4)",
            params![path, kind.to_db(), serial, no_tags],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn remove_root(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM roots WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Chuyển mọi bài của các gốc `inside` (nằm trong `path`) sang một gốc mới, giữ nguyên thẻ và
    /// ID. Một transaction: hỏng giữa chừng thì như chưa làm gì.
    pub fn merge_roots(
        &mut self,
        path: &str,
        kind: DriveKind,
        inside: &[RootRow],
    ) -> rusqlite::Result<i64> {
        // Chỉ nhận số sê-ri khi mọi gốc cũ cùng một ổ; khác nhau thì để lần quét tự học.
        let first = inside.first().and_then(|r| r.serial);
        let serial = first.filter(|_| inside.iter().all(|r| r.serial == first));
        let serial = serial.filter(|_| kind != DriveKind::Virtual);
        let no_tags = kind == DriveKind::Virtual || inside.iter().any(|r| r.no_tags);
        let depth = Path::new(path).components().count();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO roots(path, kind, volume_serial, no_tags) VALUES(?1, ?2, ?3, ?4)",
            params![path, kind.to_db(), serial, no_tags],
        )?;
        let id = tx.last_insert_rowid();
        for r in inside {
            let mut prefix: PathBuf = r.path.components().skip(depth).collect();
            prefix.push("");
            tx.execute(
                "UPDATE tracks SET root_id = ?2, rel_path = ?3 || rel_path WHERE root_id = ?1",
                params![r.id, id, prefix.to_string_lossy()],
            )?;
            tx.execute("DELETE FROM roots WHERE id = ?1", [r.id])?;
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn set_no_tags(&self, id: i64, on: bool) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE roots SET no_tags = ?2 WHERE id = ?1",
            params![id, on],
        )?;
        Ok(())
    }

    /// Nhận ra ổ thật hoặc ổ mạng: ghi lại, giữ nguyên lựa chọn "Không đọc thẻ".
    pub fn set_drive(&self, id: i64, kind: DriveKind, serial: Option<u32>) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE roots SET kind = ?2, volume_serial = ?3 WHERE id = ?1",
            params![id, kind.to_db(), serial],
        )?;
        Ok(())
    }

    /// Ổ của thư mục hoá ra là ổ ảo: từ nay không tin số sê-ri, và không đọc thẻ.
    pub fn set_virtual(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE roots SET kind = ?2, volume_serial = NULL, no_tags = 1 WHERE id = ?1",
            params![id, DriveKind::Virtual.to_db()],
        )?;
        Ok(())
    }

    /// Không tới được thư mục gốc: giữ mọi bài, chỉ đánh dấu.
    pub fn root_offline(&mut self, id: i64) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("UPDATE roots SET online = 0 WHERE id = ?1", [id])?;
        tx.execute("UPDATE tracks SET missing = 1 WHERE root_id = ?1", [id])?;
        tx.commit()
    }

    pub fn root_scanned(&self, id: i64, now: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE roots SET online = 1, last_scan = ?2 WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// Mọi bài, hoặc chỉ của một thư mục gốc.
    pub fn tracks(&self, root: Option<i64>) -> rusqlite::Result<Vec<TrackRow>> {
        let mut st = self.conn.prepare(
            "SELECT id, root_id, rel_path, size, mtime, state, cloud, missing, error,
                    reader_version, title, artists, album, album_artists, genres, track_no,
                    disc_no, year, compilation, duration_ms, codec, sample_rate, bits, channels,
                    dsd_rate
             FROM tracks WHERE ?1 IS NULL OR root_id = ?1",
        )?;
        st.query_map([root], track_row)?.collect()
    }

    /// Ghi một lô vào một transaction.
    pub fn apply(&mut self, changes: &[Change], now: i64) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        for c in changes {
            match c {
                Change::Seen { root, file, keep } => {
                    tx.prepare(
                        "INSERT INTO tracks(root_id, rel_path, size, mtime, cloud, state, added_at)
                         VALUES(?1, ?2, ?3, ?4, ?5, 1, ?6)
                         ON CONFLICT(root_id, rel_path) DO UPDATE SET
                           size = excluded.size, mtime = excluded.mtime, cloud = excluded.cloud,
                           state = 1, missing = 0, error = NULL, reader_version = 0",
                    )?
                    .execute(params![
                        root,
                        file.rel,
                        file.size as i64,
                        file.mtime,
                        file.cloud_only(),
                        now
                    ])?;
                    if !keep {
                        tx.prepare(
                            "UPDATE tracks SET title = NULL, artists = NULL, album = NULL, album_artists = NULL,
                           genres = NULL, track_no = NULL, disc_no = NULL, year = NULL,
                           compilation = 0, duration_ms = NULL, codec = NULL, sample_rate = NULL,
                           bits = NULL, channels = NULL, dsd_rate = NULL
                             WHERE root_id = ?1 AND rel_path = ?2",
                        )?
                        .execute(params![root, file.rel])?;
                    }
                }
                Change::Flags { id, cloud, missing } => {
                    tx.prepare("UPDATE tracks SET cloud = ?2, missing = ?3 WHERE id = ?1")?
                        .execute(params![id, cloud, missing])?;
                }
                Change::Rename { id, rel } => {
                    tx.prepare("UPDATE tracks SET rel_path = ?2 WHERE id = ?1")?
                        .execute(params![id, rel])?;
                }
                Change::Remove(id) => {
                    tx.prepare("DELETE FROM tracks WHERE id = ?1")?
                        .execute([id])?;
                }
                Change::Tags { id, read } => write_tags(&tx, *id, read)?,
                Change::ReadFailed { id, error } => {
                    tx.prepare("UPDATE tracks SET error = ?2 WHERE id = ?1")?
                        .execute(params![id, error])?;
                }
            }
        }
        tx.commit()
    }

    pub fn covers(&self) -> rusqlite::Result<HashMap<String, CoverRow>> {
        let mut st = self
            .conn
            .prepare("SELECT album_key, source_sig, file FROM covers")?;
        st.query_map([], |r| {
            let row = CoverRow {
                sig: r.get(1)?,
                file: r.get(2)?,
            };
            Ok((r.get(0)?, row))
        })?
        .collect()
    }

    pub fn set_cover(&self, key: &str, row: &CoverRow) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO covers(album_key, source_sig, file) VALUES(?1, ?2, ?3)",
            params![key, row.sig, row.file],
        )?;
        Ok(())
    }

    pub fn remove_covers(&mut self, keys: &[&String]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        for key in keys {
            tx.execute("DELETE FROM covers WHERE album_key = ?1", [key])?;
        }
        tx.commit()
    }

    pub fn track(&self, id: i64) -> rusqlite::Result<Option<TrackRow>> {
        let root: Option<i64> = self
            .conn
            .query_row("SELECT root_id FROM tracks WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(root) = root else { return Ok(None) };
        Ok(self.tracks(Some(root))?.into_iter().find(|t| t.id == id))
    }
}

#[derive(Clone, Debug)]
pub enum Change {
    /// File mới, hoặc nội dung đã đổi: chờ đọc lại. `keep`: giữ thẻ cũ tới khi đọc xong; không
    /// giữ thì về tên file (khi không được phép đọc file).
    Seen {
        root: i64,
        file: FileMeta,
        keep: bool,
    },
    /// Cùng một file, tên chỉ khác chữ hoa/thường. Phải đứng trước mọi thay đổi khác của bài.
    Rename {
        id: i64,
        rel: String,
    },
    /// Gỡ bài khỏi thư viện. Không đụng tới file nhạc.
    Remove(i64),
    Flags {
        id: i64,
        cloud: bool,
        missing: bool,
    },
    Tags {
        id: i64,
        read: ReadTags,
    },
    /// Đĩa hoặc mạng lỗi: vẫn là chưa đọc, lần quét sau thử lại.
    ReadFailed {
        id: i64,
        error: String,
    },
}

fn write_tags(conn: &Connection, id: i64, read: &ReadTags) -> rusqlite::Result<()> {
    let t = &read.tags;
    let json = |v: &Vec<String>| {
        (!v.is_empty())
            .then(|| serde_json::to_string(v).ok())
            .flatten()
    };
    conn.prepare(
        "UPDATE tracks SET state = ?2, error = ?3, reader_version = ?4, cloud = 0,
           title = ?5, artists = ?6, album = ?7, album_artists = ?8, genres = ?9, track_no = ?10,
           disc_no = ?11, year = ?12, compilation = ?13, duration_ms = ?14, codec = ?15,
           sample_rate = ?16, bits = ?17, channels = ?18, dsd_rate = ?19
         WHERE id = ?1",
    )?
    .execute(params![
        id,
        if read.problem.is_some() { 2 } else { 0 },
        read.problem,
        READER_VERSION,
        t.title,
        json(&t.artists),
        t.album,
        json(&t.album_artists),
        json(&t.genres),
        t.track_no,
        t.disc_no,
        t.year,
        t.compilation,
        t.duration_ms.map(|d| d.min(i64::MAX as u64) as i64),
        t.codec,
        t.sample_rate,
        t.bits,
        t.channels,
        t.dsd_rate,
    ])?;
    Ok(())
}

fn track_row(r: &Row) -> rusqlite::Result<TrackRow> {
    let list = |i: usize| -> rusqlite::Result<Vec<String>> {
        let s: Option<String> = r.get(i)?;
        Ok(s.and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default())
    };
    Ok(TrackRow {
        id: r.get(0)?,
        root_id: r.get(1)?,
        rel: r.get(2)?,
        size: r.get::<_, i64>(3)?.max(0) as u64,
        mtime: r.get(4)?,
        state: match r.get::<_, i64>(5)? {
            0 => TagState::Read,
            2 => TagState::Damaged,
            _ => TagState::Pending,
        },
        cloud: r.get(6)?,
        missing: r.get(7)?,
        error: r.get(8)?,
        reader_version: r.get(9)?,
        tags: Tags {
            title: r.get(10)?,
            artists: list(11)?,
            album: r.get(12)?,
            album_artists: list(13)?,
            genres: list(14)?,
            track_no: r.get(15)?,
            disc_no: r.get(16)?,
            year: r.get(17)?,
            compilation: r.get(18)?,
            duration_ms: r.get::<_, Option<i64>>(19)?.map(|d| d.max(0) as u64),
            codec: r.get(20)?,
            sample_rate: r.get(21)?,
            bits: r.get(22)?,
            channels: r.get(23)?,
            dsd_rate: r.get(24)?,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(root: i64, rel: &str) -> Change {
        Change::Seen {
            keep: false,
            root,
            file: FileMeta {
                rel: rel.into(),
                size: 10,
                mtime: 5,
                attributes: 0x20,
            },
        }
    }

    fn sample(path: &Path) -> (Db, i64) {
        let (mut db, fresh) = Db::open(path).expect("mở");
        assert!(fresh);
        let root = db
            .add_root("D:\\Nhạc", DriveKind::Local, Some(0xBEAD_A7B9), false)
            .expect("root");
        db.apply(&[seen(root, "Trịnh\\1.flac"), seen(root, "2.flac")], 9)
            .expect("ghi");
        (db, root)
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .expect("đọc thư mục")
            .map(|e| e.expect("mục").file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn round_trip_and_changed_file_drops_old_tags() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("library.db");
        let (mut db, root) = sample(&path);
        let id = db.tracks(Some(root)).expect("bài")[0].id;
        let tags = Tags {
            title: Some("Diễm Xưa".into()),
            artists: vec!["Khánh Ly".into(), "A;B".into()],
            compilation: true,
            duration_ms: Some(1234),
            dsd_rate: Some(2_822_400),
            ..Default::default()
        };
        let read = ReadTags {
            tags: tags.clone(),
            problem: None,
        };
        db.apply(&[Change::Tags { id, read }], 9).expect("ghi");
        drop(db);

        let (mut db, fresh) = Db::open(&path).expect("mở lại");
        assert!(!fresh);
        let t = db.track(id).expect("đọc").expect("có bài");
        assert_eq!((t.tags, t.state), (tags, TagState::Read));
        assert_eq!(t.reader_version, READER_VERSION);
        assert_eq!(db.roots().expect("gốc")[0].serial, Some(0xBEAD_A7B9));

        let rel = t.rel.clone();
        db.apply(&[seen(root, &rel)], 9).expect("ghi");
        let t = db.track(id).expect("đọc").expect("vẫn cùng id");
        assert_eq!((t.tags, t.state), (Tags::default(), TagState::Pending));

        db.root_offline(root).expect("ghi");
        assert!(db.tracks(None).expect("bài").iter().all(|t| t.missing));
        assert!(!db.roots().expect("gốc")[0].online);
        db.remove_root(root).expect("gỡ");
        assert_eq!(db.tracks(None).expect("bài"), []);
    }

    #[test]
    fn migration_keeps_data_and_a_backup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("library.db");
        drop(sample(&path));
        let v2 = [MIGRATIONS[0], "ALTER TABLE tracks ADD COLUMN thu TEXT"];
        let (db, fresh) = Db::open_with(&path, &v2).expect("nâng");
        assert!(!fresh);
        assert_eq!(db.tracks(None).expect("bài").len(), 2);
        drop(db);
        let old = tmp.path().join("library.db.v1.bak");
        assert!(old.is_file() && Db::open(&old).is_ok());

        // Bản cũ gặp dữ liệu mới hơn: không đụng tới file.
        let before = fs::read(&path).expect("đọc");
        assert!(matches!(Db::open(&path), Err(OpenError::Newer(2))));
        assert!(Db::open_or_recover(&path, 1).is_err());
        assert_eq!(fs::read(&path).expect("đọc"), before);

        // Nâng hỏng giữa chừng: giữ nguyên phiên bản cũ.
        let bad = [MIGRATIONS[0], v2[1], "CREATE TABLE moi(x); LỖI"];
        assert!(Db::open_with(&path, &bad).is_err());
        assert!(Db::open_with(&path, &v2).is_ok());
    }

    #[test]
    fn damaged_file_is_kept_and_replaced() {
        for cut in [false, true] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let path = tmp.path().join("library.db");
            let bad = if cut {
                drop(sample(&path));
                let mut b = fs::read(&path).expect("đọc");
                b.truncate(b.len() / 2);
                b
            } else {
                b"day khong phai sqlite ".repeat(300)
            };
            fs::write(&path, &bad).expect("ghi");
            fs::write(tmp.path().join("library.db-journal"), b"cu").expect("ghi");
            let o = Db::open_or_recover(&path, 77).expect("tạo mới");
            assert!(o.fresh, "cắt cụt: {cut}");
            assert_eq!(o.db.tracks(None).expect("bài"), []);
            let kept = o.kept.expect("có giữ bản cũ");
            assert_eq!(fs::read(&kept).expect("đọc bản cũ"), bad);
            drop(o.db);
            let left = files(tmp.path());
            assert!(
                !left.contains(&"library.db-journal".to_string()),
                "{left:?}"
            );
        }
    }

    #[test]
    fn locked_file_is_not_treated_as_damaged() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("library.db");
        let (db, _) = sample(&path);
        db.conn.execute_batch("BEGIN EXCLUSIVE").expect("khoá");
        assert!(Db::open_or_recover(&path, 1).is_err());
        db.conn.execute_batch("ROLLBACK").expect("mở khoá");
        assert_eq!(files(tmp.path()), ["library.db"]);
        assert_eq!(
            Db::open(&path)
                .expect("mở")
                .0
                .tracks(None)
                .expect("bài")
                .len(),
            2
        );
    }
}

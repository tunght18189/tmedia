//! `settings.json`: mọi trường có giá trị mặc định để file cũ/thiếu trường vẫn đọc được.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::engine::output::{DeviceInfo, match_name};
use crate::engine::player::OutputConfig;
use crate::store::{self, with_suffix};

/// Các mức DSD chọn được cho DoP.
pub const DOP_LEVELS: [u32; 3] = [64, 128, 256];

/// Cấu hình đầu ra nhớ theo từng thiết bị. Mặc định an toàn: Shared, DoP tắt, chưa xác nhận.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceProfile {
    pub id: String,
    /// Để tìm lại khi ID đổi (vd. cắm sang cổng USB khác).
    pub name: String,
    pub exclusive: bool,
    pub dop: bool,
    /// Mức DSD cao nhất gửi qua DoP: 64, 128, 256.
    pub dop_max: u32,
    /// Mức cao nhất người dùng đã nghe thử và xác nhận. 0: chưa.
    pub dop_confirmed: u32,
}

impl Default for DeviceProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            exclusive: false,
            dop: false,
            dop_max: DOP_LEVELS[0],
            dop_confirmed: 0,
        }
    }
}

impl DeviceProfile {
    /// Mức đang chọn đã được nghe thử chưa.
    pub fn dop_allowed(&self) -> bool {
        DOP_LEVELS.contains(&self.dop_max) && self.dop_max <= self.dop_confirmed
    }

    /// Tắt Exclusive thì DoP cũng tắt.
    pub fn set_exclusive(&mut self, on: bool) {
        self.exclusive = on;
        self.dop &= on;
    }

    /// Bật DoP kéo theo Exclusive; mức chưa xác nhận thì không bật được.
    pub fn set_dop(&mut self, on: bool) {
        self.dop = on && self.dop_allowed();
        self.exclusive |= self.dop;
    }

    /// Mức chưa xác nhận thì DoP tắt tới khi thử lại.
    pub fn set_dop_max(&mut self, level: u32) {
        self.dop_max = level;
        self.dop &= self.dop_allowed();
    }

    pub fn confirm(&mut self, level: u32) {
        self.dop_confirmed = self.dop_confirmed.max(level);
    }

    /// Nghe thử không đạt: mức này trở lên không còn được coi là đã xác nhận.
    pub fn reject(&mut self, level: u32) {
        let below = DOP_LEVELS.into_iter().filter(|l| *l < level).max();
        self.dop_confirmed = self.dop_confirmed.min(below.unwrap_or(0));
        self.dop &= self.dop_allowed();
    }

    /// Cấu hình gửi player. Kiểm lại điều kiện để file cài đặt bị sửa tay cũng không bật được
    /// DoP chưa xác nhận.
    pub fn config(&self) -> OutputConfig {
        OutputConfig {
            exclusive: self.exclusive,
            dop_max: (self.exclusive && self.dop && self.dop_allowed()).then_some(self.dop_max),
        }
    }
}

/// Bản sao danh sách thư mục của thư viện, để dựng lại khi `library.db` hỏng hoặc mất.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryFolder {
    pub path: PathBuf,
    pub no_tags: bool,
}

/// Chỗ và bề rộng của mini player. Chiều cao luôn theo nội dung nên không lưu.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MiniPlace {
    /// Góc trên trái, tính bằng pixel thật của Windows. `None`: chưa kéo đi đâu.
    pub pos: Option<[i32; 2]>,
    /// Tính bằng điểm, như kích thước cửa sổ lớn.
    pub width: f32,
}

impl Default for MiniPlace {
    fn default() -> Self {
        Self {
            pos: None,
            width: 400.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Kích thước thường của cửa sổ lớn: không ghi khi phóng to hay đang ở mini player.
    pub window_width: f32,
    pub window_height: f32,
    /// Vị trí thanh âm lượng 0..=1 (chưa qua đường cong).
    pub volume: f32,
    /// Thiết bị người dùng chọn. Cả hai `None`: mặc định của Windows (hoặc chưa từng chọn).
    pub output_device_id: Option<String>,
    /// Tên thiết bị, để tìm lại khi ID đổi (vd. cắm sang cổng USB khác).
    pub output_device_name: Option<String>,
    pub device_profiles: Vec<DeviceProfile>,
    pub library_folders: Vec<LibraryFolder>,
    /// Xem album dạng danh sách chữ thay vì lưới bìa.
    pub library_as_list: bool,
    pub mini: MiniPlace,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            window_width: 1100.0,
            window_height: 700.0,
            volume: 0.5,
            output_device_id: None,
            output_device_name: None,
            device_profiles: Vec::new(),
            library_folders: Vec::new(),
            library_as_list: false,
            mini: MiniPlace::default(),
        }
    }
}

impl Settings {
    /// Hồ sơ của thiết bị theo ID; chưa có thì mặc định.
    pub fn profile(&self, id: &str) -> DeviceProfile {
        self.device_profiles
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .unwrap_or_default()
    }

    /// Sửa hồ sơ của thiết bị, tạo mới nếu chưa có.
    pub fn edit_profile(&mut self, id: &str, name: &str, f: impl FnOnce(&mut DeviceProfile)) {
        if let Some(p) = self.device_profiles.iter_mut().find(|p| p.id == id) {
            p.name = name.into();
            return f(p);
        }
        let mut p = DeviceProfile {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        };
        f(&mut p);
        self.device_profiles.push(p);
    }

    /// Thiết bị có ID chưa gặp: nhận lại hồ sơ cũ cùng tên. Chỉ khi chắc chắn là một thiết bị:
    /// tên (bỏ số thứ tự của Windows) không trùng ở cả hai phía và ID cũ không còn trong danh sách. Trả true nếu có đổi.
    pub fn adopt_profile(&mut self, dev: &DeviceInfo, list: &[DeviceInfo]) -> bool {
        let name = match_name(&dev.name);
        if self.device_profiles.iter().any(|p| p.id == dev.id)
            || list.iter().filter(|d| match_name(&d.name) == name).count() > 1
        {
            return false;
        }
        let mut same: Vec<&mut DeviceProfile> = self
            .device_profiles
            .iter_mut()
            .filter(|p| match_name(&p.name) == name)
            .collect();
        match same.as_mut_slice() {
            [p] if !list.iter().any(|d| d.id == p.id) => {
                p.id = dev.id.clone();
                p.name = dev.name.clone();
                true
            }
            _ => false,
        }
    }

    /// Đọc cài đặt. Không có file thì dùng mặc định.
    /// JSON hỏng thì đổi tên thành `settings.json.bak` và dùng mặc định.
    /// `Err`: file có đó mà không đọc được. Đừng ghi đè nó: trong đó có mức DoP đã xác nhận.
    pub fn load(path: &Path) -> io::Result<Self> {
        let Some(bytes) = store::read(path)? else {
            return Ok(Self::default());
        };
        Ok(serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            let _ = fs::rename(path, with_suffix(path, ".bak"));
            Self::default()
        }))
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        store::write_atomic(path, &serde_json::to_vec_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = Settings::load(&dir.path().join("settings.json")).expect("đọc");
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn missing_fields_use_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        fs::write(&p, r#"{ "window_width": 800.0, "truong_la": 1 }"#).expect("write");
        let s = Settings::load(&p).expect("đọc");
        assert_eq!(s.window_width, 800.0);
        assert_eq!(s.window_height, Settings::default().window_height);
    }

    #[test]
    fn old_file_gets_default_volume_and_device() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        fs::write(&p, r#"{ "window_width": 900.0, "window_height": 600.0 }"#).expect("write");
        let s = Settings::load(&p).expect("đọc");
        assert_eq!(s.volume, 0.5, "lần chạy đầu: 50%");
        assert_eq!(s.output_device_id, None);
        assert_eq!(s.output_device_name, None);
        assert_eq!(s.profile("x").config(), OutputConfig::default());
    }

    fn dev(id: &str, name: &str) -> DeviceInfo {
        DeviceInfo {
            id: id.into(),
            name: name.into(),
            is_default: false,
        }
    }

    #[test]
    fn dop_needs_confirmation_at_the_chosen_level() {
        let mut p = DeviceProfile::default();
        p.set_dop(true);
        assert_eq!(p.config(), OutputConfig::default());
        p.confirm(128);
        p.set_dop_max(128);
        assert!(!p.dop, "xác nhận chỉ cho phép, không tự bật");
        p.set_dop(true);
        assert!(p.exclusive, "DoP kéo theo Exclusive");
        assert_eq!(p.config().dop_max, Some(128));
        p.set_dop_max(64);
        assert_eq!(p.config().dop_max, Some(64));
        p.set_dop_max(256);
        assert_eq!((p.dop, p.config().dop_max), (false, None));
        p.set_dop_max(128);
        assert!(!p.dop, "phải tự bật lại");
        p.set_dop(true);
        p.set_exclusive(false);
        assert_eq!(p.config(), OutputConfig::default());
    }

    #[test]
    fn failed_test_revokes_confirmation() {
        let mut p = DeviceProfile::default();
        p.confirm(256);
        p.set_dop_max(128);
        p.set_dop(true);
        p.reject(128);
        assert_eq!((p.dop, p.dop_confirmed), (false, 64));
        p.reject(64);
        assert_eq!(p.dop_confirmed, 0);
        p.reject(256);
        assert_eq!(p.dop_confirmed, 0);
    }

    #[test]
    fn hand_edited_file_cannot_enable_unconfirmed_dop() {
        for json in [
            r#"{"exclusive":true,"dop":true,"dop_max":256,"dop_confirmed":128}"#,
            r#"{"exclusive":true,"dop":true}"#,
            r#"{"exclusive":false,"dop":true,"dop_max":64,"dop_confirmed":64}"#,
            r#"{"exclusive":true,"dop":true,"dop_max":0}"#,
        ] {
            let p: DeviceProfile = serde_json::from_str(json).expect("json");
            assert_eq!(p.config().dop_max, None, "{json}");
        }
    }

    #[test]
    fn profile_follows_device_to_new_port_only_when_unambiguous() {
        let base = || {
            let mut s = Settings::default();
            s.edit_profile("cu", "DAC", |p| p.set_exclusive(true));
            s
        };
        let moved = dev("moi", "DAC");
        let mut s = base();
        assert!(s.adopt_profile(&moved, &[moved.clone(), dev("x", "Loa")]));
        assert!(s.profile("moi").exclusive);
        assert_eq!(s.device_profiles.len(), 1);
        assert!(!s.adopt_profile(&moved, std::slice::from_ref(&moved)));

        // Hai thiết bị cùng tên đang cắm, hoặc thiết bị cũ vẫn còn: không đoán.
        for other in ["y", "cu"] {
            let mut s = base();
            assert!(!s.adopt_profile(&moved, &[moved.clone(), dev(other, "DAC")]));
            assert_eq!(s.profile("moi").config(), OutputConfig::default());
        }
        // Hai hồ sơ cùng tên.
        let mut s = base();
        s.edit_profile("cu-2", "DAC", |_| {});
        assert!(!s.adopt_profile(&moved, std::slice::from_ref(&moved)));
    }

    #[test]
    fn profile_survives_windows_port_number() {
        let (plain, numbered) = ("Headphones (HiBy FC4)", "Headphones (2- HiBy FC4)");
        let saved = |name| {
            let mut s = Settings::default();
            s.edit_profile("cu", name, |p| {
                p.confirm(128);
                p.set_dop(true);
            });
            s
        };
        for (old, new) in [(plain, numbered), (numbered, plain)] {
            let mut s = saved(old);
            let d = dev("moi", new);
            assert!(s.adopt_profile(&d, std::slice::from_ref(&d)));
            assert_eq!(s.profile("moi").config().dop_max, Some(64));
            assert_eq!(s.profile("moi").name, new);
        }
        // Hai DAC cùng loại đang cắm: không cái nào được nhận DoP của cái cũ.
        let mut s = saved(plain);
        let list = [dev("a", plain), dev("b", numbered)];
        for d in &list {
            assert!(!s.adopt_profile(d, &list));
            assert_eq!(s.profile(&d.id).config(), OutputConfig::default());
        }
        // Hai hồ sơ trùng tên sau khi bỏ số.
        s.edit_profile("cu-2", numbered, |_| {});
        assert!(!s.adopt_profile(&list[0], &list[..1]));
    }

    #[test]
    fn broken_json_is_backed_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        for broken in [&b"{ khong phai json"[..], b"{\"volume\":\xff\xfe}", b""] {
            fs::write(&p, broken).expect("write");
            assert_eq!(Settings::load(&p).expect("đọc"), Settings::default());
            assert!(!p.exists());
            let bak = dir.path().join("settings.json.bak");
            assert_eq!(fs::read(bak).expect("bak"), broken);
        }
    }

    /// Không đọc được khác với chưa có: app không được coi như cài đặt trống rồi ghi đè.
    #[test]
    fn unreadable_file_is_an_error_and_stays() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        fs::create_dir(&p).expect("mkdir");
        assert!(Settings::load(&p).is_err());
        assert!(p.is_dir());
    }

    /// File có đúng các trường của v0.2.0: chưa có mini player.
    #[test]
    fn a_file_of_0_2_0_opens_with_a_default_mini_player() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        fs::write(&p, include_str!("fixtures/settings-v0.2.0.json")).expect("ghi");
        let s = Settings::load(&p).expect("đọc");
        assert_eq!((s.window_width, s.window_height), (1280.0, 720.5));
        assert!(s.library_as_list && s.library_folders.len() == 1);
        assert!(s.device_profiles[0].dop_allowed());
        assert_eq!(s.mini, MiniPlace::default());
        assert!(!with_suffix(&p, ".bak").exists());
        // Thiếu một trường bên trong cũng đọc được.
        fs::write(&p, r#"{ "mini": { "pos": [-5, 7] } }"#).expect("ghi");
        let mini = Settings::load(&p).expect("đọc").mini;
        assert_eq!((mini.pos, mini.width), (Some([-5, 7]), 400.0));
    }

    #[test]
    fn save_then_load_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        let s = Settings {
            window_width: 1234.0,
            window_height: 567.0,
            volume: 0.8,
            output_device_id: Some("{id}".into()),
            output_device_name: Some("Tai nghe".into()),
            device_profiles: vec![DeviceProfile {
                id: "{id}".into(),
                name: "Tai nghe".into(),
                exclusive: true,
                dop: true,
                dop_max: 128,
                dop_confirmed: 128,
            }],
            library_folders: vec![LibraryFolder {
                path: "D:/Nhạc".into(),
                no_tags: true,
            }],
            library_as_list: true,
            mini: MiniPlace {
                pos: Some([-1500, 40]),
                width: 420.5,
            },
        };
        s.save(&p).expect("save");
        s.save(&p).expect("save đè file cũ");
        assert_eq!(Settings::load(&p).expect("đọc"), s);
        assert!(!dir.path().join("settings.json.tmp").exists());
    }
}

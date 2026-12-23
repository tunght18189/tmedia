//! `settings.json`: mọi trường có giá trị mặc định để file cũ/thiếu trường vẫn đọc được.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub window_width: f32,
    pub window_height: f32,
    /// Vị trí thanh âm lượng 0..=1 (chưa qua đường cong).
    pub volume: f32,
    /// Thiết bị người dùng chọn. Cả hai `None`: mặc định của Windows (hoặc chưa từng chọn).
    pub output_device_id: Option<String>,
    /// Tên thiết bị, để tìm lại khi ID đổi (vd. cắm sang cổng USB khác).
    pub output_device_name: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            window_width: 1100.0,
            window_height: 700.0,
            volume: 0.5,
            output_device_id: None,
            output_device_name: None,
        }
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

impl Settings {
    /// Đọc cài đặt. Không có file thì dùng mặc định.
    /// JSON hỏng thì đổi tên thành `settings.json.bak` và dùng mặc định.
    pub fn load(path: &Path) -> Self {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(_) => return Self::default(),
        };
        match serde_json::from_str(&text) {
            Ok(s) => s,
            Err(_) => {
                let _ = fs::rename(path, with_suffix(path, ".bak"));
                Self::default()
            }
        }
    }

    /// Ghi ra file tạm rồi đổi tên, để không bao giờ còn lại file ghi dở.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let json = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let tmp = with_suffix(path, ".tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            Settings::load(&dir.path().join("settings.json")),
            Settings::default()
        );
    }

    #[test]
    fn missing_fields_use_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        fs::write(&p, r#"{ "window_width": 800.0, "truong_la": 1 }"#).expect("write");
        let s = Settings::load(&p);
        assert_eq!(s.window_width, 800.0);
        assert_eq!(s.window_height, Settings::default().window_height);
    }

    #[test]
    fn old_file_gets_default_volume_and_device() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        fs::write(&p, r#"{ "window_width": 900.0, "window_height": 600.0 }"#).expect("write");
        let s = Settings::load(&p);
        assert_eq!(s.volume, 0.5, "lần chạy đầu: 50%");
        assert_eq!(s.output_device_id, None);
        assert_eq!(s.output_device_name, None);
    }

    #[test]
    fn broken_json_is_backed_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("settings.json");
        fs::write(&p, "{ khong phai json").expect("write");
        assert_eq!(Settings::load(&p), Settings::default());
        assert!(!p.exists());
        let bak = dir.path().join("settings.json.bak");
        assert_eq!(fs::read_to_string(bak).expect("bak"), "{ khong phai json");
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
        };
        s.save(&p).expect("save");
        s.save(&p).expect("save đè file cũ");
        assert_eq!(Settings::load(&p), s);
        assert!(!dir.path().join("settings.json.tmp").exists());
    }
}

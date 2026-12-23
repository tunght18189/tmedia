//! Danh sách thiết bị: lấy ở luồng nền (không bao giờ trong lúc vẽ) và đối chiếu thiết bị đã lưu.

use std::sync::mpsc;
use std::thread;

use crate::engine::output::{self, DeviceInfo, match_name};

/// Kết quả đối chiếu thiết bị đã lưu với danh sách hiện có.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceSel {
    /// Mặc định của Windows (người dùng chọn mục này, hoặc chưa từng chọn).
    Default,
    /// Thiết bị cụ thể, theo ID hiện tại.
    Id(String),
    /// Thiết bị đã lưu không có trong danh sách (theo ID lẫn theo tên).
    Missing { name: String },
}

/// Tìm theo ID trước, rồi theo tên đã bỏ số thứ tự của Windows (cả hai có thể đổi khi cắm sang
/// cổng USB khác). Có hai thiết bị trùng tên thì không đoán.
pub fn resolve(saved_id: Option<&str>, saved_name: Option<&str>, list: &[DeviceInfo]) -> DeviceSel {
    if saved_id.is_none() && saved_name.is_none() {
        return DeviceSel::Default;
    }
    if let Some(id) = saved_id
        && list.iter().any(|d| d.id == id)
    {
        return DeviceSel::Id(id.to_string());
    }
    if let Some(name) = saved_name.map(match_name) {
        let mut same = list.iter().filter(|d| match_name(&d.name) == name);
        if let (Some(d), None) = (same.next(), same.next()) {
            return DeviceSel::Id(d.id.clone());
        }
    }
    DeviceSel::Missing {
        name: saved_name.or(saved_id).unwrap_or_default().to_string(),
    }
}

/// Liệt kê thiết bị ở luồng nền. `poll()` mỗi khung hình, không chặn.
#[derive(Default)]
pub struct DeviceLoader {
    rx: Option<mpsc::Receiver<Result<Vec<DeviceInfo>, String>>>,
}

impl DeviceLoader {
    pub fn refresh(&mut self) {
        if self.rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("tmedia-devices".into())
            .spawn(move || {
                let _ = tx.send(output::list_devices().map_err(|e| e.to_string()));
            });
        if spawned.is_ok() {
            self.rx = Some(rx);
        }
    }

    pub fn is_loading(&self) -> bool {
        self.rx.is_some()
    }

    /// Có kết quả mới thì trả về.
    pub fn poll(&mut self) -> Option<Result<Vec<DeviceInfo>, String>> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok(r) => {
                self.rx = None;
                Some(r)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                Some(Err("luồng liệt kê thiết bị dừng bất ngờ".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, name: &str) -> DeviceInfo {
        DeviceInfo {
            id: id.into(),
            name: name.into(),
            is_default: false,
        }
    }

    #[test]
    fn never_chosen_means_default() {
        assert_eq!(resolve(None, None, &[]), DeviceSel::Default);
        assert_eq!(resolve(None, None, &[dev("a", "A")]), DeviceSel::Default);
    }

    #[test]
    fn finds_by_id_then_by_name() {
        let list = [dev("id-1", "Loa"), dev("id-2", "DAC USB")];
        assert_eq!(
            resolve(Some("id-2"), Some("DAC USB"), &list),
            DeviceSel::Id("id-2".into())
        );
        // Cắm sang cổng khác: ID đổi, tên giữ nguyên.
        assert_eq!(
            resolve(Some("id-cu"), Some("DAC USB"), &list),
            DeviceSel::Id("id-2".into())
        );
    }

    #[test]
    fn port_number_in_name_is_ignored_but_duplicates_are_not_guessed() {
        let (plain, numbered) = ("Headphones (HiBy FC4)", "Headphones (2- HiBy FC4)");
        for (saved, now) in [(plain, numbered), (numbered, plain)] {
            let list = [dev("loa", "Loa"), dev("moi", now)];
            assert_eq!(
                resolve(Some("cu"), Some(saved), &list),
                DeviceSel::Id("moi".into())
            );
        }
        let both = [dev("a", plain), dev("b", numbered)];
        assert_eq!(
            resolve(Some("cu"), Some(plain), &both),
            DeviceSel::Missing { name: plain.into() }
        );
        // ID còn đúng thì trùng tên không sao.
        assert_eq!(
            resolve(Some("b"), Some(plain), &both),
            DeviceSel::Id("b".into())
        );
    }

    #[test]
    fn missing_device_is_not_replaced_by_default() {
        let list = [dev("id-1", "Loa")];
        assert_eq!(
            resolve(Some("id-x"), Some("DAC USB"), &list),
            DeviceSel::Missing {
                name: "DAC USB".into()
            }
        );
        assert_eq!(
            resolve(Some("id-x"), None, &[]),
            DeviceSel::Missing {
                name: "id-x".into()
            }
        );
    }
}

//! Nhận loại ổ của một thư mục, để biết đọc file ở đó có thể kéo dữ liệu từ mạng về hay không.
//!
//! Không dựa vào tên hãng hay ký tự ổ. Ổ đĩa thật luôn ứng với một thiết bị lưu trữ; ổ do phần
//! mềm dựng lên (đám mây, FUSE) thì báo là "cố định" nhưng không có thiết bị nào phía sau. Không
//! chắc thì coi là ổ ảo.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DriveKind {
    /// Đĩa thật gắn vào máy.
    Local,
    /// Thư mục chia sẻ trong mạng (SMB, NFS).
    Network,
    /// Ổ do phần mềm dựng lên, hoặc không xác định được.
    #[default]
    Virtual,
}

impl DriveKind {
    /// Giá trị lưu trong SQLite.
    pub fn to_db(self) -> i64 {
        match self {
            DriveKind::Local => 0,
            DriveKind::Network => 1,
            DriveKind::Virtual => 2,
        }
    }

    pub fn from_db(v: i64) -> Self {
        match v {
            0 => DriveKind::Local,
            1 => DriveKind::Network,
            _ => DriveKind::Virtual,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DriveInfo {
    pub kind: DriveKind,
    /// Chưa hỏi được (vd. NAS vừa mất kết nối), nên `kind` chỉ là phỏng đoán an toàn: không
    /// dùng để thay loại ổ đã biết.
    pub uncertain: bool,
    /// Vì sao kết luận như vậy.
    pub reason: String,
    /// Gốc của ổ, vd. `D:\`.
    pub mount: PathBuf,
    /// Loại ổ Windows báo: 2 tháo rời, 3 cố định, 4 mạng, 5 CD, 6 RAM.
    pub drive_type: u32,
    pub file_system: String,
    /// Số sê-ri Windows báo. Với ổ ảo thì không dùng để nhận ra ổ.
    pub serial: Option<u32>,
}

impl DriveInfo {
    /// Số sê-ri dùng được để biết có đúng ổ cũ không.
    pub fn trusted_serial(&self) -> Option<u32> {
        self.serial.filter(|_| self.kind != DriveKind::Virtual)
    }
}

/// File chỉ có trên mạng: đọc nội dung sẽ làm Windows tải về. Cờ REPARSE_POINT không tính, vì file
/// OneDrive đã tải về vẫn mang cờ đó.
pub fn is_cloud_only(attributes: u32) -> bool {
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    attributes & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

/// Hỏi Windows về ổ chứa `path`. Không mở file nào. Có thể chờ lâu với ổ mạng đã mất.
#[cfg(windows)]
pub fn probe(path: &Path) -> DriveInfo {
    win::probe(path)
}

#[cfg(not(windows))]
pub fn probe(path: &Path) -> DriveInfo {
    DriveInfo {
        reason: "chỉ hỗ trợ Windows".into(),
        mount: path.to_path_buf(),
        ..Default::default()
    }
}

/// Đặt luồng hiện tại ở mức nền của Windows (CPU và đọc đĩa) tới khi bị bỏ.
pub struct BackgroundMode(bool);

impl BackgroundMode {
    pub fn enter() -> Self {
        #[cfg(windows)]
        return Self(win::background(true));
        #[cfg(not(windows))]
        Self(false)
    }
}

impl Drop for BackgroundMode {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.0 {
            win::background(false);
        }
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_DEVICE_CD_ROM, FILE_DEVICE_DISK, FILE_DEVICE_DVD,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_REMOTE_PROTOCOL_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileRemoteProtocolInfo, GetDriveTypeW, GetFileInformationByHandleEx,
        GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
        OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        THREAD_MODE_BACKGROUND_END,
    };
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

    use super::{DriveInfo, DriveKind};

    /// Giao thức mạng Windows tự nói được (`WNNC_NET_SMB`, `WNNC_NET_MS_NFS`). Ổ đám mây giả làm
    /// ổ mạng thì mang số khác hoặc không trả lời.
    const SMB: u32 = 0x0002_0000;
    const NFS: u32 = 0x0042_0000;

    /// Vì sao không coi là ổ thật.
    struct Doubt {
        why: String,
        /// Windows không trả lời được lúc này, khác với việc ổ trả lời là không phải đĩa.
        temporary: bool,
    }

    impl Doubt {
        fn sure(why: impl Into<String>) -> Self {
            Self {
                why: why.into(),
                temporary: false,
            }
        }

        /// Lời gọi vừa lỗi. Ổ không biết câu hỏi thì chắc chắn không phải ổ thật; lỗi khác có
        /// thể chỉ là tạm thời.
        fn last_error(why: &str) -> Self {
            // SAFETY: không có điều kiện gì.
            let code = unsafe { GetLastError() };
            let unknown_question = matches!(
                code,
                ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER
            );
            Self {
                why: format!("{why}, lỗi {code}"),
                temporary: !unknown_question,
            }
        }
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain([0]).collect()
    }

    fn from_wide(b: &[u16]) -> OsString {
        let n = b.iter().position(|c| *c == 0).unwrap_or(b.len());
        OsString::from_wide(&b[..n])
    }

    struct Handle(HANDLE);

    impl Handle {
        /// Mở chỉ để hỏi thông tin (không xin quyền đọc hay ghi).
        fn query(name: &[u16], flags: u32) -> Option<Self> {
            let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
            // SAFETY: `name` kết thúc bằng 0 và sống qua lời gọi; các con trỏ khác được phép rỗng.
            let h = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    0,
                    share,
                    null(),
                    OPEN_EXISTING,
                    flags,
                    null_mut(),
                )
            };
            (h != INVALID_HANDLE_VALUE).then_some(Self(h))
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: handle hợp lệ, do chính ta mở và chỉ đóng một lần.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn background(on: bool) -> bool {
        let mode = if on {
            THREAD_MODE_BACKGROUND_BEGIN
        } else {
            THREAD_MODE_BACKGROUND_END
        };
        // SAFETY: handle giả của luồng hiện tại luôn hợp lệ.
        unsafe { SetThreadPriority(GetCurrentThread(), mode) != 0 }
    }

    /// Ổ có ứng với một thiết bị đĩa thật không.
    fn has_disk(mount: &[u16]) -> Result<(), Doubt> {
        let mut volume = [0u16; 64];
        // SAFETY: `mount` kết thúc bằng 0; bộ đệm đúng độ dài đã khai.
        let ok = unsafe {
            GetVolumeNameForVolumeMountPointW(
                mount.as_ptr(),
                volume.as_mut_ptr(),
                volume.len() as u32,
            )
        };
        if ok == 0 {
            return Err(Doubt::last_error("Windows không có tên ổ đĩa cho nó"));
        }
        // Mở chính ổ đĩa, không phải thư mục gốc: bỏ dấu gạch cuối.
        let mut name: Vec<u16> = volume.iter().copied().take_while(|c| *c != 0).collect();
        while name.last() == Some(&u16::from(b'\\')) {
            name.pop();
        }
        name.push(0);
        let h =
            Handle::query(&name, 0).ok_or_else(|| Doubt::last_error("không mở được ổ để hỏi"))?;
        let mut num = STORAGE_DEVICE_NUMBER::default();
        let mut got = 0u32;
        // SAFETY: handle hợp lệ; bộ đệm ra đúng kiểu và kích thước, sống qua lời gọi đồng bộ.
        let ok = unsafe {
            DeviceIoControl(
                h.0,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                null(),
                0,
                (&raw mut num).cast(),
                size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                &mut got,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(Doubt::last_error("không ứng với đĩa vật lý nào"));
        }
        if (got as usize) < size_of::<STORAGE_DEVICE_NUMBER>() {
            return Err(Doubt::sure("trả lời thiếu số đĩa"));
        }
        match num.DeviceType {
            FILE_DEVICE_DISK | FILE_DEVICE_CD_ROM | FILE_DEVICE_DVD => Ok(()),
            t => Err(Doubt::sure(format!("thiết bị kiểu lạ ({t})"))),
        }
    }

    /// Ổ mạng có đi qua giao thức chia sẻ file thật không.
    fn has_share(mount: &[u16]) -> Result<(), Doubt> {
        let h = Handle::query(mount, FILE_FLAG_BACKUP_SEMANTICS)
            .ok_or_else(|| Doubt::last_error("không kết nối được"))?;
        let mut info = FILE_REMOTE_PROTOCOL_INFO::default();
        // SAFETY: handle hợp lệ; bộ đệm đúng kiểu và kích thước.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                h.0,
                FileRemoteProtocolInfo,
                (&raw mut info).cast(),
                size_of::<FILE_REMOTE_PROTOCOL_INFO>() as u32,
            )
        };
        match info.Protocol {
            _ if ok == 0 => Err(Doubt::last_error("không cho biết giao thức mạng")),
            SMB | NFS => Ok(()),
            p => Err(Doubt::sure(format!("giao thức mạng lạ (0x{p:X})"))),
        }
    }

    pub fn probe(path: &Path) -> DriveInfo {
        let mut info = DriveInfo::default();
        let mut mount = [0u16; 1024];
        let input = wide(path.as_os_str());
        // SAFETY: `input` kết thúc bằng 0; bộ đệm đúng độ dài đã khai.
        let ok =
            unsafe { GetVolumePathNameW(input.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) };
        if ok == 0 {
            info.reason = "không tìm được gốc của ổ".into();
            info.uncertain = true;
            return info;
        }
        info.mount = PathBuf::from(from_wide(&mount));
        // SAFETY: `mount` kết thúc bằng 0.
        info.drive_type = unsafe { GetDriveTypeW(mount.as_ptr()) };

        let (mut serial, mut fs) = (0u32, [0u16; 64]);
        // SAFETY: các con trỏ không dùng được phép rỗng; bộ đệm đúng độ dài đã khai.
        let ok = unsafe {
            GetVolumeInformationW(
                mount.as_ptr(),
                null_mut(),
                0,
                &mut serial,
                null_mut(),
                null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        };
        if ok != 0 {
            info.serial = Some(serial);
            info.file_system = from_wide(&fs).to_string_lossy().into_owned();
        }

        let (kind, checked) = if info.drive_type == DRIVE_REMOTE {
            (DriveKind::Network, has_share(&mount))
        } else {
            (DriveKind::Local, has_disk(&mount))
        };
        match (checked, kind) {
            (Err(doubt), _) => {
                info.reason = doubt.why;
                info.uncertain = doubt.temporary;
            }
            (Ok(()), DriveKind::Network) => {
                info.kind = kind;
                info.reason = "thư mục chia sẻ trong mạng".into();
            }
            (Ok(()), _) => {
                info.kind = kind;
                info.reason = "có đĩa vật lý".into();
            }
        }
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Giá trị đo thật trên OneDrive, đối chiếu với biểu tượng trong File Explorer.
    #[test]
    fn cloud_only_attributes() {
        assert!(!is_cloud_only(0x420), "đã tải về, vẫn có REPARSE_POINT");
        assert!(is_cloud_only(0x50_1620), "chỉ có trên mạng");
        assert!(!is_cloud_only(0x80) && !is_cloud_only(0x20));
        for bit in [0x1000, 0x4_0000, 0x40_0000] {
            assert!(is_cloud_only(0x20 | bit));
        }
    }

    #[test]
    fn unknown_is_treated_as_virtual() {
        assert_eq!(DriveKind::default(), DriveKind::Virtual);
        for k in [DriveKind::Local, DriveKind::Network, DriveKind::Virtual] {
            assert_eq!(DriveKind::from_db(k.to_db()), k);
        }
        assert_eq!(DriveKind::from_db(99), DriveKind::Virtual);
        let mut d = DriveInfo {
            serial: Some(7),
            ..Default::default()
        };
        assert_eq!(d.trusted_serial(), None, "ổ ảo: không tin số sê-ri");
        d.kind = DriveKind::Local;
        assert_eq!(d.trusted_serial(), Some(7));
    }

    #[cfg(windows)]
    #[test]
    fn system_drive_is_a_real_disk() {
        let windir = std::env::var_os("WINDIR").expect("WINDIR");
        let d = probe(Path::new(&windir));
        assert_eq!(d.kind, DriveKind::Local, "{d:?}");
        assert!(d.trusted_serial().is_some() && !d.file_system.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn missing_drive_is_not_a_real_disk() {
        let used = |c: &char| Path::new(&format!("{c}:\\")).exists();
        if let Some(c) = ('A'..='Z').rev().find(|c| !used(c)) {
            assert_eq!(
                probe(Path::new(&format!("{c}:\\x"))).kind,
                DriveKind::Virtual
            );
        }
    }
}

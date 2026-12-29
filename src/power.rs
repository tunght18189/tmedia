//! Báo cho player khi máy sắp ngủ, và khi vừa thức mà trước đó không được báo: player tạm dừng, trả
//! thiết bị, chờ người dùng bấm Phát trong app. Không đăng ký được thì app vẫn chạy, chỉ thiếu tín
//! hiệu này.

use crate::engine::player::SleepBell;

/// Đang nghe tín hiệu ngủ/thức của Windows. Thả ra thì thôi nghe.
pub struct PowerWatch {
    #[cfg(windows)]
    handle: windows_sys::Win32::System::Power::HPOWERNOTIFY,
}

#[cfg(not(windows))]
impl PowerWatch {
    pub fn start(_: SleepBell) -> Option<Self> {
        None
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr;

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, PowerRegisterSuspendResumeNotification,
        PowerUnregisterSuspendResumeNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
    };

    use super::{PowerWatch, SleepBell};

    /// Windows gọi ở luồng của nó và chờ trả về. Chỉ lúc sắp ngủ mới chờ player, có giới hạn.
    /// `PBT_APMRESUMESUSPEND` bị bỏ qua: nó có thể tới sau khi người dùng đã bấm Phát.
    pub(super) unsafe extern "system" fn notify(
        context: *const c_void,
        event: u32,
        _setting: *const c_void,
    ) -> u32 {
        // Panic không được đi qua ranh giới FFI.
        let _ = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `context` là `SleepBell` do `start` cấp, không bao giờ bị giải phóng.
            let bell = unsafe { &*context.cast::<SleepBell>() };
            match event {
                PBT_APMSUSPEND => bell.sleeping(),
                PBT_APMRESUMEAUTOMATIC => bell.woke(),
                _ => {}
            }
        }));
        ERROR_SUCCESS
    }

    impl PowerWatch {
        pub fn start(bell: SleepBell) -> Option<Self> {
            let context = Box::into_raw(Box::new(bell));
            let params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(notify),
                Context: context.cast(),
            };
            let mut handle = ptr::null_mut();
            // SAFETY: `params` và `handle` hợp lệ suốt lời gọi; `context` sống tới hết chương trình.
            let code = unsafe {
                PowerRegisterSuspendResumeNotification(
                    DEVICE_NOTIFY_CALLBACK,
                    (&raw const params).cast_mut().cast(),
                    &mut handle,
                )
            };
            if code != ERROR_SUCCESS {
                // SAFETY: đăng ký không thành nên không ai khác giữ con trỏ này.
                drop(unsafe { Box::from_raw(context) });
                return None;
            }
            Some(Self {
                handle: handle as HPOWERNOTIFY,
            })
        }
    }

    impl Drop for PowerWatch {
        fn drop(&mut self) {
            // Cố ý không giải phóng `SleepBell` (vài byte, một lần mỗi lần chạy): Microsoft không nói
            // hàm này có chờ callback đang chạy dở hay không.
            // SAFETY: handle do `start` nhận được, chỉ huỷ một lần.
            unsafe {
                PowerUnregisterSuspendResumeNotification(self.handle);
            }
        }
    }
}

/// Như khi Windows báo `event`.
#[cfg(all(test, windows))]
pub(crate) fn fire(bell: &SleepBell, event: u32) {
    // SAFETY: `bell` sống qua lời gọi.
    let code = unsafe { sys::notify((&raw const *bell).cast(), event, std::ptr::null()) };
    assert_eq!(code, 0);
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::engine::player::{Backends, OutputConfig, Player};

    #[test]
    fn windows_accepts_the_registration() {
        let p = Player::new(Backends::real(), 0.0, None, OutputConfig::default());
        for _ in 0..3 {
            assert!(PowerWatch::start(p.sleep_bell()).is_some());
        }
    }
}

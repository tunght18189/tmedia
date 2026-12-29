//! Báo cho player khi máy sắp ngủ và khi vừa thức: từ đó lệnh Phát từ ngoài bị từ chối tới khi người
//! dùng bấm Phát trong app. Không đăng ký được thì app vẫn chạy, chỉ thiếu tín hiệu này.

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
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    };

    use super::{PowerWatch, SleepBell};

    /// Windows gọi ở luồng của nó và chờ trả về: chỉ gửi lệnh, không chờ gì.
    pub(super) unsafe extern "system" fn notify(
        context: *const c_void,
        event: u32,
        _setting: *const c_void,
    ) -> u32 {
        if matches!(
            event,
            PBT_APMSUSPEND | PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND
        ) {
            // SAFETY: `context` là `SleepBell` do `start` cấp, không bao giờ bị giải phóng.
            let bell = unsafe { &*context.cast::<SleepBell>() };
            // Panic không được đi qua ranh giới FFI.
            let _ = catch_unwind(AssertUnwindSafe(|| bell.ring()));
        }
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

#[cfg(all(test, windows))]
mod tests {
    use std::ptr;
    use std::sync::mpsc;

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        PBT_APMPOWERSTATUSCHANGE, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    };

    use super::*;
    use crate::engine::player::Command;

    #[test]
    fn sleep_and_wake_each_send_one_command() {
        let (tx, rx) = mpsc::channel();
        let bell = SleepBell::new(tx);
        let fire = |event| {
            // SAFETY: `bell` sống qua lời gọi.
            let code = unsafe { sys::notify((&raw const bell).cast(), event, ptr::null()) };
            assert_eq!(code, 0);
        };
        for event in [PBT_APMSUSPEND, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND] {
            fire(event);
            assert_eq!(rx.try_recv(), Ok(Command::DistrustRemote));
        }
        // Cắm hay rút sạc thì không liên quan.
        fire(PBT_APMPOWERSTATUSCHANGE);
        assert!(rx.try_recv().is_err());
        // Player đã đóng.
        drop(rx);
        fire(PBT_APMSUSPEND);
    }

    #[test]
    fn windows_accepts_the_registration() {
        for _ in 0..3 {
            let (tx, _rx) = mpsc::channel();
            assert!(PowerWatch::start(SleepBell::new(tx)).is_some());
        }
    }
}

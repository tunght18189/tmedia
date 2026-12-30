//! Đổi cửa sổ chính giữa cỡ lớn và mini player. Vẫn là một cửa sổ: bảng nhạc của Windows gắn với
//! nó, và eframe không gọi `ui()` của cửa sổ bị ẩn. Không biết gì về player.
//!
//! Winit xử lý thay đổi cửa sổ sau khung hình, nên mỗi lần đổi đi qua vài khung; trong lúc đó
//! [`Shape::is_large`] là false và không ai được ghi nhớ kích thước.

use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Vec2, ViewportCommand as V, WindowLevel, vec2};

use crate::settings::MiniPlace;

/// Cửa sổ lớn nhỏ nhất vẫn còn chỗ cho vài dòng của danh sách.
pub const MIN_SIZE: Vec2 = vec2(560.0, 520.0);
/// Mini hẹp hơn mức này thì các nút phải xuống dòng.
pub const MINI_WIDTH: [f32; 2] = [360.0, 800.0];

/// Xem lại mini còn thấy được không đều chừng này (màn hình có thể bị rút).
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// Chờ chừng này khung hình cho winit làm xong rồi mới tin số đo của cửa sổ.
const SETTLE: u32 = 3;
/// Windows không cho đặt lại đúng chỗ cũ sau chừng này lần thì thôi.
const TRIES: u32 = 30;
/// Khoảng cách tới góc màn hình ở lần mở mini đầu tiên, tính bằng điểm.
const MARGIN: f32 = 24.0;

/// Chữ nhật tính bằng pixel thật.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Area {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Area {
    fn at([x, y]: [i32; 2], [w, h]: [i32; 2]) -> Self {
        Self {
            left: x,
            top: y,
            right: x.saturating_add(w),
            bottom: y.saturating_add(h),
        }
    }

    fn pos(&self) -> [i32; 2] {
        [self.left, self.top]
    }

    fn size(&self) -> [i32; 2] {
        [self.right - self.left, self.bottom - self.top]
    }

    fn overlap(&self, o: &Self) -> [i32; 2] {
        let w = self.right.min(o.right) - self.left.max(o.left);
        let h = self.bottom.min(o.bottom) - self.top.max(o.top);
        [w.max(0), h.max(0)]
    }

    fn shared(&self, o: &Self) -> i64 {
        let [w, h] = self.overlap(o);
        i64::from(w) * i64::from(h)
    }
}

/// Một màn hình: phần không bị thanh tác vụ che, và tỉ lệ phóng (1.0 = 100%).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Screen {
    work: Area,
    scale: f32,
    primary: bool,
}

/// Còn thấy đủ để đọc và kéo: thanh tiêu đề nắm được, và ít nhất nửa cửa sổ nằm trên các màn hình.
fn is_seen(window: Area, screens: &[Screen]) -> bool {
    let [w, h] = window.size();
    let title = Area {
        bottom: window.top + (h / 6).max(1),
        ..window
    };
    let grip = |s: &Screen| {
        let [tw, th] = title.overlap(&s.work);
        tw * 3 >= w && th * 2 >= title.size()[1]
    };
    let seen: i64 = screens.iter().map(|s| window.shared(&s.work)).sum();
    screens.iter().any(grip) && seen * 2 >= i64::from(w) * i64::from(h)
}

/// Đẩy `window` vào trọn trong `work`. To hơn `work` thì giữ góc trên trái.
fn push_inside(window: Area, work: Area) -> [i32; 2] {
    let [w, h] = window.size();
    [
        window.left.min(work.right - w).max(work.left),
        window.top.min(work.bottom - h).max(work.top),
    ]
}

/// Chỗ đặt cửa sổ cỡ `size` điểm (tính cả viền) để thấy trọn vẹn: chỗ muốn đặt `want` nếu còn thấy
/// được, không thì góc dưới phải của màn hình chính. `None`: không hỏi được màn hình nào.
fn place(want: Option<[i32; 2]>, size: Vec2, screens: &[Screen]) -> Option<[i32; 2]> {
    let pixels = |s: &Screen| {
        let px = |v: f32| (v * s.scale).round() as i32;
        [px(size.x), px(size.y)]
    };
    // File cài đặt hỏng có thể chứa số bất kỳ.
    let sane = |pos: [i32; 2]| pos.map(|v| v.clamp(-1_000_000, 1_000_000));
    if let Some(pos) = want.map(sane) {
        // Mỗi màn hình có tỉ lệ riêng nên cùng một cửa sổ có cỡ khác nhau ở mỗi nơi.
        let on = |s: &&Screen| Area::at(pos, pixels(s)).shared(&s.work);
        if let Some(s) = screens.iter().max_by_key(on)
            && is_seen(Area::at(pos, pixels(s)), screens)
        {
            return Some(push_inside(Area::at(pos, pixels(s)), s.work));
        }
    }
    let main = screens.iter().find(|s| s.primary).or(screens.first())?;
    let [w, h] = pixels(main);
    let gap = (MARGIN * main.scale) as i32;
    let corner = [main.work.right - w - gap, main.work.bottom - h - gap];
    Some(push_inside(Area::at(corner, [w, h]), main.work))
}

/// Chỗ của cửa sổ lớn lúc vào mini.
#[derive(Clone, Copy)]
struct Home {
    /// Cỡ thường tính bằng điểm, khi không đặt được bằng `spot`.
    size: Vec2,
    maximized: bool,
    spot: Option<os::Spot>,
}

struct Mini {
    home: Home,
    /// Bề rộng, bề cao và tỉ lệ đã yêu cầu lần gần nhất.
    asked: Option<(f32, f32, f32)>,
    /// Còn chờ chừng này khung hình.
    settle: u32,
    /// Phải xem lại chỗ đặt khi hết chờ.
    refit: bool,
    /// Chỗ cửa sổ đang đứng. Khác đi thì người dùng vừa kéo.
    at: Option<[i32; 2]>,
    looked: Instant,
}

struct Back {
    home: Home,
    tries: u32,
    /// Số khung hình liền nhau thấy cửa sổ đã đúng chỗ.
    right: u32,
}

#[derive(Default)]
enum State {
    #[default]
    Large,
    Mini(Mini),
    /// Đang trở lại cửa sổ lớn.
    Back(Back),
}

#[derive(Default)]
pub struct Shape(State);

impl Shape {
    /// Cửa sổ lớn, không phải đang đổi dở.
    pub fn is_large(&self) -> bool {
        matches!(self.0, State::Large)
    }

    pub fn is_mini(&self) -> bool {
        matches!(self.0, State::Mini(_))
    }

    /// Kích thước thường của cửa sổ lớn trong khung hình này, để nhớ cho lần mở app sau. `None`:
    /// đang ở mini, đang đổi, phóng to hoặc thu nhỏ.
    pub fn normal_size(&self, ctx: &egui::Context) -> Option<Vec2> {
        let info = |i: &egui::InputState| {
            let v = i.viewport();
            let odd = [v.maximized, v.minimized, v.fullscreen].contains(&Some(true));
            v.inner_rect.filter(|_| !odd).map(|r| r.size())
        };
        ctx.input(info).filter(|_| self.is_large())
    }

    /// `size`: kích thước thường của cửa sổ lớn, đã được lưu.
    pub fn to_mini(&mut self, ctx: &egui::Context, window: Option<isize>, size: Vec2) {
        if !self.is_large() {
            return;
        }
        let maximized = ctx.input(|i| i.viewport().maximized) == Some(true);
        let home = Home {
            size,
            maximized,
            spot: window.and_then(os::Spot::of),
        };
        if maximized {
            ctx.send_viewport_cmd(V::Maximized(false));
        }
        buttons(ctx, false);
        ctx.send_viewport_cmd(V::WindowLevel(WindowLevel::AlwaysOnTop));
        ctx.request_repaint();
        self.0 = State::Mini(Mini {
            home,
            asked: None,
            settle: 0,
            refit: true,
            at: None,
            looked: Instant::now(),
        });
    }

    pub fn to_large(&mut self, ctx: &egui::Context) {
        let State::Mini(m) = &self.0 else { return };
        let home = m.home;
        ctx.send_viewport_cmd(V::WindowLevel(WindowLevel::Normal));
        buttons(ctx, true);
        // Giới hạn tính theo tỉ lệ của màn hình đang đứng, có thể khác màn hình sắp về.
        ctx.send_viewport_cmd(V::MaxInnerSize(Vec2::INFINITY));
        ctx.send_viewport_cmd(V::MinInnerSize(Vec2::ZERO));
        if home.spot.is_none() {
            ctx.send_viewport_cmd(V::InnerSize(home.size));
            if home.maximized {
                ctx.send_viewport_cmd(V::Maximized(true));
            }
        }
        ctx.request_repaint();
        self.0 = State::Back(Back {
            home,
            tries: 0,
            right: 0,
        });
    }

    /// Gọi cuối mỗi khung hình. `height`: chiều cao mà nội dung mini cần. Trả true khi `saved`
    /// (chỗ và bề rộng của mini) đổi.
    pub fn frame(
        &mut self,
        ctx: &egui::Context,
        window: Option<isize>,
        saved: &mut MiniPlace,
        height: Option<f32>,
    ) -> bool {
        match &mut self.0 {
            State::Large => false,
            State::Mini(m) => height.is_some_and(|h| m.frame(ctx, window, saved, h)),
            State::Back(b) => {
                ctx.request_repaint();
                if b.is_done(window) {
                    ctx.send_viewport_cmd(V::MinInnerSize(MIN_SIZE));
                    self.0 = State::Large;
                }
                false
            }
        }
    }
}

/// Nút phóng to không có ở mini: nhấp đúp thanh tiêu đề cũng không phóng to được.
fn buttons(ctx: &egui::Context, maximize: bool) {
    ctx.send_viewport_cmd(V::EnableButtons {
        close: true,
        minimized: true,
        maximize,
    });
}

impl Mini {
    fn frame(
        &mut self,
        ctx: &egui::Context,
        window: Option<isize>,
        saved: &mut MiniPlace,
        height: f32,
    ) -> bool {
        let mut changed = false;
        let scale = ctx.pixels_per_point();
        let shown = ctx.input(|i| i.viewport().inner_rect).map(|r| r.width());
        if self.settle > 0 {
            self.settle -= 1;
            ctx.request_repaint();
        } else if let (Some(w), Some((asked, _, at))) = (shown, self.asked)
            && at == scale
            && (w - asked).abs() > 1.0
        {
            // Người dùng vừa kéo cạnh.
            saved.width = w;
            changed = true;
        }
        let [min, max] = MINI_WIDTH;
        let width = saved.width.clamp(min, max);
        let height = height.ceil();
        let same = |(_, h, s): (f32, f32, f32)| h == height && s == scale;
        if !self.asked.is_some_and(same) {
            // Đặt trần và sàn bằng nhau: chiều cao luôn theo nội dung, không cảnh báo nào bị cắt.
            ctx.send_viewport_cmd(V::MinInnerSize(Vec2::ZERO));
            ctx.send_viewport_cmd(V::MaxInnerSize(vec2(max, height)));
            ctx.send_viewport_cmd(V::InnerSize(vec2(width, height)));
            ctx.send_viewport_cmd(V::MinInnerSize(vec2(min, height)));
            ctx.request_repaint();
            (self.settle, self.refit) = (SETTLE, true);
        }
        self.asked = Some((width, height, scale));
        if self.settle > 0 {
            return changed;
        }
        let Some((window, now)) = window.and_then(|w| Some((w, os::rect(w)?))) else {
            return changed;
        };
        if self.at.is_some_and(|at| at != now.pos()) {
            saved.pos = Some(now.pos());
            changed = true;
        }
        self.at = Some(now.pos());
        let late = self.looked.elapsed() >= LOOK_EVERY;
        // Đang kéo thì đừng giật cửa sổ khỏi tay người dùng; khung hình sau xem lại.
        if (!self.refit && !late) || os::is_dragging(window) {
            return changed;
        }
        self.looked = Instant::now();
        let screens = os::screens();
        if self.refit || !is_seen(now, &screens) {
            self.refit = false;
            let own = os::scale(window);
            let size = now.size().map(|v| v as f32 / own);
            if let Some(to) = place(saved.pos, size.into(), &screens)
                && to != now.pos()
            {
                os::move_to(window, to);
                // Sang màn hình có tỉ lệ khác thì cửa sổ còn đổi cỡ.
                self.settle = SETTLE;
                self.at = None;
                ctx.request_repaint();
            }
        }
        changed
    }
}

impl Back {
    /// Đưa về chỗ cũ, và làm lại tới khi đúng: đổi tỉ lệ màn hình thì winit tự đổi cỡ thêm một lần.
    fn is_done(&mut self, window: Option<isize>) -> bool {
        self.tries += 1;
        let (Some(window), Some(spot)) = (window, &self.home.spot) else {
            return self.tries > SETTLE;
        };
        // Lệnh gửi winit ở khung hình trước còn chưa làm xong.
        if self.tries == 1 {
            return false;
        }
        if spot.holds(window) {
            self.right += 1;
        } else {
            self.right = 0;
            spot.apply(window);
        }
        self.right >= SETTLE || self.tries > TRIES
    }
}

#[cfg(windows)]
mod os {
    use super::{Area, Screen, is_seen, place};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GUI_INMOVESIZE, GUITHREADINFO, GetGUIThreadInfo, GetWindowPlacement, GetWindowRect,
        GetWindowThreadProcessId, IsIconic, IsZoomed, MONITORINFOF_PRIMARY, SW_SHOWMAXIMIZED,
        SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos,
        WINDOWPLACEMENT,
    };

    fn area(r: RECT) -> Area {
        Area {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    fn dpi_scale(dpi: u32) -> f32 {
        if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
    }

    /// `None` khi cửa sổ đang thu nhỏ.
    pub fn rect(window: isize) -> Option<Area> {
        let mut r = RECT::default();
        // SAFETY: `r` là nơi nhận hợp lệ; handle hỏng thì hàm chỉ báo lỗi.
        let ok =
            unsafe { IsIconic(window as HWND) == 0 && GetWindowRect(window as HWND, &mut r) != 0 };
        ok.then(|| area(r))
    }

    pub fn scale(window: isize) -> f32 {
        // SAFETY: handle hỏng thì trả 0.
        dpi_scale(unsafe { GetDpiForWindow(window as HWND) })
    }

    pub fn screens() -> Vec<Screen> {
        unsafe extern "system" fn add(m: HMONITOR, _: HDC, _: *mut RECT, to: LPARAM) -> i32 {
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let (mut x, mut y) = (0, 0);
            // SAFETY: `to` là `list` bên dưới, còn sống suốt lời gọi; các nơi nhận hợp lệ.
            unsafe {
                if GetMonitorInfoW(m, &mut info) != 0 {
                    GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y);
                    (*(to as *mut Vec<Screen>)).push(Screen {
                        work: area(info.rcWork),
                        scale: dpi_scale(x),
                        primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
                    });
                }
            }
            1
        }
        let mut list: Vec<Screen> = Vec::new();
        let to = &raw mut list as LPARAM;
        // SAFETY: hàm chỉ gọi `add` trước khi trả về.
        unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(add), to) };
        list
    }

    /// Người dùng đang kéo hoặc đổi cỡ cửa sổ.
    pub fn is_dragging(window: isize) -> bool {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` là nơi nhận hợp lệ; không cần số tiến trình nên để trống.
        unsafe {
            let thread = GetWindowThreadProcessId(window as HWND, std::ptr::null_mut());
            GetGUIThreadInfo(thread, &mut info) != 0 && info.flags & GUI_INMOVESIZE != 0
        }
    }

    fn set_pos(window: isize, [x, y]: [i32; 2], [w, h]: [i32; 2], more: u32) {
        let flags = SWP_NOACTIVATE | SWP_NOZORDER | more;
        // SAFETY: handle hỏng thì hàm chỉ báo lỗi.
        unsafe { SetWindowPos(window as HWND, std::ptr::null_mut(), x, y, w, h, flags) };
    }

    pub fn move_to(window: isize, pos: [i32; 2]) {
        set_pos(window, pos, [0, 0], SWP_NOSIZE);
    }

    /// Chỗ của cửa sổ lớn.
    #[derive(Clone, Copy)]
    pub struct Spot {
        placement: WINDOWPLACEMENT,
        /// Chữ nhật thật khi không phóng to. Khác `placement` khi cửa sổ đang dán vào cạnh màn hình.
        rect: Area,
    }

    fn placement(window: isize) -> Option<WINDOWPLACEMENT> {
        let mut p = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: `p` là nơi nhận hợp lệ, đã ghi độ dài.
        (unsafe { GetWindowPlacement(window as HWND, &mut p) } != 0).then_some(p)
    }

    impl Spot {
        pub fn of(window: isize) -> Option<Self> {
            Some(Self {
                rect: rect(window)?,
                placement: placement(window)?,
            })
        }

        fn is_maximized(&self) -> bool {
            self.placement.showCmd == SW_SHOWMAXIMIZED as u32
        }

        /// Màn hình cũ đã bị rút thì đưa về màn hình chính.
        fn target(&self) -> Area {
            let screens = screens();
            if is_seen(self.rect, &screens) {
                return self.rect;
            }
            let [w, h] = self.rect.size();
            let primary = screens.iter().find(|s| s.primary);
            let scale = primary.map_or(1.0, |s| s.scale);
            let size = eframe::egui::vec2(w as f32 / scale, h as f32 / scale);
            place(None, size, &screens).map_or(self.rect, |pos| Area::at(pos, [w, h]))
        }

        pub fn apply(&self, window: isize) {
            if self.is_maximized() {
                // SAFETY: `placement` do chính Windows điền.
                unsafe { SetWindowPlacement(window as HWND, &self.placement) };
            } else {
                let to = self.target();
                set_pos(window, to.pos(), to.size(), 0);
            }
        }

        pub fn holds(&self, window: isize) -> bool {
            if !self.is_maximized() {
                return rect(window) == Some(self.target());
            }
            // SAFETY: handle hỏng thì trả 0.
            let zoomed = unsafe { IsZoomed(window as HWND) } != 0;
            let normal = |p: &WINDOWPLACEMENT| area(p.rcNormalPosition);
            zoomed && placement(window).is_some_and(|p| normal(&p) == normal(&self.placement))
        }
    }
}

#[cfg(not(windows))]
mod os {
    use super::{Area, Screen};

    pub fn rect(_: isize) -> Option<Area> {
        None
    }

    pub fn scale(_: isize) -> f32 {
        1.0
    }

    pub fn screens() -> Vec<Screen> {
        Vec::new()
    }

    pub fn is_dragging(_: isize) -> bool {
        false
    }

    pub fn move_to(_: isize, _: [i32; 2]) {}

    #[derive(Clone, Copy)]
    pub struct Spot;

    impl Spot {
        pub fn of(_: isize) -> Option<Self> {
            None
        }

        pub fn apply(&self, _: isize) {}

        pub fn holds(&self, _: isize) -> bool {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Vec2 = vec2(400.0, 200.0);

    fn screen(left: i32, top: i32, w: i32, h: i32, scale: f32, primary: bool) -> Screen {
        Screen {
            work: Area::at([left, top], [w, h]),
            scale,
            primary,
        }
    }

    /// Màn hình chính 100%, màn hình bên trái 150% (toạ độ âm).
    fn two() -> [Screen; 2] {
        [
            screen(-2880, 0, 2880, 1700, 1.5, false),
            screen(0, 0, 1920, 1040, 1.0, true),
        ]
    }

    #[test]
    fn first_time_goes_to_the_corner_of_the_main_screen() {
        assert_eq!(place(None, SIZE, &two()), Some([1496, 816]));
        let big = [screen(0, 0, 2880, 1700, 1.5, true)];
        assert_eq!(place(None, SIZE, &big), Some([2880 - 636, 1700 - 336]));
        assert_eq!(place(None, SIZE, &[]), None);
    }

    #[test]
    fn a_place_still_on_a_screen_is_kept() {
        for pos in [[100, 100], [-2000, 300], [1520, 840], [-600, 1400]] {
            assert_eq!(place(Some(pos), SIZE, &two()), Some(pos), "{pos:?}");
        }
        // Vừa ở 100% nhưng tràn ở 150%: kéo vào cho trọn.
        assert_eq!(place(Some([-500, 1450]), SIZE, &two()), Some([-600, 1400]));
        // Cao thêm vì có lời nhắc: đẩy lên, không để thanh tác vụ che.
        let tall = vec2(400.0, 340.0);
        assert_eq!(place(Some([1500, 840]), tall, &two()), Some([1500, 700]));
    }

    #[test]
    fn a_place_no_longer_seen_goes_to_the_main_screen() {
        let alone = [two()[1]];
        let home = place(None, SIZE, &alone);
        for pos in [
            [-2000, 300],
            [5000, 5000],
            // Chỉ còn ló ra một góc.
            [1880, 1000],
            [-300, 500],
            // Thanh tiêu đề nằm trên mép màn hình: không kéo xuống được.
            [500, -90],
            [i32::MAX, i32::MIN],
            [i32::MIN, i32::MAX],
        ] {
            assert_eq!(place(Some(pos), SIZE, &alone), home, "{pos:?}");
        }
    }

    #[test]
    fn a_window_across_two_screens_is_seen() {
        let side = [
            screen(0, 0, 1920, 1040, 1.0, true),
            screen(1920, 0, 1920, 1040, 1.0, false),
        ];
        assert!(is_seen(Area::at([1720, 300], [400, 200]), &side));
        assert!(!is_seen(Area::at([1720, 300], [400, 200]), &[]));
    }

    #[test]
    fn a_window_larger_than_the_screen_keeps_its_title_bar() {
        let small = [screen(0, 0, 300, 150, 1.0, true)];
        assert_eq!(place(None, SIZE, &small), Some([0, 0]));
    }

    #[cfg(windows)]
    #[test]
    fn windows_reports_at_most_one_main_screen() {
        let list = os::screens();
        assert!(list.iter().filter(|s| s.primary).count() <= 1);
        assert!(list.iter().all(|s| s.scale >= 1.0));
    }
}

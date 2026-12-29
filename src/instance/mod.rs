//! Một cửa sổ TMedia cho mỗi thư mục dữ liệu: mở thêm file thì chuyển sang cửa sổ đang chạy.
//!
//! Đường nhận chỉ mang danh sách đường dẫn; danh sách trống nghĩa là chỉ đưa cửa sổ lên. Mỗi lần gửi
//! kèm một [`Ticket`]: cửa sổ chính lấy được vé thì nó mở file, bên gửi lấy được vé thì bên gửi tự
//! lo. Vé chỉ lấy được một lần, nên không bao giờ cả hai cùng mở hay cùng bỏ, kể cả khi cửa sổ chính
//! đang treo và hết giờ đúng lúc nó tỉnh lại.
//!
//! Vé chỉ được lấy ở [`Inbox::collect`], do `logic()` của cửa sổ gọi: luồng nhận còn sống không có
//! nghĩa là cửa sổ còn sống.

use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::library::scan::sort_paths;
use crate::paths::AppPaths;
use crate::store::{self, Claim};

mod packet;
#[cfg(windows)]
mod pipe;
#[cfg(test)]
mod tests;

/// Cửa sổ chính không nhận trong chừng này thì mở cửa sổ thứ hai.
const PATIENCE: Duration = Duration::from_secs(3);
/// Đã nối được thì chờ ít nhất chừng này, dài hơn hẳn [`LONGEST`].
const ANSWER: Duration = Duration::from_millis(2500);
const RETRY_GAP: Duration = Duration::from_millis(30);
/// Hai lần xem đồng hồ cách nhau quá chừng này: máy đã ngủ (hoặc tiến trình bị đóng băng).
const FROZEN: Duration = Duration::from_secs(2);

/// Chọn nhiều file rồi mở thì Explorer chạy một tiến trình cho mỗi file: yên chừng này thì mở.
const QUIET: Duration = Duration::from_millis(400);
/// Nhưng không chờ quá chừng này kể từ file đầu tiên; file tới sau thì chèn vào danh sách đã mở.
const LONGEST: Duration = Duration::from_millis(1500);
/// Hai tiến trình được chạy cách nhau không quá chừng này là của cùng một lần chọn.
const SAME_CLICK: Duration = Duration::from_secs(1);
/// Đang khởi động, chưa có `logic()`: nhận luôn, trong chừng này.
const STARTING: Duration = Duration::from_secs(10);
/// Vừa có file tới thì gọi cửa sổ dậy đều chừng này cho tới khi nó nhận.
#[cfg(windows)]
const NUDGE: Duration = Duration::from_millis(100);

/// Quyền xử lý một lần gửi.
pub trait Ticket: Send {
    /// Lấy vé. Trong mọi lần gọi, ở mọi tiến trình, chỉ một lần trả true.
    fn take(&self) -> bool;
}

/// Đường dẫn gửi đi được: tuyệt đối, không phải thiết bị (`\\.\...`), không có ký tự NUL.
fn acceptable(path: &Path) -> bool {
    let device = match path.components().next() {
        Some(Component::Prefix(p)) => {
            matches!(p.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_))
        }
        _ => false,
    };
    path.is_absolute() && !device && !path.as_os_str().as_encoded_bytes().contains(&0)
}

/// File exe của TMedia: có khi chính nó lọt vào các đối số.
pub fn is_own_exe(path: &Path) -> bool {
    let exe = std::env::current_exe().ok();
    let own = exe.as_deref().and_then(Path::file_name);
    let same = |a: &std::ffi::OsStr| {
        let is = |b: &std::ffi::OsStr| a.eq_ignore_ascii_case(b);
        is("TMedia.exe".as_ref()) || is("TMedia-Portable.exe".as_ref()) || own.is_some_and(is)
    };
    path.file_name().is_some_and(same)
}

/// Các file cần mở từ đối số dòng lệnh. Đường dẫn tương đối chỉ đúng với thư mục đang đứng lúc
/// này nên phải đổi ngay ở đây.
pub fn files_from(args: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
    args.filter_map(|p| std::path::absolute(p).ok())
        .filter(|p| acceptable(p) && !is_own_exe(p))
        .collect()
}

/// Đo thời gian chờ, và biết máy có ngủ giữa chừng không. Phải gọi [`Self::tick`] đều.
struct Clock {
    last: Instant,
    spent: Duration,
    slept: bool,
}

impl Clock {
    fn new() -> Self {
        Self {
            last: Instant::now(),
            spent: Duration::ZERO,
            slept: false,
        }
    }

    /// Thời gian đã chờ, không tính lúc máy ngủ.
    fn tick(&mut self) -> Duration {
        self.advance(self.last.elapsed())
    }

    fn advance(&mut self, by: Duration) -> Duration {
        self.last += by;
        if by > FROZEN {
            self.slept = true;
        } else {
            self.spent += by;
        }
        self.spent
    }
}

/// Tiến trình này phải mở cửa sổ.
pub struct Entry {
    /// `None`: một cửa sổ khác đang giữ quyền ghi mà không trả lời.
    pub claim: Option<Claim>,
    pub inbox: Inbox,
}

/// Quyết định tiến trình này làm gì. `None`: cửa sổ đang chạy đã nhận, thoát được rồi.
pub fn enter(paths: &AppPaths, files: Vec<PathBuf>) -> Option<Entry> {
    #[cfg(windows)]
    let door = pipe::Door::of(&paths.data_dir);
    #[cfg(windows)]
    let send = |backup: bool, clock: &mut Clock, until: Duration| {
        let door = door.as_ref();
        door.is_some_and(|d| d.send(backup, &files, clock, until))
    };
    let mut clock = Clock::new();
    let claim = loop {
        if let Some(claim) = store::claim(&paths.lock_file(), Duration::ZERO) {
            break Some(claim);
        }
        #[cfg(windows)]
        if send(false, &mut clock, PATIENCE) {
            return None;
        }
        if clock.tick() >= PATIENCE {
            break None;
        }
        thread::sleep(RETRY_GAP);
    };
    let mut inbox = Inbox::new(Instant::now());
    #[cfg(windows)]
    {
        // Cửa sổ thứ hai cũng nhận file: mở 15 file lúc cửa sổ chính treo không ra 15 cửa sổ.
        let backup = claim.is_none();
        inbox.server = door.as_ref().and_then(|d| d.listen(backup, &inbox.shared));
        if backup && inbox.server.is_none() {
            // Có cửa sổ dự phòng rồi. Nó có thể đang bận nhận của tiến trình khác.
            let until = clock.tick() + PATIENCE;
            while clock.tick() < until {
                if send(true, &mut clock, until) {
                    return None;
                }
                thread::sleep(RETRY_GAP);
            }
        }
    }
    let born = born_now();
    inbox.shared.lock().add_own(files, born, clock.slept);
    Some(Entry { claim, inbox })
}

#[cfg(windows)]
fn born_now() -> Duration {
    pipe::born(std::process::id())
}
#[cfg(not(windows))]
fn born_now() -> Duration {
    Duration::ZERO
}

/// Một lần gửi, của tiến trình khác hoặc của chính dòng lệnh này.
struct Batch {
    paths: Vec<PathBuf>,
    /// Lúc tiến trình gửi được chạy.
    born: Duration,
    arrived: Instant,
    /// Số lần máy đã ngủ lúc bắt đầu nhận. `None`: máy ngủ trong lúc chuyển.
    sleeps: Option<u64>,
    /// `None`: đã là của cửa sổ này.
    ticket: Option<Box<dyn Ticket>>,
}

/// Các file đã nhận, phải mở.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub paths: Vec<PathBuf>,
    /// Cùng số là cùng một lần chọn trong Explorer: phần tới sau chèn vào danh sách đã mở.
    pub group: u64,
    /// `None`: máy đã ngủ trong lúc chờ, không được tự phát.
    pub sleeps: Option<u64>,
}

type Wake = Arc<dyn Fn() + Send + Sync>;
type Sleeps = Arc<dyn Fn() -> u64 + Send + Sync>;

struct State {
    closed: bool,
    /// Chưa tới lần [`Inbox::collect`] đầu tiên.
    starting: Option<Instant>,
    waiting: Vec<Batch>,
    group: u64,
    /// Khoảng thời gian chạy của các tiến trình trong nhóm gần nhất.
    span: Option<(Duration, Duration)>,
    raise: bool,
    wake: Option<Wake>,
    sleeps: Option<Sleeps>,
}

impl State {
    fn sleeps(&self) -> u64 {
        self.sleeps.as_ref().map_or(0, |f| f())
    }

    fn add_own(&mut self, paths: Vec<PathBuf>, born: Duration, slept: bool) {
        if !paths.is_empty() {
            self.waiting.push(Batch {
                paths,
                born,
                arrived: Instant::now(),
                sleeps: (!slept).then_some(0),
                ticket: None,
            });
        }
    }

    /// Đã đóng thì bỏ `batch` mà không lấy vé: bên gửi tự lo.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn add(&mut self, mut batch: Batch) {
        if self.closed {
            return;
        }
        if self.starting.is_some_and(|t| t.elapsed() < STARTING)
            && !batch.ticket.take().is_none_or(|t| t.take())
        {
            return;
        }
        self.raise = true;
        self.waiting.push(batch);
    }

    /// Nhóm của tiến trình được chạy lúc `born`.
    fn join(&mut self, born: Duration) -> u64 {
        let near = |(first, last): (Duration, Duration)| {
            born + SAME_CLICK >= first && born <= last + SAME_CLICK
        };
        match &mut self.span {
            Some(span) if near(*span) => *span = (span.0.min(born), span.1.max(born)),
            span => {
                *span = Some((born, born));
                self.group += 1;
            }
        }
        self.group
    }

    fn wait(&self, now: Instant) -> Option<Duration> {
        let arrived = || self.waiting.iter().map(|b| b.arrived);
        let quiet = arrived().max()? + QUIET;
        let longest = arrived().min()? + LONGEST;
        Some(quiet.min(longest).saturating_duration_since(now))
    }

    fn collect(&mut self, now: Instant) -> Vec<Delivery> {
        self.starting = None;
        let sleeps = self.sleeps();
        // Không có file nào thì chỉ là đưa cửa sổ lên: không việc gì phải chờ.
        self.waiting.retain(|b| {
            let bare = b.paths.is_empty();
            if bare && let Some(t) = &b.ticket {
                t.take();
            }
            !bare
        });
        if self.wait(now).is_none_or(|w| !w.is_zero()) {
            return Vec::new();
        }
        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.retain(|b| b.ticket.as_ref().is_none_or(|t| t.take()));
        waiting.sort_by_key(|b| b.born);
        let mut out: Vec<(Delivery, usize)> = Vec::new();
        for b in waiting {
            let group = self.join(b.born);
            let asked = b.sleeps.filter(|s| *s == sleeps);
            match out.last_mut() {
                Some((d, parts)) if d.group == group => {
                    d.paths.extend(b.paths);
                    d.sleeps = d.sleeps.and(asked);
                    *parts += 1;
                }
                _ => {
                    let d = Delivery {
                        paths: b.paths,
                        group,
                        sleeps: asked,
                    };
                    out.push((d, 1));
                }
            }
        }
        let sorted = out.into_iter().map(|(mut d, parts)| {
            // Một tiến trình thì giữ thứ tự người dùng gõ; nhiều tiến trình thì thứ tự chạy của
            // Explorer không nói lên gì.
            if parts > 1 {
                sort_paths(&mut d.paths);
            }
            d
        });
        sorted.collect()
    }
}

struct Shared(Mutex<State>);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Nơi các file mở từ ngoài cửa sổ nằm chờ.
pub struct Inbox {
    shared: Arc<Shared>,
    #[cfg(windows)]
    server: Option<pipe::Server>,
}

impl Inbox {
    fn new(now: Instant) -> Self {
        let state = State {
            closed: false,
            starting: Some(now),
            waiting: Vec::new(),
            group: 0,
            span: None,
            raise: false,
            wake: None,
            sleeps: None,
        };
        Self {
            shared: Arc::new(Shared(Mutex::new(state))),
            #[cfg(windows)]
            server: None,
        }
    }

    /// Chỉ có các file của dòng lệnh này, không nhận từ đâu khác.
    pub fn local(files: Vec<PathBuf>) -> Self {
        let inbox = Self::new(Instant::now());
        let state = || inbox.shared.lock();
        state().add_own(files, Duration::ZERO, false);
        inbox
    }

    /// `wake` làm `logic()` chạy; `sleeps` là số lần máy đã ngủ.
    pub fn attach(
        &self,
        wake: impl Fn() + Send + Sync + 'static,
        sleeps: impl Fn() -> u64 + Send + Sync + 'static,
    ) {
        let mut state = self.shared.lock();
        state.wake = Some(Arc::new(wake));
        state.sleeps = Some(Arc::new(sleeps));
    }

    /// Các file tới lượt mở. Lấy vé ở đây: mọi file trả về đều là của cửa sổ này.
    pub fn collect(&self, now: Instant) -> Vec<Delivery> {
        self.shared.lock().collect(now)
    }

    /// Có tiến trình vừa gửi: phải đưa cửa sổ lên. Chỉ trả true một lần.
    pub fn take_raise(&self) -> bool {
        std::mem::take(&mut self.shared.lock().raise)
    }

    /// Còn phải chờ chừng này nữa mới tới lượt. `None`: không có gì đang chờ.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        self.shared.lock().wait(now)
    }

    /// App sắp đóng: thôi nhận, và trả lại những lần gửi chưa nhận.
    pub fn close(&mut self) {
        let waiting = {
            let mut state = self.shared.lock();
            state.closed = true;
            state.wake = None;
            std::mem::take(&mut state.waiting)
        };
        drop(waiting);
        #[cfg(windows)]
        {
            self.server = None;
        }
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.close();
    }
}

/// Đặt tên cho tiến trình của bản cài, trùng với tên ghi trong lối tắt: bảng nhạc của Windows hiện
/// "TMedia" thay vì tên file exe. Bản portable và file exe chạy lẻ giữ nguyên.
pub fn name_process(paths: &AppPaths) {
    #[cfg(windows)]
    if paths.is_installed() {
        use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
        // SAFETY: chuỗi UTF-16 hằng, kết thúc bằng 0.
        unsafe { SetCurrentProcessExplicitAppUserModelID(windows_sys::w!("TMedia")) };
    }
    #[cfg(not(windows))]
    let _ = paths;
}

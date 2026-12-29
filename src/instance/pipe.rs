//! Named pipe giữa các tiến trình TMedia của cùng một người dùng, cùng phiên đăng nhập và cùng thư
//! mục dữ liệu. Mọi lần đọc, ghi đều có giới hạn thời gian: bên kia có thể đang bị đóng băng.
//!
//! Bên nhận không trả lời gì: nó chỉ đóng đường nối khi đã quyết định xong, và bên gửi biết kết quả
//! bằng cách thử lấy vé.

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, FILETIME, GENERIC_READ,
    GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetProcessTimes, INFINITE, OpenEventW, OpenProcess,
    OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use super::packet::{self, HEAD};
use super::{ANSWER, Batch, Clock, NUDGE, Shared, Ticket};

/// Thời gian đọc hoặc ghi trọn một lần gửi.
const TRANSFER: Duration = Duration::from_secs(1);
/// Bên gửi xem đồng hồ đều chừng này trong lúc chờ.
const SLICE: Duration = Duration::from_millis(50);
/// Số lần gửi được đọc cùng lúc. Nhiều hơn thì đóng đường nối, bên gửi thử lại.
const MAX_READERS: usize = 64;
/// Cửa sổ không nhận trong chừng này thì thôi gọi nó dậy: bên gửi đã bỏ cuộc từ lâu.
const NUDGE_FOR: Duration = Duration::from_secs(10);
const PIPE_BUFFER: u32 = 64 * 1024;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn raw(h: &OwnedHandle) -> HANDLE {
    h.as_raw_handle()
}

/// Nhận handle vừa mở. `None`: mở hỏng.
fn own(h: HANDLE) -> Option<OwnedHandle> {
    let ok = !h.is_null() && h != INVALID_HANDLE_VALUE;
    // SAFETY: handle hợp lệ vừa nhận từ Windows, chưa ai giữ.
    ok.then(|| unsafe { OwnedHandle::from_raw_handle(h) })
}

fn event(manual: bool, set: bool) -> Option<OwnedHandle> {
    // SAFETY: không tên, không thuộc tính bảo mật.
    own(unsafe { CreateEventW(ptr::null(), manual.into(), set.into(), ptr::null()) })
}

/// Vùng nhớ Windows cấp, phải trả bằng `LocalFree`.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: con trỏ do Windows cấp bằng LocalAlloc, chỉ trả một lần.
        unsafe { LocalFree(self.0) };
    }
}

fn sid_text(sid: PSID) -> Option<String> {
    let mut text = ptr::null_mut();
    // SAFETY: `sid` hợp lệ, `text` nhận chuỗi kết thúc bằng 0 mà ta phải trả.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return None;
    }
    let _free = Local(text.cast());
    // SAFETY: như trên.
    let units = unsafe {
        let n = (0..).take_while(|&i| *text.add(i) != 0).count();
        std::slice::from_raw_parts(text, n)
    };
    String::from_utf16(units).ok()
}

/// SID của người dùng đang chạy tiến trình này.
fn my_sid() -> Option<String> {
    let mut token = ptr::null_mut();
    // SAFETY: handle giả của tiến trình hiện tại luôn hợp lệ.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = own(token)?;
    // Đủ cho TOKEN_USER kèm SID dài nhất (68 byte), căn theo con trỏ.
    let mut buf = [0u64; 16];
    let mut used = 0;
    // SAFETY: `buf` đủ chỗ và đúng căn cho TOKEN_USER.
    unsafe {
        let ok = GetTokenInformation(
            raw(&token),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut used,
        );
        (ok != 0).then(|| sid_text((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid))?
    }
}

/// Chủ của pipe ở đầu bên kia.
fn owner(pipe: &OwnedHandle) -> Option<String> {
    let mut sid: PSID = ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: các nơi nhận hợp lệ; `sid` trỏ vào trong `sd`, nên `sd` được giữ tới khi đọc xong.
    let code = unsafe {
        GetSecurityInfo(
            raw(pipe),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut sid,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sd,
        )
    };
    if code != 0 {
        return None;
    }
    let _free = Local(sd);
    sid_text(sid)
}

/// Quyền chỉ dành cho đúng một người dùng.
struct OnlyMe {
    sd: Local,
}

impl OnlyMe {
    fn new(sid: &str) -> Option<Self> {
        let text = wide(&format!("O:{sid}D:P(A;;GA;;;{sid})"));
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: chuỗi kết thúc bằng 0, `sd` là nơi nhận hợp lệ.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        (ok != 0).then(|| Self { sd: Local(sd) })
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: 0,
        }
    }
}

/// Lúc tiến trình `pid` được chạy. Không hỏi được thì coi như vừa chạy.
pub(super) fn born(pid: u32) -> Duration {
    let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut start, mut a, mut b, mut c) = (zero, zero, zero, zero);
    // SAFETY: các nơi nhận hợp lệ; handle còn mở suốt lời gọi.
    let known = own(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }).is_some_and(
        |p| unsafe { GetProcessTimes(raw(&p), &mut start, &mut a, &mut b, &mut c) } != 0,
    );
    if known {
        return Duration::from_nanos(ticks(start) * 100);
    }
    let epoch = Duration::from_secs(11_644_473_600);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    epoch + now.unwrap_or_default()
}

// ---------- đọc và ghi có giới hạn thời gian ----------

/// Một lần đọc, ghi hay chờ nối đang chạy trên `file`. Bỏ đi thì huỷ và chờ Windows buông bộ đệm.
struct Io<'a> {
    file: &'a OwnedHandle,
    ov: Box<OVERLAPPED>,
    done: OwnedHandle,
    pending: bool,
}

impl<'a> Io<'a> {
    /// `start` gọi hàm của Windows, trả BOOL. `None`: hỏng ngay.
    fn start(
        file: &'a OwnedHandle,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> Option<Self> {
        let done = event(true, false)?;
        let mut ov = Box::new(OVERLAPPED::default());
        ov.hEvent = raw(&done);
        let ok = start(raw(file), &mut *ov) != 0;
        // SAFETY: chỉ đọc mã lỗi của luồng này.
        let pending = !ok && unsafe { GetLastError() } == ERROR_IO_PENDING;
        // Hỏng ngay thì không có gì để chờ hay huỷ, nên không được tạo ra `Self`.
        (ok || pending).then(|| Self {
            file,
            ov,
            done,
            pending: true,
        })
    }

    /// Số byte, khi xong trong `timeout`. `None`: chưa xong; `Some(None)`: hỏng.
    fn wait(&mut self, timeout: Duration) -> Option<Option<usize>> {
        // SAFETY: handle còn mở.
        let r = unsafe { WaitForSingleObject(raw(&self.done), timeout.as_millis() as u32) };
        (r == WAIT_OBJECT_0).then(|| self.finish())
    }

    fn finish(&mut self) -> Option<usize> {
        let mut n = 0;
        self.pending = false;
        // SAFETY: `ov` là của lần gọi này và còn nguyên chỗ.
        let ok = unsafe { GetOverlappedResult(raw(self.file), &*self.ov, &mut n, 1) };
        (ok != 0).then_some(n as usize)
    }
}

impl Drop for Io<'_> {
    fn drop(&mut self) {
        if self.pending {
            // SAFETY: huỷ đúng lần gọi này rồi chờ nó kết thúc, để `ov` và bộ đệm được trả.
            unsafe { CancelIoEx(raw(self.file), &*self.ov) };
            self.finish();
        }
    }
}

/// Đọc đầy `buf` trước `until`.
fn read_full(pipe: &OwnedHandle, buf: &mut [u8], until: Instant) -> bool {
    let mut at = 0;
    while at < buf.len() {
        let rest = &mut buf[at..];
        // SAFETY: `rest` sống lâu hơn `Io`, và `Io` chờ Windows buông nó trước khi biến mất.
        let io = Io::start(pipe, |h, ov| unsafe {
            ReadFile(h, rest.as_mut_ptr(), rest.len() as u32, ptr::null_mut(), ov)
        });
        let left = until.saturating_duration_since(Instant::now());
        match io.and_then(|mut io| io.wait(left)).flatten() {
            Some(n) if n > 0 => at += n,
            _ => return false,
        }
    }
    true
}

fn write_all(pipe: &OwnedHandle, mut bytes: &[u8], until: Instant) -> bool {
    while !bytes.is_empty() {
        // SAFETY: như `read_full`.
        let io = Io::start(pipe, |h, ov| unsafe {
            WriteFile(h, bytes.as_ptr(), bytes.len() as u32, ptr::null_mut(), ov)
        });
        let left = until.saturating_duration_since(Instant::now());
        match io.and_then(|mut io| io.wait(left)).flatten() {
            Some(n) if n > 0 => bytes = &bytes[n.min(bytes.len())..],
            _ => return false,
        }
    }
    true
}

// ---------- vé ----------

/// Event tự tắt, bật sẵn: chờ được nó tức là đã lấy vé, và Windows chỉ cho một bên chờ được.
pub(super) struct EventTicket(OwnedHandle);

fn ticket_name(pid: u32, nonce: u64) -> Vec<u16> {
    wide(&format!(r"Local\TMedia-{pid}-{nonce:016x}"))
}

impl EventTicket {
    fn issue(only_me: &OnlyMe, nonce: u64) -> Option<Self> {
        let name = ticket_name(std::process::id(), nonce);
        // SAFETY: tên kết thúc bằng 0, thuộc tính bảo mật sống qua lời gọi.
        let (h, code) = unsafe {
            let h = CreateEventW(&only_me.attributes(), 0, 1, name.as_ptr());
            (h, GetLastError())
        };
        let ticket = own(h).map(Self);
        ticket.filter(|_| code != ERROR_ALREADY_EXISTS)
    }

    fn open(pid: u32, nonce: u64) -> Option<Self> {
        let name = ticket_name(pid, nonce);
        // SAFETY: tên kết thúc bằng 0.
        own(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) }).map(Self)
    }
}

impl Ticket for EventTicket {
    fn take(&self) -> bool {
        // SAFETY: handle còn mở.
        unsafe { WaitForSingleObject(raw(&self.0), 0) == WAIT_OBJECT_0 }
    }
}

/// Vé kèm đường nối: bỏ đi thì đường nối đóng, và bên gửi biết là đã có quyết định.
struct Caller {
    ticket: EventTicket,
    _line: OwnedHandle,
}

impl Ticket for Caller {
    fn take(&self) -> bool {
        self.ticket.take()
    }
}

// ---------- hai đầu ----------

/// Tên của đường nhận file cho một thư mục dữ liệu.
pub(super) struct Door {
    sid: String,
    name: String,
}

impl Door {
    pub(super) fn of(data_dir: &Path) -> Option<Self> {
        let sid = my_sid()?;
        let mut session = 0;
        // SAFETY: `session` là nơi nhận hợp lệ. Hỏng thì để 0.
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session) };
        let dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        // FNV-1a: phải ra cùng một số ở mọi phiên bản của TMedia.
        let hash = dir
            .to_string_lossy()
            .to_lowercase()
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            });
        let name = format!(r"\\.\pipe\TMedia-{sid}-{session}-{hash:016x}");
        Some(Self { sid, name })
    }

    fn name(&self, backup: bool) -> Vec<u16> {
        wide(&format!("{}{}", self.name, if backup { "-2" } else { "" }))
    }

    /// `None`: tên này đã có người dùng, hoặc Windows không cho.
    pub(super) fn listen(&self, backup: bool, shared: &Arc<Shared>) -> Option<Server> {
        let only_me = OnlyMe::new(&self.sid)?;
        let name = self.name(backup);
        let first = instance(&name, &only_me, true)?;
        let stop = event(true, false)?;
        let stopped = stop.try_clone().ok()?;
        let shared = shared.clone();
        let sid = self.sid.clone();
        let thread = thread::Builder::new()
            .name("tmedia-inbox".into())
            .spawn(move || {
                if let Some(only_me) = OnlyMe::new(&sid) {
                    serve(&name, &only_me, first, &stopped, &shared);
                }
            })
            .ok()?;
        Some(Server {
            stop,
            thread: Some(thread),
        })
    }

    /// Nối vào cửa sổ đang chạy. `None`: không có, hoặc nó đang bận.
    pub(super) fn dial(&self, backup: bool) -> Option<OwnedHandle> {
        let name = self.name(backup);
        // Bên kia không được mượn danh tính của tiến trình này.
        let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
        // SAFETY: tên kết thúc bằng 0.
        own(unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        })
    }

    /// Gửi cho cửa sổ đang chạy, chờ tới khi `clock` đạt `until`. True: nó đã nhận. False: chắc
    /// chắn nó không mở và sẽ không mở các file này.
    pub(super) fn send(
        &self,
        backup: bool,
        paths: &[PathBuf],
        clock: &mut Clock,
        until: Duration,
    ) -> bool {
        static NONCE: AtomicU64 = AtomicU64::new(0);
        let Some(line) = self.dial(backup) else {
            return false;
        };
        if owner(&line).as_deref() != Some(self.sid.as_str()) {
            return false;
        }
        let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
        let only_me = OnlyMe::new(&self.sid);
        let ticket = only_me.and_then(|o| EventTicket::issue(&o, nonce));
        let (Some(ticket), Some(bytes)) = (ticket, packet::encode(nonce, paths)) else {
            return false;
        };
        let mut pid = 0;
        // Tiến trình vừa được người dùng mở có quyền lên trước, và nhường được quyền đó.
        // SAFETY: đường nối còn mở, `pid` là nơi nhận hợp lệ.
        unsafe {
            if GetNamedPipeServerProcessId(raw(&line), &mut pid) != 0 {
                AllowSetForegroundWindow(pid);
            }
        }
        let until = until.max(clock.tick() + ANSWER);
        if write_all(&line, &bytes, Instant::now() + TRANSFER) {
            let mut answer = [0u8; 1];
            // SAFETY: `answer` sống lâu hơn `Io`.
            let mut io = Io::start(&line, |h, ov| unsafe {
                ReadFile(h, answer.as_mut_ptr(), 1, ptr::null_mut(), ov)
            });
            while clock.tick() < until
                && let Some(io) = &mut io
                && io.wait(SLICE).is_none()
            {}
        }
        clock.tick();
        // Quyết định duy nhất nằm ở đây: đường nối đóng hay hết giờ chỉ là lý do để hỏi vé.
        !ticket.take()
    }
}

fn instance(name: &[u16], only_me: &OnlyMe, first: bool) -> Option<OwnedHandle> {
    let first = if first {
        FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        0
    };
    // SAFETY: tên kết thúc bằng 0, thuộc tính bảo mật sống qua lời gọi.
    own(unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | first,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            &only_me.attributes(),
        )
    })
}

/// Luồng nhận. Bỏ đi thì thôi nhận.
pub(super) struct Server {
    stop: OwnedHandle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // SAFETY: handle còn mở.
        unsafe { SetEvent(raw(&self.stop)) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve(
    name: &[u16],
    only_me: &OnlyMe,
    first: OwnedHandle,
    stop: &OwnedHandle,
    shared: &Arc<Shared>,
) {
    let readers = Arc::new(AtomicUsize::new(0));
    let mut next = Some(first);
    loop {
        let Some(pipe) = next.take().or_else(|| instance(name, only_me, false)) else {
            // Hết tài nguyên: thử lại, trừ khi đang đóng.
            // SAFETY: handle còn mở.
            if unsafe { WaitForSingleObject(raw(stop), 100) } == WAIT_OBJECT_0 {
                return;
            }
            continue;
        };
        if !connected(&pipe, stop) {
            // SAFETY: như trên.
            if unsafe { WaitForSingleObject(raw(stop), 0) } == WAIT_OBJECT_0 {
                return;
            }
            continue;
        }
        if readers.fetch_add(1, Ordering::SeqCst) >= MAX_READERS {
            readers.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (busy, shared) = (readers.clone(), shared.clone());
        let spawned = thread::Builder::new()
            .name("tmedia-inbox-read".into())
            .spawn(move || {
                let got = receive(pipe, &shared);
                busy.fetch_sub(1, Ordering::SeqCst);
                if got {
                    nudge(&shared);
                }
            });
        if spawned.is_err() {
            readers.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Chờ có bên nối vào. False: hỏng, hoặc được báo dừng.
fn connected(pipe: &OwnedHandle, stop: &OwnedHandle) -> bool {
    let mut already = false;
    // SAFETY: `ov` sống lâu hơn lời gọi (xem `Io`).
    let io = Io::start(pipe, |h, ov| unsafe {
        let ok = ConnectNamedPipe(h, ov);
        already = ok == 0 && GetLastError() == ERROR_PIPE_CONNECTED;
        ok
    });
    if already {
        return true;
    }
    let Some(mut io) = io else { return false };
    let both = [raw(&io.done), raw(stop)];
    // SAFETY: hai handle còn mở.
    let r = unsafe { WaitForMultipleObjects(2, both.as_ptr(), 0, INFINITE) };
    r == WAIT_OBJECT_0 && io.finish().is_some()
}

/// Đọc một lần gửi và để nó chờ cửa sổ. Sai hay dở dang thì đóng đường nối, không đụng tới vé.
fn receive(line: OwnedHandle, shared: &Shared) -> bool {
    let sleeps = shared.lock().sleeps();
    let until = Instant::now() + TRANSFER;
    let mut pid = 0;
    // SAFETY: đường nối còn mở, `pid` là nơi nhận hợp lệ.
    if unsafe { GetNamedPipeClientProcessId(raw(&line), &mut pid) } == 0 {
        return false;
    }
    let mut head = [0; HEAD];
    if !read_full(&line, &mut head, until) {
        return false;
    }
    let Some(head) = packet::head(&head) else {
        return false;
    };
    let mut body = vec![0; head.bytes];
    if !read_full(&line, &mut body, until) {
        return false;
    }
    let (Some(paths), Some(ticket)) = (
        packet::body(&head, &body),
        EventTicket::open(pid, head.nonce),
    ) else {
        return false;
    };
    shared.lock().add(Batch {
        paths,
        born: born(pid),
        arrived: Instant::now(),
        sleeps: Some(sleeps),
        ticket: Some(Box::new(Caller {
            ticket,
            _line: line,
        })),
    });
    true
}

/// Gọi cửa sổ dậy cho tới khi không còn gì chờ: đang thu nhỏ thì không có gì khác làm `logic()` chạy.
fn nudge(shared: &Shared) {
    let start = Instant::now();
    loop {
        let wake = {
            let state = shared.lock();
            let busy = !state.waiting.is_empty() || state.raise;
            state.wake.clone().filter(|_| busy)
        };
        let Some(wake) = wake.filter(|_| start.elapsed() < NUDGE_FOR) else {
            return;
        };
        wake();
        thread::sleep(NUDGE);
    }
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;

    /// Gửi dữ liệu thô rồi chờ bên nhận đóng đường nối. False: nó không đóng trong `patience`.
    pub fn send_raw(line: &OwnedHandle, bytes: &[u8], patience: Duration) -> bool {
        write_all(line, bytes, Instant::now() + patience);
        let mut answer = [0u8; 1];
        // SAFETY: `answer` sống lâu hơn `Io`.
        let io = Io::start(line, |h, ov| unsafe {
            ReadFile(h, answer.as_mut_ptr(), 1, ptr::null_mut(), ov)
        });
        io.is_none_or(|mut io| io.wait(patience).is_some())
    }

    /// Hai đầu của cùng một vé, mở qua tên như giữa hai tiến trình.
    pub fn ticket_pair(nonce: u64) -> (EventTicket, EventTicket) {
        let only_me = OnlyMe::new(&my_sid().expect("sid")).expect("quyền");
        let mine = EventTicket::issue(&only_me, nonce).expect("vé");
        let theirs = EventTicket::open(std::process::id(), nonce).expect("mở vé");
        (mine, theirs)
    }
}

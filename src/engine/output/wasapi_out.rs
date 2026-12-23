//! WASAPI Shared và Exclusive, event-driven. COM và mọi đối tượng WASAPI sống trong luồng output.
//!
//! Shared ghi phần trống theo padding. Exclusive có hai buffer luân phiên: mỗi sự kiện ghi
//! trọn một buffer, không dùng padding.
//!
//! Vòng lặp phát không cấp phát (bộ đệm cấp sẵn), không khoá, không log; chỉ đọc ring và atomic.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasapi::{
    AudioClient, AudioRenderClient, Device, DeviceEnumerator, DeviceState, Direction, Handle,
    SampleType, ShareMode as WasapiShareMode, StreamMode, WasapiError, WaveFormat,
    calculate_period_100ns,
};

use super::fill::{FillState, fill};
use super::{
    DeviceInfo, DopFillState, NegotiatedFormat, Output, OutputError, OutputRequest, OutputShared,
    SampleLayout, ShareMode, WireFormat, encode_dop, encode_pcm, fill_dop, hresult,
};

/// Bộ đệm thiết bị yêu cầu (100 ns): 50 ms.
const BUFFER_HNS: i64 = 500_000;
/// Chờ sự kiện tối đa; hết giờ thì kiểm tra thiết bị còn sống không.
const EVENT_TIMEOUT_MS: u32 = 200;
/// Exclusive: hết giờ chừng này lần liên tiếp thì coi như driver đã ngừng gọi (1 s).
const MAX_EXCLUSIVE_TIMEOUTS: u32 = 5;
/// Thiết bị bận: thử lại (vd. driver chưa kịp nhả sau lần đóng trước).
const BUSY_RETRIES: u32 = 5;
const BUSY_DELAY: Duration = Duration::from_millis(100);
/// Chờ luồng output báo kết quả mở.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Chờ luồng output thoát khi đóng; quá thì bỏ lại luồng (driver kẹt không được làm treo app).
const JOIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Thời gian tối đa để ramp xuống và phát nốt bộ đệm trước khi dừng stream.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(300);

/// Chờ luồng kết thúc tối đa `timeout`. Quá thì thả handle (luồng tự chạy tiếp tới khi thoát).
fn join_bounded(handle: JoinHandle<()>, timeout: Duration) {
    let t = Instant::now();
    while !handle.is_finished() {
        if t.elapsed() >= timeout {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let _ = handle.join();
}

/// Luôn báo kết thúc cho decode, kể cả khi luồng output panic (khi đó báo thêm `failed`).
struct FinishGuard(Arc<OutputShared>);

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.mark_failed();
        }
        self.0.mark_finished();
    }
}

impl From<WasapiError> for OutputError {
    fn from(e: WasapiError) -> Self {
        match &e {
            WasapiError::Windows(w) => {
                OutputError::from_hresult(w.code().0 as u32, w.message().to_string())
            }
            _ => OutputError::other(e),
        }
    }
}

/// Phân loại lỗi khi hỏi hoặc mở định dạng.
fn format_error(e: WasapiError, rate: u32, channels: u16) -> OutputError {
    match &e {
        WasapiError::Windows(w) => OutputError::from_format_hresult(
            w.code().0 as u32,
            w.message().to_string(),
            rate,
            channels,
        ),
        _ => e.into(),
    }
}

/// Chạy `f`; thiết bị bận thì chờ rồi thử lại, tối đa `retries` lần nữa. Bỏ cuộc sớm khi `stop`.
fn retry_busy<T>(
    retries: u32,
    delay: Duration,
    stop: &AtomicBool,
    mut f: impl FnMut() -> Result<T, OutputError>,
) -> Result<T, OutputError> {
    let mut left = retries;
    loop {
        match f() {
            Err(OutputError::Busy) if left > 0 && !stop.load(Ordering::Acquire) => {
                left -= 1;
                thread::sleep(delay);
            }
            r => return r,
        }
    }
}

/// Thử lần lượt từng dạng mẫu. Chỉ "không nhận định dạng" mới thử dạng kế, lỗi khác trả ngay.
/// Bị từ chối hết thì trả lỗi đầu tiên.
fn first_accepted<T>(
    layouts: &[SampleLayout],
    mut open: impl FnMut(SampleLayout) -> Result<T, OutputError>,
) -> Result<(T, SampleLayout), OutputError> {
    let mut rejected = None;
    for &l in layouts {
        match open(l) {
            Ok(t) => return Ok((t, l)),
            Err(e @ OutputError::FormatRejected { .. }) => {
                rejected.get_or_insert(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(rejected.unwrap_or_else(|| OutputError::other("không có dạng mẫu nào để thử")))
}

/// Phát hiện luồng output thức dậy trễ: hai sự kiện cách nhau quá 1,5 chu kỳ.
struct LateMeter {
    limit: Duration,
    last: Option<Instant>,
}

impl LateMeter {
    fn new(buffer_frames: u32, rate: u32) -> Self {
        Self {
            limit: Duration::from_secs_f64(1.5 * f64::from(buffer_frames) / f64::from(rate.max(1))),
            last: None,
        }
    }

    /// Gọi mỗi khi có sự kiện. Trả true nếu lần này trễ.
    fn tick(&mut self, now: Instant) -> bool {
        let late = self
            .last
            .is_some_and(|t| now.duration_since(t) > self.limit);
        self.last = Some(now);
        late
    }
}

/// Mở Exclusive một dạng mẫu, chu kỳ mặc định của thiết bị.
fn open_exclusive(
    device: &Device,
    rate: u32,
    channels: u16,
    layout: SampleLayout,
) -> Result<AudioClient, OutputError> {
    let rejected = |e| format_error(e, rate, channels);
    let mut client = device.get_iaudioclient()?;
    let wanted = WaveFormat::new(
        layout.container_bytes() * 8,
        usize::from(layout.valid_bits()),
        SampleType::Int,
        rate as usize,
        usize::from(channels),
        None,
    );
    let format = match client.is_supported_exclusive_with_quirks(&wanted) {
        Ok(f) => f,
        // Hàm trên gộp mọi lỗi làm một: hỏi lại một lần để lấy mã lỗi thật.
        Err(_) => {
            client
                .is_supported(&wanted, WasapiShareMode::Exclusive)
                .map_err(rejected)?;
            wanted
        }
    };
    let (period_hns, _) = client.get_device_period()?;
    let mode = StreamMode::EventsExclusive { period_hns };
    match client.initialize_client(&format, Direction::Render, mode, None) {
        Ok(()) => Ok(client),
        Err(WasapiError::Windows(w)) if w.code().0 as u32 == hresult::BUFFER_SIZE_NOT_ALIGNED => {
            // Thiết bị cho biết số frame đã căn; tính lại chu kỳ rồi mở bằng client mới.
            let frames = client.get_buffer_size()?;
            drop(client);
            let period_hns = calculate_period_100ns(i64::from(frames), i64::from(rate));
            let mut client = device.get_iaudioclient()?;
            let mode = StreamMode::EventsExclusive { period_hns };
            client
                .initialize_client(&format, Direction::Render, mode, None)
                .map_err(rejected)?;
            Ok(client)
        }
        Err(e) => Err(rejected(e)),
    }
}

fn open_shared(device: &Device, rate: u32, channels: u16) -> Result<AudioClient, OutputError> {
    let mut client = device.get_iaudioclient()?;
    let format = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        rate as usize,
        usize::from(channels),
        None,
    );
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: BUFFER_HNS,
    };
    client
        .initialize_client(&format, Direction::Render, mode, None)
        .map_err(|e| format_error(e, rate, channels))?;
    Ok(client)
}

/// Nâng ưu tiên luồng theo MMCSS "Pro Audio". Lỗi thì bỏ qua, vẫn phát.
struct Mmcss(windows_sys::Win32::Foundation::HANDLE);

impl Mmcss {
    fn register() -> Option<Self> {
        use windows_sys::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
        let name: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
        let mut index = 0u32;
        // SAFETY: `name` là chuỗi UTF-16 kết thúc bằng 0 và sống qua lời gọi.
        let h = unsafe { AvSetMmThreadCharacteristicsW(name.as_ptr(), &mut index) };
        if h.is_null() { None } else { Some(Self(h)) }
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Threading::AvRevertMmThreadCharacteristics;
        // SAFETY: handle lấy từ AvSetMmThreadCharacteristicsW trong chính luồng này.
        unsafe {
            AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

pub(super) fn list_devices() -> Result<Vec<DeviceInfo>, OutputError> {
    // Luồng riêng để luôn ở MTA, không phụ thuộc kiểu COM của luồng gọi (luồng UI).
    thread::Builder::new()
        .name("tmedia-devlist".into())
        .spawn(|| {
            let _ = wasapi::initialize_mta();
            enumerate()
        })
        .map_err(OutputError::other)?
        .join()
        .map_err(|_| OutputError::other("luồng liệt kê thiết bị bị panic"))?
}

fn enumerate() -> Result<Vec<DeviceInfo>, OutputError> {
    let en = DeviceEnumerator::new()?;
    let default_id = en
        .get_default_device(Direction::Render)
        .ok()
        .and_then(|d| d.get_id().ok());
    let mut out = Vec::new();
    for dev in &en.get_device_collection(Direction::Render)? {
        // Một thiết bị lỗi không được làm hỏng cả danh sách.
        let Ok(dev) = dev else { continue };
        let Ok(id) = dev.get_id() else { continue };
        let name = dev.get_friendlyname().unwrap_or_else(|_| id.clone());
        out.push(DeviceInfo {
            is_default: default_id.as_deref() == Some(id.as_str()),
            id,
            name,
        });
    }
    Ok(out)
}

pub struct WasapiOutput {
    thread: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    negotiated: NegotiatedFormat,
}

impl Output for WasapiOutput {
    fn negotiated(&self) -> &NegotiatedFormat {
        &self.negotiated
    }

    fn stop(self: Box<Self>) {
        drop(self);
    }
}

impl Drop for WasapiOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            join_bounded(t, JOIN_TIMEOUT);
        }
    }
}

type Ready = mpsc::SyncSender<Result<NegotiatedFormat, OutputError>>;

pub(super) fn open(
    req: OutputRequest,
    rx: rtrb::Consumer<f32>,
    shared: Arc<OutputShared>,
) -> Result<Box<dyn Output>, OutputError> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = thread::Builder::new()
        .name("tmedia-output".into())
        .spawn(move || run(req, rx, shared, stop_thread, ready_tx))
        .map_err(OutputError::other)?;
    match ready_rx.recv_timeout(OPEN_TIMEOUT) {
        Ok(Ok(negotiated)) => Ok(Box::new(WasapiOutput {
            thread: Some(handle),
            stop,
            negotiated,
        })),
        Ok(Err(e)) => {
            join_bounded(handle, JOIN_TIMEOUT);
            Err(e)
        }
        Err(_) => {
            // Không join: luồng có thể đang kẹt trong driver. Nó sẽ thoát khi thấy `stop`.
            stop.store(true, Ordering::Release);
            Err(OutputError::Timeout)
        }
    }
}

fn run(
    req: OutputRequest,
    mut rx: rtrb::Consumer<f32>,
    shared: Arc<OutputShared>,
    stop: Arc<AtomicBool>,
    ready: Ready,
) {
    let _finish = FinishGuard(shared.clone());
    let _mmcss = Mmcss::register();
    let _ = wasapi::initialize_mta();
    let opened = retry_busy(BUSY_RETRIES, BUSY_DELAY, &stop, || {
        Stream::setup(&req, &shared)
    });
    let result = match opened {
        Ok(mut stream) => {
            let _ = ready.send(Ok(stream.negotiated.clone()));
            let r = stream.play(&mut rx, &shared, &stop);
            let _ = stream.client.stop_stream();
            r
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            Ok(())
        }
    };
    match result {
        Ok(()) => {}
        Err(OutputError::DeviceLost) => shared.mark_device_lost(),
        Err(_) => shared.mark_failed(),
    }
    // `_finish` đặt finished khi ra khỏi hàm.
}

/// Phần lấp buffer theo dạng dữ liệu: PCM (volume, ramp) hoặc DoP (nguyên từng bit).
enum Feed {
    Pcm { st: FillState, buf: Vec<f32> },
    Dop { st: DopFillState, buf: Vec<u32> },
}

impl Feed {
    fn new(req: &OutputRequest, samples: usize, shared: &OutputShared) -> Self {
        match req.wire {
            WireFormat::Pcm => Feed::Pcm {
                st: FillState::new(req.channels, req.sample_rate, shared),
                buf: vec![0.0; samples],
            },
            WireFormat::Dop => Feed::Dop {
                st: DopFillState::new(req.channels, req.sample_rate, shared),
                buf: vec![0; samples],
            },
        }
    }

    fn begin_close(&mut self) {
        match self {
            Feed::Pcm { st, .. } => st.begin_close(),
            Feed::Dop { st, .. } => st.begin_close(),
        }
    }

    fn close_done(&self) -> bool {
        match self {
            Feed::Pcm { st, .. } => st.close_done(),
            Feed::Dop { st, .. } => st.close_done(),
        }
    }
}

struct Stream {
    device: Device,
    client: AudioClient,
    render: AudioRenderClient,
    event: Handle,
    buffer_frames: u32,
    /// Số lần lặp mỗi mẫu khi ghi (mono ra 2 kênh ở Exclusive: 2).
    repeat: usize,
    channels: usize,
    late: LateMeter,
    bbuf: Vec<u8>,
    feed: Feed,
    negotiated: NegotiatedFormat,
}

impl Stream {
    fn setup(req: &OutputRequest, shared: &OutputShared) -> Result<Self, OutputError> {
        let en = DeviceEnumerator::new()?;
        let device = match &req.device_id {
            Some(id) => en
                .get_device(id)
                .map_err(|_| OutputError::DeviceNotFound(id.clone()))?,
            None => en.get_default_device(Direction::Render)?,
        };
        if !matches!(device.get_state(), Ok(DeviceState::Active)) {
            return Err(OutputError::DeviceNotFound(
                req.device_id.clone().unwrap_or_else(|| "mặc định".into()),
            ));
        }
        let device_id = device.get_id()?;
        let device_name = device
            .get_friendlyname()
            .unwrap_or_else(|_| device_id.clone());
        let (client, layout, repeat, mixer_rate) = match req.mode {
            ShareMode::Shared => {
                let client = open_shared(&device, req.sample_rate, req.channels)?;
                let mixer = client.get_mixformat().map_or(0, |f| f.get_samplespersec());
                (client, SampleLayout::F32, 1, mixer)
            }
            ShareMode::Exclusive => {
                // DAC thường không nhận mono: nhân đôi thành 2 kênh, vẫn đúng từng bit.
                let repeat = if req.channels == 1 { 2 } else { 1 };
                let ch = req.channels * repeat;
                let layouts: &[SampleLayout] = match req.wire {
                    WireFormat::Pcm => &SampleLayout::PCM_EXCLUSIVE,
                    WireFormat::Dop => &SampleLayout::DOP,
                };
                let (client, layout) =
                    first_accepted(layouts, |l| open_exclusive(&device, req.sample_rate, ch, l))?;
                (client, layout, repeat, 0)
            }
        };
        let event = client.set_get_eventhandle()?;
        let render = client.get_audiorenderclient()?;
        let buffer_frames = client.get_buffer_size()?;
        let channels = usize::from(req.channels);
        let samples = buffer_frames as usize * channels;

        Ok(Self {
            device,
            client,
            render,
            event,
            buffer_frames,
            repeat: usize::from(repeat),
            channels,
            late: LateMeter::new(buffer_frames, req.sample_rate),
            bbuf: vec![0; samples * usize::from(repeat) * layout.container_bytes()],
            feed: Feed::new(req, samples, shared),
            negotiated: NegotiatedFormat {
                device_id,
                device_name,
                mode: req.mode,
                wire: req.wire,
                sample_rate: req.sample_rate,
                channels: req.channels * repeat,
                layout,
                mixer_rate,
                buffer_frames,
            },
        })
    }

    /// Ghi `frames` frame vào thiết bị. Không cấp phát.
    fn write(
        &mut self,
        frames: u32,
        padding: u32,
        rx: &mut rtrb::Consumer<f32>,
        shared: &OutputShared,
    ) -> Result<(), OutputError> {
        let n = frames as usize * self.channels;
        if n == 0 {
            return Ok(());
        }
        let layout = self.negotiated.layout;
        let bytes = &mut self.bbuf[..n * self.repeat * layout.container_bytes()];
        match &mut self.feed {
            Feed::Pcm { st, buf } => {
                fill(st, rx, shared, &mut buf[..n], padding);
                encode_pcm(&buf[..n], layout, self.repeat, bytes);
            }
            Feed::Dop { st, buf } => {
                fill_dop(st, rx, shared, &mut buf[..n], padding);
                encode_dop(&buf[..n], layout, self.repeat, bytes);
            }
        }
        self.render.write_to_device(bytes, None)?;
        Ok(())
    }

    fn play(
        &mut self,
        rx: &mut rtrb::Consumer<f32>,
        shared: &OutputShared,
        stop: &AtomicBool,
    ) -> Result<(), OutputError> {
        // Lấp đầy trước khi chạy để không bắt đầu bằng bộ đệm rỗng.
        self.write(self.buffer_frames, 0, rx, shared)?;
        self.client.start_stream()?;
        let exclusive = self.negotiated.mode == ShareMode::Exclusive;
        let mut timeouts = 0;
        let mut close_deadline: Option<Instant> = None;
        loop {
            if close_deadline.is_none() && stop.load(Ordering::Acquire) {
                // Ramp xuống 0 (DoP: phát im lặng 0x69) rồi chờ thiết bị phát hết trước khi stop_stream.
                self.feed.begin_close();
                close_deadline = Some(Instant::now() + CLOSE_TIMEOUT);
            }
            if let Some(d) = close_deadline
                && (self.feed.close_done() || Instant::now() >= d)
            {
                return Ok(());
            }
            match self.event.wait_for_event(EVENT_TIMEOUT_MS) {
                Ok(()) => {
                    timeouts = 0;
                    if exclusive && self.late.tick(Instant::now()) {
                        shared.add_late_wake();
                    }
                }
                Err(WasapiError::EventTimeout) => {
                    if !matches!(self.device.get_state(), Ok(DeviceState::Active)) {
                        return Err(OutputError::DeviceLost);
                    }
                    if exclusive {
                        // Không có sự kiện thì chưa có buffer trống: không được ghi.
                        timeouts += 1;
                        if timeouts >= MAX_EXCLUSIVE_TIMEOUTS {
                            return Err(OutputError::Timeout);
                        }
                        continue;
                    }
                }
                Err(e) => return Err(e.into()),
            }
            if exclusive {
                // Buffer kia đang phát, nên thiết bị còn giữ đúng một buffer.
                self.write(self.buffer_frames, self.buffer_frames, rx, shared)?;
                continue;
            }
            let padding = self.client.get_current_padding()?;
            let free = self.buffer_frames.saturating_sub(padding);
            self.write(free, padding, rx, shared)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_in_output_thread_marks_failed_and_finished() {
        let shared = OutputShared::new();
        let sh = shared.clone();
        let h = thread::spawn(move || {
            let _g = FinishGuard(sh);
            panic!("giả lập panic trong luồng output");
        });
        assert!(h.join().is_err());
        assert!(shared.failed());
        assert!(shared.finished());
        assert!(!shared.device_lost());
    }

    #[test]
    fn normal_exit_marks_finished_only() {
        let shared = OutputShared::new();
        let sh = shared.clone();
        thread::spawn(move || {
            let _g = FinishGuard(sh);
        })
        .join()
        .expect("join");
        assert!(shared.finished());
        assert!(!shared.failed());
    }

    #[test]
    fn busy_is_retried_five_times_then_reported() {
        let stop = AtomicBool::new(false);
        let mut calls = 0;
        let r: Result<(), _> = retry_busy(BUSY_RETRIES, Duration::ZERO, &stop, || {
            calls += 1;
            Err(OutputError::Busy)
        });
        assert_eq!(r, Err(OutputError::Busy));
        assert_eq!(calls, 6, "1 lần đầu + 5 lần thử lại");

        let mut calls = 0;
        let r = retry_busy(BUSY_RETRIES, Duration::ZERO, &stop, || {
            calls += 1;
            if calls < 3 {
                Err(OutputError::Busy)
            } else {
                Ok(7)
            }
        });
        assert_eq!((r, calls), (Ok(7), 3));

        let mut calls = 0;
        let r: Result<(), _> = retry_busy(BUSY_RETRIES, Duration::ZERO, &stop, || {
            calls += 1;
            Err(OutputError::ExclusiveNotAllowed)
        });
        assert_eq!((r, calls), (Err(OutputError::ExclusiveNotAllowed), 1));
    }

    #[test]
    fn layouts_are_tried_in_order_and_only_after_rejection() {
        use SampleLayout::*;
        let rejected = || OutputError::FormatRejected {
            sample_rate: 44_100,
            channels: 2,
            code: hresult::UNSUPPORTED_FORMAT,
        };
        // (dạng thiết bị nhận, dạng phải được chọn): HiBy FC4, rồi hai màn hình.
        for (accepts, want) in [
            (vec![I16, I24Packed, I32], I32),
            (vec![I16, I24In32], I24In32),
            (vec![I16, I24Packed], I24Packed),
            (vec![I16], I16),
        ] {
            let r = first_accepted(&SampleLayout::PCM_EXCLUSIVE, |l| {
                if accepts.contains(&l) {
                    Ok(())
                } else {
                    Err(rejected())
                }
            });
            assert_eq!(r, Ok(((), want)));
        }
        let r = first_accepted(&SampleLayout::PCM_EXCLUSIVE, |_| Err::<(), _>(rejected()));
        assert_eq!(r, Err(rejected()));
        let mut calls = 0;
        let r = first_accepted(&SampleLayout::PCM_EXCLUSIVE, |_| {
            calls += 1;
            Err::<(), _>(OutputError::Busy)
        });
        assert_eq!((r, calls), (Err(OutputError::Busy), 1));
    }

    #[test]
    fn late_wakes_counted_above_one_and_a_half_periods() {
        // 480 frame ở 48 kHz = 10 ms, ngưỡng 15 ms.
        let mut m = LateMeter::new(480, 48_000);
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        assert!(!m.tick(at(0)), "sự kiện đầu không có gì để so");
        assert!(!m.tick(at(10)));
        assert!(!m.tick(at(24)));
        assert!(m.tick(at(40)));
        assert!(!m.tick(at(50)));
    }

    #[test]
    fn bounded_join_gives_up_on_stuck_thread() {
        let stuck = thread::spawn(|| thread::sleep(Duration::from_secs(3)));
        let t = Instant::now();
        join_bounded(stuck, Duration::from_millis(100));
        assert!(t.elapsed() < Duration::from_millis(1000));
        let quick = thread::spawn(|| {});
        let t = Instant::now();
        join_bounded(quick, Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}

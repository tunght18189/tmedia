//! WASAPI Shared, event-driven. COM và mọi đối tượng WASAPI sống trong luồng output.
//!
//! Vòng lặp phát không cấp phát (bộ đệm cấp sẵn), không khoá, không log; chỉ đọc ring và atomic.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasapi::{
    AudioClient, AudioRenderClient, Device, DeviceEnumerator, DeviceState, Direction, Handle,
    SampleType, StreamMode, WasapiError, WaveFormat,
};

use super::fill::{FillState, fill};
use super::{
    DeviceInfo, NegotiatedFormat, Output, OutputError, OutputRequest, OutputShared, ShareMode,
    WireFormat,
};

/// `AUDCLNT_E_DEVICE_INVALIDATED`: thiết bị bị rút hoặc bị vô hiệu.
const AUDCLNT_E_DEVICE_INVALIDATED: i32 = 0x8889_0004_u32 as i32;
/// Bộ đệm thiết bị yêu cầu (100 ns): 50 ms.
const BUFFER_HNS: i64 = 500_000;
/// Chờ sự kiện tối đa; hết giờ thì kiểm tra thiết bị còn sống không.
const EVENT_TIMEOUT_MS: u32 = 200;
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
            WasapiError::Windows(w) if w.code().0 == AUDCLNT_E_DEVICE_INVALIDATED => {
                OutputError::DeviceLost
            }
            _ => OutputError::Wasapi(e.to_string()),
        }
    }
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
        .map_err(|e| OutputError::Wasapi(e.to_string()))?
        .join()
        .map_err(|_| OutputError::Wasapi("luồng liệt kê thiết bị bị panic".into()))?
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
        .map_err(|e| OutputError::Wasapi(e.to_string()))?;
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
    let result = match Stream::setup(&req, &shared) {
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

struct Stream {
    device: Device,
    client: AudioClient,
    render: AudioRenderClient,
    event: Handle,
    buffer_frames: u32,
    channels: usize,
    fbuf: Vec<f32>,
    bbuf: Vec<u8>,
    fill: FillState,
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
        let mut client = device.get_iaudioclient()?;
        let mixer_rate = client
            .get_mixformat()
            .map(|f| f.get_samplespersec())
            .unwrap_or(0);

        let channels = usize::from(req.channels);
        let format = WaveFormat::new(
            32,
            32,
            SampleType::Float,
            req.sample_rate as usize,
            channels,
            None,
        );
        client.initialize_client(
            &format,
            Direction::Render,
            StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: BUFFER_HNS,
            },
            None,
        )?;
        let event = client.set_get_eventhandle()?;
        let render = client.get_audiorenderclient()?;
        let buffer_frames = client.get_buffer_size()?;
        let samples = buffer_frames as usize * channels;

        Ok(Self {
            device,
            client,
            render,
            event,
            buffer_frames,
            channels,
            fbuf: vec![0.0; samples],
            bbuf: vec![0; samples * 4],
            fill: FillState::new(req.channels, req.sample_rate, shared),
            negotiated: NegotiatedFormat {
                device_id,
                device_name,
                mode: ShareMode::Shared,
                wire: WireFormat::Pcm,
                sample_rate: req.sample_rate,
                channels: req.channels,
                bits_per_sample: 32,
                float: true,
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
        let samples = &mut self.fbuf[..n];
        fill(&mut self.fill, rx, shared, samples, padding);
        let bytes = &mut self.bbuf[..n * 4];
        for (b, s) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples.iter()) {
            b.copy_from_slice(&s.to_le_bytes());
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
        let mut close_deadline: Option<Instant> = None;
        loop {
            if close_deadline.is_none() && stop.load(Ordering::Acquire) {
                // Ramp xuống 0 rồi chờ thiết bị phát hết trước khi stop_stream.
                self.fill.begin_close();
                close_deadline = Some(Instant::now() + CLOSE_TIMEOUT);
            }
            if let Some(d) = close_deadline
                && (self.fill.close_done() || Instant::now() >= d)
            {
                return Ok(());
            }
            match self.event.wait_for_event(EVENT_TIMEOUT_MS) {
                Ok(()) => {}
                Err(WasapiError::EventTimeout) => {
                    if !matches!(self.device.get_state(), Ok(DeviceState::Active)) {
                        return Err(OutputError::DeviceLost);
                    }
                }
                Err(e) => return Err(e.into()),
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

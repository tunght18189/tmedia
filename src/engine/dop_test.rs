//! Phát sin nhỏ qua DoP để người dùng nghe xem DAC có hiểu DoP không.
//! Dùng cho `examples/dop_check.rs` và nút "Thử DoP".

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::decode::{Block, ReadStatus, Source};
use super::dop::DopSource;
use super::dsd_tone::DsdTone;
use super::output::{
    NegotiatedFormat, Output, OutputError, OutputRequest, OutputShared, ShareMode, WireFormat,
    new_ring, push_frames,
};

const RING_MS: u32 = 500;
const POLL: Duration = Duration::from_millis(5);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToneReport {
    pub negotiated: NegotiatedFormat,
    pub underruns: u64,
    pub late_wakes: u64,
}

/// Phát sin `secs` giây ở tốc độ `dsd_rate`, chặn tới khi xong hoặc `cancel`. Không bao giờ
/// chuyển sang PCM: lỗi mở được trả nguyên. `open` thường là [`super::output::open`].
/// Phải trả thiết bị (dừng player) trước khi gọi.
pub fn play_tone(
    open: impl FnOnce(
        OutputRequest,
        rtrb::Consumer<f32>,
        Arc<OutputShared>,
    ) -> Result<Box<dyn Output>, OutputError>,
    device_id: String,
    dsd_rate: u32,
    secs: f64,
    cancel: &AtomicBool,
) -> Result<ToneReport, OutputError> {
    let mut src =
        DopSource::new(Box::new(DsdTone::new(dsd_rate, secs))).map_err(OutputError::other)?;
    let (rate, channels) = (src.info().sample_rate, src.info().channels);
    let (mut tx, rx) = new_ring(rate, channels, RING_MS);
    let shared = OutputShared::new();
    let req = OutputRequest {
        device_id: Some(device_id),
        mode: ShareMode::Exclusive,
        wire: WireFormat::Dop,
        sample_rate: rate,
        channels,
    };
    let out = open(req, rx, shared.clone())?;
    let result = feed(&mut src, &mut tx, channels, &shared, cancel);
    let negotiated = out.negotiated().clone();
    out.stop();
    result.map(|()| ToneReport {
        negotiated,
        underruns: shared.underruns(),
        late_wakes: shared.late_wakes(),
    })
}

fn feed(
    src: &mut DopSource,
    tx: &mut rtrb::Producer<f32>,
    channels: u16,
    shared: &OutputShared,
    cancel: &AtomicBool,
) -> Result<(), OutputError> {
    let check = || {
        if shared.device_lost() {
            Err(OutputError::DeviceLost)
        } else if shared.finished() {
            Err(OutputError::other("luồng output đã dừng"))
        } else {
            Ok(())
        }
    };
    let mut block = Block::default();
    while src.read(&mut block).map_err(OutputError::other)? == ReadStatus::Data {
        let Block::Pcm(words) = &block else {
            return Err(OutputError::other("nguồn DoP trả sai dạng"));
        };
        let mut off = 0;
        while off < words.len() {
            check()?;
            if cancel.load(Ordering::Acquire) {
                return Ok(());
            }
            let n = push_frames(tx, &words[off..], channels);
            off += n;
            if n == 0 {
                thread::sleep(POLL);
            }
        }
    }
    shared.set_eof();
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    while !shared.drained() && !cancel.load(Ordering::Acquire) {
        check()?;
        if Instant::now() >= deadline {
            return Err(OutputError::Timeout);
        }
        thread::sleep(POLL);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::output::{DopFillState, SampleLayout, fill_dop};

    struct Sink(NegotiatedFormat);

    impl Output for Sink {
        fn negotiated(&self) -> &NegotiatedFormat {
            &self.0
        }
        fn stop(self: Box<Self>) {}
    }

    fn sink(req: &OutputRequest) -> Box<dyn Output> {
        Box::new(Sink(NegotiatedFormat {
            device_id: req.device_id.clone().unwrap_or_default(),
            device_name: "giả".into(),
            mode: req.mode,
            wire: req.wire,
            sample_rate: req.sample_rate,
            channels: req.channels,
            layout: SampleLayout::I24Packed,
            mixer_rate: 0,
            buffer_frames: 1764,
        }))
    }

    #[test]
    fn tone_runs_to_the_end_over_exclusive_dop() {
        let open = |req: OutputRequest, mut rx: rtrb::Consumer<f32>, sh: Arc<OutputShared>| {
            let out = sink(&req);
            thread::spawn(move || {
                let mut st = DopFillState::new(req.channels, req.sample_rate, &sh);
                let mut buf = vec![0; 1764 * 2];
                while !sh.drained() {
                    fill_dop(&mut st, &mut rx, &sh, &mut buf, 0);
                    thread::sleep(Duration::from_millis(1));
                }
            });
            Ok(out)
        };
        let r =
            play_tone(open, "dac".into(), 2_822_400, 0.2, &AtomicBool::new(false)).expect("phát");
        assert_eq!(r.negotiated.mode, ShareMode::Exclusive);
        assert_eq!(r.negotiated.wire, WireFormat::Dop);
        assert_eq!(r.negotiated.sample_rate, 176_400);
        assert_eq!(r.negotiated.device_id, "dac");
    }

    #[test]
    fn open_error_lost_device_and_cancel() {
        let go = AtomicBool::new(false);
        let r = play_tone(
            |_, _, _| Err(OutputError::Busy),
            "dac".into(),
            2_822_400,
            0.1,
            &go,
        );
        assert_eq!(r, Err(OutputError::Busy));

        let lost = |req: OutputRequest, _rx, sh: Arc<OutputShared>| {
            sh.mark_device_lost();
            sh.mark_finished();
            Ok(sink(&req))
        };
        let r = play_tone(lost, "dac".into(), 2_822_400, 0.1, &go);
        assert_eq!(r, Err(OutputError::DeviceLost));

        // Không ai lấy dữ liệu: chỉ cancel mới thoát được.
        let stuck = |req: OutputRequest, _rx, _sh| Ok(sink(&req));
        let r = play_tone(stuck, "dac".into(), 2_822_400, 5.0, &AtomicBool::new(true));
        assert!(r.is_ok());
    }
}

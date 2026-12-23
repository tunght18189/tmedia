//! Kiểm đầu ra WASAPI Shared và Exclusive, không cần file nhạc.
//!
//! - `cargo run --release --example output_check`: liệt kê thiết bị.
//! - `cargo run --release --example output_check -- <số thứ tự> [tần số] [exclusive]`:
//!   phát sin 440 Hz khoảng -30 dBFS: 2 s trái, 2 s phải, 2 s cả hai; rồi thử pause/resume,
//!   flush, và đo thời điểm drained. VẶN NHỎ ÂM LƯỢNG AMPLI/TAI NGHE TRƯỚC KHI CHẠY.

use std::f64::consts::TAU;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use tmedia::engine::output::{
    self, OutputRequest, OutputShared, ShareMode, WireFormat, new_ring, push_frames,
};

/// -30 dBFS.
const AMPLITUDE: f64 = 0.031_622_776;
const CHANNELS: u16 = 2;
const RING_MS: u32 = 500;

#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
    Both,
}

struct Sine {
    rate: f64,
    phase: f64,
    buf: Vec<f32>,
}

impl Sine {
    fn block(&mut self, freq: f64, frames: usize, side: Side) -> &[f32] {
        self.buf.clear();
        for _ in 0..frames {
            let v = (self.phase.sin() * AMPLITUDE) as f32;
            self.phase = (self.phase + TAU * freq / self.rate) % TAU;
            let (l, r) = match side {
                Side::Left => (v, 0.0),
                Side::Right => (0.0, v),
                Side::Both => (v, v),
            };
            self.buf.push(l);
            self.buf.push(r);
        }
        &self.buf
    }
}

struct Feeder {
    tx: rtrb::Producer<f32>,
    sine: Sine,
    shared: Arc<OutputShared>,
    rate: u32,
}

impl Feeder {
    /// Đẩy `secs` giây sin vào ring, chờ khi ring đầy. Trả false nếu output đã chết.
    fn feed(&mut self, secs: f64, freq: f64, side: Side) -> bool {
        let mut left = (secs * f64::from(self.rate)) as usize;
        let mut pending: Vec<f32> = Vec::new();
        while left > 0 || !pending.is_empty() {
            if self.shared.finished() {
                return false;
            }
            if pending.is_empty() {
                let n = left.min(1024);
                pending.extend_from_slice(self.sine.block(freq, n, side));
                left -= n;
            }
            let pushed = push_frames(&mut self.tx, &pending, CHANNELS);
            pending.drain(..pushed);
            if !pending.is_empty() {
                sleep(Duration::from_millis(2));
            }
        }
        true
    }

    fn ring_secs(&self) -> f64 {
        let cap = self.tx.buffer().capacity();
        (cap - self.tx.slots()) as f64 / f64::from(CHANNELS) / f64::from(self.rate)
    }
}

fn list() {
    match output::list_devices() {
        Ok(devs) if devs.is_empty() => println!("Không có thiết bị phát nào đang hoạt động."),
        Ok(devs) => {
            for (i, d) in devs.iter().enumerate() {
                let mark = if d.is_default { " (mặc định)" } else { "" };
                println!("[{i}] {}{mark}\n    ID: {}", d.name, d.id);
            }
        }
        Err(e) => println!("Lỗi liệt kê thiết bị: {e}"),
    }
}

fn report(shared: &OutputShared, phase: &str, last_underruns: &mut u64) {
    let u = shared.underruns();
    println!(
        "  {phase}: underrun +{} (tổng {u}), frames_played {}",
        u - *last_underruns,
        shared.frames_played()
    );
    *last_underruns = u;
}

fn play(index: usize, rate: u32, mode: ShareMode) {
    let devs = match output::list_devices() {
        Ok(d) => d,
        Err(e) => return println!("Lỗi liệt kê thiết bị: {e}"),
    };
    let Some(dev) = devs.get(index) else {
        return println!("Không có thiết bị số {index}.");
    };
    println!("Thiết bị: {} | nguồn {rate} Hz", dev.name);

    let shared = OutputShared::new();
    let (tx, rx) = new_ring(rate, CHANNELS, RING_MS);
    let mut f = Feeder {
        tx,
        sine: Sine {
            rate: f64::from(rate),
            phase: 0.0,
            buf: Vec::new(),
        },
        shared: shared.clone(),
        rate,
    };
    // Lấp đầy ring trước khi mở để không underrun lúc đầu.
    let prefill = f64::from(RING_MS) / 1000.0;
    let _ = f.feed(prefill * 0.9, 440.0, Side::Left);

    let req = OutputRequest {
        device_id: Some(dev.id.clone()),
        mode,
        wire: WireFormat::Pcm,
        sample_rate: rate,
        channels: CHANNELS,
    };
    let out = match output::open(req, rx, shared.clone()) {
        Ok(o) => o,
        Err(e) => return println!("Lỗi mở thiết bị: {e}"),
    };
    let n = out.negotiated();
    println!(
        "Định dạng thực tế: {} Hz, {:?}, {} kênh, {}, bộ trộn Windows {} Hz{}, bộ đệm {} frame ({:.1} ms)",
        n.sample_rate,
        n.mode,
        n.channels,
        n.layout,
        n.mixer_rate,
        if n.mixer_rate != 0 && n.mixer_rate != n.sample_rate {
            " (Windows resample)"
        } else {
            ""
        },
        n.buffer_frames,
        f64::from(n.buffer_frames) * 1000.0 / f64::from(n.sample_rate),
    );

    let mut u = 0u64;
    let steps: [(&str, f64, Side); 3] = [
        ("2 s kênh TRÁI", 2.0 - prefill * 0.9, Side::Left),
        ("2 s kênh PHẢI", 2.0, Side::Right),
        ("2 s CẢ HAI", 2.0, Side::Both),
    ];
    for (name, secs, side) in steps {
        println!("> {name}");
        if !f.feed(secs, 440.0, side) {
            return lost(&shared);
        }
        report(&shared, name, &mut u);
    }

    println!("> Pause 1.5 s");
    shared.set_paused(true);
    sleep(Duration::from_millis(100)); // chờ ramp xuống xong
    let before = shared.frames_played();
    sleep(Duration::from_millis(1400));
    let after = shared.frames_played();
    println!(
        "  frames_played khi pause: {before} -> {after} ({})",
        if before == after {
            "đứng yên, đúng"
        } else {
            "VẪN CHẠY, SAI"
        }
    );
    report(&shared, "pause", &mut u);
    println!("> Resume 2 s cả hai");
    shared.set_paused(false);
    if !f.feed(2.0, 440.0, Side::Both) {
        return lost(&shared);
    }
    report(&shared, "resume", &mut u);

    println!(
        "> Flush khi ring còn {:.2} s, rồi phát 660 Hz 2 s",
        f.ring_secs()
    );
    let t = Instant::now();
    let epoch = shared.request_flush();
    while !shared.flush_acked(epoch) {
        if shared.finished() || t.elapsed() > Duration::from_secs(1) {
            println!("  KHÔNG có ack sau {:?}", t.elapsed());
            return lost(&shared);
        }
        sleep(Duration::from_millis(1));
    }
    println!(
        "  ack sau {:.1} ms, frames_played = {} (phải nhỏ, ~0)",
        t.elapsed().as_secs_f64() * 1000.0,
        shared.frames_played()
    );
    // Ring vừa bị bỏ: decode thật sẽ đẩy lại ngay; ở đây cũng vậy.
    if !f.feed(2.0, 660.0, Side::Both) {
        return lost(&shared);
    }
    report(&shared, "sau flush", &mut u);

    println!("> Hết bài: 1 s cuối rồi đặt eof");
    shared.clear_stream_flags();
    if !f.feed(1.0, 440.0, Side::Both) {
        return lost(&shared);
    }
    let in_ring = f.ring_secs();
    shared.set_eof();
    let t = Instant::now();
    while !shared.drained() {
        if shared.finished() || t.elapsed() > Duration::from_secs(5) {
            println!("  KHÔNG thấy drained sau {:?}", t.elapsed());
            break;
        }
        sleep(Duration::from_millis(1));
    }
    let buf_ms = f64::from(n.buffer_frames) * 1000.0 / f64::from(n.sample_rate);
    println!(
        "  drained sau {:.0} ms; dự kiến khoảng {:.0} ms (ring) + tối đa {:.0} ms (bộ đệm thiết bị)",
        t.elapsed().as_secs_f64() * 1000.0,
        in_ring * 1000.0,
        buf_ms
    );
    report(&shared, "cuối", &mut u);
    out.stop();
    println!(
        "Xong. Underrun tổng: {}, thức dậy trễ: {}",
        shared.underruns(),
        shared.late_wakes()
    );
}

fn lost(shared: &OutputShared) {
    if shared.device_lost() {
        println!("Thiết bị đã bị ngắt (device_lost).");
    } else if shared.failed() {
        println!("Luồng output dừng vì lỗi.");
    } else {
        println!("Luồng output đã dừng.");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(first) = args.first() else {
        return list();
    };
    let Ok(index) = first.parse::<usize>() else {
        return println!("Cách dùng: output_check [số thứ tự thiết bị] [tần số] [exclusive]");
    };
    let rate = match args.get(1).map(|s| s.parse::<u32>()) {
        None => 48_000,
        Some(Ok(r @ 8_000..=768_000)) => r,
        _ => return println!("Tần số không hợp lệ."),
    };
    let mode = match args.get(2).map(String::as_str) {
        None => ShareMode::Shared,
        Some("exclusive") => ShareMode::Exclusive,
        Some(s) => return println!("Không hiểu tham số {s}"),
    };
    play(index, rate, mode);
}

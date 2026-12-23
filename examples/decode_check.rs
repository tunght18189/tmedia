//! Mở và giải mã hết từng file, in thông tin, thời gian, đỉnh và RMS từng kênh. Dùng để kiểm `decode::open`.
//!
//! `cargo run --release --example decode_check -- <file>...`

use std::path::Path;
use std::time::Instant;

use tmedia::engine::decode::{self, Block, ReadStatus};

/// RMS dạng dBFS (sin đỉnh 1,0 là -3,01).
fn dbfs(sum_sq: f64, n: u64) -> f64 {
    10.0 * (sum_sq / n.max(1) as f64).max(1e-30).log10()
}

fn check(path: &Path) {
    let t0 = Instant::now();
    let mut src = match decode::open(path) {
        Ok(s) => s,
        Err(e) => {
            println!("{}: LỖI MỞ: {e}", path.display());
            return;
        }
    };
    let info = src.info().clone();
    let ch = u64::from(info.channels);
    let mut out = Block::default();
    let mut samples = 0u64;
    let mut peak = 0f32;
    let mut sum_sq = vec![0f64; usize::from(info.channels)];
    let result = loop {
        match src.read(&mut out) {
            Ok(ReadStatus::Data) => {
                samples += out.len() as u64;
                if let Block::Pcm(v) = &out {
                    peak = v.iter().fold(peak, |m, x| m.max(x.abs()));
                    for frame in v.chunks_exact(sum_sq.len()) {
                        for (s, &x) in sum_sq.iter_mut().zip(frame) {
                            *s += f64::from(x) * f64::from(x);
                        }
                    }
                }
            }
            Ok(ReadStatus::EndOfStream) => break "hết bài".to_string(),
            Err(e) => break format!("LỖI ĐỌC: {e}"),
        }
    };
    let secs = t0.elapsed().as_secs_f64();
    let frames = samples / ch.max(1);
    let audio_secs = frames as f64 / f64::from(info.sample_rate);
    let total = info.total_frames.map_or("?".to_string(), |t| t.to_string());
    let bits = info
        .bits_per_sample
        .map_or("-".to_string(), |b| b.to_string());
    let rms: Vec<String> = sum_sq
        .iter()
        .map(|&s| format!("{:.2}", dbfs(s, frames)))
        .collect();
    let dsd = info
        .dsd_rate
        .map_or(String::new(), |r| format!(" (từ DSD {r} Hz)"));
    println!(
        "{}\n  {}{} {} Hz, {} kênh, {} bit | đọc {} / total_frames {} | {:.1} s nhạc, giải mã {:.3} s ({:.0}x) | đỉnh {:.3} | RMS {} dBFS | {}",
        path.display(),
        info.codec,
        dsd,
        info.sample_rate,
        info.channels,
        bits,
        frames,
        total,
        audio_secs,
        secs,
        audio_secs / secs.max(1e-9),
        peak,
        rms.join(" / "),
        result
    );
}

fn main() {
    for arg in std::env::args().skip(1) {
        check(Path::new(&arg));
    }
}

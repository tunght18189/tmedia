//! Mở và giải mã hết từng file, in thông tin và thời gian. Dùng để kiểm `decode::open`.
//!
//! `cargo run --release --example decode_check -- <file>...`

use std::path::Path;
use std::time::Instant;

use tmedia::engine::decode::{self, Block, ReadStatus};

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
    let result = loop {
        match src.read(&mut out) {
            Ok(ReadStatus::Data) => {
                samples += out.len() as u64;
                if let Block::Pcm(v) = &out {
                    peak = v.iter().fold(peak, |m, x| m.max(x.abs()));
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
    println!(
        "{}\n  {} {} Hz, {} kênh, {} bit | đọc {} / total_frames {} | {:.1} s nhạc, giải mã {:.3} s ({:.0}x) | đỉnh {:.3} | {}",
        path.display(),
        info.codec,
        info.sample_rate,
        info.channels,
        bits,
        frames,
        total,
        audio_secs,
        secs,
        audio_secs / secs.max(1e-9),
        peak,
        result
    );
}

fn main() {
    for arg in std::env::args().skip(1) {
        check(Path::new(&arg));
    }
}

//! Nghe thử DoP. CÓ PHÁT ÂM THANH: vặn nhỏ âm lượng ampli/tai nghe trước khi chạy.
//!
//! - `cargo run --release --example dop_check`: liệt kê thiết bị, không phát gì.
//! - `cargo run --release --example dop_check -- <số thứ tự> [64|128|256]`: chỉ phát sin nhỏ.
//! - `cargo run --release --example dop_check -- <số thứ tự> <file.dsf|file.dff>`: phát sin nhỏ
//!   ở đúng tốc độ DSD của file, dừng, chờ gõ xác nhận, rồi mới phát file (có pause, seek, dừng).

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::thread::sleep;
use std::time::{Duration, Instant};

use tmedia::engine::decode::{self, dsd_multiple};
use tmedia::engine::dop_test::play_tone;
use tmedia::engine::output::{self, DeviceInfo, WireFormat};
use tmedia::engine::player::{Backends, Command, OutputConfig, PlayState, Player};
use tmedia::ui::format_line;

const TONE_SECS: f64 = 4.0;
/// Âm lượng khi lỡ phải phát PCM thay cho DoP (example dừng ngay khi thấy).
const PCM_VOLUME: f32 = 0.05;

/// Chỉ trả true khi người dùng gõ đúng `word`. Hết đầu vào cũng là không.
fn confirm(prompt: &str, word: &str) -> bool {
    print!("{prompt}\nGõ \"{word}\" rồi Enter để tiếp tục, gõ khác để thôi: ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && line.trim().eq_ignore_ascii_case(word)
}

fn list(devs: &[DeviceInfo]) {
    for (i, d) in devs.iter().enumerate() {
        println!("[{i}] {}", d.name);
    }
    println!("\nCách dùng: dop_check <số thứ tự> [64|128|256 | file.dsf | file.dff]");
}

fn tone(dev: &DeviceInfo, dsd_rate: u32) -> bool {
    println!("> Sin nhỏ 440 Hz, {TONE_SECS} s, DSD {dsd_rate} Hz qua DoP");
    let cancel = AtomicBool::new(false);
    match play_tone(output::open, dev.id.clone(), dsd_rate, TONE_SECS, &cancel) {
        Ok(r) => {
            println!(
                "  Đã phát và dừng: DoP {} Hz, {}, bộ đệm {} frame, underrun {}, trễ {}",
                r.negotiated.sample_rate,
                r.negotiated.layout,
                r.negotiated.buffer_frames,
                r.underruns,
                r.late_wakes
            );
            true
        }
        Err(e) => {
            println!("  Không phát được DoP: {e}");
            false
        }
    }
}

/// Theo dõi `secs` giây. Trả false (và phải dừng) nếu lỗi hoặc không còn là DoP.
fn watch(p: &Player, what: &str, secs: f64, playing: bool) -> bool {
    println!("> {what}");
    let t = Instant::now();
    while t.elapsed().as_secs_f64() < secs {
        sleep(Duration::from_millis(50));
        let s = p.status();
        if let Some(e) = &s.error {
            println!("  LỖI: {e}");
            return false;
        }
        if let Some(n) = &s.negotiated
            && n.wire != WireFormat::Dop
        {
            println!("  KHÔNG phải DoP, dừng: {}", format_line(&s));
            return false;
        }
        if playing && s.state == PlayState::Stopped && t.elapsed().as_secs_f64() > 1.0 {
            println!("  Hết bài.");
            return false;
        }
    }
    let s = p.status();
    println!("  {:.1} s | {}", s.position_secs(), format_line(&s));
    true
}

fn play_file(dev: &DeviceInfo, path: PathBuf, mult: u32) {
    let p = Player::new(Backends::real(), PCM_VOLUME, None);
    p.send(Command::SetOutput {
        device_id: Some(dev.id.clone()),
        config: OutputConfig {
            exclusive: true,
            dop_max: Some(mult),
        },
    });
    p.send(Command::Open {
        path,
        autoplay: true,
    });
    let steps = |p: &Player| -> bool {
        if !watch(p, "Phát từ đầu 8 s", 8.0, true) {
            return false;
        }
        p.send(Command::Pause);
        if !watch(p, "Pause 3 s: phải im, DAC vẫn báo DSD", 3.0, false) {
            return false;
        }
        p.send(Command::Play);
        if !watch(p, "Phát tiếp 4 s", 4.0, true) {
            return false;
        }
        let dur = p.status().duration_secs().unwrap_or(0.0);
        for part in [0.5, 0.25] {
            p.send(Command::Seek(dur * part));
            let what = format!("Tua tới {:.0}% bài, nghe 5 s", part * 100.0);
            if !watch(p, &what, 5.0, true) {
                return false;
            }
        }
        p.send(Command::Stop);
        if !watch(p, "Dừng 2 s: thiết bị đã trả", 2.0, false) {
            return false;
        }
        p.send(Command::Play);
        watch(p, "Phát lại từ đầu 4 s", 4.0, true)
    };
    let done = steps(&p);
    p.send(Command::Stop);
    drop(p);
    println!("{}", if done { "Xong." } else { "Đã dừng sớm." });
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let devs = match output::list_devices() {
        Ok(d) => d,
        Err(e) => return println!("Lỗi liệt kê thiết bị: {e}"),
    };
    let Some(dev) = args
        .first()
        .and_then(|a| a.parse::<usize>().ok())
        .and_then(|i| devs.get(i))
    else {
        return list(&devs);
    };

    let (rate, file) = match args.get(1).map(String::as_str) {
        None => (64 * 44_100, None),
        Some(m @ ("64" | "128" | "256")) => (m.parse().unwrap_or(64) * 44_100, None),
        Some(f) => {
            let path = PathBuf::from(f);
            match decode::open_dop(&path) {
                Ok(s) => (s.info().dsd_rate.unwrap_or(0), Some(path)),
                Err(e) => return println!("Không mở được {f}: {e}"),
            }
        }
    };
    let Some((mult, _)) = dsd_multiple(rate) else {
        return println!("Tốc độ DSD lạ: {rate} Hz");
    };

    println!("Thiết bị: {} | DSD{mult}", dev.name);
    if !confirm(
        "VẶN NHỎ ÂM LƯỢNG trên DAC/ampli. Nếu DAC không hiểu DoP, bạn sẽ nghe tiếng xì.",
        "ok",
    ) {
        return println!("Đã thôi, chưa phát gì.");
    }
    if !tone(dev, rate) {
        return;
    }
    println!("  Xem đèn báo hoặc màn hình DAC: có đổi sang DSD không?");
    let Some(path) = file else { return };

    println!("\n*** CẢNH BÁO: file sắp phát qua DoP ở MỨC TỐI ĐA. ***");
    println!("*** App và Windows KHÔNG giảm được âm lượng; chỉ chỉnh được trên DAC/ampli. ***");
    if !confirm(
        "Chỉ tiếp tục nếu tiếng sin vừa rồi sạch, KHÔNG có tiếng xì, và đã vặn nhỏ DAC/ampli.",
        "phat",
    ) {
        return println!("Đã thôi, chưa phát file.");
    }
    play_file(dev, path, mult);
}

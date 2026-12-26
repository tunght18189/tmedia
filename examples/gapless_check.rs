//! Nghe thử chỗ nối bài. CÓ PHÁT ÂM THANH: vặn nhỏ âm lượng ampli/tai nghe trước khi chạy.
//!
//! - `cargo run --release --example gapless_check`: liệt kê thiết bị, không phát gì.
//! - `cargo run --release --example gapless_check -- <số thứ tự>`: qua WASAPI Shared (DSD đổi PCM).
//! - `cargo run --release --example gapless_check -- <số thứ tự> dop`: cặp DSF qua DoP DSD64. Chỉ
//!   dùng với DAC đã đạt hộp "Thử DoP" trong TMedia.
//!
//! Mỗi định dạng phát ba lần: bản liền, bản cắt đôi (phải giống hệt bản liền), rồi bản cố ý hở để
//! biết chỗ nối hỏng nghe ra sao. File sin -30 dBFS nằm trong thư mục tạm, xong thì xoá.

use std::io::Write;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

use tmedia::engine::gapless_files::{Pair, write_all};
use tmedia::engine::output;
use tmedia::engine::player::{Backends, Command, OutputConfig, PlayState, Player};

const HALF_SECS: f64 = 3.0;

/// Chỉ trả true khi người dùng gõ đúng `word`. Hết đầu vào cũng là không.
fn confirm(prompt: &str, word: &str) -> bool {
    print!("{prompt}\nGõ \"{word}\" rồi Enter để tiếp tục, gõ khác để thôi: ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && line.trim().eq_ignore_ascii_case(word)
}

/// Phát tới hết danh sách. Trả false nếu có lỗi.
fn play(player: &Player, what: &str, files: &[&PathBuf]) -> bool {
    println!("> {what}");
    player.send(Command::Open {
        start: None,
        paths: files.iter().map(|p| p.to_path_buf()).collect(),
        autoplay: false,
    });
    player.send(Command::Play);
    let (start, mut playing, mut underruns) = (Instant::now(), false, 0);
    loop {
        sleep(Duration::from_millis(20));
        let s = player.status();
        if let Some(e) = &s.error {
            println!("  Lỗi: {e}");
            return false;
        }
        if let (false, Some(n)) = (playing, &s.negotiated) {
            println!("  {:?} {:?}, {} Hz", n.mode, n.wire, n.sample_rate);
            if let Some(f) = &s.fallback {
                println!("  Lưu ý: {f}");
            }
            playing = true;
        }
        underruns = underruns.max(s.underruns);
        if playing && s.state == PlayState::Stopped {
            println!("  Xong, underrun {underruns}");
            return true;
        }
        if start.elapsed() > Duration::from_secs(30) {
            println!("  Quá lâu, dừng.");
            player.send(Command::Stop);
            return false;
        }
    }
}

fn check(player: &Player, name: &str, pair: &Pair) -> bool {
    play(player, &format!("{name}: bản liền"), &[&pair.whole])
        && play(
            player,
            &format!("{name}: cắt đôi, phải giống hệt bản liền"),
            &[&pair.first, &pair.second],
        )
        && play(player, &format!("{name}: CỐ Ý HỞ, nửa đầu"), &[&pair.first])
        && play(
            player,
            &format!("{name}: CỐ Ý HỞ, nửa sau"),
            &[&pair.second],
        )
}

fn main() -> anyhow::Result<()> {
    let devs = output::list_devices()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dop = match args.get(1).map(String::as_str) {
        None => false,
        Some("dop") => true,
        Some(other) => anyhow::bail!("không hiểu tham số {other:?}"),
    };
    let Some(first) = args.first() else {
        for (i, d) in devs.iter().enumerate() {
            println!("[{i}] {}", d.name);
        }
        println!("\nCách dùng: gapless_check <số thứ tự> [dop]");
        return Ok(());
    };
    let Some(dev) = first.parse::<usize>().ok().and_then(|i| devs.get(i)) else {
        anyhow::bail!("không có thiết bị {first:?}");
    };
    println!("Thiết bị: {}", dev.name);
    if dop {
        println!("DoP: âm lượng của app và Windows KHÔNG có tác dụng.");
    }
    if !confirm("VẶN NHỎ âm lượng ampli/tai nghe trước.", "ok") {
        println!("Đã thôi, không phát gì.");
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let files = write_all(dir.path(), HALF_SECS)?;
    let player = Player::new(Backends::real(), 1.0, None, OutputConfig::default());
    player.send(Command::SetOutput {
        device_id: Some(dev.id.clone()),
        config: OutputConfig {
            exclusive: dop,
            dop_max: dop.then_some(64),
        },
    });
    if dop {
        check(&player, "DSF qua DoP", &files.dsf);
    } else if check(&player, "WAV", &files.wav) {
        check(&player, "DSF đổi sang PCM", &files.dsf);
    }
    Ok(())
}

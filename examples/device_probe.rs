//! Hỏi khả năng của thiết bị ở WASAPI Exclusive. Chỉ hỏi định dạng: không mở luồng,
//! không phát âm thanh.
//!
//! - `cargo run --release --example device_probe`: liệt kê thiết bị.
//! - `cargo run --release --example device_probe -- <số thứ tự>`: in chu kỳ và bảng định dạng.
//!
//! Driver nhận định dạng không có nghĩa DAC hiểu DoP ở tần số đó.

use std::collections::BTreeSet;

use tmedia::engine::output::{self, OutputError};
use wasapi::{AudioClient, DeviceEnumerator, SampleType, ShareMode, WasapiError, WaveFormat};

const CHANNELS: usize = 2;
const RATES: [usize; 10] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
];
/// Tên cột, số bit lưu trữ, số bit có nghĩa.
const FORMATS: [(&str, usize, usize); 4] = [
    ("16", 16, 16),
    ("24 (3 byte)", 24, 24),
    ("24 trong 32", 32, 24),
    ("32", 32, 32),
];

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

/// Một ô của bảng. Mã từ chối ghi vào `codes`, lỗi khác ghi vào `errors`.
fn query(
    client: &AudioClient,
    fmt: &WaveFormat,
    codes: &mut BTreeSet<u32>,
    errors: &mut BTreeSet<String>,
) -> String {
    if let Ok(found) = client.is_supported_exclusive_with_quirks(fmt) {
        return if found.as_waveformatex_ref().cbSize == 0 {
            "có (EX)".into()
        } else if found.get_dwchannelmask() != fmt.get_dwchannelmask() {
            format!("có (mask {:#x})", found.get_dwchannelmask())
        } else {
            "có".into()
        };
    }
    // Hàm trên gộp mọi lỗi thành UnsupportedFormat. Hỏi lại một lần để biết lý do thật,
    // ví dụ thiết bị đang bị chiếm hoặc Windows cấm chế độ Exclusive.
    match client.is_supported(fmt, ShareMode::Exclusive) {
        Err(WasapiError::Windows(e)) => {
            let e = OutputError::from_format_hresult(
                e.code().0 as u32,
                e.message().to_string(),
                fmt.get_samplespersec(),
                fmt.get_nchannels(),
            );
            let cell = match &e {
                OutputError::FormatRejected { code, .. } => {
                    codes.insert(*code);
                    return "-".into();
                }
                OutputError::Busy => "bận",
                OutputError::ExclusiveNotAllowed => "bị cấm",
                OutputError::DeviceLost => "đã rút",
                _ => "LỖI",
            };
            errors.insert(e.to_string());
            cell.into()
        }
        Err(e) => {
            errors.insert(e.to_string());
            "LỖI".into()
        }
        Ok(_) => "không ổn định".into(),
    }
}

fn probe(index: usize) -> Result<(), Box<dyn std::error::Error>> {
    let devs = output::list_devices()?;
    let Some(info) = devs.get(index) else {
        println!("Không có thiết bị số {index}. Chạy không tham số để xem danh sách.");
        return Ok(());
    };
    wasapi::initialize_mta().ok()?;
    let client = DeviceEnumerator::new()?
        .get_device(&info.id)?
        .get_iaudioclient()?;

    println!("[{index}] {}", info.name);
    let (default, min) = client.get_device_period()?;
    // Đơn vị của WASAPI là 100 ns.
    println!(
        "Chu kỳ mặc định {:.4} ms, tối thiểu {:.4} ms",
        default as f64 / 10_000.0,
        min as f64 / 10_000.0
    );
    println!("\nWASAPI Exclusive, stereo, PCM số nguyên:");
    print!("{:>8}", "Hz");
    for (name, _, _) in FORMATS {
        print!(" | {name:^13}");
    }
    println!("\n{}{}", "-".repeat(8), "-+--------------".repeat(4));

    let mut codes = BTreeSet::new();
    let mut errors = BTreeSet::new();
    for rate in RATES {
        print!("{rate:>8}");
        for (_, store, valid) in FORMATS {
            let fmt = WaveFormat::new(store, valid, SampleType::Int, rate, CHANNELS, None);
            print!(" | {:^13}", query(&client, &fmt, &mut codes, &mut errors));
        }
        println!();
    }
    println!(
        "\n\"-\": không nhận. (EX): chỉ nhận khi khai kiểu WAVEFORMATEX. (mask): chỉ nhận với mask kênh khác."
    );
    for c in codes {
        println!("Mã từ chối gặp phải: 0x{c:08X}");
    }
    for e in errors {
        println!("LỖI: {e}");
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => list(),
        [n] if n.parse::<usize>().is_ok() => {
            if let Err(e) = probe(n.parse().unwrap_or_default()) {
                println!("Lỗi hỏi thiết bị: {e}");
            }
        }
        _ => println!("Cách dùng: device_probe [số thứ tự thiết bị]"),
    }
}

//! Xem TMedia nhận ra ổ và file đám mây thế nào. KHÔNG mở file nào, chỉ đọc danh sách thư mục.
//!
//!   cargo run --example library_ls -- "D:\Nhac" [số file tối đa]
//!   cargo run --example library_ls -- --drive "D:\" "H:\"      (chỉ thông tin ổ)

use std::path::{Path, PathBuf};

use tmedia::library::drive::{self, DriveKind};
use tmedia::library::walk::walk;

fn show_drive(path: &Path) {
    let d = drive::probe(path);
    let kind = match d.kind {
        DriveKind::Local => "ổ thật",
        DriveKind::Network => "ổ mạng",
        DriveKind::Virtual => "Ổ ẢO hoặc không chắc",
    };
    println!("{}", path.display());
    println!("  gốc ổ:        {}", d.mount.display());
    println!("  loại ổ:       {}", d.drive_type);
    println!("  hệ thống file: {}", d.file_system);
    match d.serial {
        Some(s) => println!("  số sê-ri:     {s:08X}"),
        None => println!("  số sê-ri:     không có"),
    }
    println!("  nhận là:      {kind} ({})", d.reason);
    if d.uncertain {
        println!("  (chưa hỏi được lúc này, lần quét sau sẽ hỏi lại)");
    }
    let no_tags = d.kind == DriveKind::Virtual;
    println!(
        "  \"Không đọc thẻ\" bật sẵn: {}",
        if no_tags { "có" } else { "không" }
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--drive") {
        for a in &args[1..] {
            show_drive(Path::new(a));
        }
        return;
    }
    let Some(root) = args.first().map(PathBuf::from) else {
        eprintln!("Cách dùng: library_ls <thư mục> [số file tối đa]  |  --drive <ổ>...");
        return;
    };
    let max = args.get(1).and_then(|n| n.parse().ok()).unwrap_or(20);
    show_drive(&root);
    let Some(found) = walk(&root, &|_| true) else {
        return;
    };
    if let Some(e) = &found.root_error {
        println!("Không đọc được thư mục: {e}");
    }
    let cloud = found.files.iter().filter(|f| f.cloud_only()).count();
    println!(
        "{} file nhạc, {cloud} chưa tải về, {} thư mục không đọc được",
        found.files.len(),
        found.unreadable.len()
    );
    for f in found.files.iter().take(max) {
        let mark = if f.cloud_only() {
            "chưa tải"
        } else {
            "trên máy"
        };
        println!(
            "  0x{:06X}  {mark}  {:>11}  {}",
            f.attributes, f.size, f.rel
        );
    }
}

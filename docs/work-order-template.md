# WO-XX: <tên việc>

- Nhánh: `feat/<tên>`
- Người/AI nhận việc:
- Phụ thuộc WO khác / thứ tự gộp:

## Mục tiêu
<1-3 câu, mô tả kết quả người dùng thấy được>

## Đã kiểm chứng trong code
<tên hàm, struct, file đã đọc thật; không đoán>

## Được sửa
-

## Cấm đụng
- `Cargo.toml`, `src/main.rs` (trừ khi WO này ghi rõ được phép)
- `src/engine/output/`, `src/engine/dop.rs` (trừ WO về âm thanh)

## Hợp đồng dữ liệu
<kiểu, chữ ký hàm, bảng SQLite liên quan>

## Bất biến
- Luồng âm thanh: không cấp phát bộ nhớ, không khoá, không đọc file, không ghi log.
- `settings.json` và database cũ vẫn mở được.
- Không ghi vào file nhạc của người dùng.

## Lệnh tự kiểm
```
cargo fmt
cargo check -q
cargo test -q
cargo clippy -- -D warnings
```

## Tiêu chí xong
- [ ]
- [ ] Đã nghe/thử tay trên Windows: <file nào, thiết bị nào>

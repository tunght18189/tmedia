# TMedia

Trình phát nhạc hi-res cho Windows, trọng tâm DSD (.dsf, .dff) và PCM bit-perfect.

Trạng thái: giai đoạn 0 (khung ứng dụng). Chưa phát được nhạc. Lộ trình: `docs/ROADMAP.md`.

## Dữ liệu
- Bản cài đặt: `%APPDATA%\TMedia`
- Bản portable: thư mục `TMedia-data` cạnh file exe (bật khi có thư mục này, có file `portable.txt`,
  hoặc tên exe chứa "portable")
- Không ghi được các thư mục trên thì dùng `%TEMP%\TMedia`
- Lỗi nghiêm trọng được ghi vào `crash.log` trong thư mục dữ liệu

## Build
Cần Rust >= 1.95 (MSVC).

    cargo run --release

# TMedia

Trình phát nhạc hi-res và quản lý thư viện cho Windows, lấy cảm hứng từ các tính năng của JRiver Media Center. Trọng tâm: DSD (.dsf, .dff) và PCM bit-perfect. Trả lời người dùng bằng tiếng Việt, ngắn gọn. Lộ trình: `docs/ROADMAP.md`.

## Tech stack
Đã có trong `Cargo.toml`: eframe 0.38, serde/serde_json, anyhow, symphonia 0.6.1, wasapi 0.28, rtrb 0.4, windows-sys (dev: tempfile). Các crate dưới đây thêm khi tới giai đoạn cần.
- Rust 2024, MSVC. Giao diện: eframe/egui 0.38 (cần Rust >= 1.95). `impl App` dùng `fn ui(&mut self, ui, frame)`, không còn `update`
- Giải mã PCM: symphonia 0.6 (FLAC, MP3, AAC, ALAC, WAV, OGG; bật thêm id3v1/id3v2 để mở MP3 có thẻ). Symphonia KHÔNG đọc DSD.
- DSD: dsd-reader 0.4 (DSF/DFF/raw; không hỗ trợ DST; DFF chỉ mono/stereo). Không có hàm seek công khai: phải tự seek theo data offset và block size
- Đầu ra: wasapi 0.28 (Shared và Exclusive). ASIO để sau.
- Resample: rubato 5. Hàng đợi luồng âm thanh: rtrb 0.4 (`push_partial_slice`/`pop_partial_slice`; luôn đẩy/lấy frame trọn vẹn)
- windows-sys (chỉ `cfg(windows)`, feature Win32_System_Threading): MMCSS "Pro Audio" cho luồng output; gọi lỗi vẫn phát
- Thẻ nhạc: lofty 0.26 (PCM), tag ID3 từ dsd-reader (DSD). Thư viện: rusqlite 0.44 (bundled)

## Cấu trúc
- `src/engine/decode/`: symphonia, DSD; trả về chung trait `Source`
- `src/engine/dsd2pcm.rs`: lọc và hạ mẫu DSD sang PCM
- `src/engine/dop.rs`: đóng gói DSD over PCM
- `src/engine/output/`: trait `Output`, WASAPI (sau này ASIO)
- `src/engine/player.rs`: máy trạng thái phát, hàng đợi, gapless
- `src/library/`: quét thư mục, SQLite, playlist
- `src/ui/`: giao diện egui, không chứa logic âm thanh
- `src/app.rs` (vòng đời cửa sổ), `src/paths.rs` (portable/APPDATA/TEMP), `src/crash.rs`, `src/settings.rs`

## Lệnh
- Kiểm nhanh: `cargo check -q 2>&1 | tail -40`
- Trước commit: `cargo fmt`, `cargo test -q`, `cargo clippy --all-targets -- -D warnings`
- Chạy: `cargo run --release -- "duong-dan\bai.dsf"`

## Quy tắc âm thanh (không được phá)
- Ba luồng: UI -> (lệnh) -> decode -> (rtrb) -> output. Luồng output không cấp phát bộ nhớ, không khoá mutex, không đọc file, không ghi log.
- DSF lưu bit LSB trước, theo khối từng kênh (thường 4096 byte); DFF lưu MSB trước, xen kẽ. DoP cần MSB trước. Sai thứ tự bit thì nghe toàn tiếng ồn.
- DoP: khung PCM 24-bit, byte cao là marker 0x05/0xFA luân phiên từng khung, hai byte thấp là 16 bit DSD. Tần số = tốc độ DSD / 16: DSD64 = 176400, DSD128 = 352800, DSD256 = 705600 Hz.
- Chỉ gửi DoP khi người dùng tự bật và thiết bị nhận đúng định dạng ở WASAPI Exclusive. Khi phát DoP: không volume, không EQ, không resample, không dither.
- Im lặng khi phát DoP là mẫu DSD 0x69 kèm marker, không phải số 0. Giữ luồng này khi pause/seek/chuyển bài để tránh tiếng "bụp".
- Trước khi thử nghe mã đầu ra mới: báo người dùng vặn nhỏ âm lượng ampli/tai nghe.
- Không ghi vào file nhạc của người dùng cho tới khi giai đoạn sửa tag được duyệt.
- Không viết cứng tên DAC hay chip trong code. Khả năng thiết bị lấy bằng cách hỏi WASAPI lúc chạy (tần số, độ sâu bit ở chế độ Exclusive).
- Cấu hình đầu ra lưu riêng theo ID thiết bị, kèm tên để đối chiếu khi ID đổi (ví dụ cắm sang cổng USB khác): chế độ, DoP bật/tắt, mức DSD tối đa qua DoP.
- Thiết bị mới: mặc định PCM, DoP tắt. Windows nhận định dạng không có nghĩa DAC hiểu DoP, nên người dùng phải nghe thử và xác nhận.
- Tần số không được nhận thì chuyển sang PCM. Rút thiết bị khi đang phát thì tạm dừng, không tự chuyển sang thiết bị khác.

## Quy ước và cạm bẫy
- Không `unwrap()` ở UI và engine; lỗi file hỏng thì bỏ qua bài, báo nhẹ, phát bài kế.
- `panic = "unwind"` và panic hook ghi `crash.log`. Không dùng `panic = "abort"`.
- Không gọi engine trực tiếp trong code vẽ egui: gửi lệnh qua hàng đợi (tránh E0499).
- `clipboard_shortcuts: false` làm mất Ctrl+C/X/V trong mọi ô nhập.
- `settings.json` dùng `#[serde(default)]`. SQLite có số phiên bản schema và migration.
- Dữ liệu: `TMedia-data` cạnh exe (portable) hoặc `%APPDATA%\TMedia` (bản cài).
- Không dùng tên, logo, icon hay skin của JRiver.

## Phát hành
- Hỏi và chờ đồng ý cho TỪNG lần `git push` và TỪNG bản phát hành.
- Nâng `version` trong `Cargo.toml`, tạo `.github/release-notes/v<ver>.md` (có bảng "Tải về"). CI tạo tag và release 4 file: exe, Portable.exe, Portable.zip, Setup.exe. `TMedia.pdb` chỉ là artifact riêng, không vào release.
- `ci.yml` chạy fmt/check/test/clippy mỗi lần push; `build-windows.yml` chỉ chạy trên main và tag.

## Tiến độ bàn giao hiện tại
- Tech stack: khung đã dựng (xem trên).
- Đã hoàn thành: giai đoạn 0 (khung, CI, build Windows), đã merge vào main.
- Đang làm dở: chưa có. Kế tiếp: giai đoạn 1 (phát PCM).
- Lỗi tồn đọng và hướng đã thử: chưa có.

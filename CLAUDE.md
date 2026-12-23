# TMedia

Trình phát nhạc hi-res và quản lý thư viện cho Windows, lấy cảm hứng từ các tính năng của JRiver Media Center. Trọng tâm: DSD (.dsf, .dff) và PCM bit-perfect. Trả lời người dùng bằng tiếng Việt, ngắn gọn. Lộ trình: `docs/ROADMAP.md`.

## Tech stack
Đã có trong `Cargo.toml`: eframe 0.38, serde/serde_json, anyhow, symphonia 0.6.1, wasapi 0.28, rtrb 0.4, rfd 0.18, windows-sys (dev: tempfile). Các crate dưới đây thêm khi tới giai đoạn cần.
- Rust 2024, MSVC. Giao diện: eframe/egui 0.38 (cần Rust >= 1.95). `impl App` dùng `fn ui(&mut self, ui, frame)`, không còn `update`
- Giải mã PCM: symphonia 0.6 (FLAC, MP3, AAC, ALAC, WAV, OGG; bật thêm id3v1/id3v2 để mở MP3 có thẻ). Symphonia KHÔNG đọc DSD.
- DSD: bộ đọc DSF/DFF tự viết (không dùng dsd-reader: không seek được, header lỗi thì coi là DSD thô). Chưa hỗ trợ DST và .dsd thô
- Đầu ra: wasapi 0.28 (Shared và Exclusive). ASIO để sau.
- Resample: rubato 5. Hàng đợi luồng âm thanh: rtrb 0.4 (`push_partial_slice`/`pop_partial_slice`; luôn đẩy/lấy frame trọn vẹn)
- windows-sys (chỉ `cfg(windows)`, feature Win32_System_Threading): MMCSS "Pro Audio" cho luồng output; gọi lỗi vẫn phát
- Thẻ nhạc: lofty 0.26 (PCM), tag ID3 của DSD chọn crate ở giai đoạn 5. Thư viện: rusqlite 0.44 (bundled)

## Cấu trúc
- `src/engine/decode/`: `symphonia_source.rs`, `dsf.rs`, `dff.rs`, `dsd_io.rs` (phần chung); trả về chung trait `Source` (1 frame = 1 mẫu mỗi kênh; DSD: 1 bit mỗi kênh). `open()` luôn trả PCM. File cắt cụt là hết bài; lỗi đọc thật là `DecodeError::Io`
- `src/engine/convert.rs`: đổi mẫu int <-> f32 (24 bit quay vòng chính xác)
- `src/engine/dsd2pcm.rs`: `Dsd2PcmSource` bọc nguồn DSD, FIR một tầng, ra 88,2/96 kHz, không trễ, giữ mức gốc (không cộng 6 dB)
- `src/engine/dop.rs`: đóng gói DSD over PCM
- `src/engine/output/`: trait `Output` (dùng qua `Box<dyn Output>`), `OutputShared` (chỉ atomic), `fill.rs` (lấp buffer thuần: volume/ramp, pause, chờ dữ liệu 100 ms, underrun, eof/drained, flush/ack), `encode.rs` (f32 sang byte, thuần), `wasapi_out.rs` (Shared và Exclusive; sau này DoP, ASIO)
- `src/engine/player/`: `core.rs` (máy trạng thái thuần), `worker.rs` (luồng decode), `position.rs` (tính vị trí/seek), `mod.rs` (`Player`, `Command`, `PlayerStatus`, `Backends` để test bằng bản giả); sau này hàng đợi, gapless
- `src/library/`: quét thư mục, SQLite, playlist
- `src/ui/`: giao diện egui, không chứa logic âm thanh; `draw_main` trả `UiAction`, app gửi lệnh sau khi vẽ. `devices.rs`: liệt kê thiết bị ở luồng nền, đối chiếu ID rồi tên
- `examples/decode_check.rs` (giải mã thử file), `examples/output_check.rs` (liệt kê thiết bị, phát sin thử kênh/pause/flush/drained, thêm `exclusive`), `examples/device_probe.rs` (hỏi định dạng Exclusive, không phát tiếng)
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
- Đã hoàn thành: giai đoạn 0 (khung, CI, build Windows); giai đoạn 1 (phát PCM qua WASAPI Shared: play/pause/stop/seek/volume, chọn thiết bị, rút thiết bị thì tạm dừng, mở file qua dòng lệnh/hộp thoại/kéo thả). Đã nghe thử đạt trên HiBy FC4 (44.1/48/96 kHz, rút thiết bị); giai đoạn 2 (DSD sang PCM). Đã đo và nghe thử đạt ba file DSF DSD128 thật trên HiBy FC4. Đã merge vào main.
- Chưa thử bằng file thật: DSD64, DSD256 trở lên, .dff, file nhiều kênh.
- Đang làm dở: giai đoạn 3 trên `feat/exclusive`, chia 3 lát, dừng chờ người dùng sau mỗi lát (được push nhánh này sau mỗi lát, không push main). Lát 1 (Exclusive PCM) đã viết xong, chưa nghe thử. Kế tiếp: lát 2 (DoP), lát 3 (cài đặt theo thiết bị, nút "Thử DoP").
- Exclusive: thử 32 bit, 24 trong 32, 24 gói 3 byte, 16; chỉ `FormatRejected` (gồm E_INVALIDARG) mới sang Shared, bận/bị cấm/đã rút thì báo lỗi; bận thử lại 5 lần cách 100 ms; mono nhân đôi thành 2 kênh; "mặc định của Windows" luôn Shared. "bit-perfect" không tính các đoạn ramp 5 ms. Ô Exclusive trong giao diện là tạm, chưa lưu.
- Lát 3 phải có: DoP bật thì gain cố định 1.0 trên thiết bị đó cho mọi bài, khoá thanh trượt, không lưu đè giá trị cũ; sang thiết bị khác phải dùng lại giá trị cũ TRƯỚC mẫu đầu tiên; bật DoP thì dừng phát, chờ người dùng bấm Phát. Nút thử hỏi "Tiếng sin sạch, KHÔNG có tiếng xì?", gợi ý xem đèn/màn hình DAC.
- DoP cần nguồn `Block::Dsd` trực tiếp từ `DsfSource`/`DffSource`, không qua `open()`; worker vẫn từ chối `StreamKind::Dsd`.
- Ghi chú cho giai đoạn sau: hợp đồng DoP đã ghi ở doc comment `WireFormat::Dop`; ring chở f32 (chính xác với nguồn <= 24 bit và DoP 24 bit); số underrun ở dòng định dạng là tạm thời.
- Lỗi tồn đọng và hướng đã thử: chưa có.

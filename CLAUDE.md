# TMedia

Trình phát nhạc hi-res và quản lý thư viện cho Windows, lấy cảm hứng từ các tính năng của JRiver Media Center. Trọng tâm: DSD (.dsf, .dff) và PCM bit-perfect. Trả lời người dùng bằng tiếng Việt, ngắn gọn. Lộ trình: [docs/ROADMAP.md](docs/ROADMAP.md). Cách làm chi tiết: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Tech stack
Đã có trong `Cargo.toml`: eframe 0.38, serde/serde_json, anyhow, symphonia 0.6.1, wasapi 0.28, rtrb 0.4, rfd 0.18, windows-sys, lofty, rusqlite, unicode-normalization, image (dev: tempfile). Các crate dưới đây thêm khi tới giai đoạn cần.
- Rust 2024, MSVC. Giao diện: eframe/egui 0.38 (cần Rust >= 1.95). `impl App` dùng `fn ui(&mut self, ui, frame)`, không còn `update`
- Giải mã PCM: symphonia 0.6 (FLAC, MP3, AAC, ALAC, WAV, OGG; bật thêm id3v1/id3v2 để mở MP3 có thẻ). Symphonia KHÔNG đọc DSD.
- DSD: bộ đọc DSF/DFF tự viết (không dùng dsd-reader: không seek được, header lỗi thì coi là DSD thô). Chưa hỗ trợ DST và .dsd thô
- Đầu ra: wasapi 0.28 (Shared và Exclusive). ASIO để sau.
- Resample: rubato 5. Hàng đợi luồng âm thanh: rtrb 0.4 (`push_partial_slice`/`pop_partial_slice`; luôn đẩy/lấy frame trọn vẹn)
- windows-sys (chỉ `cfg(windows)`, feature Win32_System_Threading): MMCSS "Pro Audio" cho luồng output; gọi lỗi vẫn phát
- Thẻ nhạc: lofty 0.26 (PCM, DSF, DFF; chỉ đọc). Thư viện: rusqlite 0.44 (bundled), unicode-normalization. Ảnh bìa: image 0.25 (chỉ jpeg, png, webp)

## Cấu trúc
Bản đồ từng file và lý do thiết kế: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Đọc mục liên quan ở đó trước khi sửa engine, player hoặc hàng đợi; đổi cách làm thì cập nhật luôn file đó.
- `src/engine/`: `decode/` (đọc file, trait `Source`), `dsd2pcm.rs`, `dop.rs`, `output/` (WASAPI, lấp buffer), `player/` (worker, hàng đợi, nối bài)
- `src/library/`: quét file/thư mục ở luồng nền, thư viện SQLite và đọc thẻ. `src/ui/`: giao diện egui, không chứa logic âm thanh, chỉ trả `UiAction`
- `src/app.rs`, `src/paths.rs`, `src/crash.rs`, `src/settings.rs`; `examples/`: công cụ thử (nghe thử, sinh file thử)

## Lệnh
- Kiểm nhanh: `cargo check -q 2>&1 | tail -40`
- Trước commit: `cargo fmt`, `cargo test -q`, `cargo clippy --all-targets -- -D warnings`
- Chạy: `cargo run --release -- "duong-dan\bai.dsf"`

- Khi thêm/nâng crate và trước mỗi bản phát hành, sinh lại giấy phép: `cargo about generate --locked --fail about.hbs -o THIRD-PARTY-LICENSES.txt` (cài: `cargo install cargo-about --locked --features cli`). Giấy phép lạ làm lệnh báo lỗi: xem xét rồi mới thêm vào `about.toml`
- Không build cùng lúc với `cargo test`: test của player phụ thuộc thời gian, máy quá tải thì hỏng oan
- Test ngẫu nhiên lấy seed theo giờ và in ra khi hỏng; chạy lại bằng `TMEDIA_SEED=<số>`.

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

### An toàn âm lượng và đầu ra (không được phá)
- An toàn âm lượng (không được phá): gain gửi thiết bị chỉ lấy từ `Worker::gain()`: 1.0 khi `OutputConfig::locks_gain()` (DoP bật cho thiết bị đó, mọi bài, kể cả khi DoP bị từ chối phải phát PCM), còn lại là thanh trượt; thanh trượt khoá nhưng không bị ghi đè. Thiết bị và cấu hình luôn đổi cùng lúc qua `Command::SetOutput`. Cấu hình đổi, hoặc chuyển sang thiết bị bật DoP: trả thiết bị, giữ vị trí, `awaiting_play` = true, mọi bài mở sau không tự phát tới khi người dùng bấm Phát. Mở app với DoP đã bật cũng vậy.
- `Settings.device_profiles`: hồ sơ theo ID, theo tên khi ID đổi (so tên qua `output::match_name`, bỏ số thứ tự Windows chèn khi đổi cổng USB: "(2- HiBy FC4)"; chỉ khi không trùng tên và ID cũ không còn cắm). DoP chỉ bật được ở mức đã xác nhận qua hộp "Thử DoP" (`ui/dop_dialog.rs`): sin sạch không xì VÀ đèn/màn hình DAC báo DSD; trả lời "Không đạt" thì thu hồi xác nhận từ mức đó.
- DoP: thử 24 gói 3 byte, 24 trong 32, 32 bit. File luôn mở bản PCM trước; worker đổi sang nguồn DoP lúc mở output nếu `OutputConfig.dop_max` cho phép. Định dạng bị từ chối hoặc lỗi WASAPI khác thì phát PCM tại chỗ; bận/bị cấm/đã rút thì báo lỗi. `wire` luôn suy ra từ `StreamKind` của nguồn, không đặt riêng: từ DoP lọt vào đường PCM là tiếng ồn cực lớn.
- Exclusive: thử 32 bit, 24 trong 32, 24 gói 3 byte, 16; chỉ `FormatRejected` (gồm E_INVALIDARG) mới sang Shared, bận/bị cấm/đã rút thì báo lỗi; bận thử lại 5 lần cách 100 ms; mono nhân đôi thành 2 kênh; "mặc định của Windows" luôn Shared. "bit-perfect" không tính các đoạn ramp 5 ms.
- `push()` của worker kiểm tra loại nguồn khớp `wire` trước khi đẩy mẫu. Output đã chết thì không dùng lại mà tạm dừng như mất thiết bị.
- Nhấp đúp/Enter/mở/thêm chỉ tự phát khi `TMediaApp::autoplay()` cho phép (thiết bị đã lưu đang cắm, không ở hộp "Thử DoP").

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
- `ci.yml` chạy fmt/check/test/clippy mỗi lần push; `build-windows.yml` tự chạy trên main và tag; chạy tay từ nhánh khác thì chỉ build, không phát hành.
- Trước khi merge vào main: chạy `gh workflow run build-windows.yml --ref <nhánh>` và chờ xanh (nó chạy test bản release, CI chỉ chạy bản debug).
- Merge và push main là hai lệnh riêng. Chỉ push sau khi merge thành công và đã xem `git log origin/main..main` đúng những commit dự định.

## Tiến độ bàn giao hiện tại
- Đã xong và nghe thử đạt trên HiBy FC4, đã merge vào main: giai đoạn 0 (khung, CI, build Windows), 1 (PCM qua WASAPI Shared), 2 (DSD sang PCM), 3 (Exclusive bit-perfect, DoP, cấu hình theo thiết bị), 4 (hàng đợi, giao diện hàng đợi, quét thư mục, gapless PCM, DoP và DSD sang PCM).
- Đã nghe thử: PCM 44.1/48/96 kHz; file DSF DSD128 thật, cả sang PCM lẫn DoP (352800 Hz, 24 bit 3 byte, đèn DAC báo DSD, underrun 0, trễ 0).
- DSD64 (gồm qua DoP) mới thử bằng file sin tự tạo (`examples/gapless_gen.rs`), CHƯA thử bằng file nhạc thật.
- Chưa thử: DSD256 trở lên (cả file lẫn DoP), .dff, file nhiều kênh, DAC thứ hai (roadmap yêu cầu ít nhất 2 DAC).
- Đã phát hành v0.1.0 ngày 2026-12-24 (tag `v0.1.0`, giấy phép MIT; đã cài và gỡ thử bộ cài đạt). Bản phát hành sau: nâng `version` rồi mới tạo ghi chú mới. Giai đoạn 4 chưa nằm trong bản phát hành nào; README vẫn mô tả v0.1.0, cập nhật khi phát hành.
- Đang làm: giai đoạn 5 (thư viện), nhánh `feat/thu-vien`, 4 lát. Lát 1 (dữ liệu, quét, đọc thẻ, chặn tải file đám mây) đã thử tay đạt. Lát 2 (xem, tìm, phát, khôi phục danh sách trước) đã thử tay đạt. Lát 3 (chủ album, mở file ở luồng phụ, gỡ bài vắng mặt, tự quét khi mở app) đã thử tay đạt. Lát 4 (ảnh bìa, lưới album, gộp thư mục cha) viết xong, chờ thử tay, chưa merge. Yêu cầu chi tiết: `docs/ARCHITECTURE.md`, mục "Giai đoạn 5, yêu cầu còn lại".
- Quét thư viện không được làm tải file đám mây: file chưa tải về và thư mục "Không đọc thẻ" thì không mở file nào, kể cả ảnh bìa. Không xoá gì ngoài `covers/`.
- Chỗ nối còn hở theo thiết kế: hai bài khác định dạng; sửa danh sách làm đổi bài kế đã nạp (khoảng 0,1 s).
- Lỗi tồn đọng và hướng đã thử: chưa có.

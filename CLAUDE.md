# TMedia

Trình phát nhạc hi-res và quản lý thư viện cho Windows, lấy cảm hứng từ các tính năng của JRiver Media Center. Trọng tâm: DSD (.dsf, .dff) và PCM bit-perfect. Trả lời người dùng bằng tiếng Việt, ngắn gọn. Lộ trình: [docs/ROADMAP.md](docs/ROADMAP.md). Cách làm chi tiết: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Tech stack
Phiên bản crate: xem `Cargo.toml`. Crate mới chỉ thêm khi tới giai đoạn cần.
- Rust 2024, MSVC, Rust >= 1.95. Giao diện: eframe/egui 0.38, `impl App` dùng `fn ui(&mut self, ui, frame)`, không còn `update`
- Giải mã PCM: symphonia (bật cả id3v1/id3v2 để mở MP3 có thẻ). Symphonia KHÔNG đọc DSD: bộ đọc DSF/DFF tự viết, không dùng dsd-reader. Chưa hỗ trợ DST và .dsd thô
- Đầu ra: wasapi (Shared, Exclusive); ASIO để sau. Hàng đợi luồng âm thanh: rtrb, luôn đẩy/lấy frame trọn vẹn. Resample sau này: rubato 5
- windows-sys và `windows` (chỉ cho SMTC, cùng phiên bản với `wasapi`) chỉ trong `cfg(windows)`. MMCSS "Pro Audio" cho luồng output: gọi lỗi vẫn phát
- Thư viện: lofty (chỉ đọc thẻ), rusqlite (bundled), unicode-normalization, image (chỉ jpeg, png, webp)

## Cấu trúc
Bản đồ từng file và lý do thiết kế: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Đọc mục liên quan ở đó trước khi sửa engine, player hoặc hàng đợi; đổi cách làm thì cập nhật luôn file đó.
- `src/engine/`: `decode/` (đọc file, trait `Source`), `dsd2pcm.rs`, `dop.rs`, `output/` (WASAPI, lấp buffer), `player/` (worker, hàng đợi, nối bài)
- `src/library/`: quét file/thư mục ở luồng nền, thư viện SQLite, đọc thẻ, ảnh bìa. `src/ui/`: giao diện egui, không chứa logic âm thanh, chỉ trả `UiAction`
- `src/playlist/`: playlist, hoàn tác, lưu mỗi playlist một file, kiểm tra bài mất, đọc và xuất M3U; không mở file nhạc
- `src/smtc.rs`: phím media và bảng điều khiển nhạc của Windows, luồng riêng, không mở file nhạc
- `src/power.rs`: tín hiệu máy ngủ/thức của Windows, chỉ báo cho player
- `src/shape.rs`: đổi giữa cửa sổ lớn và mini player (`src/ui/mini.rs`), không đụng player
- `src/instance/`: một cửa sổ, nhận file từ tiến trình khác, gom nhiều file; không mở file nhạc
- `src/app.rs`, `src/session.rs` (nhớ phiên), `src/store.rs` (ghi file dữ liệu, khoá cửa sổ), `src/paths.rs`, `src/crash.rs`, `src/settings.rs`; `examples/`: công cụ thử (nghe thử, sinh file thử)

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
- Lệnh từ ngoài cửa sổ (phím media, SMTC) chỉ đi qua `Remote`. Lệnh Phát từ ngoài không bao giờ được gỡ `awaiting_play`; nó cũng bị từ chối sau khi mất thiết bị, sau khi máy ngủ/thức và khi `HoldRemote` bật, tới khi người dùng bấm Phát trong app.
- File mở từ ngoài cửa sổ (Explorer, dòng lệnh, tiến trình khác) chỉ đi qua `Inbox` và `Command::OpenOutside`/`JoinOutside`: sau khi mất thiết bị hoặc máy ngủ thì chỉ nạp danh sách, chờ bấm Phát trong app. Đường này chỉ mang đường dẫn, không mang lệnh nào khác. Mỗi lần gửi đúng một bên xử lý: ai lấy được vé.
- Máy sắp ngủ: player trả thiết bị, giữ vị trí, tạm dừng ở mọi chế độ; chỉ phát lại khi người dùng cho phát trong app. Tín hiệu thức không bao giờ làm phát nhạc.
- Nhấp đúp/Enter/mở/thêm chỉ tự phát khi `TMediaApp::autoplay()` cho phép (thiết bị đã lưu đang cắm, không ở hộp "Thử DoP").

## Quy ước và cạm bẫy
- Không `unwrap()` ở UI và engine; lỗi file hỏng thì bỏ qua bài, báo nhẹ, phát bài kế.
- `panic = "unwind"` và panic hook ghi `crash.log`. Không dùng `panic = "abort"`.
- Không gọi engine trực tiếp trong code vẽ egui: gửi lệnh qua hàng đợi (tránh E0499).
- `clipboard_shortcuts: false` làm mất Ctrl+C/X/V trong mọi ô nhập.
- `settings.json` dùng `#[serde(default)]`. SQLite có số phiên bản schema và migration.
- File JSON của app (cài đặt, phiên) chỉ ghi qua `store::write_atomic`, và chỉ ở cửa sổ giữ `Claim`: cửa sổ thứ hai không ghi. Có file mà không đọc được thì không ghi đè.
- Lời báo mới cho người dùng thì thêm vào `ui::notices`, để cửa sổ lớn và mini player cùng hiện. Hộp hỏi mới thì thêm vào `TMediaApp::is_asking`. `window_width/height` chỉ ghi qua `Shape::normal_size`.
- eframe không gọi `ui()` khi cửa sổ thu nhỏ, chỉ gọi `logic()` và `on_exit()`: việc phải chạy đều thì đặt ở luồng riêng hoặc `logic()`.
- Quét thư viện không được làm tải file đám mây: file chưa tải về và thư mục "Không đọc thẻ" thì không mở file nào, kể cả ảnh bìa. Không xoá gì ngoài `covers/`; riêng playlist chỉ được chuyển file của nó vào `playlists/backup/` và dọn file do TMedia đặt tên nằm ngay trong đó. Ghi ra ngoài thư mục dữ liệu chỉ có `playlist/export.rs`: chỉ file `.m3u8`, đúng chỗ người dùng chọn.
- Dữ liệu: `TMedia-data` cạnh exe (portable) hoặc `%APPDATA%\TMedia` (bản cài). Thử tay không đụng dữ liệu thật: đặt biến `APPDATA` sang thư mục khác rồi chạy exe.
- Đuôi nhạc hoặc playlist đổi thì sửa cả `installer/TMedia.iss` (hai chỗ, có test so). Bộ cài chỉ ghi HKCU, không đụng app mặc định; bản portable và mã Rust không ghi registry.
- Không dùng tên, logo, icon hay skin của JRiver.

## Phát hành
- Hỏi và chờ đồng ý cho TỪNG lần `git push` và TỪNG bản phát hành.
- Nâng `version` trong `Cargo.toml`, tạo `.github/release-notes/v<ver>.md` (có bảng "Tải về"). CI tạo tag và release 4 file: exe, Portable.exe, Portable.zip, Setup.exe. `TMedia.pdb` chỉ là artifact riêng, không vào release.
- `ci.yml` chạy fmt/check/test/clippy mỗi lần push; `build-windows.yml` tự chạy trên main và tag; chạy tay từ nhánh khác thì chỉ build, không phát hành.
- Trước khi merge vào main: chạy `gh workflow run build-windows.yml --ref <nhánh>` và chờ xanh (nó chạy test bản release, CI chỉ chạy bản debug).
- Merge và push main là hai lệnh riêng. Chỉ push sau khi merge thành công và đã xem `git log origin/main..main` đúng những commit dự định.

## Tiến độ
- Xong giai đoạn 0 đến 6, người dùng đã thử tay đạt (âm thanh trên HiBy FC4). Đang làm giai đoạn 8 trên nhánh `feat/windows` (làm trước giai đoạn 7): lát 1 (phím media, SMTC, ngủ/thức) và lát 2 (một cửa sổ, "Open with", trên bản cài) người dùng đã thử tay đạt; lát 3 (mini player) đã làm, chờ thử tay.
- Đã phát hành v0.1.0 ngày 2026-12-24 (tag `v0.1.0`, giấy phép MIT) và v0.2.0 ngày 2026-12-28 (tag `v0.2.0`, giai đoạn 4 đến 6).
- CHƯA thử: DSD64 bằng nhạc thật (mới có file sin tự tạo), .dff thật, DSD256 trở lên, file nhiều kênh, DAC thứ hai, thư viện trên NAS, rút ổ khi đang quét. Chi tiết: `docs/ARCHITECTURE.md`, mục "Tình trạng thử".
- Hở khi nối bài theo thiết kế: hai bài khác định dạng; sửa danh sách làm đổi bài kế đã nạp (khoảng 0,1 s).

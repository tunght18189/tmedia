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
- `src/engine/dsd2pcm.rs`: `Dsd2PcmSource` bọc nguồn DSD, FIR một tầng, ra 88,2/96 kHz, lưới mẫu và bộ lọc chạy liền qua chỗ nối bài, không trễ, giữ mức gốc (không cộng 6 dB)
- `src/engine/dop.rs`: `DopSource` gói 16 bit DSD mỗi kênh thành một số 0..=65535 trong `Block::Pcm` (`StreamKind::Dop`, frame theo tần số DoP); mở qua `decode::open_dop()`. `src/engine/decode/dsd_join.rs`: nối dòng bit giữa hai bài. `Source::take_tail()` trả phần cuối bài (DoP: bit lẻ; DSD sang PCM: các frame có cửa sổ lọc tràn qua cuối bài); `start_after()` của bài sau hoàn tất các frame đó bằng bit của nó và trả lại, tính cho BÀI TRƯỚC. Player mở qua `decode::open_joinable()`; `decode::open()` tự đệm im lặng cuối bài
- `src/engine/dsd_tone.rs` (sin DSD nhỏ), `src/engine/dop_test.rs` (`play_tone`: phát sin qua DoP, dùng cho dop_check và nút "Thử DoP")
- `src/engine/output/`: trait `Output` (dùng qua `Box<dyn Output>`), `OutputShared` (chỉ atomic), `fill.rs` (lấp buffer thuần: volume/ramp, pause, chờ dữ liệu 100 ms, underrun, eof/drained, flush/ack), `fill_dop.rs` (như fill nhưng cho DoP: marker liên tục, im lặng 0x69, 200 ms im lặng trước nhạc, 100 ms trước khi dừng), `encode.rs` (mẫu sang byte, thuần), `wasapi_out.rs` (Shared, Exclusive, DoP; sau này ASIO)
- `src/engine/player/`: `core.rs` (máy trạng thái thuần), `queue.rs` (hàng đợi thuần: repeat, shuffle, bài kế/trước; UI trỏ bài bằng `ItemId`, không bằng chỉ số), `worker.rs` (luồng decode, chuyển bài), `position.rs` (tính vị trí/seek), `mod.rs` (`Player`, `Command`, `PlayerStatus`, `Backends` để test bằng bản giả), `timeline.rs` (thuần: bài đang nghe, các bài đã nằm trong ring, mốc theo `frames_played`), `preload.rs` (mở sẵn bài kế ở luồng phụ); test nối bài ở `gapless_tests.rs`
- `src/library/`: `scan.rs` (đổi file/thư mục thành danh sách file nhạc ở luồng nền: lọc theo đuôi, sắp tự nhiên, không đi vào symlink/junction, huỷ được; mọi đường mở file trong app đều qua `TMediaApp::scan`); sau này SQLite, playlist
- `src/ui/`: giao diện egui, không chứa logic âm thanh; `draw_main` trả `UiAction`, app gửi lệnh sau khi vẽ. `about.rs`: hộp "Giới thiệu", nhúng LICENSE và THIRD-PARTY-LICENSES.txt bằng `include_str!`. `queue_view.rs`: danh sách đang phát, là MỘT widget duy nhất (dòng tính từ toạ độ chuột, chỉ vẽ dòng đang thấy), chọn theo `ItemId`; phím chỉ nhận khi danh sách có focus và không có hộp thoại. `devices.rs`: liệt kê thiết bị ở luồng nền, đối chiếu ID rồi tên
- `examples/decode_check.rs` (giải mã thử file), `examples/output_check.rs` (liệt kê thiết bị, phát sin thử kênh/pause/flush/drained, thêm `exclusive`), `examples/device_probe.rs` (hỏi định dạng Exclusive, không phát tiếng), `examples/dop_check.rs` (nghe thử DoP: sin nhỏ, chờ gõ xác nhận, rồi file thật)
- `src/engine/gapless_files.rs` và `examples/gapless_gen.rs`: tạo cặp file sin -30 dBFS cắt đôi (WAV, DSF lẻ bit) để thử nối bài; không phát tiếng, không ghi đè. `examples/gapless_check.rs`: phát các cặp đó (Shared, hoặc thêm `dop`), có hỏi xác nhận trước khi phát
- `build.rs` + winresource (chỉ build-dependency): nhúng `assets/tmedia.ico` và thông tin file vào exe. `assets/tmedia-256.png`: icon cửa sổ
- `src/app.rs` (vòng đời cửa sổ), `src/paths.rs` (portable/APPDATA/TEMP), `src/crash.rs`, `src/settings.rs`

## Lệnh
- Kiểm nhanh: `cargo check -q 2>&1 | tail -40`
- Trước commit: `cargo fmt`, `cargo test -q`, `cargo clippy --all-targets -- -D warnings`
- Chạy: `cargo run --release -- "duong-dan\bai.dsf"`

- Khi thêm/nâng crate và trước mỗi bản phát hành, sinh lại giấy phép: `cargo about generate --locked --fail about.hbs -o THIRD-PARTY-LICENSES.txt` (cài: `cargo install cargo-about --locked --features cli`). Giấy phép lạ làm lệnh báo lỗi: xem xét rồi mới thêm vào `about.toml`
- Không build cùng lúc với `cargo test`: test của player phụ thuộc thời gian, máy quá tải thì hỏng oan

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
- Đã hoàn thành: giai đoạn 0 (khung, CI, build Windows); giai đoạn 1 (phát PCM qua WASAPI Shared: play/pause/stop/seek/volume, chọn thiết bị, rút thiết bị thì tạm dừng, mở file qua dòng lệnh/hộp thoại/kéo thả). Đã nghe thử đạt trên HiBy FC4 (44.1/48/96 kHz, rút thiết bị); giai đoạn 2 (DSD sang PCM). Đã đo và nghe thử đạt ba file DSF DSD128 thật trên HiBy FC4; giai đoạn 3 (WASAPI Exclusive bit-perfect, DoP, cấu hình theo thiết bị, nút "Thử DoP"). Đã nghe thử và thử tay đạt trên HiBy FC4; DoP bằng DSD128 thật: 352800 Hz, 24 bit 3 byte, đèn chuyển trắng (DSD), underrun 0, trễ 0. Tất cả đã merge vào main.
- Đã phát hành v0.1.0 ngày 2026-12-24 (tag `v0.1.0`, giấy phép MIT; đã cài và gỡ thử bộ cài đạt). Bản phát hành sau: nâng `version` rồi mới tạo ghi chú mới.
- Chưa thử bằng file thật: DSD256 trở lên, .dff, file nhiều kênh. Chưa thử: DoP với DSD256, DAC thứ hai (roadmap yêu cầu ít nhất 2 DAC).
- Đang làm: giai đoạn 4 trên nhánh `feat/hang-doi`, 4 lát, dừng chờ người dùng sau mỗi lát; được phép push nhánh này sau mỗi lát, không push main. Lát 1 (hàng đợi trong player) đã nghe thử đạt trên HiBy FC4. Lát 2 (giao diện hàng đợi, quét thư mục) đã thử tay đạt. Lát 3 (gapless PCM và DoP) đã nghe thử đạt trên HiBy FC4, gồm DSD64 qua DoP. Lát 4 (gapless DSD sang PCM) đã xong mã và test, chưa nghe thử. Chưa merge vào main; đánh dấu giai đoạn 4 trong ROADMAP sau khi nghe thử đạt.
- Hàng đợi: bài cùng `FormatKey` (tần số, số kênh, tốc độ DSD nếu muốn DoP) giữ nguyên output, chỉ flush; output đã chết thì không dùng lại mà tạm dừng như mất thiết bị. `push()` kiểm tra loại nguồn khớp `wire` trước khi đẩy. File lỗi: mỗi vòng lặp thử một file, theo hướng đang đi, tối đa một vòng hàng đợi. Xoá bài đang phát thì phát nốt; Kế/Trước giữ trạng thái; kéo thả là thêm vào cuối. Nhấp đúp/Enter/mở/thêm chỉ tự phát khi `TMediaApp::autoplay()` cho phép (thiết bị đã lưu đang cắm, không ở hộp "Thử DoP"). Repeat và shuffle chưa lưu qua lần chạy (giai đoạn 6).
- DSD sang PCM chỉ nối bit khi cùng tốc độ DSD và số kênh; không thì mỗi bài kết thúc bằng im lặng DSD, đủ mọi mẫu cuối. Một bài phát riêng phải ra đúng từng bit như `reference()` trong test của `dsd2pcm.rs`.
- Nối bài: `source`/`path` của Worker là bài ĐANG NGHE, các bài sau nằm trong `timeline`; `settle()` đọc `frames_played` đúng một lần rồi mới suy ra bài, hàng đợi và vị trí. Eof đã gửi thì không gỡ nếu chưa flush, nên chỉ gửi khi không còn gì để nối và ring còn dưới 200 ms.
- Vạch `stop_at` (danh sách bị sửa khi bài cũ đã vào ring): luồng output tự gỡ khi xử lý flush, trước khi ack; decode không gỡ trước `request_flush` và chỉ đặt vạch mới sau ack; worker kiểm tra đã vượt vạch ở mọi vòng tới khi flush; chỉ coi là đã dừng ở vạch khi output báo `held_at_stop()` (số frame bằng vạch thì chưa đủ, một lần lấp có thể đang chạy với vạch cũ); chờ ở vạch không tính underrun (fill và fill_dop).
- Test ngẫu nhiên lấy seed theo giờ và in ra khi hỏng; chạy lại bằng `TMEDIA_SEED=<số>`.
- Khi TMedia giữ Exclusive, trình duyệt (vd. YouTube) mất tiếng và phải tải lại trang sau khi Dừng: hành vi của trình duyệt, không sửa.
- Exclusive: thử 32 bit, 24 trong 32, 24 gói 3 byte, 16; chỉ `FormatRejected` (gồm E_INVALIDARG) mới sang Shared, bận/bị cấm/đã rút thì báo lỗi; bận thử lại 5 lần cách 100 ms; mono nhân đôi thành 2 kênh; "mặc định của Windows" luôn Shared. "bit-perfect" không tính các đoạn ramp 5 ms.
- An toàn âm lượng (không được phá): gain gửi thiết bị chỉ lấy từ `Worker::gain()`: 1.0 khi `OutputConfig::locks_gain()` (DoP bật cho thiết bị đó, mọi bài, kể cả khi DoP bị từ chối phải phát PCM), còn lại là thanh trượt; thanh trượt khoá nhưng không bị ghi đè. Thiết bị và cấu hình luôn đổi cùng lúc qua `Command::SetOutput`. Cấu hình đổi, hoặc chuyển sang thiết bị bật DoP: trả thiết bị, giữ vị trí, `awaiting_play` = true, mọi bài mở sau không tự phát tới khi người dùng bấm Phát. Mở app với DoP đã bật cũng vậy.
- `Settings.device_profiles`: hồ sơ theo ID, theo tên khi ID đổi (so tên qua `output::match_name`, bỏ số thứ tự Windows chèn khi đổi cổng USB: "(2- HiBy FC4)"; chỉ khi không trùng tên và ID cũ không còn cắm). DoP chỉ bật được ở mức đã xác nhận qua hộp "Thử DoP" (`ui/dop_dialog.rs`): sin sạch không xì VÀ đèn/màn hình DAC báo DSD; trả lời "Không đạt" thì thu hồi xác nhận từ mức đó.
- DoP: thử 24 gói 3 byte, 24 trong 32, 32 bit. File luôn mở bản PCM trước; worker đổi sang nguồn DoP lúc mở output nếu `OutputConfig.dop_max` cho phép. Định dạng bị từ chối hoặc lỗi WASAPI khác thì phát PCM tại chỗ; bận/bị cấm/đã rút thì báo lỗi. `wire` luôn suy ra từ `StreamKind` của nguồn, không đặt riêng: từ DoP lọt vào đường PCM là tiếng ồn cực lớn.
- Ghi chú cho giai đoạn sau: ring chở f32 (chính xác với nguồn <= 24 bit và DoP 24 bit); số underrun ở dòng định dạng là tạm thời.
- Lỗi tồn đọng và hướng đã thử: chưa có.

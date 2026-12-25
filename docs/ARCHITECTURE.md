# Kiến trúc TMedia

Chi tiết cách làm của các phần đã xong (giai đoạn 0 đến 4), chuyển từ `CLAUDE.md` sang. Quy tắc bắt buộc về âm thanh, an toàn âm lượng, push và phát hành nằm ở [CLAUDE.md](../CLAUDE.md); chỗ nào khác nhau thì theo CLAUDE.md. Đọc mục liên quan trước khi sửa mã phần đó.

## Bản đồ mã nguồn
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

## Hàng đợi
- Hàng đợi: bài cùng `FormatKey` (tần số, số kênh, tốc độ DSD nếu muốn DoP) giữ nguyên output, chỉ flush; output đã chết thì không dùng lại mà tạm dừng như mất thiết bị. `push()` kiểm tra loại nguồn khớp `wire` trước khi đẩy. File lỗi: mỗi vòng lặp thử một file, theo hướng đang đi, tối đa một vòng hàng đợi. Xoá bài đang phát thì phát nốt; Kế/Trước giữ trạng thái; kéo thả là thêm vào cuối. Nhấp đúp/Enter/mở/thêm chỉ tự phát khi `TMediaApp::autoplay()` cho phép (thiết bị đã lưu đang cắm, không ở hộp "Thử DoP"). Repeat và shuffle chưa lưu qua lần chạy (giai đoạn 6).

## Nối bài (gapless)
- Nối bài: `source`/`path` của Worker là bài ĐANG NGHE, các bài sau nằm trong `timeline`; `settle()` đọc `frames_played` đúng một lần rồi mới suy ra bài, hàng đợi và vị trí. Eof đã gửi thì không gỡ nếu chưa flush, nên chỉ gửi khi không còn gì để nối và ring còn dưới 200 ms.
- Vạch `stop_at` (danh sách bị sửa khi bài cũ đã vào ring): luồng output tự gỡ khi xử lý flush, trước khi ack; decode không gỡ trước `request_flush` và chỉ đặt vạch mới sau ack; worker kiểm tra đã vượt vạch ở mọi vòng tới khi flush; chỉ coi là đã dừng ở vạch khi output báo `held_at_stop()` (số frame bằng vạch thì chưa đủ, một lần lấp có thể đang chạy với vạch cũ); chờ ở vạch không tính underrun (fill và fill_dop).
- DSD sang PCM chỉ nối bit khi cùng tốc độ DSD và số kênh; không thì mỗi bài kết thúc bằng im lặng DSD, đủ mọi mẫu cuối. Một bài phát riêng phải ra đúng từng bit như `reference()` trong test của `dsd2pcm.rs`.

## Ghi chú khác
- Ring chở f32 (chính xác với nguồn <= 24 bit và DoP 24 bit); số underrun ở dòng định dạng là tạm thời.
- Khi TMedia giữ Exclusive, trình duyệt (vd. YouTube) mất tiếng và phải tải lại trang sau khi Dừng: hành vi của trình duyệt, không sửa.

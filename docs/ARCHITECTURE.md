# Kiến trúc TMedia

Chi tiết cách làm của các phần đã xong (giai đoạn 0 đến 5, giai đoạn 6), chuyển từ `CLAUDE.md` sang. Quy tắc bắt buộc về âm thanh, an toàn âm lượng, push và phát hành nằm ở [CLAUDE.md](../CLAUDE.md); chỗ nào khác nhau thì theo CLAUDE.md. Đọc mục liên quan trước khi sửa mã phần đó.

## Bản đồ mã nguồn
- `src/engine/decode/`: `symphonia_source.rs`, `dsf.rs`, `dff.rs`, `dsd_io.rs` (phần chung); trả về chung trait `Source` (1 frame = 1 mẫu mỗi kênh; DSD: 1 bit mỗi kênh). `open()` luôn trả PCM. File cắt cụt là hết bài; lỗi đọc thật là `DecodeError::Io`
- `src/engine/convert.rs`: đổi mẫu int <-> f32 (24 bit quay vòng chính xác)
- `src/engine/dsd2pcm.rs`: `Dsd2PcmSource` bọc nguồn DSD, FIR một tầng, ra 88,2/96 kHz, lưới mẫu và bộ lọc chạy liền qua chỗ nối bài, không trễ, giữ mức gốc (không cộng 6 dB)
- `src/engine/dop.rs`: `DopSource` gói 16 bit DSD mỗi kênh thành một số 0..=65535 trong `Block::Pcm` (`StreamKind::Dop`, frame theo tần số DoP); mở qua `decode::open_dop()`. `src/engine/decode/dsd_join.rs`: nối dòng bit giữa hai bài. `Source::take_tail()` trả phần cuối bài (DoP: bit lẻ; DSD sang PCM: các frame có cửa sổ lọc tràn qua cuối bài); `start_after()` của bài sau hoàn tất các frame đó bằng bit của nó và trả lại, tính cho BÀI TRƯỚC. Player mở qua `decode::open_joinable()`; `decode::open()` tự đệm im lặng cuối bài
- `src/engine/dsd_tone.rs` (sin DSD nhỏ), `src/engine/dop_test.rs` (`play_tone`: phát sin qua DoP, dùng cho dop_check và nút "Thử DoP")
- `src/engine/output/`: trait `Output` (dùng qua `Box<dyn Output>`), `OutputShared` (chỉ atomic), `fill.rs` (lấp buffer thuần: volume/ramp, pause, chờ dữ liệu 100 ms, underrun, eof/drained, flush/ack), `fill_dop.rs` (như fill nhưng cho DoP: marker liên tục, im lặng 0x69, 200 ms im lặng trước nhạc, 100 ms trước khi dừng), `encode.rs` (mẫu sang byte, thuần), `wasapi_out.rs` (Shared, Exclusive, DoP; sau này ASIO)
- `src/engine/player/`: `core.rs` (máy trạng thái thuần), `queue.rs` (hàng đợi thuần: repeat, shuffle, bài kế/trước, dạng để lưu ra đĩa; UI trỏ bài bằng `ItemId`, không bằng chỉ số), `worker.rs` (luồng decode, chuyển bài), `position.rs` (tính vị trí/seek), `mod.rs` (`Player`, `Command`, `PlayerStatus`, `Backends` để test bằng bản giả), `timeline.rs` (thuần: bài đang nghe, các bài đã nằm trong ring, mốc theo `frames_played`), `preload.rs` (mở file ở luồng phụ: bài kế và bài vừa chọn); test nối bài ở `gapless_tests.rs`, test ổ chậm ở `opening_tests.rs`, test dựng lại phiên ở `session_tests.rs`
- `src/library/`: `scan.rs` (đổi file/thư mục thành danh sách file nhạc ở luồng nền cho HÀNG ĐỢI: lọc theo đuôi, sắp tự nhiên, không đi vào symlink/junction, huỷ được; mọi đường mở file để phát đều qua `TMediaApp::scan`). Phần thư viện: `worker.rs` (luồng `tmedia-library`), `db.rs` (SQLite), `walk.rs` (duyệt thư mục gốc, không mở file), `tags.rs` (đọc thẻ bằng lofty), `names.rs` (đoán từ tên file, thuần), `model.rs` (bản chụp cho UI, gom album, danh sách để phát; thuần), `fold.rs` (bỏ dấu, tìm; thuần), `drive.rs` (nhận ổ thật/mạng/ảo), `covers.rs` (chọn nguồn ảnh bìa, tạo ảnh thu nhỏ, dọn `covers/`). Xem mục Thư viện
- `src/ui/`: giao diện egui, không chứa logic âm thanh; `draw_main` trả `UiAction`, app gửi lệnh sau khi vẽ. `about.rs`: hộp "Giới thiệu", nhúng LICENSE và THIRD-PARTY-LICENSES.txt bằng `include_str!`. `list.rs`: danh sách dài dùng chung (chọn, kéo, phím; trả `ListEvent`). `queue_view.rs`: danh sách đang phát, là MỘT widget duy nhất (dòng tính từ toạ độ chuột, chỉ vẽ dòng đang thấy), chọn theo `ItemId`; phím chỉ nhận khi danh sách có focus và không có hộp thoại. `library_view.rs`: thẻ Thư viện. `covers.rs`: luồng `tmedia-covers` nạp ảnh bìa đang thấy, giữ tối đa 128 texture. `devices.rs`: liệt kê thiết bị ở luồng nền, đối chiếu ID rồi tên
- `examples/decode_check.rs` (giải mã thử file), `examples/output_check.rs` (liệt kê thiết bị, phát sin thử kênh/pause/flush/drained, thêm `exclusive`), `examples/device_probe.rs` (hỏi định dạng Exclusive, không phát tiếng), `examples/dop_check.rs` (nghe thử DoP: sin nhỏ, chờ gõ xác nhận, rồi file thật)
- `src/engine/gapless_files.rs` và `examples/gapless_gen.rs`: tạo cặp file sin -30 dBFS cắt đôi (WAV, DSF lẻ bit) để thử nối bài; không phát tiếng, không ghi đè. `examples/gapless_check.rs`: phát các cặp đó (Shared, hoặc thêm `dop`), có hỏi xác nhận trước khi phát
- `build.rs` + winresource (chỉ build-dependency): nhúng `assets/tmedia.ico` và thông tin file vào exe. `assets/tmedia-256.png`: icon cửa sổ
- `src/playlist/`: `model.rs` (playlist, lệnh sửa, hoàn tác, thuần), `store.rs` (mỗi playlist một file, luồng `tmedia-playlist`), `check.rs` (bài còn truy cập được không), `m3u.rs` (đọc M3U), `export.rs` (xuất M3U8), `mod.rs` (`Shelf`: gộp cả ba cho app). `src/ui/playlist_view.rs`: thẻ Playlist
- `src/app.rs` (vòng đời cửa sổ), `src/session.rs` (lưu và đọc phiên), `src/store.rs` (ghi file nguyên vẹn, khoá cửa sổ), `src/paths.rs` (portable/APPDATA/TEMP), `src/crash.rs`, `src/settings.rs`

- `src/smtc.rs`: bảng điều khiển nhạc của Windows và phím media; xem mục Điều khiển từ ngoài. Test của các lệnh từ ngoài ở `src/engine/player/remote_tests.rs`, của ngủ/thức ở `sleep_tests.rs`
- `src/power.rs`: tín hiệu máy sắp ngủ và vừa thức; xem mục Điều khiển từ ngoài
- `src/shape.rs`: đổi cửa sổ giữa cỡ lớn và mini player, chỗ đặt mini trên các màn hình; `src/ui/mini.rs`: nội dung mini. Xem mục Mini player
- `src/instance/`: một cửa sổ và nhận file từ ngoài: `mod.rs` (`enter`, `Inbox`, gom file), `packet.rs` (dạng dữ liệu, thuần), `pipe.rs` (named pipe, vé). Xem mục Một cửa sổ. Test phía player ở `src/engine/player/outside_tests.rs`
- `installer/TMedia.iss`: bộ cài. `.github/check-installer.ps1`: cài, cài lại, gỡ thật trên máy ảo CI rồi so registry

## Hàng đợi
- Hàng đợi: bài cùng `FormatKey` (tần số, số kênh, tốc độ DSD nếu muốn DoP) giữ nguyên output, chỉ flush; output đã chết thì không dùng lại mà tạm dừng như mất thiết bị. `push()` kiểm tra loại nguồn khớp `wire` trước khi đẩy. File lỗi: mỗi vòng lặp thử một file, theo hướng đang đi, tối đa một vòng hàng đợi. Xoá bài đang phát thì phát nốt; Kế/Trước giữ trạng thái; kéo thả là thêm vào cuối. Nhấp đúp/Enter/mở/thêm chỉ tự phát khi `TMediaApp::autoplay()` cho phép (thiết bị đã lưu đang cắm, không ở hộp "Thử DoP").
- `Command::Open { start }`: có `start` thì phát đúng bài đó kể cả khi đang trộn; `None` thì như mở thường. `Queue` nhớ MỘT danh sách vừa bị thay (được lưu cùng phiên) cho `Command::RestoreQueue`; thêm, xoá, đổi chỗ, xoá hết thì bỏ bản cũ. Khôi phục không ngắt bài đang nghe (phát nốt rồi phát lại từ đầu bài từng bị ngắt), không đụng output, `gain()` hay `awaiting_play`; bài kế đã vào ring được gỡ bằng `stop_at`.
- Mở file luôn ở luồng phụ (`preload::Job`), kể cả lúc đổi PCM/DoP trước khi mở output (`Worker::switching`). Worker chờ tại chỗ tối đa `OPEN_GRACE` (30 ms) cho ổ nhanh; quá thì vào `opening`: ngắt tiếng bài cũ, giữ output ở trạng thái tạm dừng (DoP vẫn phát 0x69 kèm marker, không tính underrun), `PlayerStatus::opening` = true. Dừng thì bỏ lần mở; Phát/Tạm dừng chỉ đổi trạng thái sẽ vào khi mở xong; bài bị xoá khỏi hàng đợi thì sang bài sau. Bài kế đang mở sẵn mà tới lượt thì chờ tiếp lần đó. `Job` bị bỏ thì kết quả tới muộn bị vứt. Đọc và seek trong bài vẫn ở luồng decode.
- Phiên trước (`Command::RestoreSession`, app gửi một lần lúc khởi động, trước mọi lệnh mở bài): worker chỉ đặt hàng đợi và `resume` (bài hiện tại, chỗ đang nghe, trạng thái Tạm dừng). Không mở file, không mở output, không hỏi đĩa; `PlayerCore` vẫn `Stopped`, `awaiting_play` theo luật cũ. Bấm Phát mới mở file ở luồng phụ; `start_at` đặt `latched` và `need_resync` TRƯỚC `Event::Opened`, nên nguồn được tua trước khi output mở và mẫu đầu tiên ra thiết bị đã đúng chỗ.
- Còn `resume` thì mọi thao tác không phải Phát đều không mở file: Kế/Trước chỉ chọn bài (từ đầu bài, giữ Tạm dừng), tua chỉ đổi số, Dừng thì về đầu bài. Bài đang chờ bị xoá thì bài đứng sau nó chờ thay (`follow_resume`, chạy sau MỌI lệnh); không còn bài nào phía sau thì Phát bắt đầu lại từ đầu danh sách. Nhấp đúp và mở danh sách khác thì bỏ `resume`, phát từ đầu bài.
- Mở hỏng khi còn `resume` thì đứng yên, không sang bài kế: ổ mạng chưa nối mà cứ nhảy bài thì cả danh sách lần lượt lỗi và mất chỗ đang nghe. `resume` chỉ bị bỏ khi file đã mở được.
- `Spot` là vị trí đếm bằng frame kèm tần số, không phải giây. Lưu khi phát DoP mà mở lại phát PCM (hay ngược lại) thì đổi theo tần số, lệch không quá một frame của bản PCM. File nay ngắn hơn chỗ đã lưu thì phát từ đầu. `PlayerStatus::spot()` dùng được cả khi bài chưa mở; `restored` = false thì hàng đợi trống chưa có nghĩa gì.

## Điều khiển từ ngoài (phím media, SMTC)
- Mọi thứ ngoài cửa sổ app chỉ cầm `Remote`, chỉ gửi được `RemoteCmd`: không mở file, không đổi âm lượng hay thiết bị. Chốt chặn nằm trong `Worker::remote`, không ở phía gửi, nên không có khe hở giữa lúc kiểm tra và lúc phát.
- `RemoteCmd::Play` bị từ chối khi `awaiting_play`, khi `remote_held`, hoặc khi `lost`. Bị từ chối thì không gỡ cờ nào, chỉ tăng `PlayerStatus::refusals` và bật `remote_refused` (giao diện hiện lời nhắc). Các lệnh khác giữ trạng thái nên không làm ra tiếng khi đang im.
- `lost`: bật khi thiết bị bị ngắt, luồng output chết, hoặc mở mà không thấy thiết bị; và khi máy ngủ/thức. Tắt khi người dùng bấm Phát trong app hoặc mở/chọn bài trong app mà được tự phát. Không ảnh hưởng nút Phát trong app.
- `remote_held`: bật từ lúc tạo player. App tắt (`sync_remote`) khi đã có danh sách thiết bị VÀ `autoplay()` cho phép, tức là cùng điều kiện với phím Space.
- `Seek` mang `ItemId` của bài mà bảng đang hiện; player đã sang bài khác thì bỏ.
- Luồng `tmedia-smtc` chép `PlayerStatus` mỗi 250 ms, `Mirror` (thuần) chỉ gửi những gì đổi; vị trí báo mỗi 5 giây và khi tua. Bìa đọc từ `covers/`, đưa cho Windows bản sao trong bộ nhớ. Thấy `refusals` tăng thì gọi `request_repaint`, để `logic()` chạy cả khi thu nhỏ.
- `show_refusal` (trong `logic()`): hiện cửa sổ; đang có ứng dụng toàn màn hình thì chỉ nhấp nháy thanh tác vụ. Các lần từ chối cách nhau dưới 5 giây tính là một lần.
- `TMediaApp::close` gỡ SMTC trước khi cửa sổ bị huỷ, chờ tối đa 1 giây.
- Ngủ/thức: `src/power.rs` nghe `PowerRegisterSuspendResumeNotification` và gọi `SleepBell`. Sắp ngủ (`PBT_APMSUSPEND`): gửi `Command::Slept`, chờ player trả thiết bị tối đa 500 ms, để không còn mẫu cũ trong bộ đệm phát ra lúc thức. Vừa thức (`PBT_APMRESUMEAUTOMATIC`): chỉ gửi khi lần đó chưa được báo sắp ngủ. `PBT_APMRESUMESUSPEND`: bỏ qua, vì nó có thể tới sau khi người dùng đã bấm Phát.
- `Command::Slept`: bật `lost`; đang phát, đang tạm dừng hay đang mở file thì đi đường `Event::OutputHeld` như khi đổi cấu hình (trả thiết bị, giữ vị trí, Tạm dừng) và bật `PlayerStatus::slept` cho dòng nhắc. Không đụng `awaiting_play` và `gain()`. Lần quét file bắt đầu trước khi ngủ mà xong sau đó thì không tự phát (`Player::sleeps`).
- Callback chờ không khoá chéo khi đóng app: nó chỉ chờ luồng decode, luồng này không chờ luồng giao diện; player đóng thì kênh báo lại đứt nên callback về ngay. Dữ liệu của callback cố ý không giải phóng, vì Microsoft không nói hàm huỷ đăng ký có chờ callback đang chạy dở hay không.
- Giới hạn: driver nhả thiết bị lâu hơn 500 ms (hoặc player đang kẹt khi mở thiết bị) thì máy có thể ngủ trước khi trả xong, lúc thức có thể nghe một đoạn rất ngắn rồi mới im. Đăng ký với Windows không được thì chỉ còn dừng khi thiết bị thật sự bị ngắt. Tiếng sin của hộp "Thử DoP" (4 giây, mức nhỏ) không đi qua player nên không dừng khi ngủ.

## Một cửa sổ và file từ ngoài
- `instance::enter` chạy trước khi tạo cửa sổ. Giành được `store::claim` thì là cửa sổ chính và mở pipe ngay. Không giành được thì gửi file cho cửa sổ chính; quá 3 giây thì mở cửa sổ dự phòng, không lưu gì. Cửa sổ dự phòng cũng có pipe, để nhiều file cùng lúc không ra nhiều cửa sổ.
- Tên pipe gồm SID, phiên đăng nhập và mã băm của thư mục dữ liệu: bản cài và mỗi bản portable là một app riêng. Quyền pipe chỉ cho đúng SID đó, từ chối kết nối qua mạng; bên gửi kiểm chủ của pipe trước khi gửi.
- **Vé:** mỗi lần gửi kèm một event đặt tên, bật sẵn, tự tắt khi có người lấy. Cửa sổ chính lấy được vé thì nhận; bên gửi hết giờ hoặc thấy pipe đóng cũng phải lấy vé: lấy được thì tự mở, không được thì tức là bên kia đã nhận. Không có lời xác nhận nào để tin, nên không có khe hở.
- Vé chỉ được lấy trong `Inbox::collect`, do `logic()` và `ui()` gọi: cửa sổ treo thì không nhận, thu nhỏ vẫn nhận. Trước lần `collect` đầu (đang khởi động, tối đa 10 giây) thì nhận ngay. Đang đóng thì `Inbox::close` chạy trước khi nhả khoá, bên gửi tự mở cửa sổ mới.
- Gói chỉ có danh sách đường dẫn UTF-16 (giữ được tên lạ): tối đa 256 KB, 10.000 đường dẫn, 1 giây để đọc, 64 lần đọc cùng lúc. Chỉ đường dẫn tuyệt đối, không đường dẫn thiết bị, không NUL; sai một chỗ thì bỏ cả gói.
- Gom: chờ yên 400 ms, tối đa 1,5 giây. Các tiến trình được chạy cách nhau không quá 1 giây là một nhóm (giờ chạy lấy từ PID ở phía nhận). Nhiều tiến trình thì xếp theo tên, một tiến trình thì giữ thứ tự dòng lệnh. Phần tới muộn của nhóm đã mở đi bằng `Command::JoinOutside`: chèn đúng chỗ, không ngắt bài, danh sách trước vẫn khôi phục được.
- `Origin::Outside` bỏ mọi thứ không phải nhạc, M3U hay thư mục; exe của app bị bỏ mà không báo. Không còn gì thì không gửi lệnh nào cho player.
- `Command::OpenOutside`: khi `lost` đang bật, hoặc máy đã ngủ từ lúc file bắt đầu được gửi, worker nạp danh sách, không phát và bật `PlayerStatus::open_held` cho dòng nhắc. `awaiting_play` và `autoplay()` áp dụng như cũ.
- Đưa cửa sổ lên: tiến trình gửi gọi `AllowSetForegroundWindow`, app gọi `SetForegroundWindow` ở luồng phụ; không dùng `ViewportCommand::Focus` vì winit giả lập phím Alt.
- Bản cài đặt AppUserModelID "TMedia" cho tiến trình và lối tắt (`AppPaths::is_installed`), để bảng nhạc của Windows hiện tên TMedia thay vì "TMedia.exe". Icon đã ghim từ bản cũ có thể phải ghim lại. Bản portable không đặt.
- Giới hạn: Explorer ẩn mục mở khi chọn quá khoảng 100 file; mở một file chậm thêm 0,4 giây; v0.2.0 đang chạy không có pipe nên bản mới thành cửa sổ thứ hai; nhận file lúc khởi động mà sau đó không tạo được cửa sổ thì file đó mất.

## Mini player
- Cùng một cửa sổ đổi cỡ, không phải cửa sổ thứ hai: SMTC gắn với HWND này, và eframe không gọi `ui()` của cửa sổ bị ẩn. `Shape` không biết gì về player; đổi qua lại không gửi lệnh nào cho player.
- Winit làm các lệnh cửa sổ sau khung hình nên mỗi lần đổi mất vài khung. `Shape::normal_size` chỉ trả kích thước khi đang ở cửa sổ lớn, đã đổi xong, không phóng to và không thu nhỏ; đó là chỗ duy nhất ghi `window_width/height`. Cài đặt được lưu ngay trước khi vào mini, để tắt ngang vẫn đúng cỡ.
- Về cửa sổ lớn: nhớ `WINDOWPLACEMENT` và chữ nhật thật lúc vào mini, đặt lại và kiểm tra tới khi đúng 3 khung liền (tối đa 30 lần), vì sang màn hình khác tỉ lệ thì winit tự đổi cỡ thêm một lần. Màn hình cũ đã rút thì về màn hình chính.
- Chiều cao mini luôn bằng nội dung (trần và sàn bằng nhau), nên chỉ lưu vị trí (pixel thật) và bề rộng (điểm) ở `Settings.mini`. Cao thêm vì lời nhắc mà tràn khỏi màn hình thì đẩy lên, hết lời nhắc thì về chỗ người dùng đã đặt. Mỗi 2 giây xem lại còn thấy được không; đang kéo thì không giật cửa sổ.
- `ui::notices` là danh sách lời báo duy nhất, cả hai chế độ cùng vẽ. Nút, thanh tua, âm lượng cũng là hàm chung (`transport`, `seek_bar`, `volume_bar`).
- `TMediaApp::is_asking`: có hộp hỏi thì về cửa sổ lớn trước, và không cho vào mini. Đang chọn file hay đang xuất cũng không vào được.
- Đang phát ở mini thì vẽ mỗi 250 ms (cửa sổ lớn 100 ms).

## Lưu phiên và cài đặt
- Hai file trong thư mục dữ liệu. `session.json`: danh sách, thứ tự trộn, lặp, danh sách trước, bài và chỗ đang nghe; 10.000 bài khoảng 0,9 MB (đường dẫn dài chừng 60 ký tự) nên chỉ ghi khi danh sách đổi. `session-pos.json`: chỉ bài và chỗ đang nghe, dưới 100 byte, ghi khi đang phát. Mỗi lần ghi `session.json` thì số `list` tăng; file vị trí mang số khác là của danh sách khác, bỏ qua. File vị trí còn sót lại mang số lớn hơn thì lần ghi đầu tiên là cả phiên với số mới, để các vị trí ghi sau đó không bị bỏ qua. Đo bản release với 10.000 bài và danh sách trước cũng 10.000 bài: đọc lúc mở app 15 đến 19 ms, ghi cả phiên khoảng 20 ms, ghi vị trí 4 ms.
- Luồng `tmedia-session` (`session::Saver`) mỗi giây chép `PlayerStatus` một lần. Không làm trong `ui()`: eframe không gọi `ui()` khi cửa sổ thu nhỏ. `Keeper` (thuần) quyết định ghi gì, lúc nào: danh sách đổi thì ghi sau 2 giây (cả loạt sửa một lần ghi); đang phát đều thì ghi vị trí mỗi 10 giây; tua, đổi bài, tạm dừng thì ghi ở nhịp kế; không đổi thì không ghi. Ghi lỗi thì báo và 10 giây sau thử lại. Đóng app: ghi lần cuối, chờ tối đa 2 giây.
- `Keeper` bắt đầu bằng nội dung vừa đọc, coi như đã ghi, nên mở rồi đóng app thì file còn nguyên từng byte. Trước khi `PlayerStatus::restored` thì không ghi gì. Vị trí chỉ được lưu khi hàng đợi có bài hiện tại: bài đang phát mà đã bị xoá khỏi danh sách thì vị trí của nó không thuộc về bài nào. Thứ tự các vòng trộn đã qua không được lưu.
- File hỏng: đổi tên thành `session.json.bak`, báo nhẹ, bắt đầu phiên mới. File do bản TMedia mới hơn ghi, hoặc có đó mà không đọc được: không đụng tới, lần chạy này không lưu phiên. Đổi định dạng thì tăng `VERSION` và giữ test đọc file của bản cũ.
- `store::write_atomic` là đường ghi duy nhất cho file JSON của app: file tạm cạnh đó, `sync_all`, đổi tên; bị chương trình khác giữ thì thử lại trong 0,1 giây. `SavedPath` lưu đường dẫn không phải Unicode bằng mã UTF-16.
- Cửa sổ thứ hai: `store::claim` khoá `tmedia.lock` (app sập thì Windows tự nhả). Không giành được khoá thì `Startup` không có đường dẫn `settings.json` và không có phiên, nên không ghi được hai thứ đó; dòng báo `not_saving` hiện ở mọi thẻ. Thư viện vẫn dùng chung như trước, SQLite tự khoá. Cửa sổ thứ hai chỉ còn mở khi cửa sổ chính không phản hồi trong 3 giây, xem mục Một cửa sổ. `TMediaApp::close` ghi cài đặt, ghi phiên rồi nhả khoá TRƯỚC khi chờ player dừng.
- `settings.json` được ghi lúc đổi cài đặt, lúc đóng app (`on_exit`, chạy cả khi đang thu nhỏ) và 2 giây sau khi thanh âm lượng đứng yên (`logic()`, cũng chạy khi thu nhỏ), để app bị tắt ngang thì lần sau không quay về mức to hơn. Không đọc được file (khác với chưa có, khác với JSON hỏng) thì chạy bằng mặc định và không ghi đè: trong đó có mức DoP đã xác nhận.
- App gửi `RestoreSession` khi đã có danh sách thiết bị, trước mọi lần quét đang chờ. File trên dòng lệnh vì vậy thay danh sách cũ và để lại nút khôi phục; nó luôn phát từ file đầu tiên, kể cả khi đang trộn. "Thử DoP" khi bài của phiên trước chưa phát thì không gửi `Stop` (`device_free`), vì lệnh đó làm mất chỗ nghe dở.
- Giới hạn: Windows tắt máy không báo cho app (winit 0.30), và mất điện, thì mất tối đa khoảng 10 giây vị trí.

## Playlist
- **Mô hình:** mỗi mục có `EntryId` riêng, nên một bài có mặt nhiều lần vẫn chọn, kéo, xoá, phát đúng mục. Mục giữ sẵn đường dẫn, tên bài, nghệ sĩ, album, độ dài lúc thêm; thư viện còn bài đó thì ưu tiên thẻ của thư viện (`Library::track_at`). Playlist không tham chiếu gì tới `library.db`.
- **Hoàn tác:** lùi theo từng playlist; cả app nhớ 20 lần sửa và 20 lần xoá gần nhất, chỉ trong lần chạy này. Hoàn tác việc của playlist này không đụng playlist khác. Tạo và nhân bản không phải bước hoàn tác (xoá là đủ).
- **Trên đĩa:** `playlists/pl-<n>.json`; bản trước khi sửa ở `playlists/backup/pl-<n>.v<k>.json` (3 bản), playlist đã xoá ở `backup/pl-<n>.deleted-<k>.json` (20 bản, lấy lại bằng cách chép tay về `playlists/pl-<n>.json` khi app đóng). Chỉ dọn file có đúng dạng tên này, nằm ngay trong `backup/`. Không sao lưu được thì không ghi đè. File hỏng: dùng bản sao lưu, giữ file hỏng thành `.bak`. File do bản TMedia mới hơn tạo, hoặc không đọc được: không đụng tới.
- **Ghi:** mỗi lần sửa gửi ngay cho luồng ghi. Ghi lỗi thì báo ở mọi thẻ, giữ trong bộ nhớ và thử lại.
- **Đóng app:** `TMediaApp::tick` chạy trong `logic()` (có cả khi thu nhỏ), thấy yêu cầu đóng thì chờ file vừa thả vào playlist quét xong và mọi thay đổi ghi xong, tối đa 1,5 giây. Chưa xong thì huỷ việc đóng, hiện lại cửa sổ và hỏi: Thử lại, Đóng và bỏ thay đổi, Không đóng; ghi được thì tự đóng.
- **Bài không truy cập được:** `check.rs` hỏi gốc ổ trước, ổ mất thì mờ cả nhóm; sau đó `symlink_metadata` từng file, không mở file nào. Mỗi gốc một luồng nên NAS treo không chặn ổ khác. Hỏi khi mở playlist, khi cửa sổ được chọn lại, khi bấm "Kiểm tra lại file" hoặc nhấp đúp bài mờ.
- **Phát:** `Playlist::playable` bỏ bài không truy cập được rồi mới tính `start` theo `EntryId`, gửi `UiAction::PlayPaths` như thư viện nên có sẵn `autoplay()` và nút khôi phục. Nhấp đúp bài mờ chỉ kiểm lại và báo, không tự phát.
- **Cửa sổ thứ hai:** xem và phát được, nút sửa bị khoá kèm lý do. Nó hiện playlist như lúc nó mở, không thấy các sửa đổi sau đó của cửa sổ đầu.

## M3U
- **Đọc** (`playlist/m3u.rs`, gọi từ luồng quét `library/scan.rs`): tối đa 10 MB và 100.000 bài; có ký tự điều khiển thì coi là không phải văn bản. Chỉ mở chính file M3U; file nhạc chỉ hỏi `symlink_metadata`. `Finder` hỏi gốc ổ trước, mỗi gốc một lần: ổ vắng thì cả nhóm là không tìm thấy.
- **Bảng mã:** có BOM (UTF-8, UTF-16) hoặc là UTF-8 hợp lệ thì dùng luôn. Còn lại thử bảng mã của Windows, 1258, 1252, lấy bảng tìm thấy nhiều file nhất; không tìm thấy file nào thì lấy bảng đầu, nên có thể đoán sai khi nhập lúc ổ đang vắng.
- **Tìm file:** đúng như đã ghi trước, rồi thử dấu dựng sẵn, dấu tổ hợp, và dạng `%20`. Không thấy thì vẫn giữ dòng (vào playlist, hiện mờ); phát hoặc thêm vào Đang phát thì chỉ lấy bài có trên đĩa.
- **Vào đâu:** ở Đang phát, "Mở file…" và dòng lệnh, M3U đi cùng đường với file nhạc (`Found::playable`). Ở thẻ Playlist mỗi file M3U luôn thành playlist mới. Chọn M3U chung với file nhạc hay thư mục thì bỏ M3U, để không nhân đôi bài. Quét thư mục không đọc M3U bên trong.
- **Các lần quét:** playlist và danh sách đang phát mỗi bên một thứ tự, không chờ nhau. Mở danh sách khác chỉ bỏ các lần quét của danh sách đang phát (`drop_player_scans`); người dùng bấm "Huỷ quét" thì bỏ hết và báo playlist nào chưa nhận được bài.
- **Xuất** (`playlist/export.rs`): UTF-8 không BOM. Tên bắt đầu bằng `#` hoặc khoảng trắng được ghi `.\` ở trước. Bài khác ổ thì ghi đường dẫn đầy đủ. `save` từ chối mọi đuôi khác `.m3u8`; gõ đuôi khác thì app nối thêm `.m3u8`, và tự hỏi nếu tên mới đã có. Ghi ra file tạm mới tinh cạnh đó rồi đổi tên; lỗi thì xoá file tạm, file cũ còn nguyên. Đóng app thì chờ xuất xong. App bị tắt ngang đúng lúc ghi thì có thể còn lại một file `.tmedia-*.tmp`.

## Nối bài (gapless)
- Nối bài: `source`/`path` của Worker là bài ĐANG NGHE, các bài sau nằm trong `timeline`; `settle()` đọc `frames_played` đúng một lần rồi mới suy ra bài, hàng đợi và vị trí. Eof đã gửi thì không gỡ nếu chưa flush, nên chỉ gửi khi không còn gì để nối và ring còn dưới 200 ms.
- Vạch `stop_at` (danh sách bị sửa khi bài cũ đã vào ring): luồng output tự gỡ khi xử lý flush, trước khi ack; decode không gỡ trước `request_flush` và chỉ đặt vạch mới sau ack; worker kiểm tra đã vượt vạch ở mọi vòng tới khi flush; chỉ coi là đã dừng ở vạch khi output báo `held_at_stop()` (số frame bằng vạch thì chưa đủ, một lần lấp có thể đang chạy với vạch cũ); chờ ở vạch không tính underrun (fill và fill_dop).
- DSD sang PCM chỉ nối bit khi cùng tốc độ DSD và số kênh; không thì mỗi bài kết thúc bằng im lặng DSD, đủ mọi mẫu cuối. Một bài phát riêng phải ra đúng từng bit như `reference()` trong test của `dsd2pcm.rs`.

## Thư viện
- Luồng `tmedia-library` giữ kết nối SQLite duy nhất. UI chỉ gửi `LibraryCmd` và chép `LibraryState` (phần lớn là `Arc`). Đóng app không chờ luồng này vì ổ mạng có thể treo; mỗi lô ghi là một transaction nên dừng lúc nào cũng được.
- `library.db` chỉ lưu dữ kiện đọc từ file; tên đoán từ file, album, thứ tự tính ở `model.rs`. Schema: thêm mục vào `MIGRATIONS`, không sửa mục đã phát hành. Sửa cách đọc thẻ thì tăng `READER_VERSION` để đọc lại.
- File dữ liệu hỏng: đổi tên thành `library.db.hong-<giờ>` (nhật ký đi trước), tạo mới, dựng lại từ `Settings.library_folders`. Đang bị khoá hoặc do bản mới hơn tạo thì không đụng tới, chỉ tắt thư viện.
- Quét: duyệt thư mục, ghi danh sách (bài hiện ngay theo tên file), rồi đọc thẻ bài mới/đổi (kích thước, ngày sửa). Lỗi đọc đĩa thì để lần sau thử lại; file hỏng thì ghi nhận và không đọc lại tới khi file đổi. Gốc mất hoặc trống trơn: đánh dấu cả gốc và báo.
- Bài vắng mặt (`judge_missing`): chỉ gỡ khi mọi thư mục phía trên đọc trọn, hỏi đích danh file cũng "không tìm thấy", rồi SAU đó hỏi lại ổ vẫn đúng loại và số sê-ri đã lưu. Còn nghi ngờ thì đánh dấu. File không thấy khi duyệt mà vẫn mở được (thư mục cha nay là junction) thì giữ. Trên 20 bài và quá nửa gốc: `LibraryState::removals`, giao diện hỏi. `RemoveMissing` nhận đích danh ID đã hiện trong câu hỏi và kiểm lại từng file.
- Tự quét khi mở app (`StartupScan`): 2 giây sau khung hình đầu, khi đã có danh sách thiết bị và không có bài nào đang mở. Một lần mỗi lần mở app, ở luồng thư viện mức nền. Dữ liệu đã lưu hiện ngay, không chờ quét.
- Gộp gốc (`Db::merge_roots`): thêm thư mục chứa các gốc đã có thì hỏi trước (`LibraryState::merges`). Bài giữ nguyên ID và thẻ, chỉ đổi gốc và thêm tiền tố đường dẫn, trong một transaction. Số sê-ri chỉ được mang theo khi mọi gốc cũ cùng số.
- Tên file so không kể hoa thường (`match_case`) TRƯỚC khi xét bài vắng mặt: chỉ khác hoa/thường thì đổi đường dẫn, giữ thẻ; hai dòng trỏ một file thì gộp. Ổ có phân biệt hoa thường và có cả hai file thì không đoán.
- Số sê-ri đã lưu không bao giờ bị thay, và chỉ học số mới khi mọi bài đều đang nằm trên ổ đó. Nếu không, lần quét sau sẽ tưởng ổ khác là "đúng ổ cũ" rồi gỡ sạch. Đổi hẳn sang ổ mới thì người dùng bấm "Gỡ các bài không truy cập được", hoặc gỡ thư mục rồi thêm lại.
- File đám mây: cờ `OFFLINE`/`RECALL_ON_*` là chưa tải về, không mở. `REPARSE_POINT` không có nghĩa gì: file OneDrive đã tải vẫn mang cờ này.
- Ổ ảo: Google Drive không báo file nào chưa tải, nên phải nhận ra cả ổ. `IOCTL_STORAGE_GET_DEVICE_NUMBER` lỗi (pCloud), HOẶC thành công nhưng kiểu thiết bị không phải đĩa (Google Drive trả 8). Ổ mạng phải nói SMB hoặc NFS. Không chắc thì coi là ổ ảo: bật sẵn "Không đọc thẻ", không lưu số sê-ri. Kiểm lại mỗi lần quét.
- "Không đọc thẻ": khi quét không mở file nào. Chỉ `ReadAlbum` (người dùng bấm, có ghi dung lượng) hoặc tắt ô đó sau khi xác nhận mới đọc.
- Hỏi loại ổ lỗi tạm thời (`DriveInfo.uncertain`): giữ loại đã biết, lần quét đó không mở file nào và báo. Không ghi đè loại ổ bằng kết quả không chắc.
- Đọc thẻ: panic của lofty được bắt và không ghi `crash.log` (`crash::quietly`, chỉ luồng đó). Mỗi khung thẻ tối đa `MAX_TAG_BYTES`, nên thẻ khai kích thước khổng lồ không chiếm bộ nhớ.
- Gom album (`group_albums`): gốc + thư mục album (đã bỏ CD1/Đĩa 1) + tên album + album artist, so không kể hoa thường nhưng CÓ kể dấu. Thiếu album artist mà cả album chỉ có một thì theo đó; không ai có thì suy từ nghệ sĩ từng bài, chỉ khi MỌI bài đều có (thẻ hoặc tên file): giống nhau thì lấy; khác nhau thì lấy phần đầu chung dài nhất khi cắt ở "&", "feat."… (`shared_lead`), không có là "Nhiều nghệ sĩ"; còn bài chưa rõ thì "Không rõ nghệ sĩ". Bài không có thẻ album theo album duy nhất trong thư mục. Mục Nghệ sĩ xếp theo album artist.
- Phát từ thư viện: `Library::playable` bỏ bài không truy cập được TRƯỚC rồi mới tính `start`; nhấp đúp luôn phát cả album, kể cả ở kết quả tìm. Cú nhấp đầu phải trúng đúng bài đó: nhấp đúp để mở album không được phát bài hay bấm nút vừa hiện ra dưới con trỏ (`pressed`). App khoá nút khi chưa có danh sách thiết bị hoặc đang thử DoP; "thêm" đi qua `TMediaApp::scan` để giữ thứ tự.
- Ảnh bìa (`library/covers.rs`): sau mỗi lần quét, `plan` lập danh sách nguồn từ các bài và các file ảnh thấy khi duyệt thư mục (không mở file). Luồng thư viện chỉ làm một bìa khi không có lệnh nào chờ, ở mức nền; `LibraryState::covers` tách khỏi `progress` nên các nút khác không bị khoá. Bảng `covers` nhớ `sig` (đường dẫn, kích thước, ngày sửa của mọi nguồn): không đổi thì không mở gì. Lỗi đọc đĩa không được ghi là "không có bìa". File bìa đã mất thì xoá dòng trong bảng để lần quét sau tạo lại (gốc "Không đọc thẻ": hiện lại nút lấy bìa).
- Bìa và file đám mây: gốc "Không đọc thẻ" không có kế hoạch nào khi quét, bật ô đó thì bỏ các bìa đang chờ. Có nguồn chưa tải về (`Plan.partial`) thì giữ bìa đang có. Chỉ `ReadAlbum` mới được tải file (`recall`).
- `Album::key` theo đường dẫn, không theo ID gốc, nên bìa sống qua gộp gốc. Tên file bìa đổi theo nội dung nguồn, giao diện không bao giờ hiện nhầm ảnh cũ. Tạo lại từ cùng nguồn thì tên giữ nguyên, nên giao diện thử lại ảnh từng đọc hỏng mỗi khi `LibraryState::version` đổi, không phải mỗi khung hình.
- Dọn `covers/` (`tidy`): chỉ xoá file thường nằm ngay trong đó và tên đúng 32 chữ số hex `.jpg`/`.tmp`. `covers` là symlink hay junction thì không ghi, không xoá gì.
- Lưới (`tiles`): ô to dần theo cửa sổ để số ô nhìn thấy không quá 110, luôn ít hơn số texture được giữ. Ảnh cần nạp được thay mới mỗi khung hình nên cuộn nhanh không dồn việc.
- Đo ngày 2026-12-26, bản release, 500 album giả (5.000 bài, ảnh nguồn 1400 px, ổ trong máy): tạo bìa 13,8 giây (khoảng 28 ms mỗi ảnh), `covers/` 21 MB; bộ nhớ riêng đỉnh 347 MB khi cuộn hết, so với 317 MB khi thư viện trống; khung hình dài nhất khi cuộn 22 ms, bằng lúc đứng yên. Exe: 18.189.312 byte trước giai đoạn 5, 23.028.224 byte sau.
- Thử trên máy khác: `cargo run --example library_ls -- --drive "H:\"` hoặc `-- "D:\Nhac"` (không mở file nào).

## Giai đoạn 5, yêu cầu đã duyệt
Đã xong cả 4 lát và thử tay đạt.

Lát 3, mỗi mục một commit:
- [x] **A. Chủ album khi không bài nào có album artist:** nghệ sĩ ĐẦU TIÊN của mọi bài giống nhau thì dùng người đó ("Dan Nguyen", "Dan Nguyen & Cat Lynh", "Dan Nguyen feat. X" cùng nghệ sĩ đầu tiên). Chỉ để suy ra chủ album: không tách tên ca sĩ của từng bài, không ảnh hưởng tên có sẵn dấu & như "Simon & Garfunkel". Một bài khác nghệ sĩ đầu tiên thì vẫn "Nhiều nghệ sĩ".
- [x] **B. Mở bài ở luồng phụ, không mở trong luồng phát:** khi chờ hiện "Đang mở…"; Dừng, Kế, chọn bài khác có tác dụng ngay. Kết quả mở muộn của bài đã bỏ thì bị loại, không được phát. Bài kế đang được mở sẵn thì chờ tiếp lần mở đó, không mở lại. Giữ nguyên gapless, bỏ qua file lỗi, `awaiting_play`, `gain()` và chốt kiểm tra `wire`. Test bằng nguồn giả mở chậm vài giây, cả PCM và DoP.
- [x] **C. Bài vắng mặt,** xét từ trên xuống, dòng đầu khớp thì dùng ("thư mục cấp trên" là thư mục gần nhất còn tồn tại, không vượt ra ngoài gốc):
  1. Gốc không còn, hoặc không còn file nhạc nào trong khi thư viện đang có bài ở đó: không gỡ, đánh dấu cả gốc và báo kèm đường dẫn.
  2. Gốc không đọc được, có lỗi đọc trên đường đi, hoặc số sê-ri ổ khác/không lấy được: chỉ đánh dấu.
  3. Thư mục cấp trên đọc trọn vẹn, đúng ổ cũ, không còn mục đó: gỡ khỏi thư viện.
  4. Một lần quét sẽ gỡ trên 20 bài và quá nửa gốc: không gỡ, hỏi người dùng.
  - Ổ ảo KHÔNG BAO GIỜ tự gỡ, chỉ đánh dấu. Quét bị huỷ thì không xét.
  - Nút "Gỡ các bài không truy cập được", hỏi lại và ghi rõ số bài.
- [x] **D. Tự quét khi mở app,** sau khi cửa sổ đã hiện; không làm chậm việc mở app và phát nhạc.

Sửa trước lát 4 (một commit, có test):
- [x] **1. Đổi chữ hoa/thường** của file hoặc thư mục là CÙNG một file (Windows không phân biệt): cập nhật đường dẫn, giữ thẻ đã đọc, không tạo bài thứ hai.
- [x] **2. Nhấp đúp bài bị đánh dấu do cả thư mục gốc không truy cập được:** báo "Đang kiểm tra lại ổ…" và tự quét lại đúng gốc đó một lần. Không tự phát khi ổ trở lại.

Lát 4, ảnh bìa (giới hạn trong kế hoạch: nguồn tối đa 20 MB và 8000 px mỗi cạnh, lưu JPEG 320 px trong `covers/`, UI nạp ở luồng riêng, tối đa 128 texture):
- [x] **3.** File chưa tải về và thư mục "Không đọc thẻ": không mở file nào để lấy bìa, kể cả `cover.jpg`. Người dùng bấm "Đọc thẻ album này" thì được lấy bìa của album đó.
- [x] **4.** Thứ tự: ảnh nhúng, rồi `cover`, `folder`, `front` (`.jpg`/`.jpeg`/`.png`), không phân biệt hoa thường. Ảnh hỏng thì thử ảnh kế tiếp.
- [x] **5.** Tạo ảnh thu nhỏ ở luồng nền, huỷ được, không làm chậm việc hiện danh sách bài hay phát nhạc. Lưới dùng được ngay với ô trống có tên album.
- [x] **6.** Dọn ảnh trong `covers/` của album không còn. KHÔNG BAO GIỜ xoá gì ngoài `covers/`.
- [x] **7.** Giữ kiểu xem danh sách chữ, có nút đổi qua lại và nhớ lựa chọn.
- [x] **8.** Đo và báo: bộ nhớ khi cuộn hết 500 album, thời gian tạo bìa, kích thước exe trước và sau giai đoạn 5.
- [x] **9.** Rê chuột vào album hiện đường dẫn thư mục. Có album trùng tên và nghệ sĩ thì hiện mờ tên ổ và thư mục ngay trên dòng/ô đó. Album có mọi bài không truy cập được thì hiện mờ.
- [x] **10.** Thêm thư mục chứa các gốc đã có (đã có `Music\CD01`, `Music\CD02`, nay thêm `Music`): hỏi "Gộp vào thư mục này?" thay vì từ chối. Đồng ý thì chuyển bài cũ sang gốc mới, giữ thẻ, không tạo bài trùng. Một gốc cũ bật "Không đọc thẻ" thì gốc mới cũng bật.
- [x] **11.** Test: `CD01` và `CD02` cùng tên album trong một gốc, không có album artist, thành một album hai đĩa.
- [x] **12.** Cập nhật tài liệu và `THIRD-PARTY-LICENSES.txt`. Push `feat/thu-vien`, không push main, chưa merge.

## Giai đoạn 6, yêu cầu đã duyệt
Nhánh `feat/playlist`, 3 lát; xong mỗi lát thì push nhánh, dừng cho người dùng thử tay. Không push main, không merge. Ô đánh dấu là đã làm.

Lát 1, nhớ phiên. Chia commit: test chờ lỏng; hàng đợi và player; lưu phiên và app:
- [x] **1.** Mở lại app: hiện đúng danh sách, bài, vị trí, trộn, lặp, nhưng TẠM DỪNG chờ bấm Phát. Không bao giờ tự phát. Giữ nguyên `awaiting_play`, `gain()` và mọi quy tắc an toàn âm lượng.
- [x] **2.** Khi khôi phục không mở file nhạc nào (bài trên đám mây sẽ bị tải về, NAS chưa nối sẽ bị treo). Chỉ mở khi bấm Phát, rồi tới đúng vị trí. File không còn thì báo nhẹ và giữ danh sách.
- [x] **3.** Lưu định kỳ và khi đóng app, để app bị tắt đột ngột vẫn còn phiên gần nhất. Ghi file tạm rồi đổi tên, không ghi ở luồng phát, không ghi liên tục khi không có gì đổi.
- [x] **4.** Mở app bằng một file nhạc thì phát file đó; danh sách của phiên cũ lấy lại được bằng nút "Khôi phục danh sách trước". Danh sách trước cũng được nhớ qua lần mở app sau. Khôi phục bằng nút thì bài từng bị ngắt phát lại từ đầu bài.
- [x] **5.** Bấm Phát mà bài cũ không mở được: đứng yên ở bài và vị trí đó, báo nhẹ; Phát để thử lại, Kế để bỏ qua.
- [x] **6.** Đang chờ bấm Phát mà xoá đúng bài đang chờ: bỏ vị trí, bài tới là bài đứng sau nó, phát từ đầu, vẫn tạm dừng. Dời bài, thêm bài, đổi trộn/lặp, đổi thiết bị hay bật DoP thì giữ nguyên bài và vị trí. Có test từng trường hợp.
- [x] **7.** Đóng app khi chưa bấm Phát lần nào: phiên lưu lại y như lúc mở, không mất vị trí. Mở rồi đóng nhiều lần liên tiếp cũng vậy.
- [x] **8.** Đặt đúng vị trí ngay ở mẫu đầu tiên: có test cho PCM, DoP và DSD sang PCM.
- [x] **9.** Hai cửa sổ TMedia: cửa sổ thứ hai phát bình thường, không đọc/ghi phiên, không ghi `settings.json` (file này nay được ghi thường xuyên hơn, có thể đè mất cấu hình DoP đã xác nhận). Báo một dòng cho người dùng biết. Chuyển file sang cửa sổ đang mở: để giai đoạn 8.

Lát 2, playlist:
- [x] **9b.** Cửa sổ thứ hai: playlist chỉ xem, phát và xuất.
- [x] **10.** Lưu tách khỏi `library.db`: dữ liệu thư viện hỏng, gỡ thư mục hay gỡ bài không được làm mất playlist hoặc bài trong playlist.
- [x] **11.** Sao lưu trước lần ghi đè đầu tiên của mỗi lần chạy app, giữ 3 bản mỗi playlist. Playlist đã xoá: `playlists/backup/` giữ 20 bản gần nhất, cũ hơn thì dọn. Chỉ xoá file do TMedia đặt tên, nằm ngay trong thư mục đó.
- [x] **12.** Tạo, đổi tên, nhân bản, xoá (hỏi lại, hoàn tác được trong phiên). Thêm bài hoặc album từ thư viện và từ danh sách đang phát; "Lưu danh sách đang phát thành playlist". Xoá bài, kéo đổi thứ tự.
- [x] **13.** Nhấp đúp một bài trong playlist: thay hàng đợi bằng cả playlist, phát từ bài đó. Dùng lại `Open { start }` và nút khôi phục hiện có. Bài không truy cập được hiện mờ, lọc trước khi tính `start`.
- [x] **14.** Cùng một bài được có mặt nhiều lần trong một playlist.

Lát 3, M3U:
- [x] **15.** Nhập `.m3u` và `.m3u8`: đường dẫn tuyệt đối và tương đối, UTF-8 có/không BOM, file `.m3u` cũ không phải UTF-8, dòng `#EXTINF`, dấu `/` và `\`. Bỏ qua địa chỉ http và báo số dòng không tìm thấy file. Không mở file nhạc khi nhập.
- [x] **16.** Dòng không tìm thấy file vẫn giữ trong playlist, hiện mờ. Hỏi gốc ổ trước như phần kiểm tra playlist: ổ hoặc NAS không có thì coi cả nhóm là không tìm thấy, không chờ từng file.
- [x] **17.** Xuất `.m3u8` UTF-8, chọn đường dẫn tương đối hoặc tuyệt đối. Ghi đè file có sẵn thì hỏi. Chỉ ghi vào chỗ người dùng chọn trong hộp thoại.
- [x] **18.** Thả `.m3u`/`.m3u8` vào thẻ Đang phát: thêm vào cuối như file nhạc, danh sách trống thì phát luôn. "Mở file…" và dòng lệnh thì thay danh sách.

## Giai đoạn 8, yêu cầu đã duyệt
Nhánh `feat/windows`, làm trước giai đoạn 7. 3 lát; xong mỗi lát thì push nhánh, dừng cho người dùng thử tay. Không push main, không merge. Ô đánh dấu là đã làm.

Quyết định của người dùng: nhấp đúp một file thì chỉ phát file đó; không có biểu tượng ở khay; cửa sổ chính treo thì sau 3 giây mở cửa sổ thứ hai (không lưu) kèm dòng báo; mini player có thanh âm lượng; chấp nhận giới hạn khoảng 100 file mỗi lần mở từ Explorer.

Lát 1, phím media và SMTC (bảng điều khiển nhạc của Windows):
- [x] **1.** Phát/Tạm dừng, Dừng, Kế, Trước bằng phím media, kể cả khi app thu nhỏ hoặc không được chọn. Bảng của Windows hiện tên bài, nghệ sĩ, album, ảnh bìa, vị trí, và tua được.
- [x] **2.** Khi `awaiting_play` đang bật: lệnh Phát từ bên ngoài KHÔNG được phát. Hiện cửa sổ app với lời nhắc vặn nhỏ, chờ bấm Phát trong app. Giữ nguyên `gain()` và mọi quy tắc an toàn âm lượng. Có test.
- [x] **3.** Lệnh từ SMTC đi qua hàng lệnh của player, không qua `ui()`. Không làm gì thêm ở luồng output.
- [x] **4.** Ảnh bìa lấy từ `covers/` đã có, không mở file nhạc. SMTC không dùng được thì app vẫn chạy.
- [x] **5.** Sau khi mất thiết bị (rút DAC, máy ngủ rồi thức), lệnh Phát từ ngoài cũng bị từ chối tới khi người dùng bấm Phát trong app. Phát trong app giữ như cũ. Máy sắp ngủ thì tự tạm dừng và trả thiết bị, kể cả khi Windows không ngắt thiết bị. Có test; người dùng đã thử đạt trên máy ngủ thật.
- [x] **6.** Khi lệnh Phát bị từ chối mà đang có ứng dụng toàn màn hình (`SHQueryUserNotificationState`): không giành focus, chỉ nhấp nháy ở thanh tác vụ. Bấm phím nhiều lần liên tiếp cũng chỉ hiện cửa sổ một lần.
- [x] **7.** `HoldRemote` mặc định bật từ lúc app khởi động, chỉ tắt khi đã có danh sách thiết bị.

Lát 2, một cửa sổ và mở file từ Explorer:
- [x] **8.** TMedia đang chạy mà mở thêm file: chuyển file sang cửa sổ đang chạy, đưa nó lên trước, tiến trình mới thoát. Chỉ nhận từ cùng người dùng Windows, dữ liệu nhận có giới hạn và được kiểm tra. Cửa sổ kia treo thì không được treo theo.
- [x] **9.** Chọn nhiều file rồi mở cùng lúc: gom thành một danh sách, đúng thứ tự tên, phát từ bài đầu. Danh sách cũ lấy lại được bằng nút khôi phục.
- [x] **10.** Bản cài: đăng ký vào "Open with" cho các đuôi nhạc và M3U đang hỗ trợ, chỉ trong HKCU, không đổi app mặc định. Gỡ cài đặt thì xoá sạch phần đăng ký. Bản portable không ghi registry.
- [x] **11.** Bản cài và bản portable chạy cùng lúc là hai app độc lập: khoá và đường nhận file theo thư mục dữ liệu, không chuyển file cho nhau.
- [x] **12.** Mỗi lần gửi file có đúng một kết cục: cửa sổ chính nhận, hoặc bên gửi tự xử lý; không bao giờ cả hai hay không bên nào. Quyết định nhận và quyết định huỷ là một bước nguyên tử. Có test với thời điểm hết giờ rơi đúng lúc xác nhận.
- [x] **13.** Tiến trình mới gọi `AllowSetForegroundWindow` cho cửa sổ chính trước khi gửi, để cửa sổ lên trước mà không cần giả lập phím Alt.
- [x] **14.** Bộ cài: phần "Open with" là một ô chọn, bật sẵn, bỏ chọn được. Cài lại mà bỏ chọn thì xoá phần đăng ký cũ. Báo cho Windows biết liên kết file đã đổi.

Lát 3, mini player:
- [x] **15.** Cửa sổ nhỏ, luôn nằm trên, có bìa, tên bài, nút điều khiển, thanh thời gian, âm lượng; nhớ vị trí. Màn hình đã rút thì hiện lại ở chỗ nhìn thấy được. Mọi cảnh báo âm lượng và lỗi thiết bị vẫn phải hiện ở đây.
- [x] **16.** Đóng app khi đang ở mini player rồi mở lại: cửa sổ lớn đúng kích thước cũ, kể cả khi app bị tắt ngang.

## Tình trạng thử
- Đã nghe thử đạt trên HiBy FC4: PCM 44,1/48/96 kHz; DSF DSD128 thật, cả sang PCM lẫn DoP (352800 Hz, 24 bit 3 byte, đèn DAC báo DSD, underrun 0, trễ 0); nối bài PCM, DoP và DSD sang PCM. Bộ cài v0.1.0 đã cài và gỡ thử.
- Thư viện: người dùng đã thử tay đạt cả 4 lát.
- Nhớ phiên: đã chạy bản release ở chế độ Shared với file im lặng, âm lượng 0: tắt ngang khi thu nhỏ, mở rồi đóng nhiều lần, bấm Phát tới đúng chỗ, mất file rồi có lại, mở bằng một file, hai cửa sổ, lưu âm lượng khi thu nhỏ. Người dùng đã thử tay đạt (nghe tiếp sau khi mở lại, DoP, tắt ngang, mất file, mở bằng một file, bài trên đám mây, hai cửa sổ). CHƯA thử: NAS thật chưa nối, Windows tắt máy khi đang phát, nghe riêng đường DSD sang PCM sau khi mở lại (đã có test).
- Playlist: đã chạy bản release với dữ liệu riêng: tạo, nhân bản rồi đóng ngay, mở lại, hai cửa sổ, đóng khi đang thu nhỏ mà ghi lỗi. Đo với 10.000 bài (chưa tính GPU): đọc 24 ms ở luồng nền, file 768 KB; đổi chỗ một bài 2 ms ở luồng giao diện, ghi xong sau 18 ms; khung dài nhất khi kéo 7 ms, khi cuộn 2 ms, khung đầu tiên 10 ms; kiểm tra 10.000 file 0,3 giây ở luồng nền. Người dùng đã thử tay đạt. CHƯA thử: NAS thật.
- M3U: đã chạy bản release với hộp thoại thật của Windows: nhập, xuất, gõ trúng tên file nhạc rồi đồng ý ghi đè (file nhạc còn nguyên), ghi đè file có sẵn. Người dùng đã thử tay đạt (file của phần mềm khác, .m3u cũ tên tiếng Việt, thả từ Explorer, dòng lệnh, xuất tương đối rồi chép sang ổ khác, xuất từ cửa sổ thứ hai). CHƯA thử: bài trên NAS.
- Phím media và SMTC: đã chạy bản release (Shared, file im lặng, âm lượng 0) và lái qua API phiên nhạc của Windows: phát, tạm dừng, dừng, kế, trước, tua khi đang thu nhỏ; tên, album, bìa đúng; lệnh Phát bị từ chối thì cửa sổ hiện lên, bấm liên tiếp chỉ hiện một lần; đóng app thì biến khỏi bảng. Người dùng đã thử tay đạt cả lát 1, gồm ngủ/thức trên máy thật.
- Một cửa sổ: đã chạy bản release (Shared, file im lặng, âm lượng 0): 15 tiến trình cùng lúc khi app tắt, khi đang chạy và thu nhỏ đều ra một danh sách đúng thứ tự; một file khi thu nhỏ thì cửa sổ lên trước, bên gửi thoát sau 0,5 giây; mở chính `TMedia.exe` không đổi danh sách; cửa sổ chính bị đóng băng thì hai file ra đúng một cửa sổ dự phòng, và cửa sổ chính tỉnh lại không phát thêm. Cài, cài lại bỏ chọn, gỡ, portable: chạy trên CI. Người dùng đã thử tay đạt lát 2 trên bản cài, gồm tên "TMedia" trong bảng nhạc của Windows.
- Mini player: đã chạy bản release (Shared, file im lặng, âm lượng 0, hai màn hình cùng tỉ lệ 125%): vào rồi ra trả đúng từng pixel, cả khi phóng to và sau 8 lần đổi liền; nhạc không ngắt, underrun 0; nhớ chỗ, cả ở màn hình thứ hai; chỗ cũ nằm ngoài mọi màn hình thì về màn hình chính; tắt ngang khi ở mini rồi mở lại vẫn đúng cỡ lớn; mở file từ tiến trình khác thì giữ mini và đưa lên trước. CPU khi phát, đo 3 lần mỗi lần 20 giây, tính theo một nhân: cửa sổ lớn 3,0 đến 4,8%, mini 0,9 đến 1,6%. CHƯA thử: hai màn hình khác tỉ lệ, rút màn hình thật, kéo thả thật vào mini, có tiếng thật trên DAC.
- DSD64, kể cả qua DoP: mới thử bằng file sin tự tạo (`examples/gapless_gen.rs`), CHƯA thử bằng nhạc thật.
- .dff: CHƯA thử bằng file thật, kể cả thẻ và ảnh nhúng; test chỉ dùng file tự tạo.
- Thư viện, CHƯA thử: thư mục trên NAS (nhận loại ổ, tốc độ quét, NAS treo, underrun khi vừa quét vừa phát từ NAS); rút ổ khi đang quét (test chỉ giả lập gốc biến mất và lỗi đọc).
- Đầu ra, CHƯA thử: DSD256 trở lên (cả file lẫn DoP), file nhiều kênh, DAC thứ hai (roadmap yêu cầu ít nhất 2 DAC).

## Ghi chú khác
- Ring chở f32 (chính xác với nguồn <= 24 bit và DoP 24 bit); số underrun ở dòng định dạng là tạm thời.
- Khi TMedia giữ Exclusive, trình duyệt (vd. YouTube) mất tiếng và phải tải lại trang sau khi Dừng: hành vi của trình duyệt, không sửa.

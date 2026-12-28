# Lộ trình TMedia

Mỗi giai đoạn một nhánh, một phiên Claude Code, và chỉ sang giai đoạn sau khi đạt mục "Xong khi". ✅ = đã xong.

## v0.1 - Phát được DSD (quan trọng nhất)
| Giai đoạn | Việc | Xong khi |
|---|---|---|
| ✅ 0. Khung | Cấu trúc thư mục, cửa sổ egui trống, crash.log, CI | `cargo run` mở cửa sổ; CI xanh |
| ✅ 1. Phát PCM | symphonia + WASAPI Shared, play/pause/seek/volume, chọn thiết bị | FLAC, MP3, WAV phát 10 phút không giật |
| ✅ 2. DSD sang PCM | Đọc .dsf/.dff, lọc hạ mẫu, seek | DSD64 và DSD128 nghe sạch, đúng tốc độ, đúng kênh trái/phải |
| ✅ 3. Bit-perfect | WASAPI Exclusive, đổi sample rate theo bài, DoP; nút "Thử DoP" phát đoạn ngắn, có cảnh báo vặn nhỏ âm lượng trước | Màn hình DAC báo đúng "DSD64/DSD128"; chạy đúng trên ít nhất 2 DAC khác nhau mà không sửa code, đổi qua lại vẫn nhớ đúng cấu hình từng cái |

Giai đoạn 3 còn chưa thử: DoP với DSD256, DAC thứ hai (mới thử HiBy FC4). DoP với DSD64 mới thử bằng file sin tự tạo, chưa thử bằng file nhạc thật.

## v0.2 - Dùng hằng ngày
| Giai đoạn | Việc | Xong khi |
|---|---|---|
| ✅ 4. Hàng đợi | Playing Now, kéo thả file/thư mục, shuffle, repeat, gapless | Album live chuyển bài không hở tiếng |
| ✅ 5. Thư viện | Quét thư mục nền, SQLite, ảnh bìa, xem theo Artist/Album/Genre, tìm kiếm | Quét lại lần hai nhanh; giao diện không đơ khi quét |
| ✅ 6. Playlist | Playlist thường, M3U, nhớ phiên | Mở lại app đúng bài, đúng vị trí |

Giai đoạn 5 còn chưa thử: thư mục trên NAS, rút ổ khi đang quét, file .dff thật, DSD64 bằng nhạc thật.

Giai đoạn 6 còn chưa thử: playlist và M3U có bài trên NAS, Windows tắt máy khi đang phát.

## v0.3 - Gần với JRiver
Làm giai đoạn 8 TRƯỚC giai đoạn 7 (người dùng quyết định ngày 2026-12-28); số giai đoạn giữ nguyên.

| Giai đoạn | Việc |
|---|---|
| 8. Tiện ích Windows | Phím media, SMTC, mini player, mở file bằng TMedia |
| 7. DSP | EQ tham số, ReplayGain, resample, crossfade (chỉ cho đường PCM) |
| 9. Smartlist, sửa tag | Playlist theo điều kiện; sửa tag có sao lưu và hỏi trước |

## Để sau, mỗi mục cần quyết định riêng
- ASIO / DSD native: cần cho DSD tốc độ cao mà DoP không tải được. Phải chốt giấy phép trước (ASIO SDK: GPLv3 hoặc giấy phép riêng của Steinberg).
- Video: dùng libmpv thay vì tự viết bộ giải mã.
- DLNA, điều khiển từ điện thoại, rip CD.
- DFF nén DST và SACD ISO: thư viện hiện chọn không hỗ trợ.

## File cần có để thử (để trong `testdata/`, không commit)
- 1 file .dsf DSD64, 1 file .dsf DSD128, 1 file .dff không nén DST
- 1 FLAC 16/44.1, 1 FLAC 24/96 hoặc 24/192, 1 MP3
- 1 album live (thử gapless), 1 file hỏng (cắt cụt)

# TMedia v0.1.0

Bản đầu tiên của TMedia, trình phát nhạc hi-res cho Windows 64-bit. Bản này mở và phát từng file một.

## Tải về

| File | Dùng khi |
|---|---|
| [TMedia-Setup.exe](https://github.com/tunght18189/tmedia/releases/download/v0.1.0/TMedia-Setup.exe) | Cài đặt bình thường, có lối tắt trong Start. Không cần quyền Administrator |
| [TMedia.exe](https://github.com/tunght18189/tmedia/releases/download/v0.1.0/TMedia.exe) | Chạy ngay, không cài. Cài đặt của app nằm ở `%APPDATA%\TMedia` |
| [TMedia-Portable.exe](https://github.com/tunght18189/tmedia/releases/download/v0.1.0/TMedia-Portable.exe) | Chạy ngay, cài đặt của app nằm cạnh file exe |
| [TMedia-Portable.zip](https://github.com/tunght18189/tmedia/releases/download/v0.1.0/TMedia-Portable.zip) | Thư mục portable đóng gói sẵn, tiện chép vào USB |

**Windows có thể hiện cảnh báo SmartScreen** ("Windows protected your PC") vì các file này chưa được ký số. Nếu bạn
tải từ đúng trang này, bấm **More info** (Thông tin thêm) rồi **Run anyway** (Vẫn chạy).

## Có gì trong bản này

- Phát FLAC, ALAC, WAV, MP3, AAC, Ogg Vorbis
- Phát DSD từ .dsf và .dff (không nén), chuyển sang PCM 88,2 hoặc 96 kHz
- WASAPI Exclusive: phát đúng tần số của file, bit-perfect khi âm lượng trong app ở 100%
- DoP tới DSD256 cho DAC có hỗ trợ, kèm hộp "Thử DoP" để kiểm tra trước khi bật
- Nhớ cấu hình riêng cho từng thiết bị; rút thiết bị khi đang phát thì tạm dừng

## Đọc trước khi dùng DoP

Vặn nhỏ âm lượng trên DAC hoặc ampli trước. Khi bật DoP, TMedia phát ở mức tối đa trên thiết bị đó và chỉ chỉnh
được âm lượng trên DAC hoặc ampli. DAC không hiểu DoP sẽ phát ra tiếng xì. Các bước thử có trong
[README](https://github.com/tunght18189/tmedia/blob/v0.1.0/README.md).

## Giới hạn đã biết

- Mới nghe thử trên một DAC (HiBy FC4) với PCM 44,1/48/96 kHz và .dsf DSD128. Chưa thử bằng file thật: DSD64,
  DSD256, DSD512, .dff, file nhiều kênh. Chưa thử DoP ở DSD64 và DSD256.
- Chưa có danh sách phát, gapless, thư viện nhạc, ASIO. Chưa đọc được DFF nén DST và SACD ISO.
- Khi TMedia dùng Exclusive, ứng dụng khác mất tiếng; trình duyệt có thể phải tải lại trang sau khi bấm Dừng.

## Giấy phép

TMedia dùng giấy phép [MIT](https://github.com/tunght18189/tmedia/blob/v0.1.0/LICENSE). Các thư viện đi kèm có giấy
phép riêng, ghi trong
[THIRD-PARTY-LICENSES.txt](https://github.com/tunght18189/tmedia/blob/v0.1.0/THIRD-PARTY-LICENSES.txt).
Xem toàn văn trong app bằng cách bấm vào số phiên bản ở góc phải dưới cửa sổ.

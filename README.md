# TMedia

Trình phát nhạc hi-res cho Windows 64-bit, tập trung vào DSD (.dsf, .dff) và phát PCM bit-perfect.

Đây là bản đầu tiên: mở và phát từng file một. Chưa có danh sách phát và thư viện nhạc.

## Tải và chạy

Tải ở trang [Releases](https://github.com/tunght18189/tmedia/releases):

| File | Dùng khi |
|---|---|
| `TMedia-Setup.exe` | Muốn cài đặt, có lối tắt trong Start. Không cần quyền Administrator |
| `TMedia.exe` | Muốn chạy ngay, không cài |
| `TMedia-Portable.exe` | Muốn cài đặt của app nằm cạnh file exe, ví dụ trên USB |
| `TMedia-Portable.zip` | Như trên, đóng gói sẵn thành thư mục |

File chưa ký số nên Windows SmartScreen có thể cảnh báo khi mở lần đầu. Nếu bạn tải từ đúng trang trên,
bấm **More info** (Thông tin thêm) rồi **Run anyway** (Vẫn chạy).

Để phát nhạc: bấm **Mở file…**, hoặc kéo thả một file vào cửa sổ. Phím Space để phát hoặc tạm dừng.

## Cảnh báo âm lượng

- **Vặn nhỏ âm lượng trên DAC hoặc ampli trước khi thử Exclusive hay DoP lần đầu.**
- Khi bật DoP cho một thiết bị, TMedia phát ở mức tối đa trên thiết bị đó, kể cả với file PCM. Thanh âm lượng
  trong app bị khoá và âm lượng của Windows không có tác dụng với DoP. Hãy chỉnh trên DAC hoặc ampli.
- DAC không hiểu DoP sẽ phát ra tiếng xì. Vì vậy phải thử trước, theo các bước bên dưới.

## Định dạng hỗ trợ

| Loại | Định dạng |
|---|---|
| PCM không mất dữ liệu | FLAC, ALAC (.m4a), WAV |
| PCM nén | MP3, AAC (.m4a, .mp4, .aac), Ogg Vorbis |
| DSD | .dsf và .dff không nén: DSD64, DSD128, DSD256, DSD512 |

DSD được chuyển sang PCM 88,2 hoặc 96 kHz khi phát, trừ khi bạn bật DoP.

## Shared, Exclusive và DoP

- **Shared** (mặc định): TMedia dùng chung thiết bị với các ứng dụng khác. Windows trộn âm thanh và có thể đổi
  tần số lấy mẫu.
- **WASAPI Exclusive**: TMedia dùng riêng thiết bị và phát đúng tần số của file. Muốn bit-perfect thì để âm lượng
  trong app ở 100%. Ứng dụng khác mất tiếng trong lúc này; trình duyệt có thể phải tải lại trang sau khi bạn bấm
  Dừng.
- **DoP** (DSD over PCM): gửi nguyên dữ liệu DSD tới DAC trong khung PCM, để DAC tự giải mã DSD. Cần DAC hỗ trợ
  DoP, và luôn dùng Exclusive.

Exclusive và DoP chỉ bật được khi bạn chọn đích danh một thiết bị, không phải "Mặc định của Windows". TMedia nhớ
cấu hình riêng cho từng thiết bị. Khi thiết bị từ chối định dạng, TMedia chuyển từ Exclusive về Shared, hoặc từ
DoP về PCM.

## Cách thử DoP

1. Vặn nhỏ âm lượng trên DAC hoặc ampli.
2. Chọn DAC trong ô **Thiết bị**.
3. Chọn mức DSD cạnh ô **DoP tới**. Nên bắt đầu từ DSD64.
4. Bấm **Thử DoP…**, rồi **Đã vặn nhỏ, phát thử**. TMedia phát một tiếng sin nhỏ trong 4 giây.
5. Chỉ xác nhận khi đúng cả hai: tiếng sin sạch, không có tiếng xì, **và** đèn hoặc màn hình của DAC báo DSD.
   Không đúng thì bấm **Không đạt**.
6. Đánh dấu ô **DoP tới**, rồi bấm **Phát**.

DoP chỉ bật được tới mức bạn đã xác nhận. File DSD cao hơn mức đó được chuyển sang PCM.

## Dữ liệu nằm ở đâu

- Bản cài và `TMedia.exe`: `%APPDATA%\TMedia`
- Bản portable: thư mục `TMedia-data` cạnh file exe
- Nếu không ghi được vào các chỗ trên: `%TEMP%\TMedia`

Trong đó có `settings.json` (cài đặt) và `crash.log` (chỉ có khi app gặp lỗi nghiêm trọng). Gỡ cài đặt không xoá
thư mục `%APPDATA%\TMedia`. TMedia không ghi vào file nhạc của bạn.

## Chưa thử

Đã nghe thử trên một DAC (HiBy FC4) với PCM 44,1/48/96 kHz và file .dsf DSD128. Những phần sau đã có trong app
nhưng chưa thử bằng file hoặc thiết bị thật:

- File DSD64, DSD256 và DSD512; file .dff; file nhiều kênh
- DoP ở DSD64 và DSD256
- Các DAC khác

## Chưa hỗ trợ

- Danh sách phát, chuyển bài liền mạch (gapless), thư viện nhạc
- Hiện thẻ nhạc và ảnh bìa, EQ, ReplayGain
- ASIO, DSD native, DoP trên DSD256
- DFF nén DST, SACD ISO, file .dsd thô, Opus

Kế hoạch tiếp theo: [lộ trình](https://github.com/tunght18189/tmedia/blob/main/docs/ROADMAP.md).
Báo lỗi ở trang [Issues](https://github.com/tunght18189/tmedia/issues), kèm `crash.log` nếu có.

## Tự build

Cần Rust 1.95 trở lên (MSVC) và Windows SDK.

    cargo run --release

## Giấy phép

TMedia dùng giấy phép [MIT](https://github.com/tunght18189/tmedia/blob/main/LICENSE). Các thư viện đi kèm có giấy
phép riêng, ghi trong
[THIRD-PARTY-LICENSES.txt](https://github.com/tunght18189/tmedia/blob/main/THIRD-PARTY-LICENSES.txt).

Xem toàn văn ngay trong app: bấm vào số phiên bản ở góc phải dưới cửa sổ.

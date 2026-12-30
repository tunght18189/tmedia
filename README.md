# TMedia

Trình phát nhạc hi-res và quản lý thư viện cho Windows 64-bit, tập trung vào DSD (.dsf, .dff) và phát PCM
bit-perfect.

- Phát FLAC, ALAC, WAV, MP3, AAC, Ogg Vorbis và DSD; WASAPI Exclusive và DoP cho DAC có hỗ trợ
- Chuyển bài liền mạch (gapless), trộn bài, lặp
- Thư viện theo nghệ sĩ, album, thể loại, có ảnh bìa và tìm kiếm không cần gõ dấu
- Playlist, nhập và xuất M3U
- Mở lại app thấy đúng danh sách, bài và vị trí đang nghe

## Tải và chạy

Tải ở trang [Releases](https://github.com/tunght18189/tmedia/releases):

| File | Dùng khi |
|---|---|
| `TMedia-Setup.exe` | Muốn cài đặt, có lối tắt trong Start. Không cần quyền Administrator |
| `TMedia.exe` | Muốn chạy ngay, không cài |
| `TMedia-Portable.exe` | Muốn dữ liệu của app nằm cạnh file exe, ví dụ trên USB |
| `TMedia-Portable.zip` | Như trên, đóng gói sẵn thành thư mục |

File chưa ký số nên Windows SmartScreen có thể cảnh báo khi mở lần đầu. Nếu bạn tải từ đúng trang trên,
bấm **More info** (Thông tin thêm) rồi **Run anyway** (Vẫn chạy).

Nâng cấp: đóng TMedia rồi chạy bộ cài mới, không cần gỡ bản cũ. Bản portable thì chép file exe mới đè lên file
cũ và giữ nguyên thư mục `TMedia-data`.

## Dùng hằng ngày

**Đang phát.** Bấm **Mở file…** hoặc **Mở thư mục…** để thay danh sách; kéo thả file, thư mục hoặc file M3U vào
cửa sổ để thêm vào cuối. Nhấp đúp để phát một bài, kéo để đổi thứ tự, Delete để xoá khỏi danh sách, Space để phát
hoặc tạm dừng. Lỡ thay mất danh sách thì bấm **Khôi phục danh sách trước**.

**Mở từ Explorer.** Bộ cài thêm TMedia vào menu **Open with** (Mở bằng) của file nhạc và playlist, không đổi app
mặc định của bạn. Chọn nhiều file (tối đa khoảng 100) rồi mở thì TMedia gom thành một danh sách theo thứ tự tên.
TMedia đang chạy thì file mở ngay trong cửa sổ đó. Bản portable không thêm gì vào menu.

**Phím media.** Phím Phát, Dừng, Kế, Trước trên bàn phím và bảng điều khiển nhạc của Windows dùng được cả khi
TMedia thu nhỏ. Sau khi đổi đầu ra, bật DoP, rút thiết bị hoặc máy ngủ, bạn phải bấm **Phát** trong TMedia trước.

**Mini player.** Bấm **Mini player** ở góc trên phải để thu TMedia thành cửa sổ nhỏ luôn nằm trên các cửa sổ khác,
có đủ nút, thanh thời gian, âm lượng và mọi lời nhắc. Bấm **Mở lớn** để quay lại. TMedia nhớ chỗ bạn đặt nó.

**Mở lại app.** TMedia hiện lại danh sách, bài và vị trí của lần trước nhưng không tự phát: bấm **Phát** để nghe
tiếp.

**Thư viện.** Bấm **Thư mục…** để thêm thư mục nhạc. TMedia đọc thẻ và ảnh bìa ở nền, và chỉ đọc lại những file đã
đổi. File trên đám mây chưa tải về thì không bị tải. Đánh dấu **Không đọc thẻ** cho thư mục mà bạn không muốn
TMedia mở file nào khi quét.

**Playlist.** Tạo ở thẻ Playlist, hoặc bằng **Lưu thành playlist…** ở Đang phát và **Thêm vào playlist…** ở Thư
viện. Bài đang không truy cập được (ví dụ ổ USB đã rút) hiện mờ và được bỏ qua khi phát. Xoá nhầm thì bấm **Hoàn
tác**, dùng được tới khi đóng app.

**M3U.** Thả file `.m3u` hoặc `.m3u8` vào thẻ Playlist, hoặc bấm **Nhập M3U…**, để tạo playlist. Bấm **Xuất M3U8…**
để ghi playlist ra file, với đường dẫn tương đối (chép cùng thư mục nhạc đi nơi khác vẫn dùng được) hoặc đường
dẫn đầy đủ.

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

| Tên | Chứa gì |
|---|---|
| `settings.json` | Cài đặt, cấu hình từng thiết bị |
| `session.json`, `session-pos.json` | Danh sách, bài và vị trí đang nghe |
| `library.db`, `covers` | Thư viện và ảnh bìa thu nhỏ. Mất thì quét lại là có |
| `playlists` | Mỗi playlist một file; `backup` bên trong giữ bản cũ và playlist đã xoá |
| `crash.log` | Chỉ có khi app gặp lỗi nghiêm trọng |

Gỡ cài đặt không xoá thư mục `%APPDATA%\TMedia`. TMedia không ghi vào file nhạc của bạn.

## Chưa thử

Đã nghe thử trên một DAC (HiBy FC4) với PCM 44,1/48/96 kHz và file .dsf DSD128. Những phần sau đã có trong app
nhưng chưa thử bằng file hoặc thiết bị thật:

- File DSD64 (mới thử bằng file tự tạo), DSD256 và DSD512; file .dff; file nhiều kênh
- DoP ở DSD256
- Các DAC khác
- Thư viện và playlist có nhạc trên NAS; rút ổ trong lúc đang quét

## Chưa hỗ trợ

- EQ, ReplayGain, crossfade, sửa thẻ nhạc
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

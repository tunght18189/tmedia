# Cài, cài lại, gỡ TMedia-Setup.exe rồi so registry và lối tắt. Chỉ chạy trên máy ảo CI: script này
# ghi vào HKCU và cài đặt thật.
param([Parameter(Mandatory)][string]$Setup)
$ErrorActionPreference = 'Stop'
if (-not $env:CI) { throw 'Chỉ chạy trên CI.' }

$Setup = (Resolve-Path $Setup).Path
$classes = 'HKCU:\Software\Classes'
$app = "$env:LOCALAPPDATA\Programs\TMedia"
$startMenu = "$([Environment]::GetFolderPath('Programs'))\TMedia.lnk"
$desktop = "$([Environment]::GetFolderPath('Desktop'))\TMedia.lnk"
$types = [ordered]@{}
'flac', 'mp3', 'wav', 'm4a', 'mp4', 'aac', 'ogg', 'oga', 'dsf', 'dff' | ForEach-Object { $types[$_] = 'TMedia.Audio' }
'm3u', 'm3u8' | ForEach-Object { $types[$_] = 'TMedia.Playlist' }

function Assert($ok, $what) {
    if (-not $ok) { throw "HỎNG: $what" }
    Write-Host "  đạt: $what"
}

function Install([string[]]$more) {
    $p = Start-Process $Setup -ArgumentList (@('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART') + $more) -PassThru -Wait
    Assert ($p.ExitCode -eq 0) "bộ cài thoát mã 0 ($more)"
}

function Get-Names($ext) {
    $k = Get-Item -LiteralPath "$classes\.$ext\OpenWithProgids" -ErrorAction SilentlyContinue
    if ($k) { $k.GetValueNames() }
}

function Assert-Registered($want) {
    foreach ($ext in $types.Keys) {
        Assert (((Get-Names $ext) -contains $types[$ext]) -eq $want) ".$ext có TMedia: $want"
    }
    foreach ($id in 'TMedia.Audio', 'TMedia.Playlist') {
        Assert ((Test-Path "$classes\$id") -eq $want) "khoá $id có: $want"
    }
}

# Đăng ký của app khác và app mặc định của người dùng phải y nguyên từ đầu tới cuối.
function Assert-Others {
    Assert ((Get-Names 'flac') -contains 'Other.App') 'giá trị của app khác còn nguyên'
    Assert ((Get-Item "$classes\.flac").GetValue('') -eq 'Other.App') 'mặc định của .flac không đổi'
    Assert ($null -eq (Get-Item "$classes\.dsf" -ErrorAction SilentlyContinue)?.GetValue('')) '.dsf không bị đặt mặc định'
}

function Get-AppId($link) {
    $dir = (New-Object -ComObject Shell.Application).Namespace((Split-Path $link))
    $dir.ParseName((Split-Path $link -Leaf)).ExtendedProperty('System.AppUserModel.ID')
}

New-Item "$classes\.flac\OpenWithProgids" -Force | Out-Null
Set-Item "$classes\.flac" 'Other.App'
New-ItemProperty "$classes\.flac\OpenWithProgids" -Name 'Other.App' -Value '' | Out-Null

Write-Host 'Portable'
$portable = "$env:RUNNER_TEMP\TMedia-Portable"
Install '/PORTABLE=1', "/DIR=`"$portable`""
Assert (Test-Path "$portable\TMedia-data") 'có thư mục dữ liệu'
Assert (-not (Test-Path "$portable\unins000.exe")) 'không có trình gỡ'
Assert (-not (Test-Path $startMenu) -and -not (Test-Path $desktop)) 'không có lối tắt'
Assert-Registered $false
Assert-Others

Write-Host 'Cài bình thường, mọi ô để như có sẵn'
Install @()
Assert-Registered $true
Assert-Others
$open = Get-Item "$classes\TMedia.Audio\shell\open"
Assert ($open.GetValue('MultiSelectModel') -eq 'Player') 'mở được nhiều file một lần'
Assert ($open.GetValue('FriendlyAppName') -eq 'TMedia') 'tên trong menu là TMedia'
Assert ((Get-Item "$classes\TMedia.Audio\shell\open\command").GetValue('') -eq "`"$app\TMedia.exe`" `"%1`"") 'lệnh mở đúng'
foreach ($link in $startMenu, $desktop) {
    Assert ((Get-AppId $link) -eq 'TMedia') "$link có AppUserModelID"
}

# Tên mà bảng nhạc của Windows lấy theo AppUserModelID. Chỉ in ra: Windows ghi nhận lối tắt có thể trễ.
$name = Get-StartApps | Where-Object AppID -eq 'TMedia'
Write-Host "  tên của AppUserModelID TMedia: '$($name.Name)'"

Write-Host 'Cài lại, bỏ chọn Open with'
Install '/MERGETASKS="!openwith"'
Assert-Registered $false
Assert-Others

Write-Host 'Cài lại, chọn Open with, rồi gỡ'
Install '/MERGETASKS="openwith"'
Assert-Registered $true
Start-Process "$app\unins000.exe" -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait
# Trình gỡ chạy tiếp từ một bản sao rồi mới xoá chính nó.
$deadline = (Get-Date).AddSeconds(60)
while ((Test-Path "$app\unins000.exe") -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200 }
Assert (-not (Test-Path "$app\unins000.exe")) 'đã gỡ xong'
Assert-Registered $false
Assert-Others
foreach ($ext in $types.Keys) {
    Assert (Test-Path "$classes\.$ext") "khoá chung .$ext không bị xoá"
}
Assert (-not (Test-Path $startMenu) -and -not (Test-Path $desktop)) 'lối tắt đã xoá'

; Bộ cài TMedia (Inno Setup 6). Build:  iscc installer\TMedia.iss
; Cài cho người dùng hiện tại, không cần quyền Administrator.
; Trang "Chế độ cài đặt" cho chọn: Cài bình thường hoặc Portable (giải nén vào thư mục tuỳ ý, không ghi registry).
; "Open with": chỉ ghi trong HKCU, không đổi app mặc định; bản portable không ghi gì.
; Danh sách đuôi ở [Registry] và ở RemoveOpenWith phải khớp mã Rust, test installer_lists_the_same_types so.
; Cài im lặng ở chế độ portable: TMedia-Setup.exe /VERYSILENT /PORTABLE=1 /DIR="thư mục"

#ifndef MyAppVersion
  #define MyAppVersion "0.2.0"
#endif

[Setup]
AppId={{B09DD979-E150-4777-A63F-D8C372BCBAD3}
AppName=TMedia
AppVersion={#MyAppVersion}
AppPublisher=TMedia
DefaultDirName={localappdata}\Programs\TMedia
DefaultGroupName=TMedia
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=..\dist
OutputBaseFilename=TMedia-Setup
SetupIconFile=..\assets\tmedia.ico
UninstallDisplayIcon={app}\TMedia.exe
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Uninstallable=not IsPortable
CreateUninstallRegKey=not IsPortable
ChangesAssociations=not IsPortable

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Tạo lối tắt ngoài Desktop"; Check: not IsPortable
Name: "openwith"; Description: "Thêm TMedia vào menu ""Open with"" của file nhạc và playlist (không đổi app mặc định)"; Check: not IsPortable

[Files]
Source: "..\target\release\TMedia.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Dirs]
Name: "{app}\TMedia-data"; Check: IsPortable

[Icons]
Name: "{userprograms}\TMedia"; Filename: "{app}\TMedia.exe"; AppUserModelID: "TMedia"; Check: not IsPortable
Name: "{userdesktop}\TMedia"; Filename: "{app}\TMedia.exe"; AppUserModelID: "TMedia"; Tasks: desktopicon; Check: not IsPortable

[Registry]
Root: HKCU; Subkey: "Software\Classes\TMedia.Audio"; ValueType: string; ValueData: "Bài nhạc"; Flags: uninsdeletekey; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Audio\DefaultIcon"; ValueType: string; ValueData: """{app}\TMedia.exe"",0"; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Audio\shell\open"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "TMedia"; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Audio\shell\open"; ValueType: string; ValueName: "MultiSelectModel"; ValueData: "Player"; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Audio\shell\open\command"; ValueType: string; ValueData: """{app}\TMedia.exe"" ""%1"""; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Playlist"; ValueType: string; ValueData: "Playlist"; Flags: uninsdeletekey; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Playlist\DefaultIcon"; ValueType: string; ValueData: """{app}\TMedia.exe"",0"; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Playlist\shell\open"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "TMedia"; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Playlist\shell\open"; ValueType: string; ValueName: "MultiSelectModel"; ValueData: "Player"; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\TMedia.Playlist\shell\open\command"; ValueType: string; ValueData: """{app}\TMedia.exe"" ""%1"""; Tasks: openwith; Check: not IsPortable
; Khoá của đuôi là của chung: khi gỡ chỉ xoá giá trị của TMedia, kể cả khi khoá đã trống.
Root: HKCU; Subkey: "Software\Classes\.flac\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.mp3\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.wav\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.m4a\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.mp4\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.aac\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.ogg\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.oga\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.dsf\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.dff\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Audio"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.m3u\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Playlist"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable
Root: HKCU; Subkey: "Software\Classes\.m3u8\OpenWithProgids"; ValueType: string; ValueName: "TMedia.Playlist"; ValueData: ""; Flags: uninsdeletevalue; Tasks: openwith; Check: not IsPortable

[Run]
Filename: "{app}\TMedia.exe"; Description: "Chạy TMedia"; Flags: nowait postinstall skipifsilent

[Code]
var
  ModePage: TInputOptionWizardPage;

procedure InitializeWizard;
begin
  ModePage := CreateInputOptionPage(wpWelcome,
    'Chế độ cài đặt', 'Chọn cách cài TMedia',
    'Portable: chỉ giải nén vào thư mục bạn chọn (ví dụ USB), không tạo lối tắt, không ghi registry, không có mục gỡ cài đặt. Mọi dữ liệu nằm trong thư mục TMedia-data.',
    True, False);
  ModePage.Add('Cài đặt bình thường (khuyên dùng)');
  ModePage.Add('Portable');
  ModePage.SelectedValueIndex := 0;
  if ExpandConstant('{param:PORTABLE|0}') = '1' then
    ModePage.SelectedValueIndex := 1;
end;

function IsPortable: Boolean;
begin
  Result := (ModePage <> nil) and (ModePage.SelectedValueIndex = 1);
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if (CurPageID = ModePage.ID) and IsPortable and (ExpandConstant('{param:DIR|}') = '') then
    WizardForm.DirEdit.Text := ExpandConstant('{userdesktop}\TMedia-Portable');
end;

procedure RemoveType(Ext, ProgId: String);
begin
  RegDeleteValue(HKCU, 'Software\Classes\.' + Ext + '\OpenWithProgids', ProgId);
end;

procedure RemoveOpenWith;
begin
  RemoveType('flac', 'TMedia.Audio');
  RemoveType('mp3', 'TMedia.Audio');
  RemoveType('wav', 'TMedia.Audio');
  RemoveType('m4a', 'TMedia.Audio');
  RemoveType('mp4', 'TMedia.Audio');
  RemoveType('aac', 'TMedia.Audio');
  RemoveType('ogg', 'TMedia.Audio');
  RemoveType('oga', 'TMedia.Audio');
  RemoveType('dsf', 'TMedia.Audio');
  RemoveType('dff', 'TMedia.Audio');
  RemoveType('m3u', 'TMedia.Playlist');
  RemoveType('m3u8', 'TMedia.Playlist');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\TMedia.Audio');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\TMedia.Playlist');
end;

{ Chạy trước khi ghi [Registry]: cài lại mà bỏ chọn "Open with" thì phần đăng ký cũ phải mất. }
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssInstall) and not IsPortable then
    RemoveOpenWith;
end;

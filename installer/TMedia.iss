; Bộ cài TMedia (Inno Setup 6). Build:  iscc installer\TMedia.iss
; Cài cho người dùng hiện tại, không cần quyền Administrator.
; Trang "Chế độ cài đặt" cho chọn: Cài bình thường hoặc Portable (giải nén vào thư mục tuỳ ý, không ghi registry).
; Liên kết file nhạc ("Open with") để giai đoạn 8.

#ifndef MyAppVersion
  #define MyAppVersion "0.1.0"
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

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Tạo lối tắt ngoài Desktop"; Check: not IsPortable

[Files]
Source: "..\target\release\TMedia.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Dirs]
Name: "{app}\TMedia-data"; Check: IsPortable

[Icons]
Name: "{userprograms}\TMedia"; Filename: "{app}\TMedia.exe"; Check: not IsPortable
Name: "{userdesktop}\TMedia"; Filename: "{app}\TMedia.exe"; Tasks: desktopicon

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
end;

function IsPortable: Boolean;
begin
  Result := (ModePage <> nil) and (ModePage.SelectedValueIndex = 1);
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if (CurPageID = ModePage.ID) and IsPortable then
    WizardForm.DirEdit.Text := ExpandConstant('{userdesktop}\TMedia-Portable');
end;

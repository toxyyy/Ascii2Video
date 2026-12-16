; Inno Setup script for Ascii2Video. Build with installer\build.ps1.

#define AppName "Ascii2Video"
#ifndef AppVersion
  #define AppVersion "0.3.0"
#endif

[Setup]
AppId={{6B0E4C1A-7D2F-4E8B-9A35-2C1F5D7E8A90}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher=toxyyy
AppPublisherURL=https://github.com/toxyyy/Ascii2Video
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; Per-user install: no admin prompt, and the app can write its model folder.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\dist
OutputBaseFilename=Ascii2Video-Setup-{#AppVersion}
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\ascii2video.exe
LicenseFile=..\LICENSE
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"

[Files]
Source: "..\target\release\ascii2video.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\models\u2netp.onnx"; DestDir: "{app}\models"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion isreadme

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\ascii2video.exe"
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\ascii2video.exe"; Tasks: desktopicon

[Run]
; FFmpeg is required. Installed once, only when it isn't already on this PC.
Filename: "winget"; Parameters: "install -e --id Gyan.FFmpeg --silent --accept-package-agreements --accept-source-agreements --disable-interactivity"; StatusMsg: "Installing FFmpeg (needed to read and export videos)…"; Flags: waituntilterminated runhidden; Check: FfmpegMissing
Filename: "{app}\ascii2video.exe"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent
; In-app updates install silently with /update=1; reopen the app when they're done.
Filename: "{app}\ascii2video.exe"; Flags: nowait runasoriginaluser; Check: IsAppUpdate

[UninstallDelete]
; Models downloaded from inside the app.
Type: filesandordirs; Name: "{localappdata}\Ascii2Video\models"

[Code]
function IsAppUpdate: Boolean;
begin
  Result := ExpandConstant('{param:update|0}') = '1';
end;

function FfmpegMissing: Boolean;
var
  Code: Integer;
  FindRec: TFindRec;
  Packages: String;
begin
  Result := False;
  { On PATH? }
  if Exec(ExpandConstant('{cmd}'), '/c where ffmpeg >nul 2>nul', '', SW_HIDE,
    ewWaitUntilTerminated, Code) and (Code = 0) then
    Exit;
  { Installed by winget but PATH not refreshed yet? }
  if FileExists(ExpandConstant('{localappdata}\Microsoft\WinGet\Links\ffmpeg.exe')) then
    Exit;
  Packages := ExpandConstant('{localappdata}\Microsoft\WinGet\Packages\');
  if FindFirst(Packages + 'Gyan.FFmpeg*', FindRec) then
  begin
    FindClose(FindRec);
    Exit;
  end;
  Result := True;
end;

; Inno Setup script for Ascii2Video. Build with installer\build.ps1.

#define AppName "Ascii2Video"
#ifndef AppVersion
  #define AppVersion "0.2.0"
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
Name: "ffmpeg"; Description: "Install FFmpeg with winget (required, not found on this PC)"; GroupDescription: "Requirements:"; Check: FfmpegMissing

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
Filename: "winget"; Parameters: "install -e --id Gyan.FFmpeg --accept-package-agreements --accept-source-agreements"; StatusMsg: "Installing FFmpeg…"; Flags: waituntilterminated; Tasks: ffmpeg
Filename: "{app}\ascii2video.exe"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Models downloaded from inside the app.
Type: filesandordirs; Name: "{localappdata}\Ascii2Video\models"

[Code]
function FfmpegMissing: Boolean;
var
  Code: Integer;
begin
  Result := not (Exec(ExpandConstant('{cmd}'), '/c where ffmpeg >nul 2>nul', '', SW_HIDE,
    ewWaitUntilTerminated, Code) and (Code = 0));
end;

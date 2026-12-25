; RusTidal per-user Windows installer (Inno Setup 6.3+; built with 6.7).
; Build with scripts\build-installer.ps1 -Version X.Y.Z after build-release.ps1.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef RusTidalSourceDir
  #define RusTidalSourceDir "..\dist\tidal-desktop"
#endif
#ifndef RusTidalOutputDir
  #define RusTidalOutputDir "..\dist"
#endif

[Setup]
AppId={{CBD5109B-B2E8-4DC0-84C3-9CE7CB9F9040}
AppName=RusTidal
AppVerName=RusTidal {#AppVersion}
AppVersion={#AppVersion}
AppPublisher=MaxiGP0
AppPublisherURL=https://github.com/MaxiGP0/RusTidal-desktop
AppSupportURL=https://github.com/MaxiGP0/RusTidal-desktop/issues
AppUpdatesURL=https://github.com/MaxiGP0/RusTidal-desktop/releases
VersionInfoVersion={#AppVersion}.0
VersionInfoProductName=RusTidal
VersionInfoDescription=RusTidal installer
VersionInfoCompany=MaxiGP0
DefaultDirName={localappdata}\Programs\RusTidal
DefaultGroupName=RusTidal
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#RusTidalOutputDir}
OutputBaseFilename=RusTidal-Setup-{#AppVersion}
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\tidal-desktop.exe
UninstallDisplayName=RusTidal
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
SetupLogging=yes
UsePreviousAppDir=yes
UsePreviousTasks=yes
AllowNoIcons=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "spanish"; MessagesFile: "compiler:Languages\Spanish.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#RusTidalSourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "installer.marker"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\RusTidal"; Filename: "{app}\tidal-desktop.exe"; WorkingDir: "{app}"
Name: "{autodesktop}\RusTidal"; Filename: "{app}\tidal-desktop.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\tidal-desktop.exe"; Description: "{cm:LaunchProgram,RusTidal}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\tidal-desktop.exe"; Flags: nowait; Check: IsAutoUpdate

[Code]
function IsAutoUpdate: Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), '/AUTOUPDATE=1') = 0 then
    begin
      Result := True;
      Exit;
    end;
end;

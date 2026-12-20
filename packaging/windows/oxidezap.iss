; Inno Setup script for the OxideZap Windows installer.
;
; Build with: powershell -ExecutionPolicy Bypass -File scripts/build-installer.ps1
; The WebView2 Evergreen bootstrapper next to this file is only run when the
; runtime is missing.

#define MyAppName "OxideZap"
#ifndef MyAppVersion
  #define MyAppVersion "1.2.0"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\..\dist"
#endif

[Setup]
AppId={{6E1C7C1B-3F4A-4E4B-9F1D-2B8B7A9C5D31}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher=OxideZap contributors
AppPublisherURL=https://github.com/artur282/oxidezap
AppSupportURL=https://github.com/artur282/oxidezap/issues
AppUpdatesURL=https://github.com/artur282/oxidezap/releases
DefaultDirName={autopf}\OxideZap
DefaultGroupName=OxideZap
DisableDirPage=no
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir={#MyOutputDir}
OutputBaseFilename=oxidezap-v{#MyAppVersion}-x86_64-windows-setup
SetupIconFile=..\..\assets\oxidezap.ico
UninstallDisplayIcon={app}\oxidezap.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
LicenseFile=..\..\LICENSE

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "spanish"; MessagesFile: "compiler:Languages\Spanish.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: checkedonce

[Files]
Source: "..\..\target\release\oxidezap.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "MicrosoftEdgeWebview2Setup.exe"; DestDir: "{tmp}"; Flags: deleteafterinstall

[Icons]
Name: "{autoprograms}\OxideZap"; Filename: "{app}\oxidezap.exe"; WorkingDir: "{app}"
Name: "{autoprograms}\Uninstall OxideZap"; Filename: "{uninstallexe}"
Name: "{autodesktop}\OxideZap"; Filename: "{app}\oxidezap.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{tmp}\MicrosoftEdgeWebview2Setup.exe"; Parameters: "/silent /install"; StatusMsg: "Installing Microsoft Edge WebView2 Runtime..."; Flags: waituntilterminated; Check: not IsWebView2RuntimeInstalled
Filename: "{app}\oxidezap.exe"; Description: "{cm:LaunchProgram,OxideZap}"; Flags: nowait postinstall skipifsilent

[Code]
function IsWebView2RuntimeInstalled: Boolean;
var
  Version: String;
begin
  Result :=
    RegQueryStringValue(HKLM, 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version) or
    RegQueryStringValue(HKLM, 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version) or
    RegQueryStringValue(HKCU, 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version);
end;

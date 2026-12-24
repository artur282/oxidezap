; Inno Setup script for the OxideZap Windows installer.
;
; Build from the repository root with:
;   powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1
;
; The WebView2 Evergreen bootstrapper beside this file is downloaded by the
; build script and only runs when the runtime is missing.

#ifndef MyAppVersion
  #define MyAppVersion "1.2.0"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\..\dist"
#endif

[Setup]
AppId={{0EFEE14E-C2F7-46BF-821B-63FCB329ADCB}
AppName=OxideZap
AppVersion={#MyAppVersion}
AppVerName=OxideZap {#MyAppVersion}
AppPublisher=OxideZap contributors
AppPublisherURL=https://github.com/artur282/oxidezap
AppSupportURL=https://github.com/artur282/oxidezap/issues
AppUpdatesURL=https://github.com/artur282/oxidezap/releases
DefaultDirName={autopf}\OxideZap
DefaultGroupName=OxideZap
DisableDirPage=no
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=commandline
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
VersionInfoCompany=OxideZap contributors
VersionInfoDescription=OxideZap installer
VersionInfoProductName=OxideZap
VersionInfoProductVersion={#MyAppVersion}
VersionInfoVersion={#MyAppVersion}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "spanish"; MessagesFile: "compiler:Languages\Spanish.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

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
    (RegQueryStringValue(HKLM, 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version) and
      (Version <> '') and (Version <> '0.0.0.0')) or
    (RegQueryStringValue(HKLM, 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version) and
      (Version <> '') and (Version <> '0.0.0.0')) or
    (RegQueryStringValue(HKCU, 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version) and
      (Version <> '') and (Version <> '0.0.0.0'));
end;

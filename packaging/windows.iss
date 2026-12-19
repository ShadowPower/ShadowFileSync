; Build with Inno Setup 6 after cargo build --locked --release.
#ifndef AppVersion
  #define AppVersion "0.1.12"
#endif
#ifndef AppArch
  #define AppArch "x64"
#endif
#ifndef AppBin
  #define AppBin "..\target\release\shadowfilesync.exe"
#endif
#if AppArch == "arm64"
  #define AllowedArch "arm64"
#else
  #define AllowedArch "x64compatible"
#endif
[Setup]
#ifdef SignRelease
SignTool=sfs
SignedUninstaller=yes
#endif
AppId=io.shadowfilesync.ShadowFileSync
AppName=ShadowFileSync
AppVersion={#AppVersion}
DefaultDirName={localappdata}\Programs\ShadowFileSync
DefaultGroupName=ShadowFileSync
UsePreviousAppDir=yes
CloseApplications=yes
RestartApplications=yes
WizardStyle=modern
PrivilegesRequired=lowest
ArchitecturesAllowed={#AllowedArch}
ArchitecturesInstallIn64BitMode={#AllowedArch}
ChangesAssociations=yes
UninstallDisplayIcon={app}\shadowfilesync.exe
OutputDir=..\target\dist
OutputBaseFilename=shadowfilesync-{#AppVersion}-windows-{#AppArch}
Compression=lzma2
SolidCompression=yes

[Files]
Source: "{#AppBin}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\icons\LICENSE-LUCIDE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Icons]
Name: "{group}\ShadowFileSync"; Filename: "{app}\shadowfilesync.exe"
Name: "{autodesktop}\ShadowFileSync"; Filename: "{app}\shadowfilesync.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\shadowfilesync.exe"; Description: "{cm:LaunchProgram,ShadowFileSync}"; Flags: nowait postinstall skipifsilent

[Registry]
Root: HKCU; Subkey: "Software\Classes\ShadowFileSync.Task"; ValueType: string; ValueData: "ShadowFileSync task"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\ShadowFileSync.Task\shell\open\command"; ValueType: string; ValueData: """{app}\shadowfilesync.exe"" --edit -- ""%1"""
Root: HKCU; Subkey: "Software\Classes\.ffs_gui\OpenWithProgids"; ValueType: string; ValueData: ""; ValueName: "ShadowFileSync.Task"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.ffs_batch\OpenWithProgids"; ValueType: string; ValueData: ""; ValueName: "ShadowFileSync.Task"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.ffs_real\OpenWithProgids"; ValueType: string; ValueData: ""; ValueName: "ShadowFileSync.Task"; Flags: uninsdeletevalue

; Inno Setup script for the tvscan Windows installer.
; Built by scripts/package-windows.ps1 (or the GitHub "build" workflow):
;   iscc /DAppVersion=0.1.0 /DSourceDir=..\..\target\release packaging\windows\tvscan.iss

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\..\target\release"
#endif

[Setup]
AppId={{6C1E5D0A-2F41-4B7C-9C3E-7A9B0D4E8F21}
AppName=tvscan
AppVersion={#AppVersion}
AppPublisher=tvscan contributors
AppPublisherURL=https://github.com/puneetk1/tvscan
DefaultDirName={autopf}\tvscan
DefaultGroupName=tvscan
DisableProgramGroupPage=yes
; Installs for the current user without admin rights; the user can choose all users instead.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\..\dist
OutputBaseFilename=tvscan-{#AppVersion}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\tvscan-app.exe
LicenseFile=..\..\LICENSE

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#SourceDir}\tvscan-app.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\tvscan-chart.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\tvscan.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\tvscan.example.toml"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion isreadme
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\tvscan"; Filename: "{app}\tvscan-app.exe"
Name: "{group}\Uninstall tvscan"; Filename: "{uninstallexe}"
Name: "{autodesktop}\tvscan"; Filename: "{app}\tvscan-app.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\tvscan-app.exe"; Description: "{cm:LaunchProgram,tvscan}"; Flags: nowait postinstall skipifsilent

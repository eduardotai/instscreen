; instScreen Windows installer (Inno Setup 6).
;
; GitHub windows-latest (Windows Server 2025) ships Inno Setup 6.7.1, which
; includes compiler:Languages\BrazilianPortuguese.isl (pt-BR) and
; compiler:Languages\Portuguese.isl (pt-PT). This installer is Brazilian
; Portuguese only — Portuguese.isl is European Portuguese and must not be used.
;
; Per-user by default: PrivilegesRequired=lowest so Setup never requests
; elevation. DefaultDirName is {localappdata}\instScreen (not {autopf}, which
; would still be a per-user folder under lowest but a less obvious path).
;
; Compile: iscc packaging\windows\instscreen.iss
; Override version: iscc /DMyAppVersion=0.12.3 packaging\windows\instscreen.iss
; Output filename is versionless (instscreen-setup.exe) so
; GitHub releases/latest/download/instscreen-setup.exe stays stable.

#define MyAppName "instScreen"
#define MyAppPublisher "instScreen"
#define MyAppURL "https://instscreen.com.br/"
#define MyAppExeName "instscreen.exe"
#ifndef MyAppVersion
  #define MyAppVersion "0.12.3"
#endif

[Setup]
AppId={{13DEE6F1-7D5B-4B40-8250-3C57A002A33E}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL=https://github.com/eduardotai/instscreen
AppUpdatesURL=https://github.com/eduardotai/instscreen/releases/latest
AppCopyright=Copyright (c) 2026 Eduardo Tai de Salles Rodrigues
DefaultDirName={localappdata}\instScreen
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
LicenseFile=..\..\LICENSE
SetupIconFile=instscreen.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
VersionInfoVersion={#MyAppVersion}
VersionInfoProductVersion={#MyAppVersion}
VersionInfoProductName={#MyAppName}
VersionInfoCompanyName={#MyAppPublisher}
VersionInfoDescription={#MyAppName} Setup
VersionInfoOriginalFileName=instscreen-setup.exe
VersionInfoTextVersion={#MyAppVersion}
VersionInfoProductTextVersion={#MyAppVersion}
VersionInfoCopyright=Copyright (c) 2026 Eduardo Tai de Salles Rodrigues
OutputDir=..\..\target\inno-setup
OutputBaseFilename=instscreen-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
UsePreviousAppDir=yes
SetupLogging=no

[Languages]
Name: "brazilianportuguese"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\..\target\release\instscreen.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Comment: "Compartilhe a tela com um link"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Comment: "Compartilhe a tela com um link"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; Flags: nowait postinstall skipifsilent

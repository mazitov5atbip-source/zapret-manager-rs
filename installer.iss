; Inno Setup script for Zapret Manager RS (Rust).
; Build: ISCC.exe /DMyAppVersion=0.2.0 installer.iss
; Optional: /DSourceExe=dist\ZapretManagerRS.exe

#ifndef MyAppVersion
  #define MyAppVersion "0.2.0"
#endif
#ifndef SourceExe
  #define SourceExe "dist\ZapretManagerRS.exe"
#endif

#define MyAppName "Zapret Manager RS"
#define MyAppPublisher "Flowseal"
#define MyAppExeName "ZapretManagerRS.exe"

[Setup]
AppId={{B7C2E5A1-9D34-4C6E-8B21-5F0A7D3E9C42}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={localappdata}\ZapretManagerRS
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=dist
OutputBaseFilename=ZapretManagerRS-Setup-{#MyAppVersion}
SetupIconFile=assets\app.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
RestartApplications=no

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"

[Tasks]
Name: "desktopicon"; Description: "Создать ярлык на рабочем столе"; GroupDescription: "Дополнительно:"; Flags: checkedonce

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "{#MyAppExeName}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\Удалить {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "Запустить {#MyAppName}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: files; Name: "{app}\ZapretManagerRS.exe.old"
Type: files; Name: "{app}\ZapretManagerRS.new.exe"

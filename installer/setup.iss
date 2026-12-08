; Compile via build-installer.py, which stages and validates the release payload.
[Setup]
AppId={{10A1CECA-61A2-4A58-AF62-F9BC33318836}
AppName=K1mo STT
AppVersion={#ReleaseVersion}
VersionInfoVersion={#FileVersion}
DefaultDirName={localappdata}\Programs\K1mo STT
DefaultGroupName=K1mo STT
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
UninstallDisplayIcon={app}\k1mo-stt.exe
Compression=lzma2/fast
SolidCompression=yes
WizardStyle=modern
DisableProgramGroupPage=yes
DisableStartupPrompt=yes
CloseApplications=no
RestartApplications=no
OutputBaseFilename=K1mo-STT-{#ReleaseVersion}-Windows-x64-Setup
#ifdef SignRelease
SignTool=release
SignedUninstaller=yes
#endif

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

#ifndef UpdateChannel
[InstallDelete]
Type: files; Name: "{app}\update-channel.json"
#endif

[Files]
#ifdef UpdateChannel
Source: "{#Payload}\update-channel.json"; DestDir: "{app}"; Flags: ignoreversion
#endif
Source: "{#Payload}\k1mo-stt.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\ffmpeg.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\*.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs
Source: "{#Payload}\python\*"; DestDir: "{app}\python"; Flags: ignoreversion recursesubdirs
; This is a shared user cache, also used by previous builds of K1mo STT.
Source: "{#Payload}\data\models\ggml-base.bin"; DestDir: "{localappdata}\K1mo-STT\models"; Flags: onlyifdoesntexist uninsneveruninstall

[Icons]
Name: "{group}\K1mo STT"; Filename: "{app}\k1mo-stt.exe"; WorkingDir: "{app}"

[Run]
Filename: "{app}\k1mo-stt.exe"; Description: "{cm:LaunchProgram,K1mo STT}"; Flags: postinstall nowait skipifsilent

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if FileExists(ExpandConstant('{app}\portable.flag')) then
    Result := CustomMessage('PortableDirectory');
end;

[CustomMessages]
russian.PortableDirectory=Выберите отдельную папку установки. Здесь уже находится портативная версия K1mo STT.
english.PortableDirectory=Choose a separate installation directory. This folder contains a portable copy of K1mo STT.

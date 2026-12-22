; Compile the same checked native tree as the portable build. The stable AppId
; lets Inno Setup upgrade in place and track only files owned by the installer.
[Setup]
AppId=Tofu.Native.Desktop
AppName=Tofu
AppVersion={#AppVersion}
AppPublisher=Tofu
AppPublisherURL=https://github.com/rangehow/ToFu
VersionInfoVersion={#AppVersion}
VersionInfoProductName=Tofu
VersionInfoDescription=Tofu Desktop Installer
DefaultDirName={localappdata}\Programs\Tofu
PrivilegesRequired=lowest
ArchitecturesAllowed={#TargetArch}
DisableDirPage=yes
DisableProgramGroupPage=yes
SetupIconFile={#StageDir}\static\icons\tofu.ico
WizardSmallImageFile={#StageDir}\static\icons\pwa-192.png
UninstallDisplayIcon={app}\Tofu.exe
WizardStyle=modern
WizardResizable=no
SolidCompression=yes
ShowLanguageDialog=auto
AppMutex=Local\TofuNativeDesktopInstance
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
Name: "chinesetraditional"; MessagesFile: "compiler:Languages\ChineseTraditional.isl"

[Files]
; Wine can hide dotfiles from wildcard enumeration. The manager requires this
; marker to recognize a prebuilt installation on first launch.
Source: "{#StageDir}\.tofu-prebuilt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\*"; Excludes: ".tofu-prebuilt"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{userprograms}\Tofu"; Filename: "{app}\Tofu.exe"; WorkingDir: "{app}"
Name: "{userdesktop}\Tofu"; Filename: "{app}\Tofu.exe"; WorkingDir: "{app}"

; Per-user tofu:// custom protocol handler (no Administrator rights required)
; enabling one-click Resource Fabric enrollment from a Tofu server browser page.
[Registry]
Root: HKCU; Subkey: "Software\Classes\tofu"; ValueType: string; ValueName: ""; ValueData: "URL:Tofu Protocol"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\tofu"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\tofu\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\Tofu.exe"",0"
Root: HKCU; Subkey: "Software\Classes\tofu\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\Tofu.exe"" ""%1"""

[Run]
Filename: "{app}\Tofu.exe"; Description: "{cm:LaunchProgram,Tofu}"; WorkingDir: "{app}"; Flags: postinstall nowait skipifsilent

; First launch creates these aliases outside the installer file list.
; Never recursively remove the installation directory. It can contain user data.
[UninstallDelete]
Type: files; Name: "{app}\bin\tofu.exe"
Type: files; Name: "{app}\bin\tofu-manager.exe"
Type: files; Name: "{app}\bin\tofu-engine.exe"
Type: files; Name: "{app}\bin\tofu-mcp-host.exe"
Type: files; Name: "{app}\bin\tofu-project-cli.exe"
Type: dirifempty; Name: "{app}\bin"

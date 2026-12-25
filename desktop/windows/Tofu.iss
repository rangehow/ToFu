; Compile the same checked native tree as the portable build. The stable AppId
; lets Inno Setup upgrade in place and track only files owned by the installer.
#define DashPos Pos('-', AppVersion)
#if DashPos > 0
  #define NumericAppVersion Copy(AppVersion, 1, DashPos - 1)
#else
  #define NumericAppVersion AppVersion
#endif
#define PlusPos Pos('+', NumericAppVersion)
#if PlusPos > 0
  #define NumericAppVersion Copy(NumericAppVersion, 1, PlusPos - 1)
#endif

[Setup]
AppId=Tofu.Native.Desktop
AppName=Tofu
AppVersion={#AppVersion}
AppPublisher=Tofu
AppPublisherURL=https://github.com/rangehow/ToFu
VersionInfoVersion={#NumericAppVersion}
VersionInfoProductName=Tofu
VersionInfoDescription=Tofu Desktop Installer
DefaultDirName={localappdata}\Programs\Tofu
PrivilegesRequired=lowest
ArchitecturesAllowed={#TargetArch}
ArchitecturesInstallIn64BitMode={#TargetArch}
DisableWelcomePage=no
DisableDirPage=auto
DisableProgramGroupPage=yes
SetupIconFile={#StageDir}\static\icons\tofu.ico
WizardImageFile=wizard-sidebar.png
WizardSmallImageFile=wizard-small.png
WizardImageStretch=yes
UninstallDisplayIcon={app}\Tofu.exe
WizardStyle=modern
WizardResizable=no
SolidCompression=yes
ShowLanguageDialog=auto
CloseApplications=yes
CloseApplicationsFilter=*.exe
CloseApplicationsForce=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
Name: "chinesetraditional"; MessagesFile: "compiler:Languages\ChineseTraditional.isl"

[CustomMessages]
english.WelcomeSubtitle=This will install Tofu Desktop — your standalone local AI workspace, native storage engine, and optional Computer Control & Resource Fabric node.%n%nRunning Tofu services will be stopped cleanly before files are updated. Your conversations, settings, and local data are always preserved.
chinesesimplified.WelcomeSubtitle=即将安装 Tofu 桌面版 — 包含独立桌面工作台、本地引擎与存储，以及可选的电脑控制与跨机资源融合节点。%n%n升级安装时将自动停止正在运行的 Tofu 服务，您的对话记录、配置与本地数据会被完整保留。
chinesetraditional.WelcomeSubtitle=即將安裝 Tofu 桌面版 — 包含獨立桌面工作台、本機引擎與儲存，以及可選的電腦控制與跨機資源融合節點。%n%n升級安裝時將自動停止正在執行的 Tofu 服務，您的對話紀錄、設定與本機資料都會完整保留。

english.AdditionalOptions=Startup options:
chinesesimplified.AdditionalOptions=启动选项：
chinesetraditional.AdditionalOptions=啟動選項：

english.AutostartTask=Start Tofu quietly in the system tray at Windows login
chinesesimplified.AutostartTask=开机自动在系统托盘静默启动 Tofu（保持电脑控制与资源节点在线）
chinesetraditional.AutostartTask=開機自動在系統匣靜默啟動 Tofu（保持電腦控制與資源節點在線）

english.RunningServicesPrompt=Tofu services are currently running (%1).%n%nForce-close the running Tofu services now and continue installation?%n(Your conversations, settings, and local data will be preserved.)
chinesesimplified.RunningServicesPrompt=检测到以下 Tofu 服务正在运行：%1%n%n是否立即强制关闭这些服务并继续安装？%n（您的对话记录、配置与本地数据将被完整保留。）
chinesetraditional.RunningServicesPrompt=偵測到以下 Tofu 服務正在執行：%1%n%n是否立即強制關閉這些服務並繼續安裝？%n（您的對話紀錄、設定與本機資料將會完整保留。）

english.UninstallRunningPrompt=Tofu services are currently running (%1).%n%nForce-close the running Tofu services now and continue uninstalling?%n(Your local data and logs will remain in place.)
chinesesimplified.UninstallRunningPrompt=检测到以下 Tofu 服务正在运行：%1%n%n是否立即强制关闭这些服务并继续卸载？%n（您的本地数据与日志会保留在原目录。）
chinesetraditional.UninstallRunningPrompt=偵測到以下 Tofu 服務正在執行：%1%n%n是否立即強制關閉這些服務並繼續解除安裝？%n（您的本機資料與日誌會保留在原目錄。）

english.RunningServicesCancelled=Installation cancelled because Tofu services are still running.
chinesesimplified.RunningServicesCancelled=由于未关闭正在运行的 Tofu 服务，安装已取消。
chinesetraditional.RunningServicesCancelled=由於未關閉正在執行的 Tofu 服務，安裝已取消。

english.RunningServicesBlocked=Could not close running Tofu services (%1). Please close them from the system tray or Task Manager (or run this installer with elevated permissions if they were started as Administrator), then try again.
chinesesimplified.RunningServicesBlocked=无法关闭正在运行的 Tofu 服务（%1）。请先在系统托盘退出或在任务管理器结束相关进程（若服务以管理员身份启动，请右键以管理员身份运行本安装包）后重试。
chinesetraditional.RunningServicesBlocked=無法關閉正在執行的 Tofu 服務（%1）。請先於系統匣退出或在工作管理員結束相關程序後重試。

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "autostart"; Description: "{cm:AutostartTask}"; GroupDescription: "{cm:AdditionalOptions}"; Flags: unchecked

[InstallDelete]
; Remove previously materialized multicall aliases and hashed Vite asset chunks
; before installing the new version so in-place upgrades never leave stale
; binaries in bin/ or orphaned frontend chunks in static/vite/assets/.
Type: files; Name: "{app}\bin\tofu.exe"
Type: files; Name: "{app}\bin\tofu-manager.exe"
Type: files; Name: "{app}\bin\tofu-engine.exe"
Type: files; Name: "{app}\bin\tofu-mcp-host.exe"
Type: files; Name: "{app}\bin\tofu-project-cli.exe"
Type: files; Name: "{app}\static\vite\assets\*"

[Files]
; Wine can hide dotfiles from wildcard enumeration. The manager requires this
; marker to recognize a prebuilt installation on first launch.
Source: "{#StageDir}\.tofu-prebuilt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\*"; Excludes: ".tofu-prebuilt"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{userprograms}\Tofu"; Filename: "{app}\Tofu.exe"; WorkingDir: "{app}"; IconFilename: "{app}\static\icons\tofu.ico"; AppUserModelID: "Tofu.Desktop.App"
Name: "{userdesktop}\Tofu"; Filename: "{app}\Tofu.exe"; WorkingDir: "{app}"; IconFilename: "{app}\static\icons\tofu.ico"; AppUserModelID: "Tofu.Desktop.App"; Tasks: desktopicon

; Per-user tofu:// custom protocol handler (no Administrator rights required)
; enabling one-click Resource Fabric enrollment from a Tofu server browser page,
; plus opt-in login autostart sharing the exact TofuAgent key owned by tofu-node.
[Registry]
Root: HKCU; Subkey: "Software\Classes\tofu"; ValueType: string; ValueName: ""; ValueData: "URL:Tofu Protocol"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\tofu"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\tofu\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\static\icons\tofu.ico"",0"
Root: HKCU; Subkey: "Software\Classes\tofu\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\Tofu.exe"" ""%1"""
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "TofuAgent"; ValueData: """{app}\Tofu.exe"" --no-browser"; Flags: uninsdeletevalue; Tasks: autostart
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "TofuAgent"; Flags: uninsdeletevalue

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

[Code]
const
  TOFU_INSTANCE_MUTEX = 'Local\TofuNativeDesktopInstance';
  SYNCHRONIZE_ACCESS = $00100000;
  GENERIC_WRITE_ACCESS = $40000000;
  OPEN_EXISTING_MODE = 3;
  FILE_ATTRIBUTE_NORMAL_FLAG = $00000080;
  INVALID_HANDLE_VAL = $FFFFFFFF;

function OpenMutexW(dwDesiredAccess: DWORD; bInheritHandle: BOOL; lpName: string): THandle;
  external 'OpenMutexW@kernel32.dll stdcall';
function CreateFileW(lpFileName: string; dwDesiredAccess, dwShareMode: DWORD;
  lpSecurityAttributes: LongInt; dwCreationDisposition, dwFlagsAndAttributes: DWORD;
  hTemplateFile: THandle): THandle;
  external 'CreateFileW@kernel32.dll stdcall';
function CloseHandle(hObject: THandle): BOOL;
  external 'CloseHandle@kernel32.dll stdcall';

function IsTofuMutexActive(): Boolean;
var
  H: THandle;
begin
  H := OpenMutexW(SYNCHRONIZE_ACCESS, False, TOFU_INSTANCE_MUTEX);
  Result := (H <> 0) and (H <> INVALID_HANDLE_VAL);
  if Result then
    CloseHandle(H);
end;

function IsFileWriteLocked(const FilePath: string): Boolean;
var
  H: THandle;
begin
  Result := False;
  if not FileExists(FilePath) then
    Exit;
  H := CreateFileW(
    FilePath,
    GENERIC_WRITE_ACCESS,
    0,
    0,
    OPEN_EXISTING_MODE,
    FILE_ATTRIBUTE_NORMAL_FLAG,
    0
  );
  if (H = 0) or (H = INVALID_HANDLE_VAL) then
    Result := True
  else
    CloseHandle(H);
end;

procedure AppendUniqueName(var Summary: string; const Name: string);
begin
  if Pos(Name, Summary) > 0 then
    Exit;
  if Summary <> '' then
    Summary := Summary + ', ';
  Summary := Summary + Name;
end;

function DetectRunningTofuSummary(const AppDir: string): string;
var
  RelPaths: array[0..11] of string;
  Labels: array[0..11] of string;
  I: Integer;
begin
  Result := '';
  if IsTofuMutexActive() then
    AppendUniqueName(Result, 'Tofu.exe');

  RelPaths[0] := '\Tofu.exe';               Labels[0] := 'Tofu.exe';
  RelPaths[1] := '\bin\tofu-manager.exe';   Labels[1] := 'tofu-manager.exe';
  RelPaths[2] := '\bin\tofu-node.exe';      Labels[2] := 'tofu-node.exe';
  RelPaths[3] := '\bin\tofu-server.exe';    Labels[3] := 'tofu-server.exe';
  RelPaths[4] := '\bin\tofu-engine.exe';    Labels[4] := 'tofu-engine.exe';
  RelPaths[5] := '\bin\tofu-db.exe';        Labels[5] := 'tofu-db.exe';
  RelPaths[6] := '\bin\tofu-sql-authority.exe'; Labels[6] := 'tofu-sql-authority.exe';
  RelPaths[7] := '\bin\tofu-fabric.exe';    Labels[7] := 'tofu-fabric.exe';
  RelPaths[8] := '\bin\tofu-overleaf-mcp.exe'; Labels[8] := 'tofu-overleaf-mcp.exe';
  RelPaths[9] := '\bin\tofu-mcp-host.exe';  Labels[9] := 'tofu-mcp-host.exe';
  RelPaths[10] := '\bin\tofu-project-cli.exe'; Labels[10] := 'tofu-project-cli.exe';
  RelPaths[11] := '\bin\tofu.exe';          Labels[11] := 'tofu.exe';

  if AppDir <> '' then
  begin
    for I := 0 to 11 do
    begin
      if IsFileWriteLocked(AppDir + RelPaths[I]) then
        AppendUniqueName(Result, Labels[I]);
    end;
  end;
end;

function WaitUntilTofuStopped(const AppDir: string; MaxPolls, DelayMs: Integer): Boolean;
var
  Attempt: Integer;
begin
  for Attempt := 1 to MaxPolls do
  begin
    if DetectRunningTofuSummary(AppDir) = '' then
    begin
      Result := True;
      Exit;
    end;
    Sleep(DelayMs);
  end;
  Result := DetectRunningTofuSummary(AppDir) = '';
end;

function StopAllTofuServices(const AppDir: string): Boolean;
var
  LauncherExe, TaskkillExe: string;
  ImageNames: array[0..11] of string;
  ResultCode, I: Integer;
begin
  // Phase 1: ask the running Tofu instance to drain tofu-server, tofu-engine,
  // and tofu-db cleanly so TofuDB flushes WAL/CONTROL before forced cleanup.
  LauncherExe := AppDir + '\Tofu.exe';
  if FileExists(LauncherExe) then
  begin
    Exec(
      LauncherExe,
      'desktop --stop --project "' + AppDir + '"',
      AppDir,
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    );
    if WaitUntilTofuStopped(AppDir, 10, 150) then
    begin
      Result := True;
      Exit;
    end;
  end;

  // Phase 2: forcibly terminate launcher/supervisor first (so workers are never
  // respawned), then every Tofu background daemon and process tree.
  TaskkillExe := ExpandConstant('{sys}\taskkill.exe');
  ImageNames[0] := 'Tofu.exe';
  ImageNames[1] := 'tofu-manager.exe';
  ImageNames[2] := 'tofu-node.exe';
  ImageNames[3] := 'tofu-server.exe';
  ImageNames[4] := 'tofu-engine.exe';
  ImageNames[5] := 'tofu-db.exe';
  ImageNames[6] := 'tofu-sql-authority.exe';
  ImageNames[7] := 'tofu-fabric.exe';
  ImageNames[8] := 'tofu-overleaf-mcp.exe';
  ImageNames[9] := 'tofu-mcp-host.exe';
  ImageNames[10] := 'tofu-project-cli.exe';
  ImageNames[11] := 'tofu.exe';

  for I := 0 to 11 do
  begin
    Exec(
      TaskkillExe,
      '/F /T /IM ' + ImageNames[I],
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    );
  end;

  // Phase 3: wait for Windows kernel image locks and the single-instance mutex
  // to release completely before Inno Setup replaces files.
  Result := WaitUntilTofuStopped(AppDir, 25, 200);
end;

procedure InitializeWizard();
begin
  WizardForm.WelcomePage.Color := $00FAFEFF;
  WizardForm.FinishedPage.Color := $00FAFEFF;
  WizardForm.MainPanel.Color := $00FAFEFF;
  WizardForm.WelcomeLabel1.Font.Color := $001D262C;
  WizardForm.WelcomeLabel2.Font.Color := $004C5F6A;
  WizardForm.WelcomeLabel2.Caption := CustomMessage('WelcomeSubtitle');
  WizardForm.FinishedHeadingLabel.Font.Color := $001D262C;
  WizardForm.FinishedLabel.Font.Color := $004C5F6A;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  AppDir, Running: string;
begin
  Result := '';
  AppDir := ExpandConstant('{app}');
  Running := DetectRunningTofuSummary(AppDir);
  if Running = '' then
    Exit;

  if not WizardSilent() then
  begin
    if SuppressibleMsgBox(
      FmtMessage(CustomMessage('RunningServicesPrompt'), [Running]),
      mbConfirmation,
      MB_YESNO,
      IDYES
    ) <> IDYES then
    begin
      Result := CustomMessage('RunningServicesCancelled');
      Exit;
    end;
  end;

  if not StopAllTofuServices(AppDir) then
  begin
    // One second sweep handles a child process that was spawning mid-shutdown.
    StopAllTofuServices(AppDir);
  end;

  Running := DetectRunningTofuSummary(AppDir);
  if Running <> '' then
    Result := FmtMessage(CustomMessage('RunningServicesBlocked'), [Running]);
end;

function InitializeUninstall(): Boolean;
var
  AppDir, Running: string;
begin
  Result := True;
  AppDir := ExpandConstant('{app}');
  Running := DetectRunningTofuSummary(AppDir);
  if Running = '' then
    Exit;

  if not UninstallSilent() then
  begin
    if SuppressibleMsgBox(
      FmtMessage(CustomMessage('UninstallRunningPrompt'), [Running]),
      mbConfirmation,
      MB_YESNO,
      IDYES
    ) <> IDYES then
    begin
      Result := False;
      Exit;
    end;
  end;

  if not StopAllTofuServices(AppDir) then
    StopAllTofuServices(AppDir);

  Running := DetectRunningTofuSummary(AppDir);
  if Running <> '' then
  begin
    SuppressibleMsgBox(
      FmtMessage(CustomMessage('RunningServicesBlocked'), [Running]),
      mbError,
      MB_OK,
      IDOK
    );
    Result := False;
  end;
end;

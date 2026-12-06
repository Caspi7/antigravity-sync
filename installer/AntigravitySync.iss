#ifndef MyAppVersion
  #define MyAppVersion "2.4.0"
#endif
#ifndef PayloadDir
  #define PayloadDir "..\target\release"
#endif

[Setup]
AppId={{8F6A9C3E-2D4B-4B7A-9C1E-7E8A3D5F2B10}
AppName=Antigravity Sync
AppVersion={#MyAppVersion}
AppVerName=Antigravity Sync {#MyAppVersion}
AppPublisher=Caspi7
AppPublisherURL=https://github.com/Caspi7/antigravity-sync
AppSupportURL=https://github.com/Caspi7/antigravity-sync/releases
DefaultDirName={localappdata}\Programs\AntigravitySync
DefaultGroupName=Antigravity Sync
DisableDirPage=no
UsePreviousAppDir=yes
UsePreviousTasks=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
MinVersion=10.0
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=AntigravitySync_Setup_x64_{#MyAppVersion}
Compression=lzma2/ultra64
LZMAUseSeparateProcess=yes
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\assets\AntigravitySync.ico
CloseApplications=force
CloseApplicationsFilter=*.exe
RestartApplications=no
UninstallDisplayIcon={app}\AntigravitySync.exe
UninstallDisplayName=Antigravity Sync
VersionInfoVersion={#MyAppVersion}.0
VersionInfoDescription=Antigravity Sync Setup

[Tasks]
Name: "desktopicon"; Description: "Create Desktop shortcuts (Antigravity Sync, Push & Pull)"; GroupDescription: "Shortcuts:"; Flags: checkedonce
Name: "install_plugin"; Description: "Install / repair Antigravity Sync MCP plugin (~/.gemini/config/plugins/antigravity-sync)"; GroupDescription: "Optional Integrations:"; Flags: unchecked

[Files]
Source: "{#PayloadDir}\AntigravitySync.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\plugin\plugin.json"; DestDir: "{code:GetUserProfileDir}\.gemini\config\plugins\antigravity-sync"; Flags: ignoreversion; Tasks: install_plugin
Source: "..\plugin\package.json"; DestDir: "{code:GetUserProfileDir}\.gemini\config\plugins\antigravity-sync"; Flags: ignoreversion; Tasks: install_plugin
Source: "..\plugin\server.mjs"; DestDir: "{code:GetUserProfileDir}\.gemini\config\plugins\antigravity-sync"; Flags: ignoreversion; Tasks: install_plugin

[Icons]
Name: "{group}\Antigravity Sync"; Filename: "{app}\AntigravitySync.exe"; WorkingDir: "{app}"
Name: "{autodesktop}\Antigravity Sync"; Filename: "{app}\AntigravitySync.exe"; WorkingDir: "{app}"; Tasks: desktopicon
Name: "{autodesktop}\Push Antigravity"; Filename: "{app}\AntigravitySync.exe"; Parameters: "--push --relaunch"; WorkingDir: "{app}"; Tasks: desktopicon
Name: "{autodesktop}\Pull Antigravity"; Filename: "{app}\AntigravitySync.exe"; Parameters: "--pull --relaunch"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\AntigravitySync.exe"; Description: "Launch Antigravity Sync"; Flags: nowait postinstall skipifsilent
Filename: "{app}\AntigravitySync.exe"; Flags: nowait skipifnotsilent; Check: IsAppUpdate

[Code]
function GetUserProfileDir(Param: string): string;
begin
  Result := GetEnv('USERPROFILE');
  if Result = '' then
    Result := ExpandConstant('{localappdata}');
end;

function HasCommandLineSwitch(const Switch: string): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), Switch) = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

function IsAppUpdate: Boolean;
begin
  Result := HasCommandLineSwitch('/UPDATE');
end;

function IsSilentOrUpdate: Boolean;
begin
  Result := WizardSilent or HasCommandLineSwitch('/UPDATE') or
    HasCommandLineSwitch('/SILENT') or HasCommandLineSwitch('/VERYSILENT');
end;

function ExtractJsonString(const Json, Key: string): string;
var
  SearchKey, Rest: string;
  P, QuoteStart, QuoteEnd: Integer;
begin
  Result := '';
  SearchKey := '"' + Key + '"';
  P := Pos(SearchKey, Json);
  if P = 0 then
    Exit;

  Rest := Copy(Json, P + Length(SearchKey), MaxInt);
  P := Pos(':', Rest);
  if P = 0 then
    Exit;

  Rest := Copy(Rest, P + 1, MaxInt);
  QuoteStart := Pos('"', Rest);
  if QuoteStart = 0 then
    Exit;

  Rest := Copy(Rest, QuoteStart + 1, MaxInt);
  QuoteEnd := Pos('"', Rest);
  if QuoteEnd = 0 then
    Exit;

  Result := Copy(Rest, 1, QuoteEnd - 1);
end;

function NextVersionPart(var Ver: string): Integer;
var
  DotPos, I: Integer;
  Part, Digits: string;
begin
  if Ver = '' then
  begin
    Result := 0;
    Exit;
  end;

  DotPos := Pos('.', Ver);
  if DotPos > 0 then
  begin
    Part := Copy(Ver, 1, DotPos - 1);
    Delete(Ver, 1, DotPos);
  end
  else
  begin
    Part := Ver;
    Ver := '';
  end;

  Digits := '';
  for I := 1 to Length(Part) do
  begin
    if (Part[I] >= '0') and (Part[I] <= '9') then
      Digits := Digits + Part[I]
    else
      Break;
  end;

  Result := StrToIntDef(Digits, 0);
end;

function CompareVersions(const V1, V2: string): Integer;
var
  S1, S2: string;
  N1, N2: Integer;
begin
  S1 := V1;
  S2 := V2;
  while (S1 <> '') or (S2 <> '') do
  begin
    N1 := NextVersionPart(S1);
    N2 := NextVersionPart(S2);
    if N1 > N2 then
    begin
      Result := 1;
      Exit;
    end
    else if N1 < N2 then
    begin
      Result := -1;
      Exit;
    end;
  end;
  Result := 0;
end;

function InitializeSetup(): Boolean;
var
  WinHttp: Variant;
  ResponseText, TagName, RemoteVersion: string;
  FileName, DownloadUrl, TempFile, DestFile, PromptMsg: string;
  ErrorCode: Integer;
begin
  Exec('taskkill.exe', '/F /IM AntigravitySync.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ErrorCode);
  Sleep(300);
  Result := True;

  if IsSilentOrUpdate then
    Exit;

  try
    WinHttp := CreateOleObject('WinHttp.WinHttpRequest.5.1');
    // 3-second timeout (resolve, connect, send, receive) so offline installs never hang
    WinHttp.SetTimeouts(3000, 3000, 3000, 3000);
    WinHttp.Open('GET', 'https://api.github.com/repos/Caspi7/antigravity-sync/releases/latest', False);
    WinHttp.SetRequestHeader('User-Agent', 'AntigravitySync-Setup/{#MyAppVersion}');
    WinHttp.SetRequestHeader('Accept', 'application/vnd.github+json');
    WinHttp.Send('');

    if WinHttp.Status <> 200 then
      Exit;

    ResponseText := WinHttp.ResponseText;
  except
    // Offline or network error: seamlessly continue installing the bundled version
    Exit;
  end;

  TagName := Trim(ExtractJsonString(ResponseText, 'tag_name'));
  if TagName = '' then
    Exit;

  RemoteVersion := TagName;
  if (Length(RemoteVersion) > 0) and ((RemoteVersion[1] = 'v') or (RemoteVersion[1] = 'V')) then
    Delete(RemoteVersion, 1, 1);

  if CompareVersions(RemoteVersion, '{#MyAppVersion}') <= 0 then
    Exit;

  PromptMsg := Format(
    'A newer version (%s) is available online (this installer contains %s).' + #13#10#13#10 +
    'Download and run the newer installer now? Click No to install %s offline.', [
    RemoteVersion, '{#MyAppVersion}', '{#MyAppVersion}']);

  if MsgBox(PromptMsg, mbConfirmation, MB_YESNO) <> IDYES then
    Exit;

  FileName := Format('AntigravitySync_Setup_x64_%s.exe', [RemoteVersion]);
  DownloadUrl := Format(
    'https://github.com/Caspi7/antigravity-sync/releases/download/%s/%s', [
    TagName, FileName]);

  try
    DownloadTemporaryFile(DownloadUrl, FileName, '', nil);
    TempFile := ExpandConstant('{tmp}\') + FileName;
    DestFile := GetTempDir + FileName;
    if CopyFile(TempFile, DestFile, False) then
    begin
      if ShellExec('', DestFile, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode) then
      begin
        Result := False;
        Exit;
      end;
    end;
  except
    // Download failed: inform user and fall back to bundled installer
  end;

  MsgBox(
    'Unable to download or launch the newer installer. Continuing with {#MyAppVersion} offline.',
    mbInformation, MB_OK);
end;

function PrepareToInstall(var NeedsRestart: Boolean): string;
var
  ResultCode: Integer;
begin
  Result := '';
  Exec('taskkill.exe', '/F /IM AntigravitySync.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(300);
end;

function JsonEscape(const Value: string): string;
begin
  Result := Value;
  StringChangeEx(Result, '\', '\\', True);
  StringChangeEx(Result, '"', '\"', True);
end;

function FindNodeExe(const UserProfile: string): string;
var
  NodeRoot, Candidate, NvmSymlink, WhereOut: string;
  FindRec: TFindRec;
  Lines: TArrayOfString;
  ResultCode, I: Integer;
begin
  Result := '';

  NodeRoot := UserProfile + '\.gemini\antigravity\bin\node';
  if FindFirst(NodeRoot + '\*', FindRec) then
  begin
    try
      repeat
        if (FindRec.Attributes and FILE_ATTRIBUTE_DIRECTORY <> 0) and
           (FindRec.Name <> '.') and (FindRec.Name <> '..') then
        begin
          Candidate := NodeRoot + '\' + FindRec.Name + '\node.exe';
          if FileExists(Candidate) then
          begin
            Result := Candidate;
            Exit;
          end;
        end;
      until not FindNext(FindRec);
    finally
      FindClose(FindRec);
    end;
  end;

  Candidate := ExpandConstant('{commonpf64}\nodejs\node.exe');
  if FileExists(Candidate) then begin Result := Candidate; Exit; end;

  Candidate := ExpandConstant('{commonpf32}\nodejs\node.exe');
  if FileExists(Candidate) then begin Result := Candidate; Exit; end;

  Candidate := ExpandConstant('{localappdata}\Programs\nodejs\node.exe');
  if FileExists(Candidate) then begin Result := Candidate; Exit; end;

  NvmSymlink := GetEnv('NVM_SYMLINK');
  if NvmSymlink <> '' then
  begin
    Candidate := NvmSymlink + '\node.exe';
    if FileExists(Candidate) then begin Result := Candidate; Exit; end;
  end;

  Candidate := UserProfile + '\scoop\shims\node.exe';
  if FileExists(Candidate) then begin Result := Candidate; Exit; end;

  WhereOut := ExpandConstant('{tmp}\where_node.txt');
  if Exec(ExpandConstant('{cmd}'), '/C where.exe node > "' + WhereOut + '" 2>nul',
          '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and FileExists(WhereOut) then
  begin
    if LoadStringsFromFile(WhereOut, Lines) then
    begin
      for I := 0 to GetArrayLength(Lines) - 1 do
      begin
        Candidate := Trim(Lines[I]);
        if (Candidate <> '') and FileExists(Candidate) then
        begin
          Result := Candidate;
          Exit;
        end;
      end;
    end;
  end;
end;

function FirstNonSpaceCharAfter(const S: string; StartPos: Integer): Char;
var
  I: Integer;
begin
  Result := #0;
  for I := StartPos to Length(S) do
  begin
    if (S[I] <> ' ') and (S[I] <> #9) and (S[I] <> #13) and (S[I] <> #10) then
    begin
      Result := S[I];
      Exit;
    end;
  end;
end;

procedure EnsurePluginEnabledInConfig(const ConfigPath: string);
var
  RawContent: AnsiString;
  Content, Entry, Comma: string;
  P, RelBrace, OpenBrace: Integer;
begin
  if not FileExists(ConfigPath) then
  begin
    Content :=
      '{' + #10 +
      '  "plugins": {' + #10 +
      '    "antigravity-sync": {' + #10 +
      '      "enabled": true' + #10 +
      '    }' + #10 +
      '  }' + #10 +
      '}' + #10;
    SaveStringToFile(ConfigPath, AnsiString(Content), False);
    Exit;
  end;

  if not LoadStringFromFile(ConfigPath, RawContent) then
    Exit;

  Content := string(RawContent);
  if Pos('"antigravity-sync"', Content) > 0 then
    Exit;

  Entry :=
    '"antigravity-sync": {' + #10 +
    '      "enabled": true' + #10 +
    '    }';

  P := Pos('"plugins"', Content);
  if P > 0 then
  begin
    RelBrace := Pos('{', Copy(Content, P, MaxInt));
    if RelBrace > 0 then
    begin
      OpenBrace := P + RelBrace - 1;
      if FirstNonSpaceCharAfter(Content, OpenBrace + 1) = '}' then
        Comma := ''
      else
        Comma := ',';
      Insert(#10 + '    ' + Entry + Comma, Content, OpenBrace + 1);
      SaveStringToFile(ConfigPath, AnsiString(Content), False);
    end;
  end
  else
  begin
    OpenBrace := Pos('{', Content);
    if OpenBrace > 0 then
    begin
      if FirstNonSpaceCharAfter(Content, OpenBrace + 1) = '}' then
        Comma := ''
      else
        Comma := ',';
      Insert(
        Chr(10) + '  "plugins": {' + #10 + '    ' + Entry + #10 + '  }' + Comma,
        Content,
        OpenBrace + 1);
      SaveStringToFile(ConfigPath, AnsiString(Content), False);
    end;
  end;
end;

procedure InstallOrRepairPlugin;
var
  UserProfile, ConfigDir, PluginDir, NodeExe, NodeDir: string;
  McpJson, NpmCli, NpmCmd, SdkDir: string;
  ResultCode: Integer;
begin
  UserProfile := GetUserProfileDir('');
  ConfigDir := UserProfile + '\.gemini\config';
  PluginDir := ConfigDir + '\plugins\antigravity-sync';
  ForceDirectories(PluginDir);

  NodeExe := FindNodeExe(UserProfile);
  if NodeExe = '' then
    NodeExe := 'node';

  McpJson :=
    '{' + #10 +
    '  "mcpServers": {' + #10 +
    '    "antigravity-sync": {' + #10 +
    '      "command": "' + JsonEscape(NodeExe) + '",' + #10 +
    '      "args": [' + #10 +
    '        "' + JsonEscape(PluginDir + '\server.mjs') + '"' + #10 +
    '      ]' + #10 +
    '    }' + #10 +
    '  }' + #10 +
    '}' + #10;
  SaveStringToFile(PluginDir + '\mcp_config.json', AnsiString(McpJson), False);

  SdkDir := PluginDir + '\node_modules\@modelcontextprotocol\sdk';
  if (not DirExists(SdkDir)) and FileExists(NodeExe) then
  begin
    NodeDir := ExtractFileDir(NodeExe);
    NpmCli := NodeDir + '\node_modules\npm\bin\npm-cli.js';
    NpmCmd := NodeDir + '\npm.cmd';
    if FileExists(NpmCli) then
      Exec(NodeExe, '"' + NpmCli + '" install --omit=dev --no-audit --no-fund',
           PluginDir, SW_HIDE, ewWaitUntilTerminated, ResultCode)
    else if FileExists(NpmCmd) then
      Exec(ExpandConstant('{cmd}'), '/C ""' + NpmCmd + '" install --omit=dev --no-audit --no-fund"',
           PluginDir, SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;

  EnsurePluginEnabledInConfig(ConfigDir + '\config.json');
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    if WizardIsTaskSelected('install_plugin') then
      InstallOrRepairPlugin;

    // Clean up legacy v2.x C# installer registry entry if present
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\AntigravitySync');
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  SettingsDir: string;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    SettingsDir := ExpandConstant('{userappdata}\AntigravitySync');
    if DirExists(SettingsDir) and (not UninstallSilent) then
    begin
      if MsgBox(
        'Do you want to keep your Antigravity Sync user settings (' + SettingsDir + ')?' + #13#10#13#10 +
        'Click Yes to keep your settings for future installations, or No to delete them.',
        mbConfirmation, MB_YESNO or MB_DEFBUTTON1) = IDNO then
      begin
        DelTree(SettingsDir, True, True, True);
      end;
    end;
  end;
end;

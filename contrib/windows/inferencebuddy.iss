; Inno Setup script: per-user install of InferenceBuddy for Windows 10/11 (x86_64).
;
; Build (from the repo root, after `cargo build --release --workspace` and copying the two
; exes into dist/ as inferencebuddy-x86_64-windows.exe and ibd-x86_64-windows.exe):
;
;   ISCC.exe /DMyAppVersion=0.2.2 /DSourceDir=dist /DOutputDir=dist ^
;            contrib\windows\inferencebuddy.iss
;
; No administrator is needed: everything goes under %LOCALAPPDATA%. The one-time hosting
; setup (AppContainer loopback) is offered by the app itself, with its own UAC prompt.

#define MyAppName "InferenceBuddy"
#ifndef MyAppVersion
  #define MyAppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "dist"
#endif
#ifndef OutputDir
  #define OutputDir "dist"
#endif

[Setup]
AppId={{7E1B6C43-2A4D-4C0E-9C55-6E3A7B1D9F20}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher=InferenceBuddy
DefaultDirName={localappdata}\Programs\InferenceBuddy
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=InferenceBuddy-{#MyAppVersion}-x86_64-windows-setup
SetupIconFile=inferencebuddy.ico
UninstallDisplayIcon={app}\inferencebuddy.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
; The app and ibd may be running. PrepareToInstall (below) stops them itself, because
; Windows' own way of closing programs can't reach ibd, which has no window.
CloseApplications=no
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Start InferenceBuddy when I log in, so friends can reach this machine"; GroupDescription: "Startup:"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\inferencebuddy-x86_64-windows.exe"; DestDir: "{app}"; DestName: "inferencebuddy.exe"; Flags: ignoreversion
Source: "{#SourceDir}\ibd-x86_64-windows.exe"; DestDir: "{app}"; DestName: "ibd.exe"; Flags: ignoreversion
Source: "inferencebuddy.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\InferenceBuddy"; Filename: "{app}\inferencebuddy.exe"
Name: "{group}\Uninstall InferenceBuddy"; Filename: "{uninstallexe}"
Name: "{autodesktop}\InferenceBuddy"; Filename: "{app}\inferencebuddy.exe"; Tasks: desktopicon

[Run]
; An entry in the user's own startup list (no console window, no admin). The app makes it.
Filename: "{app}\inferencebuddy.exe"; Parameters: "--autostart on"; Flags: runhidden; Tasks: autostart
Filename: "{app}\inferencebuddy.exe"; Description: "Open InferenceBuddy"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\inferencebuddy.exe"; Parameters: "--autostart off"; Flags: runhidden; RunOnceId: "autostart"
Filename: "{app}\inferencebuddy.exe"; Parameters: "--quit-all"; Flags: runhidden; RunOnceId: "quit"

[UninstallDelete]
; What updates and the installer leave next to the programs.
Type: files; Name: "{app}\install.json"
Type: files; Name: "{app}\*.previous"

[Code]
// Windows can't replace a program that is running. The new app knows how to end the old ones
// (asking ibd first, so its model stops cleanly), and the old version may not, so run the new.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  if FileExists(ExpandConstant('{app}\ibd.exe')) then
  begin
    // Named as it is installed (DestName), not as it is in the source folder.
    ExtractTemporaryFile('inferencebuddy.exe');
    Exec(ExpandConstant('{tmp}\inferencebuddy.exe'),
         '--quit-all "' + ExpandConstant('{app}') + '"', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;
end;

// ibd only replaces itself when the installer wrote this receipt next to it.
procedure CurStepChanged(CurStep: TSetupStep);
var
  Receipt: string;
  ResultCode: Integer;
begin
  if CurStep = ssPostInstall then
  begin
    // Required permissions: the one-time administrator step that lets the model run in
    // its sandbox. Always done, with one Windows prompt. If it is refused, install still
    // finishes and the app offers it again on the sharing card; what happened is in setup.log.
    WizardForm.StatusLabel.Caption := 'Allowing required permissions...';
    if not ShellExec('runas', ExpandConstant('{app}\ibd.exe'), 'sandbox-setup', '',
                     SW_HIDE, ewWaitUntilTerminated, ResultCode) then
      Log('sandbox-setup was not allowed to run');
    Receipt := '{"files":["inferencebuddy.exe","ibd.exe"],"version":"{#MyAppVersion}"}';
    SaveStringToFile(ExpandConstant('{app}\install.json'), Receipt, False);
  end;
end;

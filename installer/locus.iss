[Setup]
AppId=Locus.FileBrowser
AppName=Locus
AppVersion={#AppVersion}
VersionInfoVersion={#AppVersion}.0
AppPublisherURL={#RepositoryUrl}
AppUpdatesURL={#RepositoryUrl}/releases/latest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\Locus
DefaultGroupName=Locus
DisableProgramGroupPage=yes
SetupIconFile=..\res\locus.ico
UninstallDisplayIcon={app}\Locus.exe
OutputBaseFilename=Locus-Setup-x64
WizardStyle=modern
LicenseFile=..\LICENSE

[Files]
Source: "{#LocusBinary}"; DestDir: "{app}"; DestName: "Locus.exe"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RustCopyright}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Locus"; Filename: "{app}\Locus.exe"
Name: "{group}\获取 Locus 最新版本"; Filename: "{#RepositoryUrl}/releases/latest"

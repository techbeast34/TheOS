; Desk Companion installer (built by nix/pkgs/bridge-win.nix with makensis).
;
; Generic: it holds no key, address or fingerprint. Those come from the
; config.json next to this installer (written by `theos vm bridge-installer`),
; which is copied into %ProgramData%\DeskCompanion: owned by Administrators,
; readable only by Administrators, SYSTEM and the console user (the user last
; signed in at the console, from LogonUI, not whoever approved UAC).

Unicode true
SetCompressor /SOLID lzma
!define NAME "Desk Companion"
!define UNINST "Software\Microsoft\Windows\CurrentVersion\Uninstall\DeskCompanion"

Name "${NAME}"
OutFile "DeskCompanionSetup.exe"
InstallDir "$PROGRAMFILES64\${NAME}"
RequestExecutionLevel admin
BrandingText " "
ShowInstDetails show

VIProductVersion "1.0.0.0"
VIAddVersionKey "ProductName" "${NAME}"
VIAddVersionKey "FileDescription" "${NAME} Setup"
VIAddVersionKey "FileVersion" "1.0.0"
VIAddVersionKey "ProductVersion" "1.0.0"
VIAddVersionKey "LegalCopyright" " "

Page directory
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Section "Install"
  SetShellVarContext all
  ; Replace a running copy.
  nsExec::Exec 'taskkill /IM deskcompanion.exe /F'
  Sleep 500

  SetOutPath "$INSTDIR"
  File "deskcompanion.exe"
  File "WebView2Loader.dll"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; The settings (they hold the key): a directory owned by Administrators that
  ; only Administrators, SYSTEM and the console user can read; the file
  ; inherits that. The console user's SID comes from LogonUI, so an
  ; over-the-shoulder UAC elevation still grants the right person.
  SetRegView 64
  ReadRegStr $3 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Authentication\LogonUI" "LastLoggedOnUserSID"
  StrCmp $3 "" 0 have_sid
    ReadEnvStr $0 USERDOMAIN
    ReadEnvStr $1 USERNAME
    StrCpy $3 "$0\$1"
    Goto sid_done
  have_sid:
    StrCpy $3 "*$3"
  sid_done:
  IfFileExists "$EXEDIR\config.json" 0 no_config
    CreateDirectory "$APPDATA\DeskCompanion"
    nsExec::ExecToLog 'icacls "$APPDATA\DeskCompanion" /setowner *S-1-5-32-544'
    Pop $2
    StrCmp $2 "0" 0 acl_failed
    nsExec::ExecToLog 'icacls "$APPDATA\DeskCompanion" /inheritance:r /grant:r *S-1-5-32-544:(OI)(CI)F *S-1-5-18:(OI)(CI)F "$3:(OI)(CI)RX"'
    Pop $2
    StrCmp $2 "0" acl_ok
    acl_failed:
      MessageBox MB_ICONSTOP "Could not set permissions on $APPDATA\DeskCompanion (icacls exit $2). Settings not copied."
      Goto config_done
    acl_ok:
    CopyFiles /SILENT "$EXEDIR\config.json" "$APPDATA\DeskCompanion\config.json"
    nsExec::ExecToLog 'icacls "$APPDATA\DeskCompanion\config.json" /reset'
    Pop $2
    nsExec::ExecToLog 'icacls "$APPDATA\DeskCompanion\config.json" /setowner *S-1-5-32-544'
    Pop $2
    Goto config_done
  no_config:
    IfFileExists "$APPDATA\DeskCompanion\config.json" config_done
    MessageBox MB_ICONINFORMATION "No config.json next to the installer. ${NAME} will show $\"Not connected$\" until one is installed."
  config_done:

  ; Start at login, machine-wide (this is a single-user PC; HKCU would be the
  ; elevating admin's hive under over-the-shoulder UAC).
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Run" "DeskCompanion" '"$INSTDIR\deskcompanion.exe"'

  WriteRegStr HKLM "${UNINST}" "DisplayName" "${NAME}"
  WriteRegStr HKLM "${UNINST}" "DisplayVersion" "1.0.0"
  WriteRegStr HKLM "${UNINST}" "DisplayIcon" "$INSTDIR\deskcompanion.exe"
  WriteRegStr HKLM "${UNINST}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKLM "${UNINST}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINST}" "NoRepair" 1

  ; Start it now, unelevated, as the console user: a new explorer.exe hands
  ; the launch to the running shell, which belongs to that user.
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\deskcompanion.exe"'
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  SetRegView 64
  nsExec::Exec 'taskkill /IM deskcompanion.exe /F'
  Sleep 500
  Delete "$INSTDIR\deskcompanion.exe"
  Delete "$INSTDIR\WebView2Loader.dll"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$APPDATA\DeskCompanion\config.json"
  RMDir "$APPDATA\DeskCompanion"
  DeleteRegValue HKLM "Software\Microsoft\Windows\CurrentVersion\Run" "DeskCompanion"
  DeleteRegKey HKLM "${UNINST}"
SectionEnd

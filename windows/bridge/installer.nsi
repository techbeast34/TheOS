; Desk Companion installer (built by nix/pkgs/bridge-win.nix with makensis).
;
; Generic: it holds no key, address or fingerprint. Those come from the
; config.json next to this installer (written by `theos vm bridge-installer`),
; which is copied into %ProgramData%\DeskCompanion, readable only by
; Administrators, SYSTEM and the installing user.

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

  ; The settings (they hold the key): a directory only Administrators,
  ; SYSTEM and the installing user can read; the file inherits that.
  IfFileExists "$EXEDIR\config.json" 0 no_config
    CreateDirectory "$APPDATA\DeskCompanion"
    ReadEnvStr $0 USERDOMAIN
    ReadEnvStr $1 USERNAME
    nsExec::ExecToLog 'icacls "$APPDATA\DeskCompanion" /inheritance:r /grant:r *S-1-5-32-544:(OI)(CI)F *S-1-5-18:(OI)(CI)F "$0\$1:(OI)(CI)RX"'
    Pop $2
    StrCmp $2 "0" acl_ok
      MessageBox MB_ICONSTOP "Could not set permissions on $APPDATA\DeskCompanion (icacls exit $2). Settings not copied."
      Goto config_done
    acl_ok:
    CopyFiles /SILENT "$EXEDIR\config.json" "$APPDATA\DeskCompanion\config.json"
    nsExec::ExecToLog 'icacls "$APPDATA\DeskCompanion\config.json" /reset'
    Pop $2
    Goto config_done
  no_config:
    IfFileExists "$APPDATA\DeskCompanion\config.json" config_done
    MessageBox MB_ICONINFORMATION "No config.json next to the installer. ${NAME} will show $\"Not connected$\" until one is installed."
  config_done:

  ; Start at login for this user.
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "DeskCompanion" '"$INSTDIR\deskcompanion.exe"'

  WriteRegStr HKLM "${UNINST}" "DisplayName" "${NAME}"
  WriteRegStr HKLM "${UNINST}" "DisplayVersion" "1.0.0"
  WriteRegStr HKLM "${UNINST}" "DisplayIcon" "$INSTDIR\deskcompanion.exe"
  WriteRegStr HKLM "${UNINST}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKLM "${UNINST}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINST}" "NoRepair" 1

  ; Start it now, unelevated (explorer launches it as the desktop user).
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\deskcompanion.exe"'
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  nsExec::Exec 'taskkill /IM deskcompanion.exe /F'
  Sleep 500
  Delete "$INSTDIR\deskcompanion.exe"
  Delete "$INSTDIR\WebView2Loader.dll"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$APPDATA\DeskCompanion\config.json"
  RMDir "$APPDATA\DeskCompanion"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "DeskCompanion"
  DeleteRegKey HKLM "${UNINST}"
SectionEnd

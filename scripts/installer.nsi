Unicode true
!include "MUI2.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"

!ifndef VERSION
  !define VERSION "0.2.0"
!endif
!ifndef DIST_DIR
  !define DIST_DIR "/dist/windows"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "/dist/BitLumen-Setup-amd64.exe"
!endif
!ifndef ICON_FILE
  !define ICON_FILE "bitlumen.ico"
!endif

Name "BitLumen"
OutFile "${OUT_FILE}"
InstallDir "$PROGRAMFILES64\BitLumen"
InstallDirRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "InstallLocation"
RequestExecutionLevel admin
ShowInstDetails show
ShowUninstDetails show
SetCompressor /SOLID lzma

!define MUI_ABORTWARNING
!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!define MUI_FINISHPAGE_RUN "$INSTDIR\bitlumen.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch BitLumen now"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Function .onInit
  ${If} ${RunningX64}
    SetRegView 64
  ${EndIf}
  UserInfo::GetAccountType
  Pop $0
  ${If} $0 != "Admin"
    MessageBox MB_OK|MB_ICONSTOP "Administrator privileges are required to install BitLumen."
    Abort
  ${EndIf}
FunctionEnd

Section "BitLumen Server (required)" SecCore
  SectionIn RO
  SetOutPath "$INSTDIR"

  ; Stop any running instance before replacing binaries
  nsExec::ExecToLog 'taskkill /F /IM bitlumen.exe'
  Pop $0

  File "${DIST_DIR}\bitlumen.exe"
  File "${DIST_DIR}\ffmpeg.exe"
  File "${DIST_DIR}\ffprobe.exe"
  File "${DIST_DIR}\av*.dll"
  File "${DIST_DIR}\swresample*.dll"

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Start Menu shortcuts
  CreateDirectory "$SMPROGRAMS\BitLumen"
  CreateShortcut "$SMPROGRAMS\BitLumen\BitLumen.lnk" "$INSTDIR\bitlumen.exe" "" "$INSTDIR\bitlumen.exe" 0
  CreateShortcut "$SMPROGRAMS\BitLumen\Uninstall BitLumen.lnk" "$INSTDIR\Uninstall.exe"

  ; Installed Apps registration (machine-wide under HKLM to match $PROGRAMFILES64)
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "DisplayName" "BitLumen"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "Publisher" "BitLumen"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "DisplayIcon" "$INSTDIR\bitlumen.exe"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen" "NoRepair" 1

  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="BitLumen"'
  Pop $0
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="BitLumen" dir=in action=allow program="$INSTDIR\bitlumen.exe" enable=yes profile=private,domain'
  Pop $0
SectionEnd

Section "Desktop Shortcut" SecDesktop
  CreateShortcut "$DESKTOP\BitLumen.lnk" "$INSTDIR\bitlumen.exe" "" "$INSTDIR\bitlumen.exe" 0
SectionEnd

Section "Start with Windows" SecAutostart
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "BitLumen" '"$INSTDIR\bitlumen.exe"'
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} "BitLumen media server and bundled FFmpeg tools."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "Create a BitLumen shortcut on your Desktop."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecAutostart} "Automatically start BitLumen in the system tray when you sign in."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  nsExec::ExecToLog 'taskkill /F /IM bitlumen.exe'
  Pop $0

  UserInfo::GetAccountType
  Pop $0
  ${If} $0 != "Admin"
    MessageBox MB_OK|MB_ICONSTOP "Administrator privileges are required to uninstall BitLumen."
    Abort
  ${EndIf}
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="BitLumen"'
  Pop $0

  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "BitLumen"
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\BitLumen"

  Delete "$DESKTOP\BitLumen.lnk"
  Delete "$SMPROGRAMS\BitLumen\BitLumen.lnk"
  Delete "$SMPROGRAMS\BitLumen\Uninstall BitLumen.lnk"
  RMDir "$SMPROGRAMS\BitLumen"

  Delete "$INSTDIR\bitlumen.exe"
  Delete "$INSTDIR\ffmpeg.exe"
  Delete "$INSTDIR\ffprobe.exe"
  Delete "$INSTDIR\av*.dll"
  Delete "$INSTDIR\swresample*.dll"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd

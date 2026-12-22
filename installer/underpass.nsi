; Underpass installer (C-1).
;
; Installs for the current user only and never asks for elevation (C-6):
; the program goes under %LOCALAPPDATA%\Programs and every registry entry
; under HKCU. The session (database and logs) lives in %LOCALAPPDATA%\Underpass
; and is left alone by an install or an upgrade.
;
; build-release.ps1 runs this once the portable folder is staged. By hand:
;
;   makensis /DVERSION=2026.12.19.637 ^
;            /DSOURCE_DIR=dist\underpass-2026.12.19.637-x86_64-pc-windows-msvc ^
;            /DOUT_FILE=dist\underpass-2026.12.19.637-setup.exe ^
;            installer\underpass.nsi
;
; VERSION must be the executable's four-part version. Relative paths are taken
; from the folder makensis is started in.

Unicode true
ManifestDPIAware true
SetCompressor /SOLID lzma
RequestExecutionLevel user

!ifndef VERSION
  !error "Pass the version: /DVERSION=YYYY.M.D.HHMM"
!endif
!ifndef SOURCE_DIR
  !error "Pass the staged release folder: /DSOURCE_DIR=<folder with underpass.exe>"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "underpass-${VERSION}-setup.exe"
!endif

!define APP_NAME      "Underpass"
!define APP_EXE       "underpass.exe"
!define APP_KEY       "Software\${APP_NAME}"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
!define RUN_KEY       "Software\Microsoft\Windows\CurrentVersion\Run"
!define APPROVED_KEY  "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
!define TORRENT_CLASS "Underpass.torrent"
!define CLASSES       "Software\Classes"
!define APP_ICON      "${__FILEDIR__}\..\res\Underpass.ico"

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
; An upgrade goes where the last install went.
InstallDirRegKey HKCU "${APP_KEY}" "InstallDir"
ShowInstDetails nevershow
ShowUninstDetails nevershow

VIProductVersion "${VERSION}"
VIFileVersion "${VERSION}"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

!include "MUI2.nsh"
!include "FileFunc.nsh"

!define MUI_ICON   "${APP_ICON}"
!define MUI_UNICON "${APP_ICON}"
!define MUI_ABORTWARNING
!define MUI_COMPONENTSPAGE_NODESC
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Start ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

; Wait until the installed executable can be replaced or removed. Underpass
; keeps running in the notification area when its window is closed, so the
; user is told where to exit it. A silent run cannot ask, so it gives up.
!macro WaitUntilClosed
  ${Do}
    ${IfNot} ${FileExists} "$INSTDIR\${APP_EXE}"
      ${Break}
    ${EndIf}
    ClearErrors
    FileOpen $0 "$INSTDIR\${APP_EXE}" a
    ${IfNot} ${Errors}
      FileClose $0
      ${Break}
    ${EndIf}
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION \
      "${APP_NAME} is running.$\r$\n$\r$\nExit it from its icon in the notification area, then choose Retry." \
      /SD IDCANCEL IDRETRY +2
    Abort "${APP_NAME} is still running."
  ${Loop}
!macroend

; Tell Explorer that file associations changed.
!macro RefreshAssociations
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
!macroend

Section "${APP_NAME}" SecProgram
  SectionIn RO
  !insertmacro WaitUntilClosed

  SetOutPath "$INSTDIR"
  File "${SOURCE_DIR}\${APP_EXE}"
  File /nonfatal "${SOURCE_DIR}\THIRD-PARTY-LICENSES.txt"
  File /nonfatal "${SOURCE_DIR}\LICENSE*"
  File /nonfatal "${SOURCE_DIR}\README.md"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  WriteRegStr HKCU "${APP_KEY}" "InstallDir" "$INSTDIR"

  ; The entry under Settings > Apps > Installed apps.
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "Start Menu shortcut" SecStartMenu
  CreateShortcut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}"
SectionEnd

Section /o "Desktop shortcut" SecDesktop
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}"
SectionEnd

Section "Open .torrent files with ${APP_NAME}" SecTorrent
  WriteRegStr HKCU "${CLASSES}\${TORRENT_CLASS}" "" "Torrent file"
  WriteRegStr HKCU "${CLASSES}\${TORRENT_CLASS}\DefaultIcon" "" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "${CLASSES}\${TORRENT_CLASS}\shell\open\command" "" '"$INSTDIR\${APP_EXE}" "%1"'
  WriteRegStr HKCU "${CLASSES}\.torrent\OpenWithProgids" "${TORRENT_CLASS}" ""
  ; Keep whatever handled .torrent before, so the uninstaller can restore it.
  ReadRegStr $0 HKCU "${CLASSES}\.torrent" ""
  ${If} $0 != "${TORRENT_CLASS}"
    WriteRegStr HKCU "${APP_KEY}" "PreviousTorrentClass" "$0"
    WriteRegStr HKCU "${CLASSES}\.torrent" "" "${TORRENT_CLASS}"
  ${EndIf}
  !insertmacro RefreshAssociations
SectionEnd

Section "Open magnet links with ${APP_NAME}" SecMagnet
  WriteRegStr HKCU "${CLASSES}\magnet" "" "URL:Magnet link"
  WriteRegStr HKCU "${CLASSES}\magnet" "URL Protocol" ""
  WriteRegStr HKCU "${CLASSES}\magnet\DefaultIcon" "" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "${CLASSES}\magnet\shell\open\command" "" '"$INSTDIR\${APP_EXE}" "%1"'
  !insertmacro RefreshAssociations
SectionEnd

Function un.onInit
  ; The uninstaller removes only what an install put in this folder.
  ${IfNot} ${FileExists} "$INSTDIR\${APP_EXE}"
    MessageBox MB_OK|MB_ICONSTOP "${APP_NAME} is not installed in $INSTDIR." /SD IDOK
    Abort
  ${EndIf}
FunctionEnd

Section "Uninstall"
  !insertmacro WaitUntilClosed

  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\THIRD-PARTY-LICENSES.txt"
  Delete "$INSTDIR\LICENSE*"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\uninstall.exe"
  ; Not recursive: anything the user put in the folder stays.
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${APP_NAME}.lnk"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  ; .torrent files: hand the extension back if it is still ours.
  ReadRegStr $0 HKCU "${CLASSES}\.torrent" ""
  ${If} $0 == "${TORRENT_CLASS}"
    ReadRegStr $1 HKCU "${APP_KEY}" "PreviousTorrentClass"
    ${If} $1 == ""
      DeleteRegValue HKCU "${CLASSES}\.torrent" ""
    ${Else}
      WriteRegStr HKCU "${CLASSES}\.torrent" "" "$1"
    ${EndIf}
  ${EndIf}
  DeleteRegValue HKCU "${CLASSES}\.torrent\OpenWithProgids" "${TORRENT_CLASS}"
  DeleteRegKey /ifempty HKCU "${CLASSES}\.torrent\OpenWithProgids"
  DeleteRegKey /ifempty HKCU "${CLASSES}\.torrent"
  DeleteRegKey HKCU "${CLASSES}\${TORRENT_CLASS}"

  ; Magnet links: remove the handler only if it still points at this install.
  ReadRegStr $0 HKCU "${CLASSES}\magnet\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\${APP_EXE}" "%1"'
    DeleteRegKey HKCU "${CLASSES}\magnet"
  ${EndIf}
  !insertmacro RefreshAssociations

  ; Starting with Windows: remove the entry only if it starts this install.
  ReadRegStr $0 HKCU "${RUN_KEY}" "${APP_NAME}"
  ${If} $0 == '"$INSTDIR\${APP_EXE}"'
  ${OrIf} $0 == '"$INSTDIR\${APP_EXE}" --tray'
    DeleteRegValue HKCU "${RUN_KEY}" "${APP_NAME}"
    DeleteRegValue HKCU "${APPROVED_KEY}" "${APP_NAME}"
  ${EndIf}

  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  DeleteRegKey HKCU "${APP_KEY}"

  ; The session is the user's data: kept unless they say otherwise, and
  ; always kept by a silent uninstall. Downloaded files are never touched.
  ${If} ${FileExists} "$LOCALAPPDATA\${APP_NAME}\*.*"
    MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 \
      "Also delete your ${APP_NAME} session: the torrent list, settings and logs?$\r$\n$\r$\nYour downloaded files are not deleted either way." \
      /SD IDNO IDNO +2
    RMDir /r "$LOCALAPPDATA\${APP_NAME}"
  ${EndIf}
SectionEnd

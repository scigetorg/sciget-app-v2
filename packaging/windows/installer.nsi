; Sciget App v2 Windows NSIS Installer
; Installs side-by-side with Electron sciget-app (AppUserModelID: org.sciget.desktop,
; registered at runtime via rune-notify Identity("org.sciget.desktop", "Sciget")).

!include "MUI2.nsh"

!ifndef VERSION
  !define VERSION "0.1.0-alpha.1"
!endif
!ifndef APP_BIN
  !define APP_BIN "target\release\sciget-app-v2.exe"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "dist\Sciget-Setup-${VERSION}-x64.exe"
!endif

Name "Sciget ${VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Sciget"
RequestExecutionLevel user
Unicode True

!ifdef ICON_FILE
  !define MUI_ICON "${ICON_FILE}"
  !define MUI_UNICON "${ICON_FILE}"
!endif

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "Sciget Desktop" SecMain
  ; Refuse to overwrite binaries while a running Sciget instance holds file handles.
  ClearErrors
  IfFileExists "$INSTDIR\sciget-app-v2.exe" 0 +5
    FileOpen $0 "$INSTDIR\sciget-app-v2.exe" a
    IfErrors 0 +3
      MessageBox MB_OK|MB_ICONEXCLAMATION "Sciget is currently running. Please stop any active session and quit Sciget before upgrading."
      Abort
    FileClose $0

  SetOutPath "$INSTDIR"
  File "/oname=sciget-app-v2.exe" "${APP_BIN}"
!ifdef ICON_FILE
  File "/oname=sciget.ico" "${ICON_FILE}"
!endif
!ifdef NDAPPX_BIN
  File "/oname=NeurodeskAppX.exe" "${NDAPPX_BIN}"
!endif

  CreateDirectory "$SMPROGRAMS\Sciget"
!ifdef ICON_FILE
  CreateShortcut "$SMPROGRAMS\Sciget\Sciget.lnk" "$INSTDIR\sciget-app-v2.exe" "" "$INSTDIR\sciget.ico" 0
!else
  CreateShortcut "$SMPROGRAMS\Sciget\Sciget.lnk" "$INSTDIR\sciget-app-v2.exe"
!endif
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\org.sciget.desktop" "DisplayName" "Sciget"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\org.sciget.desktop" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\org.sciget.desktop" "Publisher" "SciGet"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\org.sciget.desktop" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\org.sciget.desktop" "UninstallString" '"$INSTDIR\Uninstall.exe"'
!ifdef ICON_FILE
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\org.sciget.desktop" "DisplayIcon" "$INSTDIR\sciget.ico"
!endif
SectionEnd

Section "Uninstall"
  ; Ensure Sciget is not holding an open file handle before removing binaries.
  ClearErrors
  IfFileExists "$INSTDIR\sciget-app-v2.exe" 0 +5
    FileOpen $0 "$INSTDIR\sciget-app-v2.exe" a
    IfErrors 0 +3
      MessageBox MB_OK|MB_ICONEXCLAMATION "Sciget is currently running. Please stop any active session and quit Sciget before uninstalling."
      Abort
    FileClose $0

  Delete "$SMPROGRAMS\Sciget\Sciget.lnk"
  RMDir "$SMPROGRAMS\Sciget"
  Delete "$INSTDIR\sciget-app-v2.exe"
  Delete "$INSTDIR\sciget.ico"
  Delete "$INSTDIR\NeurodeskAppX.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\org.sciget.desktop"
SectionEnd

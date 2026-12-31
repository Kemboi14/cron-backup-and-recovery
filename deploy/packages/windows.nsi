; The setup program for Windows. Build:
;   makensis -DVERSION=0.12.0 -DFILES=folder-with-the-programs -DOUT=cbr-setup.exe windows.nsi
; With -DTRIAL it installs into a temporary folder, without a service and without administrator.
Unicode true
SetCompressor /SOLID lzma
!include MUI2.nsh
!include nsDialogs.nsh
!include LogicLib.nsh
!include x64.nsh

!define NAME "Cron Backup and Recovery"
!define KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\cbr"
Name "${NAME}"
OutFile "${OUT}"
!ifdef TRIAL
  RequestExecutionLevel user
  InstallDir "$TEMP\cbr-trial"
!else
  RequestExecutionLevel admin
  InstallDir "$PROGRAMFILES64\cbr"
!endif
BrandingText "${NAME} ${VERSION}"
VIProductVersion "${VERSION}.0"
VIAddVersionKey ProductName "${NAME}"
VIAddVersionKey FileDescription "Setup of ${NAME}"
VIAddVersionKey FileVersion "${VERSION}"
VIAddVersionKey LegalCopyright "Apache-2.0"

!define MUI_ICON "..\..\desktop\icons\cbr.ico"
!define MUI_UNICON "..\..\desktop\icons\cbr.ico"
!define MUI_WELCOMEPAGE_TITLE "Install ${NAME}"
!define MUI_WELCOMEPAGE_TEXT "This installs the backup service, which starts with Windows, and the app to manage it.$\r$\n$\r$\nIf an older version is installed, it is replaced. Your settings and backups stay. A backup that is running now is stopped and starts again at its next time."
!insertmacro MUI_PAGE_WELCOME
Page custom AccountPage AccountDone
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_TEXT "Open ${NAME}"
!define MUI_FINISHPAGE_RUN_FUNCTION OpenApp
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE English

Var PasswordBox
Var RevealBox
Var Hidden
Var Password

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "This program needs 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
  SetShellVarContext all
FunctionEnd

; Only the first time: afterwards people are managed in the app.
Function AccountPage
  !ifndef TRIAL
    ${If} ${FileExists} "$APPDATA\cbr\state\users.json"
      Abort
    ${EndIf}
  !endif
  !insertmacro MUI_HEADER_TEXT "Set a password" "You need it to open the app. It is not your Windows password."
  nsDialogs::Create 1018
  Pop $0
  ${NSD_CreateLabel} 0 0 100% 11u "Password, at least 10 characters"
  Pop $0
  ${NSD_CreatePassword} 0 12u 70% 13u "$Password"
  Pop $PasswordBox
  ; The dot that Windows shows instead of letters.
  SendMessage $PasswordBox ${EM_GETPASSWORDCHAR} 0 0 $Hidden
  ${NSD_CreateCheckbox} 0 30u 70% 12u "Show password"
  Pop $RevealBox
  ${NSD_OnClick} $RevealBox RevealPassword
  ${NSD_CreateLabel} 0 56u 100% 33u "It protects your backups and their settings. If you share this computer, you can add other people in the app under Setup."
  Pop $0
  ${NSD_SetFocus} $PasswordBox
  nsDialogs::Show
FunctionEnd

Function RevealPassword
  Pop $0
  ${NSD_GetState} $RevealBox $0
  ${If} $0 == ${BST_CHECKED}
    SendMessage $PasswordBox ${EM_SETPASSWORDCHAR} 0 0
  ${Else}
    SendMessage $PasswordBox ${EM_SETPASSWORDCHAR} $Hidden 0
  ${EndIf}
  System::Call 'user32::InvalidateRect(p $PasswordBox, p 0, i 1)'
FunctionEnd

Function AccountDone
  ${NSD_GetText} $PasswordBox $Password
  StrLen $0 $Password
  ${If} $0 < 10
    MessageBox MB_ICONEXCLAMATION "The password needs at least 10 characters."
    Abort
  ${EndIf}
FunctionEnd

Function OpenApp
  ; Through Explorer, so that the app does not run as administrator.
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\cbr-desktop.exe"'
FunctionEnd

!macro Script ARGS
  ${DisableX64FSRedirection}
  nsExec::ExecToLog '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File ${ARGS}'
  Pop $0
  ${EnableX64FSRedirection}
!macroend

Section "Install"
  SetShellVarContext all
  !ifndef TRIAL
    InitPluginsDir
    File "/oname=$PLUGINSDIR\service.ps1" "..\install-windows.ps1"
    DetailPrint "Stopping an older version"
    nsExec::Exec 'taskkill /F /IM cbr-desktop.exe'
    Pop $0
    !insertmacro Script '"$PLUGINSDIR\service.ps1" -Stop'
  !endif
  SetOutPath $INSTDIR
  File /r "${FILES}\*.*"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  !ifndef TRIAL
    DetailPrint "Starting the service"
    ; In the environment and not in the command, which others could see. Set by whoever runs this
    ; silently, or by the page above.
    ${If} $Password != ""
      Push $Password
      System::Call 'kernel32::SetEnvironmentVariable(t "CBR_NEW_PASSWORD", t s)'
    ${EndIf}
    !insertmacro Script '"$INSTDIR\install-windows.ps1" -Cbr "$INSTDIR\cbr.exe"'
    System::Call 'kernel32::SetEnvironmentVariable(t "CBR_NEW_PASSWORD", i 0)'
    ${If} $0 == 3
      MessageBox MB_ICONEXCLAMATION "cbr is installed, but did not accept the password: it must not contain the word admin or be too easy to guess. The app asks for another one." /SD IDOK
    ${ElseIf} $0 != 0
      MessageBox MB_ICONSTOP "The service could not be installed. The details are in the window behind this message." /SD IDOK
      SetErrorLevel 2
      Abort
    ${EndIf}

    CreateShortcut "$SMPROGRAMS\${NAME}.lnk" "$INSTDIR\cbr-desktop.exe"
    CreateShortcut "$DESKTOP\${NAME}.lnk" "$INSTDIR\cbr-desktop.exe"
    WriteRegStr HKLM "${KEY}" "DisplayName" "${NAME}"
    WriteRegStr HKLM "${KEY}" "DisplayVersion" "${VERSION}"
    WriteRegStr HKLM "${KEY}" "DisplayIcon" "$INSTDIR\cbr-desktop.exe"
    WriteRegStr HKLM "${KEY}" "Publisher" "cbr"
    WriteRegStr HKLM "${KEY}" "InstallLocation" "$INSTDIR"
    WriteRegStr HKLM "${KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr HKLM "${KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
    WriteRegDWORD HKLM "${KEY}" "NoModify" 1
    WriteRegDWORD HKLM "${KEY}" "NoRepair" 1

    ; Windows 11 and an updated Windows 10 have it.
    ReadRegStr $1 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
    ${If} $1 == ""
      MessageBox MB_YESNO|MB_ICONQUESTION "The app needs the free WebView2 Runtime from Microsoft, which this computer does not have. Download and install it now?$\r$\n$\r$\nBackups work without it." /SD IDNO IDNO skip
      DetailPrint "Installing the WebView2 Runtime"
      !insertmacro Script '"$INSTDIR\install-windows.ps1" -WebView'
      ${If} $0 != 0
        MessageBox MB_ICONEXCLAMATION "That did not work. Get the WebView2 Runtime from Microsoft yourself: the page opens now. Until then, use the dashboard in a browser: http://127.0.0.1:8484"
        ExecShell open "https://developer.microsoft.com/microsoft-edge/webview2/"
      ${EndIf}
      skip:
    ${EndIf}
  !endif
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  !ifndef TRIAL
    nsExec::Exec 'taskkill /F /IM cbr-desktop.exe'
    Pop $0
    !insertmacro Script '"$INSTDIR\install-windows.ps1" -Uninstall'
    Delete "$SMPROGRAMS\${NAME}.lnk"
    Delete "$DESKTOP\${NAME}.lnk"
    DeleteRegKey HKLM "${KEY}"
  !endif
  ; Only what was installed: settings and history are in ProgramData and stay.
  Delete "$INSTDIR\cbr.exe"
  Delete "$INSTDIR\cbr-desktop.exe"
  Delete "$INSTDIR\WebView2Loader.dll"
  Delete "$INSTDIR\install-windows.ps1"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\EMERGENCY.md"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\cbr.toml"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd

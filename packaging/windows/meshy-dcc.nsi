; Meshy DCC Windows installer: a per-user install that needs no
; administrator rights. Build it with scripts/release/build_windows_installer.sh.
;
; It installs the Multi-Call meshy-dcc.exe and meshy-dcc-launcher.exe to
; %LOCALAPPDATA%\Programs\Meshy DCC, links the legacy meshy-dcc-server.exe
; name to the CLI, runs `meshy-dcc service install` (the meshy-dcc://
; link handler and the startup entry, both through the launcher so no console
; window opens, and immediate startup), adds the folder to the user PATH,
; a Start menu shortcut and an Add/Remove Programs entry. The uninstaller
; reverses each step and keeps the user's data in ~\.meshy-dcc.

Unicode true
ManifestDPIAware true
RequestExecutionLevel user
SetCompressor /SOLID lzma

!include "MUI2.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !error "Pass -DVERSION=<x.y.z>"
!endif
!ifndef VI_VERSION
  !error "Pass -DVI_VERSION=<x.y.z.0>"
!endif
!ifndef BIN_DIR
  !error "Pass -DBIN_DIR=<folder with meshy-dcc.exe and meshy-dcc-launcher.exe>"
!endif
!ifndef ICON
  !error "Pass -DICON=<path to meshy-dcc.ico>"
!endif
!ifndef LOGO_DIR
  !error "Pass -DLOGO_DIR=<folder with logo-100.bmp to logo-200.bmp>"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "meshy-dcc-installer-windows-x86_64.exe"
!endif

!define APP_NAME "Meshy DCC"
!define PUBLISHER "Meshy"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\MeshyDCC"
!define SHORTCUT "$SMPROGRAMS\Meshy DCC.lnk"

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\Meshy DCC"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
BrandingText "${APP_NAME} ${VERSION}"

VIProductVersion "${VI_VERSION}"
VIAddVersionKey /LANG=0 "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=0 "CompanyName" "${PUBLISHER}"
VIAddVersionKey /LANG=0 "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey /LANG=0 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=0 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=0 "LegalCopyright" "Meshy"

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_ABORTWARNING
; The finish page's left side: ShowLogo puts the logo for the display's scale here.
!define MUI_WELCOMEFINISHPAGE_BITMAP "${LOGO_DIR}\logo-100.bmp"
!define LOGO_BACKGROUND "0E0E0E"
; Most people come from the website and go back to it: opening the window is
; offered, not chosen, so it does not cover that page.
!define MUI_FINISHPAGE_TITLE "$FinishTitle"
!define MUI_FINISHPAGE_TEXT "$FinishText"
!define MUI_FINISHPAGE_TEXT_LARGE
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_NOTCHECKED
!define MUI_FINISHPAGE_RUN_TEXT "$(OpenApp)"
!define MUI_FINISHPAGE_RUN_FUNCTION OpenMeshyDcc

Var FinishTitle
Var FinishText

; No welcome page: opening the installer installs.
!insertmacro MUI_PAGE_INSTFILES
!define MUI_PAGE_CUSTOMFUNCTION_SHOW ArrangeFinishPage
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

; The first language is the fallback; the user's Windows language picks the other.
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

; The system's own fonts; NSIS takes SimSun for Chinese.
SetFont /LANG=${LANG_ENGLISH} "Segoe UI" 9
SetFont /LANG=${LANG_SIMPCHINESE} "Microsoft YaHei UI" 9

LangString OpenApp ${LANG_ENGLISH} "Open Meshy DCC"
LangString OpenApp ${LANG_SIMPCHINESE} "打开 Meshy DCC"
LangString InstalledTitle ${LANG_ENGLISH} "Meshy DCC is installed"
LangString InstalledTitle ${LANG_SIMPCHINESE} "Meshy DCC 已安装好"
LangString Installed ${LANG_ENGLISH} "Return to the web page to continue sending.$\r$\n$\r$\nYou can also open Meshy DCC from the Start menu."
LangString Installed ${LANG_SIMPCHINESE} "回到网页即可继续发送。$\r$\n$\r$\n也可以随时从开始菜单打开 Meshy DCC。"
LangString LinkFailed ${LANG_ENGLISH} "Could not create the meshy-dcc-server.exe hard link in the install folder."
LangString LinkFailed ${LANG_SIMPCHINESE} "无法在安装目录中创建 meshy-dcc-server.exe 硬链接。"
LangString ServiceFailedTitle ${LANG_ENGLISH} "One step left to finish setup"
LangString ServiceFailedTitle ${LANG_SIMPCHINESE} "还差一步：设置后台服务"
LangString ServiceFailed ${LANG_ENGLISH} "Meshy DCC is installed, but its background service and meshy-dcc:// links could not be set up.$\r$\n$\r$\nOpen a new terminal and run:$\r$\nmeshy-dcc service install"
LangString ServiceFailed ${LANG_SIMPCHINESE} "Meshy DCC 已安装，但后台服务和 meshy-dcc:// 链接未设置成功。$\r$\n$\r$\n请打开新的终端运行：$\r$\nmeshy-dcc service install"

; A file in use (an earlier gateway still running) cannot be overwritten, but
; it can be renamed; the renamed copy is removed by the next install or the
; uninstaller.
!macro ClearBinary NAME
  Delete "$INSTDIR\${NAME}.old"
  ClearErrors
  Delete "$INSTDIR\${NAME}"
  ${If} ${Errors}
    Rename "$INSTDIR\${NAME}" "$INSTDIR\${NAME}.old"
  ${EndIf}
!macroend

!macro InstallBinary NAME
  !insertmacro ClearBinary "${NAME}"
  ; A backslash: makensis on Windows splits File paths only at "\" (it reads
  ; "dir/name" as a file name), and makensis elsewhere converts "\" to "/".
  File "${BIN_DIR}\${NAME}"
!macroend

!macro RemoveBinary NAME
  Delete "$INSTDIR\${NAME}"
  Delete "$INSTDIR\${NAME}.old"
!macroend

LangString OlderCopy ${LANG_ENGLISH} "Meshy DCC is installed. Some files in ~\.local\bin could not be verified or removed. Close any old Meshy DCC processes, run setup again and check which copy your terminal uses in PowerShell:$\r$\n& $\"$INSTDIR\meshy-dcc.exe$\" doctor"
LangString OlderCopy ${LANG_SIMPCHINESE} "Meshy DCC 已安装。无法确认或移除 ~\.local\bin 中的部分文件。请关闭旧版 Meshy DCC 进程，重新运行安装包，再在 PowerShell 中检查终端使用的版本：$\r$\n& $\"$INSTDIR\meshy-dcc.exe$\" doctor"
LangString PathFailed ${LANG_ENGLISH} "Could not update your PATH. Check the entry for $INSTDIR and restart your terminal and agents."
LangString PathFailed ${LANG_SIMPCHINESE} "无法更新用户 PATH。请检查 $INSTDIR 这一项，并重启终端和智能体。"

!macro EditUserPath ACTION
  InitPluginsDir
  File "/oname=$PLUGINSDIR\install-path.ps1" "${LOGO_DIR}\install-path.ps1"
  !if "${ACTION}" == "add"
    File "/oname=$PLUGINSDIR\legacy-releases.json" "${LOGO_DIR}\..\legacy-releases.json"
  !endif
  System::Call 'Kernel32::SetEnvironmentVariable(t "MESHY_DCC_INSTDIR", t "$INSTDIR")'
  nsExec::ExecToLog '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\install-path.ps1" -Action ${ACTION} $1'
  Pop $0
  ${If} $0 == 2
    MessageBox MB_ICONEXCLAMATION|MB_OK "$(OlderCopy)" /SD IDOK
  ${ElseIf} $0 != 0
    MessageBox MB_ICONEXCLAMATION|MB_OK "$(PathFailed)" /SD IDOK
  ${EndIf}
  SendMessage ${HWND_BROADCAST} ${WM_SETTINGCHANGE} 0 "STR:Environment" /TIMEOUT=2000
!macroend

!macro ExtractLogo SCALE
  File "/oname=$PLUGINSDIR\logo.bmp" "${LOGO_DIR}\logo-${SCALE}.bmp"
!macroend

Function ArrangeFinishPage
  Call ShowLogo
  Call CloseTitleGap
FunctionEnd

; Centers the logo, drawn for the display's scale (96 DPI is 100%), on the left
; side. MUI would stretch one bitmap over it, which blurs.
Function ShowLogo
  System::Call 'user32::GetDC(p 0) p.r1'
  System::Call 'gdi32::GetDeviceCaps(p r1, i 88) i.r0' ; LOGPIXELSX
  System::Call 'user32::ReleaseDC(p 0, p r1)'
  ${If} $0 >= 192
    !insertmacro ExtractLogo 200
  ${ElseIf} $0 >= 144
    !insertmacro ExtractLogo 150
  ${ElseIf} $0 >= 120
    !insertmacro ExtractLogo 125
  ${Else}
    !insertmacro ExtractLogo 100
  ${EndIf}
  SetCtlColors $mui.FinishPage.Image "" "${LOGO_BACKGROUND}"
  ${NSD_AddStyle} $mui.FinishPage.Image ${SS_CENTERIMAGE}
  ${NSD_FreeImage} $mui.FinishPage.Image.Bitmap
  ${NSD_SetImage} $mui.FinishPage.Image "$PLUGINSDIR\logo.bmp" $mui.FinishPage.Image.Bitmap
FunctionEnd

; Moves CONTROL of the finish page up by $1 pixels.
!macro MoveUp CONTROL
  System::Call '*(i, i, i, i) p.r2'
  System::Call 'user32::GetWindowRect(p ${CONTROL}, p r2)'
  System::Call 'user32::MapWindowPoints(p 0, p $mui.FinishPage, p r2, i 2)'
  System::Call '*$2(i.r3, i.r4)'
  System::Free $2
  IntOp $4 $4 - $1
  System::Call 'user32::SetWindowPos(p ${CONTROL}, p 0, i r3, i r4, i 0, i 0, i 0x15)' ; keeps size and order
!macroend

; MUI leaves room for a title of two lines; these have one.
Function CloseTitleGap
  System::Call '*(i, i, i, i) p.r2'
  System::Call 'user32::GetClientRect(p $mui.FinishPage.Title, p r2)'
  System::Call '*$2(i, i, i.r3, i.r1)'
  System::Free $2
  IntOp $1 $1 / 2
  System::Call 'user32::SetWindowPos(p $mui.FinishPage.Title, p 0, i 0, i 0, i r3, i r1, i 0x16)' ; keeps place and order
  !insertmacro MoveUp $mui.FinishPage.Text
  !insertmacro MoveUp $mui.FinishPage.Run
FunctionEnd

Function OpenMeshyDcc
  Exec '"$INSTDIR\meshy-dcc-launcher.exe" ui'
FunctionEnd

Section "Install"
  SetShellVarContext current
  SetOutPath "$INSTDIR"

  ; Stop a gateway an earlier install started, so its files can be replaced.
  ${If} ${FileExists} "$INSTDIR\meshy-dcc.exe"
    nsExec::Exec '"$INSTDIR\meshy-dcc.exe" gateway stop'
    Pop $0
  ${EndIf}

  !insertmacro ClearBinary "meshy-dcc-server.exe"
  !insertmacro InstallBinary "meshy-dcc.exe"
  ; Sidecar callers use this executable name. No second payload is needed.
  System::Call 'Kernel32::CreateHardLinkW(w "$INSTDIR\meshy-dcc-server.exe", w "$INSTDIR\meshy-dcc.exe", p 0) i.r0'
  ${If} $0 == 0
    SetErrorLevel 1
    Abort "$(LinkFailed)"
  ${EndIf}
  !insertmacro InstallBinary "meshy-dcc-launcher.exe"
  File "/oname=meshy-dcc.ico" "${ICON}"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  StrCpy $FinishTitle "$(InstalledTitle)"
  StrCpy $FinishText "$(Installed)"
  DetailPrint "Registering meshy-dcc:// links and the background service"
  nsExec::ExecToLog '"$INSTDIR\meshy-dcc.exe" --output human service install'
  Pop $0
  StrCpy $1 "-Version ${VERSION}"
  ${If} $0 != 0
    ; Keep the old files if service registration or startup failed.
    StrCpy $1 ""
    StrCpy $FinishTitle "$(ServiceFailedTitle)"
    StrCpy $FinishText "$(ServiceFailed)"
    MessageBox MB_ICONEXCLAMATION|MB_OK "$(ServiceFailed)" /SD IDOK
  ${EndIf}

  DetailPrint "Adding $INSTDIR to the user PATH"
  !insertmacro EditUserPath "add"

  CreateShortCut "${SHORTCUT}" "$INSTDIR\meshy-dcc-launcher.exe" "ui" "$INSTDIR\meshy-dcc.ico" 0

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "URLInfoAbout" "https://www.meshy.ai"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\meshy-dcc.ico"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1

SectionEnd

Section "Uninstall"
  SetShellVarContext current

  nsExec::Exec '"$INSTDIR\meshy-dcc.exe" gateway stop'
  Pop $0
  nsExec::ExecToLog '"$INSTDIR\meshy-dcc.exe" --output human service uninstall'
  Pop $0
  StrCpy $1 ""
  !insertmacro EditUserPath "remove"

  Delete "${SHORTCUT}"
  !insertmacro RemoveBinary "meshy-dcc-launcher.exe"
  !insertmacro RemoveBinary "meshy-dcc.exe"
  !insertmacro RemoveBinary "meshy-dcc-server.exe"
  Delete "$INSTDIR\meshy-dcc.ico"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd

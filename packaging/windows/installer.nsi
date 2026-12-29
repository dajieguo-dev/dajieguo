; 大结果 · Dajieguo 的 Windows 安装程序（NSIS 3）。
;
; 由 scripts/windows/package.sh 编译，版本号和输入输出路径用 -D 传进来：
;   makensis -DVERSION=0.10.0 -DSOURCE=<放着 dajieguo.exe、djg.exe、licenses.html 的目录> \
;            -DOUTFILE=<输出的 setup.exe> -DICON=<icon.ico> installer.nsi
;
; 装给当前用户（不需要管理员权限）：%LOCALAPPDATA%\Programs\Dajieguo，开始菜单里一个快捷方式，
; 在「设置 → 应用」里能卸载。安装程序的界面语言跟系统走（十种语言，没有的退回英文）。
; 用户的会话和设置在 ~\.dajieguo 里，卸载时不动它。静默安装：setup.exe /S [/D=安装目录]。

Unicode true
SetCompressor /SOLID lzma
RequestExecutionLevel user
ManifestDPIAware true
SetOverwrite on

!define APP_KEY "Software\Dajieguo"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Dajieguo"
!define EXE "dajieguo.exe"

Name "Dajieguo 大结果"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\Dajieguo"
InstallDirRegKey HKCU "${APP_KEY}" "InstallDir"
BrandingText "Dajieguo ${VERSION}"

!ifndef VERSION_CORE
  !define VERSION_CORE "${VERSION}"
!endif

VIProductVersion "${VERSION_CORE}.0"
VIAddVersionKey "ProductName" "Dajieguo"
VIAddVersionKey "FileDescription" "Dajieguo 大结果 Setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "CompanyName" "Dajieguo"
VIAddVersionKey "LegalCopyright" "Copyright (C) xwzy (Dajieguo)"

!include "MUI2.nsh"
!include "WinVer.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE}"

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

; 第一个是系统语言不在列表里时的默认语言
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "TradChinese"
!insertmacro MUI_LANGUAGE "Japanese"
!insertmacro MUI_LANGUAGE "Korean"
!insertmacro MUI_LANGUAGE "Spanish"
!insertmacro MUI_LANGUAGE "French"
!insertmacro MUI_LANGUAGE "German"
!insertmacro MUI_LANGUAGE "PortugueseBR"
!insertmacro MUI_LANGUAGE "Russian"

; 开始菜单里的名字：中文叫大结果，其他语言叫 Dajieguo
LangString ShortcutName ${LANG_ENGLISH} "Dajieguo"
LangString ShortcutName ${LANG_SIMPCHINESE} "大结果"
LangString ShortcutName ${LANG_TRADCHINESE} "大結果"
LangString ShortcutName ${LANG_JAPANESE} "Dajieguo"
LangString ShortcutName ${LANG_KOREAN} "Dajieguo"
LangString ShortcutName ${LANG_SPANISH} "Dajieguo"
LangString ShortcutName ${LANG_FRENCH} "Dajieguo"
LangString ShortcutName ${LANG_GERMAN} "Dajieguo"
LangString ShortcutName ${LANG_PORTUGUESEBR} "Dajieguo"
LangString ShortcutName ${LANG_RUSSIAN} "Dajieguo"

LangString NeedWindows ${LANG_ENGLISH} "Dajieguo requires 64-bit Windows 10 or later."
LangString NeedWindows ${LANG_SIMPCHINESE} "大结果需要 64 位的 Windows 10 或更高版本。"
LangString NeedWindows ${LANG_TRADCHINESE} "大結果需要 64 位元的 Windows 10 或更新版本。"
LangString NeedWindows ${LANG_JAPANESE} "Dajieguo には 64 ビット版の Windows 10 以降が必要です。"
LangString NeedWindows ${LANG_KOREAN} "Dajieguo를 사용하려면 64비트 Windows 10 이상이 필요합니다."
LangString NeedWindows ${LANG_SPANISH} "Dajieguo requiere Windows 10 de 64 bits o posterior."
LangString NeedWindows ${LANG_FRENCH} "Dajieguo nécessite Windows 10 (64 bits) ou une version ultérieure."
LangString NeedWindows ${LANG_GERMAN} "Dajieguo benötigt 64-Bit-Windows 10 oder neuer."
LangString NeedWindows ${LANG_PORTUGUESEBR} "O Dajieguo requer o Windows 10 de 64 bits ou posterior."
LangString NeedWindows ${LANG_RUSSIAN} "Для Dajieguo требуется 64-разрядная Windows 10 или новее."

LangString CloseApp ${LANG_ENGLISH} "Dajieguo is still running. Please quit it, then click Retry."
LangString CloseApp ${LANG_SIMPCHINESE} "大结果还在运行。请先退出它，再点击“重试”。"
LangString CloseApp ${LANG_TRADCHINESE} "大結果仍在執行。請先結束它，再按「重試」。"
LangString CloseApp ${LANG_JAPANESE} "Dajieguo が実行中です。終了してから［再試行］をクリックしてください。"
LangString CloseApp ${LANG_KOREAN} "Dajieguo가 실행 중입니다. 종료한 후 [다시 시도]를 클릭하세요."
LangString CloseApp ${LANG_SPANISH} "Dajieguo sigue en ejecución. Ciérrelo y haga clic en Reintentar."
LangString CloseApp ${LANG_FRENCH} "Dajieguo est toujours en cours d’exécution. Quittez-le, puis cliquez sur Réessayer."
LangString CloseApp ${LANG_GERMAN} "Dajieguo läuft noch. Beenden Sie das Programm und klicken Sie dann auf Wiederholen."
LangString CloseApp ${LANG_PORTUGUESEBR} "O Dajieguo ainda está em execução. Feche-o e clique em Tentar novamente."
LangString CloseApp ${LANG_RUSSIAN} "Dajieguo ещё запущен. Закройте его и нажмите «Повтор»."

Function .onInit
  ${IfNot} ${AtLeastWin10}
  ${OrIfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "$(NeedWindows)"
    Abort
  ${EndIf}
FunctionEnd

Section "Install"
  SetOutPath "$INSTDIR"

  ; 旧版本还开着时 exe 被占用，覆盖不了：让用户先退出
  retry:
  ClearErrors
  Delete "$INSTDIR\${EXE}"
  Delete "$INSTDIR\djg.exe"
  IfErrors 0 +3
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(CloseApp)" /SD IDCANCEL IDRETRY retry
    Abort

  File "${SOURCE}\dajieguo.exe"
  File "${SOURCE}\djg.exe"
  File "${SOURCE}\licenses.html"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateShortCut "$SMPROGRAMS\$(ShortcutName).lnk" "$INSTDIR\${EXE}" "" "$INSTDIR\${EXE}" 0

  WriteRegStr HKCU "${APP_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "Dajieguo 大结果"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "Dajieguo"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${EXE}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "URLInfoAbout" "https://dajieguo.dev"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "Uninstall"
  ; 应用仍在运行时 exe 被占用，提示用户先退出再重试，避免留下残缺文件
  retry_uninstall:
  ClearErrors
  Delete "$INSTDIR\${EXE}"
  Delete "$INSTDIR\djg.exe"
  IfErrors 0 +3
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(CloseApp)" /SD IDCANCEL IDRETRY retry_uninstall
    Abort

  Delete "$INSTDIR\licenses.html"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  ; 快捷方式的名字随安装时的界面语言：三种名字都删
  Delete "$SMPROGRAMS\Dajieguo.lnk"
  Delete "$SMPROGRAMS\大结果.lnk"
  Delete "$SMPROGRAMS\大結果.lnk"

  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  DeleteRegKey HKCU "${APP_KEY}"
SectionEnd

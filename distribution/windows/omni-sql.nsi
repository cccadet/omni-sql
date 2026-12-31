; omni-sql installer for Windows (NSIS 3, Unicode).
;
; Per user, in %LOCALAPPDATA%\omni-sql: the same folder, uninstall key and
; Start menu shortcut as the previous (Tauri) app, so it replaces that app in
; place and an installed v0.28 updates to it. The previous app's updater and
; this app's (update.rs) run it as `setup.exe /P /UPDATE /R`:
;   /S       silent (NSIS)       /P  passive: progress only, no questions
;   /UPDATE  keep shortcuts as they are    /R  start omni-sql when done
;   /D=dir   install folder (NSIS; must be last)
; User data (omni-sql.db, the keyring, %LOCALAPPDATA%\dev.omnisql with the
; previous app's data that the first start imports) is never touched.
;
; Built by scripts/package-windows.ps1:
;   makensis /DVERSION=0.30.0 /DVERSION_NUMERIC=0.30.0.0 /DSTAGE=<dir> /DOUTFILE=<exe> omni-sql.nsi

Unicode true
ManifestDPIAware true
SetCompressor /SOLID lzma
RequestExecutionLevel user

!ifndef VERSION | VERSION_NUMERIC | STAGE | OUTFILE
  !error "Define VERSION, VERSION_NUMERIC, STAGE and OUTFILE"
!endif

!define PRODUCTNAME "omni-sql"
!define EXE "omni-sql.exe"
; As in the previous app and the WinGet manifests (AppsAndFeaturesEntries).
!define PUBLISHER "omnisql"
!define HOMEPAGE "https://github.com/cccadet/omni-sql"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCTNAME}"
; The previous app's installer kept its folder here (manufacturer "omnisql").
!define MANUPRODUCTKEY "Software\omnisql\${PRODUCTNAME}"

Name "${PRODUCTNAME}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\${PRODUCTNAME}"
BrandingText "${PRODUCTNAME} ${VERSION}"

VIProductVersion "${VERSION_NUMERIC}"
VIAddVersionKey /LANG=0 "ProductName" "${PRODUCTNAME}"
VIAddVersionKey /LANG=0 "FileDescription" "${PRODUCTNAME} installer"
VIAddVersionKey /LANG=0 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=0 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=0 "LegalCopyright" "MIT License"

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

Var PassiveMode
Var UpdateMode
Var RunAfter
Var Args

!define MUI_ICON "${STAGE}\omni-sql.ico"
!define MUI_UNICON "${STAGE}\omni-sql.ico"
!define MUI_ABORTWARNING

!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfQuiet
!insertmacro MUI_PAGE_WELCOME
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfQuiet
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfQuiet
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE}"
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "PortugueseBR"
!insertmacro MUI_LANGUAGE "SimpChinese"

Function SkipIfQuiet
  ${If} $PassiveMode = 1
  ${OrIf} $UpdateMode = 1
    Abort
  ${EndIf}
FunctionEnd

; Stops omni-sql and anything else running from $INSTDIR (the JDBC JVM, or
; the previous app's Node and Java runtimes). Waits a few seconds first: the
; app quits by itself right after starting an update.
!macro CloseRunning UN
Function ${UN}CloseRunning
  StrCpy $0 0
  ${Do}
    nsExec::ExecToStack `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "if (Get-Process | Where-Object { $$_.Path -and $$_.Path.StartsWith('$INSTDIR\', [StringComparison]::OrdinalIgnoreCase) -and $$_.Path -notlike '*\uninstall.exe' }) { exit 1 }"`
    Pop $1
    Pop $2
    ${If} $1 == 0
      Return
    ${EndIf}
    ${If} $0 = 0
    ${AndIf} $PassiveMode <> 1
    ${AndIf} $UpdateMode <> 1
      MessageBox MB_OKCANCEL|MB_ICONINFORMATION "omni-sql is running. Click OK to close it and continue." /SD IDOK IDOK close_confirmed
      Abort
      close_confirmed:
    ${EndIf}
    IntOp $0 $0 + 1
    ${If} $0 > 20
      ${Break}
    ${EndIf}
    Sleep 500
  ${Loop}
  nsExec::ExecToStack `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "Get-Process | Where-Object { $$_.Path -and $$_.Path.StartsWith('$INSTDIR\', [StringComparison]::OrdinalIgnoreCase) -and $$_.Path -notlike '*\uninstall.exe' } | Stop-Process -Force; Start-Sleep -Milliseconds 500"`
  Pop $1
  Pop $2
FunctionEnd
!macroend
!insertmacro CloseRunning ""
!insertmacro CloseRunning "un."

Function .onInit
  ${GetParameters} $Args
  ClearErrors
  ${GetOptions} $Args "/P" $0
  ${IfNot} ${Errors}
    StrCpy $PassiveMode 1
  ${EndIf}
  ClearErrors
  ${GetOptions} $Args "/UPDATE" $0
  ${IfNot} ${Errors}
    StrCpy $UpdateMode 1
  ${EndIf}
  ClearErrors
  ${GetOptions} $Args "/R" $0
  ${IfNot} ${Errors}
    StrCpy $RunAfter 1
  ${EndIf}
  ; An existing installation (this app's or the previous one's) keeps its
  ; folder, unless /D= says otherwise.
  ${If} $INSTDIR == "$LOCALAPPDATA\${PRODUCTNAME}"
    ReadRegStr $0 HKCU "${UNINSTKEY}" "UninstallString"
    ${If} $0 != ""
      StrCpy $0 $0 -1 1
      ${GetParent} $0 $0
      ${If} ${FileExists} "$0\*.*"
        StrCpy $INSTDIR $0
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "omni-sql" Main
  SectionIn RO
  Call CloseRunning
  SetOutPath "$INSTDIR"

  ; The previous app: its executable (app.exe), Tauri resources (Node, backend,
  ; JRE, sidecar) and its language seed. The new layout has none of them.
  Delete "$INSTDIR\app.exe"
  RMDir /r "$INSTDIR\resources"
  Delete "$INSTDIR\installer-language"
  ; A JRE of an earlier version must not keep stale files.
  RMDir /r "$INSTDIR\runtime"

  File "${STAGE}\${EXE}"
  File "${STAGE}\omni-sql-sidecar.jar"
  File "${STAGE}\LICENSE.txt"
  File "${STAGE}\THIRD-PARTY-LICENSES.txt"
  SetOutPath "$INSTDIR\runtime"
  File /r "${STAGE}\runtime\jre"
  SetOutPath "$INSTDIR"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  WriteRegStr HKCU "${MANUPRODUCTKEY}" "" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayName" "${PRODUCTNAME}"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayIcon" '"$INSTDIR\${EXE}"'
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTKEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${UNINSTKEY}" "InstallLocation" '"$INSTDIR"'
  WriteRegStr HKCU "${UNINSTKEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  ; WinGet reads this instead of adding /S to UninstallString.
  WriteRegStr HKCU "${UNINSTKEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegStr HKCU "${UNINSTKEY}" "MainBinaryName" "${EXE}"
  WriteRegStr HKCU "${UNINSTKEY}" "URLInfoAbout" "${HOMEPAGE}"
  WriteRegStr HKCU "${UNINSTKEY}" "HelpLink" "${HOMEPAGE}"
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKCU "${UNINSTKEY}" "EstimatedSize" $0

  ; Shortcuts: an update keeps what the user has (and repoints it here).
  CreateShortcut "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$INSTDIR\${EXE}"
  ${If} $UpdateMode <> 1
  ${OrIf} ${FileExists} "$DESKTOP\${PRODUCTNAME}.lnk"
    CreateShortcut "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${EXE}"
  ${EndIf}

  ${If} $PassiveMode = 1
  ${OrIf} $UpdateMode = 1
    SetAutoClose true
  ${EndIf}
SectionEnd

Function .onInstSuccess
  ${If} $RunAfter = 1
    Exec '"$INSTDIR\${EXE}"'
  ${EndIf}
FunctionEnd

Function un.onInit
  ${GetParameters} $Args
  ClearErrors
  ${GetOptions} $Args "/P" $0
  ${IfNot} ${Errors}
    StrCpy $PassiveMode 1
  ${EndIf}
FunctionEnd

Section "Uninstall"
  Call un.CloseRunning
  Delete "$INSTDIR\${EXE}"
  Delete "$INSTDIR\omni-sql-sidecar.jar"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\THIRD-PARTY-LICENSES.txt"
  RMDir /r "$INSTDIR\runtime"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\${PRODUCTNAME}.lnk"
  Delete "$DESKTOP\${PRODUCTNAME}.lnk"
  DeleteRegKey HKCU "${UNINSTKEY}"
  DeleteRegKey HKCU "${MANUPRODUCTKEY}"
  DeleteRegKey /ifempty HKCU "Software\omnisql"
  ${If} $PassiveMode = 1
    SetAutoClose true
  ${EndIf}
SectionEnd

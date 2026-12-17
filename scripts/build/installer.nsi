Unicode true
RequestExecutionLevel user
ManifestDPIAware true
SetCompressor lzma
Name "HLS Downloader"
OutFile "${WORK}\HLSDownloader.exe"
InstallDir "$LOCALAPPDATA\HLSDownloader"
InstallDirRegKey HKCU "Software\HLS Downloader\Native" "InstallDir"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "HLS Downloader"
VIAddVersionKey "UpgradeCode" "{1C80D5F7-A1EC-4BAE-A4A6-E010C5A3EE6B}"
VIAddVersionKey "InstallScope" "perUser"
VIAddVersionKey "FileDescription" "HLS Downloader 安装程序"
VIAddVersionKey "LegalCopyright" "HLS Downloader"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

!include MUI2.nsh
!include nsDialogs.nsh
!include x64.nsh
!include LogicLib.nsh
!include WordFunc.nsh
!include FileFunc.nsh
!include "${WORK}\payload.nsh"
!define ARP "Software\Microsoft\Windows\CurrentVersion\Uninstall\HLSDownloader"
!define Native "Software\HLS Downloader\Native"
!define Engine "$INSTDIR\app\resources\HLSDownloaderEngine.exe"
!define MUI_ICON "${ROOT}\assets\app-icon.ico"
!define MUI_UNICON "${ROOT}\assets\app-icon.ico"
!define MUI_ABORTWARNING
!define MUI_LICENSEPAGE_CHECKBOX
!insertmacro MUI_PAGE_LICENSE "${ROOT}\LICENSE"
!define MUI_DIRECTORYPAGE_TEXT_TOP "请选择 HLS Downloader 的安装位置。请勿选择旧版便携目录。下载文件的保存位置可在应用设置中更改。"
!define MUI_PAGE_CUSTOMFUNCTION_SHOW ShowDirectory
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE CheckDirectory
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\HLSDownloader.exe"
!insertmacro MUI_PAGE_FINISH
UninstPage custom un.ConfirmRemoval un.SaveRemovalChoice
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"

Var Previous
Var Stage
Var RemoveProfile
Var ProfileCheckbox
Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "需要 64 位 Windows。" /SD IDOK
    Abort
  ${EndIf}
  SetRegView 64
  ReadRegStr $Previous HKCU "${Native}" "InstallDir"
  ReadRegStr $0 HKCU "${ARP}" "DisplayVersion"
  ${If} $Previous != ""
  ${AndIf} $0 == ""
    MessageBox MB_ICONSTOP "请先在 Windows 的“已安装的应用”中卸载旧版 HLS Downloader。若有清除本机数据的选项，请取消勾选以保留任务和设置。" /SD IDOK
    Abort
  ${EndIf}
  ${If} $0 != ""
    ReadRegStr $2 HKCU "${ARP}" "InstallLocation"
    ${If} $Previous == ""
    ${OrIf} $Previous != $2
      MessageBox MB_ICONSTOP "原安装位置登记不一致，请先检查已安装的应用。" /SD IDOK
      Abort
    ${EndIf}
    ${VersionCompare} $0 "${VERSION}" $1
    ${If} $1 == 1
      MessageBox MB_ICONSTOP "已安装更高版本，不能降级。" /SD IDOK
      Abort
    ${EndIf}
  ${EndIf}
  InitPluginsDir
  File /oname=$PLUGINSDIR\HLSDownloaderPreflight.exe "${HELPER}"
FunctionEnd

Function ShowDirectory
  ${If} $Previous != ""
    ${NSD_SetText} $mui.DirectoryPage.Text "已检测到 HLS Downloader。将更新此目录中的程序文件，保留任务、设置和下载文件。无需先卸载。"
    EnableWindow $mui.DirectoryPage.Directory 0
    EnableWindow $mui.DirectoryPage.BrowseButton 0
  ${EndIf}
FunctionEnd

; 先逐层核对目录，再检查文件。不能把同名目录移入暂存区并递归删除。
!macro CheckPath Path ExpectedType
  StrCpy $1 "${Path}"
  System::Call 'kernel32::GetFileAttributesW(w r1) i .r0 ?e'
  Pop $2
  ${If} $0 == -1
    ${If} $2 != 2
    ${AndIf} $2 != 3
      Goto unsafePath
    ${EndIf}
  ${Else}
    ; 0x400 = 重解析点，0x10 = 目录。
    IntOp $2 $0 & 0x410
    IntCmp $2 ${ExpectedType} +1 unsafePath unsafePath
  ${EndIf}
!macroend

!macro CheckFolder Path
  !insertmacro CheckPath "${Path}" 16
!macroend

!macro CheckFile File
  !insertmacro CheckPath "$INSTDIR\${File}" 0
!macroend

!macro CheckRemoval File
  !insertmacro CheckFile "${File}"
  ${If} $0 != -1
    ; 删除权限和共享锁必须在清除任务库和系统登记前检查。
    IntOp $2 $0 & 1
    IntCmp $2 0 +1 removalFailed removalFailed
    System::Call 'kernel32::CreateFileW(w r1, i 0x10000, i 7, p 0, i 3, i 0, p 0) p .r2'
    StrCmp $2 -1 removalFailed
    System::Call 'kernel32::CloseHandle(p r2)'
  ${EndIf}
!macroend

Function CheckDirectory
  ${If} $Previous != ""
  ${AndIf} $Previous != $INSTDIR
    MessageBox MB_ICONSTOP "升级将保留安装位置。要更换位置，请先卸载旧版并取消勾选清除本机数据。" /SD IDOK
    Abort
  ${EndIf}
  !insertmacro CheckFolders
  !insertmacro Payload CheckFile
  ClearErrors
  ExecWait '"$PLUGINSDIR\HLSDownloaderPreflight.exe" --check-target "$INSTDIR\."' $0
  ${If} ${Errors}
  ${OrIf} $0 != 0
    MessageBox MB_ICONSTOP "目录不可用或含便携版标记。请选择新的安装目录。" /SD IDOK
    Abort
  ${EndIf}
  ${If} $Previous == ""
    FindFirst $1 $2 "$INSTDIR\*"
    ${DoWhile} $2 != ""
      ${If} $2 != "."
      ${AndIf} $2 != ".."
      ${AndIf} $2 != "window-geometry.properties"
      ${AndIf} $2 != "tray-close-hint.marker"
        FindClose $1
        MessageBox MB_ICONSTOP "此目录已有文件。请选择空目录，避免覆盖原文件。" /SD IDOK
        Abort
      ${EndIf}
      FindNext $1 $2
    ${Loop}
    FindClose $1
  ${EndIf}
  Return
unsafePath:
  MessageBox MB_ICONSTOP "安装路径无法访问、类型不符或包含目录联接，请检查 $1。" /SD IDOK
  Abort
FunctionEnd

; 仅替换清单里的文件。暂存与目标位于同一卷，移动失败时还原已替换的文件。
!macro Publish File
  ${GetParent} "$INSTDIR\${File}" $0
  CreateDirectory "$0"
  ${If} ${FileExists} "$INSTDIR\${File}"
    ${GetParent} "$Stage\old\${File}" $0
    CreateDirectory "$0"
    Rename "$INSTDIR\${File}" "$Stage\old\${File}"
    IfErrors rollback
  ${EndIf}
  Rename "$Stage\new\${File}" "$INSTDIR\${File}"
  IfErrors rollback
!macroend

!macro Restore File
  ${IfNot} ${FileExists} "$Stage\new\${File}"
    Delete "$INSTDIR\${File}"
  ${EndIf}
  ${If} ${FileExists} "$Stage\old\${File}"
    Rename "$Stage\old\${File}" "$INSTDIR\${File}"
    IfErrors recovery
  ${EndIf}
!macroend

!macro Remove File
  StrCpy $1 "$INSTDIR\${File}"
  Delete "$INSTDIR\${File}"
  IfErrors removalFailed
!macroend

Section
  SetRegView 64
  Call CheckDirectory
  ${If} $Previous != ""
    ClearErrors
    ExecWait '"$PLUGINSDIR\HLSDownloaderPreflight.exe" "$INSTDIR\."' $0
    ${If} ${Errors}
    ${OrIf} $0 != 0
      MessageBox MB_ICONSTOP "无法退出旧版本，请先关闭程序和浏览器后重试。" /SD IDOK
      Abort
    ${EndIf}
  ${EndIf}
  ClearErrors
  CreateDirectory "$INSTDIR"
  GetTempFileName $Stage "$INSTDIR"
  IfErrors failed
  Delete "$Stage"
  CreateDirectory "$Stage"
  IfErrors failed
  SetOutPath "$Stage\new"
  File /r "${IMAGE}\*"
  WriteUninstaller "$Stage\new\Uninstall.exe"
  SetOutPath "$INSTDIR"
  IfErrors cleanup
  !insertmacro Payload Publish
  ExecWait '"${Engine}" --register-native-host' $0
  IfErrors rollback
  StrCmp $0 0 +2
    Goto rollback
  WriteRegStr HKCU "${Native}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${ARP}" "DisplayName" "HLS Downloader"
  WriteRegStr HKCU "${ARP}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${ARP}" "DisplayIcon" "$INSTDIR\HLSDownloader.exe"
  WriteRegStr HKCU "${ARP}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${ARP}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${ARP}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${ARP}" "NoModify" 1
  WriteRegDWORD HKCU "${ARP}" "NoRepair" 1
  CreateDirectory "$SMPROGRAMS\HLS Downloader"
  CreateShortcut "$SMPROGRAMS\HLS Downloader\HLS Downloader.lnk" "$INSTDIR\HLSDownloader.exe"
  ; 旧版 11.0.3 本地安装包附带这两个文件。仅在升级成功后移除，保留其他文件。
  ${If} $Previous != ""
    StrCpy $1 "$INSTDIR\app\resources\extensions"
    System::Call 'kernel32::GetFileAttributesW(w r1) i .r0'
    IntOp $0 $0 & 0x400
    ${If} $0 == 0
      Delete "$1\HLSDownloader-11.0.3-Chromium.zip"
      Delete "$1\HLSDownloader-11.0.3-Firefox.zip"
      RMDir "$1"
    ${EndIf}
  ${EndIf}
  RMDir /r "$Stage"
  Goto done
rollback:
  !insertmacro Payload Restore
cleanup:
  RMDir /r "$Stage"
failed:
  MessageBox MB_ICONSTOP "安装失败，请检查目录权限、可用空间和程序占用情况。" /SD IDOK
  Abort
recovery:
  MessageBox MB_ICONSTOP "无法完全恢复原文件。已保留备份目录 $Stage。" /SD IDOK
  Abort
done:
SectionEnd

Function un.ConfirmRemoval
  !insertmacro MUI_HEADER_TEXT "卸载 HLS Downloader" "请确认要移除的内容。"
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}
  ${NSD_CreateLabel} 0 0 100% 30u "即将从以下位置卸载 HLS Downloader：$\r$\n$INSTDIR"
  Pop $0
  ${NSD_CreateCheckbox} 0 36u 100% 18u "同时删除本机的设置、任务记录、下载缓存、凭据和日志"
  Pop $ProfileCheckbox
  ${NSD_Check} $ProfileCheckbox
  ${NSD_CreateLabel} 0 61u 100% 42u "删除后无法恢复任务和续传进度。如需重装后继续下载，请取消勾选。$\r$\n$\r$\n已下载的文件不会被删除。"
  Pop $0
  nsDialogs::Show
FunctionEnd

; 静默卸载不经过确认页，保留已有任务库。
Function un.SaveRemovalChoice
  ${NSD_GetState} $ProfileCheckbox $RemoveProfile
FunctionEnd

Function un.RemoveLocalData
  ; 不进入重解析目录，也不递归删除用户自行存放的文件。
  StrCpy $1 "$LOCALAPPDATA\HLS Downloader"
  System::Call 'kernel32::GetFileAttributesW(w r1) i .r0'
  IntOp $0 $0 & 0x400
  StrCmp $0 0 0 done
  StrCpy $1 "$1\v7"
  System::Call 'kernel32::GetFileAttributesW(w r1) i .r0'
  IntOp $0 $0 & 0x400
  StrCmp $0 0 0 done
  ClearErrors
  Delete "$1\data.db"
  IfErrors locked
  Delete "$1\data.db-wal"
  Delete "$1\data.db-shm"
  Delete "$1\data.db-journal"
  Delete "$1\instance.lock"
  Delete "$1\presenter.lock"
  Delete "$1\user-shutdown.marker"
  Delete "$1\known_hosts"
  Delete "$1\known_hosts.ssh"
  Delete "$1\cast-tls-pins.json"
  Delete "$1\cast-tls-pins.lock"
  Delete "$1\cast-tls-pins.tmp"
  IfErrors locked
  StrCpy $2 "$1\logs"
  System::Call 'kernel32::GetFileAttributesW(w r2) i .r0'
  IntOp $0 $0 & 0x400
  ${If} $0 == 0
    Delete "$2\core.jsonl"
    Delete "$2\core.1.jsonl"
    Delete "$2\core.2.jsonl"
    Delete "$2\core.3.jsonl"
    Delete "$2\presenter-startup.json"
    IfErrors locked
    RMDir "$2"
  ${EndIf}
  RMDir "$1"
  RMDir "$LOCALAPPDATA\HLS Downloader"
  Goto done
locked:
  MessageBox MB_ICONSTOP "未能完整删除本机数据，已停止卸载。请关闭占用文件的程序后重试。目录：$1" /SD IDOK
  Abort
done:
FunctionEnd

Section "Uninstall"
  SetRegView 64
  ReadRegStr $0 HKCU "${Native}" "InstallDir"
  StrCmp $0 "$INSTDIR" +2
    Abort
  ReadRegStr $0 HKCU "${ARP}" "InstallLocation"
  StrCmp $0 "$INSTDIR" +2
    Abort
  !insertmacro CheckFolders
  !insertmacro Payload CheckFile
  ; 锁检查会独占打开安装目录中的 EXE，助手必须从临时目录运行。
  InitPluginsDir
  File /oname=$PLUGINSDIR\HLSDownloaderPreflight.exe "${HELPER}"
  ClearErrors
  ExecWait '"$PLUGINSDIR\HLSDownloaderPreflight.exe" "$INSTDIR\."' $0
  ${If} ${Errors}
  ${OrIf} $0 != 0
    MessageBox MB_ICONSTOP "请先关闭 HLS Downloader 和浏览器后重试。" /SD IDOK
    Abort
  ${EndIf}
  !insertmacro Payload CheckRemoval
  ${If} $RemoveProfile == ${BST_CHECKED}
    ; 没有任务库时也可能存在更新缓存。
    ClearErrors
    ExecWait '"${Engine}" --cleanup-uninstall-cache' $0
    ${If} ${Errors}
    ${OrIf} $0 != 0
      MessageBox MB_ICONSTOP "未能完整清理缓存，已停止卸载并保留任务库。请检查文件占用和数据目录设置，或取消勾选清除本机数据后重试。" /SD IDOK
      Abort
    ${EndIf}
  ${EndIf}
  ClearErrors
  ExecWait '"${Engine}" --unregister-startup' $0
  IfErrors unregisterFailed
  StrCmp $0 0 +2
    Goto unregisterFailed
  ExecWait '"${Engine}" --unregister-native-host' $0
  IfErrors unregisterFailed
  StrCmp $0 0 unregistered
unregisterFailed:
  MessageBox MB_ICONSTOP "未能移除启动项或浏览器登记，已停止卸载。请检查程序文件和权限，必要时重新安装后再卸载。" /SD IDOK
  Abort
unregistered:
  ${If} $RemoveProfile == ${BST_CHECKED}
    Call un.RemoveLocalData
  ${EndIf}
  Delete "$SMPROGRAMS\HLS Downloader\HLS Downloader.lnk"
  RMDir "$SMPROGRAMS\HLS Downloader"
  ClearErrors
  !insertmacro Payload Remove
  !insertmacro RemoveFolders
  StrCpy $1 "$LOCALAPPDATA\HLSDownloader"
  System::Call 'kernel32::GetFileAttributesW(w r1) i .r0'
  IntOp $0 $0 & 0x400
  ${If} $0 == 0
    Delete "$1\window-geometry.properties"
    Delete "$1\tray-close-hint.marker"
    RMDir "$1"
  ${EndIf}
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${ARP}"
  DeleteRegValue HKCU "${Native}" "InstallDir"
  DeleteRegKey /ifempty HKCU "${Native}"
  DeleteRegKey /ifempty HKCU "Software\HLS Downloader"
  Goto done
unsafePath:
  MessageBox MB_ICONSTOP "卸载路径无法访问、类型不符或包含目录联接，已停止卸载。请检查 $1。" /SD IDOK
  Abort
removalFailed:
  MessageBox MB_ICONSTOP "无法移除 $1。请关闭占用文件的程序，检查权限后重试。" /SD IDOK
  Abort
done:
SectionEnd

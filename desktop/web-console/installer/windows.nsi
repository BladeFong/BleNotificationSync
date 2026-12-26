; BLE Notification Sync Web 控制台版 Windows 安装包（按用户安装，无需管理员权限）
;
; 构建：
;   makensis /DVERSION=0.1.1 /DSTAGE_DIR=<含 ble-notification-sync-web.exe 与 simple-tray-host.bin 的目录> ^
;            /DOUTFILE=<输出安装包路径> windows.nsi
;
; 安装后：
;   - 写入 HKCU\Software\Classes\AppUserModelId\com.ble-notification-sync-st.desktop，
;     程序启动时据此给 simple-tray-host 传 --aumid，走 WinRT Toast 通知
;   - 开始菜单快捷方式带同一个 AppUserModelID（System.AppUserModel.ID）
;   - simple-tray-host.bin 保持 .bin 后缀，避免用户在安装目录里直接双击

Unicode true

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef STAGE_DIR
  !error "缺少 /DSTAGE_DIR=<安装文件目录>"
!endif
!ifndef OUTFILE
  !error "缺少 /DOUTFILE=<安装包输出路径>"
!endif

!define APP_NAME "BLE Notification Sync Web"
!define APP_EXE "ble-notification-sync-web.exe"
!define HOST_EXE "simple-tray-host.bin"
!define APP_USER_MODEL_ID "com.ble-notification-sync-st.desktop"
!define AUMID_REG_KEY "Software\Classes\AppUserModelId\${APP_USER_MODEL_ID}"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\ble-notification-sync-web"
!define SHORTCUT_NAME "BLE Notification Sync Web"
; 图标与 ../icons/icon.ico 相同；与 set-shortcut-aumid.ps1 一样以脚本目录为基准引用（makensis 的 File 相对路径按脚本目录解析）
!define ICON_FILE "icon.ico"
!define AUMID_SCRIPT "set-shortcut-aumid.ps1"

Name "${APP_NAME} ${VERSION}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
RequestExecutionLevel user
ShowInstDetails show
ShowUninstDetails show

!include "MUI2.nsh"
!include "LogicLib.nsh"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Section "Install"
  SetOutPath "$INSTDIR"
  File "${STAGE_DIR}/${APP_EXE}"
  File "${STAGE_DIR}/${HOST_EXE}"
  File "/oname=icon.ico" "${ICON_FILE}"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; AppUserModelId 注册：程序启动时查该键存在才给宿主传 --aumid
  WriteRegStr HKCU "${AUMID_REG_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${AUMID_REG_KEY}" "IconUri" "$INSTDIR\icon.ico"

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\icon.ico"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1

  ; 开始菜单快捷方式，并把 AppUserModelID 写进快捷方式的属性（WinRT Toast 需要已注册 AUMID 的快捷方式）
  CreateDirectory "$SMPROGRAMS\${SHORTCUT_NAME}"
  CreateShortCut "$SMPROGRAMS\${SHORTCUT_NAME}\${SHORTCUT_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\icon.ico" 0
  InitPluginsDir
  File "/oname=$PLUGINSDIR/set-shortcut-aumid.ps1" "${AUMID_SCRIPT}"
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$PLUGINSDIR\set-shortcut-aumid.ps1" "$SMPROGRAMS\${SHORTCUT_NAME}\${SHORTCUT_NAME}.lnk" "${APP_USER_MODEL_ID}"'
  Pop $0
  ${If} $0 != 0
    DetailPrint "设置快捷方式 AppUserModelID 失败（退出码 $0）"
    Abort "安装未完成：无法写入快捷方式的 AppUserModelID，请检查 PowerShell 是否可用后重试"
  ${EndIf}
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\${HOST_EXE}"
  Delete "$INSTDIR\icon.ico"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${SHORTCUT_NAME}\${SHORTCUT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${SHORTCUT_NAME}"

  DeleteRegKey HKCU "${AUMID_REG_KEY}"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd

# Progress Log

## 2026-12-27 — Web 控制台版适配 simple-tray-host v0.1.4：AUMID Toast、操作中心过期与 Windows 安装包

- **宿主版本与文件名**：发布流程与本地包改用 SimpleTrayHost v0.1.4；Windows 宿主资产为 `simple-tray-host-windows-amd64.bin`（仍是 PE，按完整路径以子进程启动），程序在 Windows 上查找同目录的 `simple-tray-host.bin`，绿色包内保持 `.bin` 后缀防双击。
- **安装版 WinRT Toast（--aumid）**：新增 NSIS 安装包（`desktop/web-console/installer/windows.nsi` 与 `set-shortcut-aumid.ps1`）：按用户安装到 `%LOCALAPPDATA%\Programs\BLE Notification Sync Web`，写 `HKCU\Software\Classes\AppUserModelId\com.ble-notification-sync-st.desktop`（DisplayName、IconUri），并用 IPropertyStore 给开始菜单快捷方式写入同一 AUMID，卸载时清理。程序启动时查该注册表键存在才把 `--aumid com.ble-notification-sync-st.desktop` 传给宿主（`TrayHostLaunch.aumid`），未注册（绿色包）不传，宿主回退经典托盘气泡。
- **操作中心停留时间**：`notify` 消息新增 `expireAfter: 180000`（宿主 protocol v3 字段，仅 WinRT Toast 路径映射为 `ExpirationTime`），与 Tauri 版“3 分钟后清理操作中心”对齐且无需 PowerShell；其他平台宿主忽略该字段。
- **发布流程**：Windows Web 步骤新增 NSIS 安装包构建（缺 makensis 时现场安装 NSIS），上传 zip（含 `simple-tray-host.bin`）与 `ble-notification-sync_<version>_windows_x64_web_setup.exe`；Linux / macOS 步骤宿主下载改为 v0.1.4。
- **验证结果**：`cargo test -p ble-notification-sync-web` 全部通过（含新增 `expireAfter` 序列化、`--aumid` 传参、AUMID 判定用例）；`cargo check -p ble-notification-sync-web --target x86_64-pc-windows-gnu --tests` 通过；WSL 用 makensis 3.10 编译安装包成功并按 v0.1.4 重打绿色 zip（`desktop/ble-notification-sync_0.1.1_windows_x64_web.zip` 与 `..._web_setup.exe`）；工作流 YAML 解析通过。
- **待实机验证**：安装包在 Windows 上的安装与卸载、快捷方式 AUMID 写入与 WinRT Toast 显示、操作中心 3 分钟过期、绿色包仍走经典气泡。

## 2026-12-26 — 桌面双版本：共享 core、Web 控制台版与 simple-tray-host 接入

- **workspace 与共享核心**：`desktop` 改为 Cargo workspace（`core` / `src-tauri` / `web-console`）。新增 `ble-notification-core` 承载 BLE GATT 服务、分片重组、协议、加解密、绑定存储、配置、系统凭据库访问、托盘菜单文案与 panic 钩子，不依赖 UI 框架；异步任务经注入的 `tokio::runtime::Handle` 启动，事件经 `EventBus` 广播（日志 / BLE 状态 / 设备注册），通知经 `Notifier` trait 与 `NotifyLog` 派发。Tauri 版瘦身为壳（命令薄包装、事件转发、`TauriNotifier`），命令名、事件名、日志文案与通知三级回退不变；菜单 id 收敛为常量；事件积压（`Lagged`）时按核心当前状态补同步。core 导出面随后按两版实际使用收窄。
- **行为修正**：`add_paired_device` 在密钥长度不是 32 字节时返回 `Err("密钥长度错误: <len>")`，不再 panic；Tauri 版自启动注册表写入失败时托盘勾选回退实际状态；非 Windows 平台 panic 也写 `crash.log`。
- **Web 控制台版（`desktop/web-console`，库与二进制 `ble-notification-sync-web`）**：
  - 托盘宿主客户端：拉起 `simple-tray-host` 子进程、JSON Lines 收发、等待 ready（15 秒上限，失败原因可区分）、1/2/4/8/16/30 秒退避重拉（稳定运行满 30 秒才算新周期）、通知与勾选回写以 `ack` 为成功、重连后按菜单顺序重放勾选态、写入失败或取消即收回连接重拉、宿主 stderr 逐行进日志；`TrayHostNotifier` 实现 `Notifier`；`build.rs` 在 Windows 目标嵌入图标与版本信息（非 Windows 目标提前返回）。
  - 内嵌 HTTP 控制台（axum）：仅监听 `127.0.0.1`，令牌与 Host 头双重校验；静态页编译期内嵌并带 `nosniff` / `no-referrer`；`/api` 提供状态、设备信息、设备列表与移除、服务启停；`/api/events` 的 SSE 先回放当前状态与最近 200 行日志再接实时流，按事件序号去重，单连接 `Lagged` 补发状态与设备刷新信号。控制台页面原生 HTML/CSS/JS 无构建，交互与原 Tauri 窗口一致，视觉按 gemini-frontend-design 准则重写；日志 DOM 上限 500 条；手机侧数据一律 `textContent` 渲染；二维码服务 UUID 取自接口。
  - 二进制入口与启动流程：单实例锁文件加地址文件（Unix 0600，退出删除；第二个实例轮询等待地址文件后打开已有实例的控制台）、随机令牌与 `127.0.0.1:0` 随机端口、托盘资源与宿主首次就绪、主事件循环（`BleStatus` 同步托盘勾选、`Lagged` 补同步、菜单点击分派）、静默模式语义不变、退出清理（停服务、删地址文件、宿主 shutdown）。
- **发布流程**：新增 Web 控制台版构建与打包步骤，宿主从 SimpleTrayHost v0.1.3 Release 下载并按 SHA256SUMS 校验后改名 `simple-tray-host(.exe)` 打进包内，上传 `ble-notification-sync_<version>_<platform>_<arch>_web` 资产（Windows zip、Linux / macOS tar.gz）；Tauri 版产物路径随 workspace 调整为 `desktop/target`。
- **验证结果**：`cargo test -p ble-notification-sync-web` 93 项、`cargo test -p ble-notification-core` 37 项、`cargo test -p ble-notification-sync --lib` 4 项在 Linux 全部通过；`x86_64-pc-windows-gnu` 下 web 92 项、core 36 项全部通过，Tauri 壳测试仅编译检查（既有环境限制）；Windows 产物 `.rsrc` 含 `RT_ICON` / `RT_GROUP_ICON` / `RT_VERSION` 与 `0.1.1` 版本信息；`cargo check` 三 crate 两目标通过，新 crate clippy 零告警、rustfmt 通过。工作流经 YAML 解析与 `bash -n` 校验。
- **待实机验证**：真实 `simple-tray-host`（Windows 托盘注册与通知气泡、MSVC 资源编译路径）、浏览器打开控制台、静默模式启动起 BLE、托盘交互与退出清理、两版通知表现差异。

## 2026-12-24 — 高分辨率通知图标与 HICON 进程级缓存

- **Android AAR 图标提取**：`PairingManager.extractAppIcon` 不再缩放到 64×64；通过 `Resources.getDrawableForDensity(..., DENSITY_XXXHIGH, theme)` 加载包内最高密度图标（失败回退 `getApplicationIcon`），输出 256×256 PNG。`AdaptiveIconDrawable` 按 108dp 画布→中央 72dp 可见区域 1.5 倍居中裁切渲染；超过 BLE 协议 255 分片 × 200 字节上限时依次降级 192/128。不修改宿主 App 图标资源。
- **Windows HICON 创建**：PNG 路径由 GDI+ 缩放改为 `CreateIconFromResourceEx` 直接解析 PNG 生成 256×256 HICON，移除 `Win32_Graphics_GdiPlus` 依赖；ICO 回退仍用 `LoadImageW`。
- **Windows HICON 生命周期**：新增进程级 HICON 缓存（路径 + 文件大小 + 修改时间），生成后常驻内存，同一来源通知复用；移除每条通知独立的 60 秒延时销毁任务，通知风暴下不再按通知数量累积句柄；系统兜底共享图标不缓存、不销毁。
- **验证结果**：桌面 Windows（含 tests 编译）与 Linux `cargo check --locked` 通过；Android `:sdk:bundleReleaseAar :demo:assembleRelease` 成功；Windows `npm run tauri build` 成功并重新打包 `ble-notification-sync.zip`（仅 exe）；Demo Release APK 已安装到设备（`xuanyuan 25019PNF3C`）。真机配对图标传输与 Windows 风暴通知效果待验证。

## 2026-12-24 — Windows 托盘通知自定义图标与 0.1.1 发布流程

- **Windows 开发版通知**：`send_inner` 调整为 安装版 WinRT Toast → 托盘气球通知 → PowerShell 兜底。新增 `Shell_NotifyIconW(NIM_MODIFY, NIF_INFO)` 路径，通过 `EnumWindows` + `Shell_NotifyIconGetRect` 动态探测既有托盘图标 `(HWND, uID)`。
- **图标策略**：package 缓存 PNG 经 GDI+ 生成 256×256 HICON → exe 同目录 `icon.ico` → 系统信息图标；`NIF_INFO` 配合 `NIIF_USER/NIIF_LARGE_ICON` 与 `hBalloonIcon`；自有 HICON 在发送成功后延时 60 秒销毁，失败立即销毁，系统共享图标不销毁。
- **验证结果**：Windows（`x86_64-pc-windows-gnu`）与 Linux 目标 `cargo check` 通过；Windows-only 单元测试 15 通过 / 0 失败；Windows release 打包产出免安装版与安装包；Windows 实机确认开发版托盘通知可显示自定义图标。
- **0.1.1 发布流程**：版本号升至 0.1.1；CI 全平台资产命名统一加平台标识，并新增 Windows 免安装 zip（仅 exe）与 Linux 免安装 tar.gz（仅可执行文件）上传 Release。

## 2026-08-21 — 前台服务通知临时化与无桌面端时常驻清理

- **根因确认**：`BleForegroundService` 中此前仅调用 `stopSelf()`，未显式调用 `stopForeground(STOP_FOREGROUND_REMOVE)`，导致前台通知在对端未开启超时后遗留在通知栏；且误设了 `.setOngoing(true)` 阻止用户主动划掉，返回了 `START_STICKY` 导致系统异常重启。
- **重构与优化措施**：
  1. **移除 ongoing 属性**：通知构建器移除 `.setOngoing(true)`，允许用户在同步期间随时划掉。
  2. **显式优雅清理**：封装 `stopServiceGracefully()`，显式调用 `ServiceCompat.stopForeground(this, STOP_FOREGROUND_REMOVE)` 与 `NotificationManager.cancel(NOTIFICATION_ID)`，并在 `onDestroy()` 中双重兜底清理。
  3. **服务模式调整**：`onStartCommand` 返回 `START_NOT_STICKY`，单次瞬间任务结束后不被系统错误重启。
  4. **扫描超时与即时报错**：`BleClient.connectWithScan` 超时时间从 10s 优化为 5s，并在 `onScanFailed` 时立即回调结束，杜绝扫描异常时无响应挂起。
  5. **产物同步**：重新编译 Release 版 `ble-notification-sdk.aar` 与 Release Demo APK，并重新发布至本地 Maven 仓库。详见 `android/progress.md`。

- **根因确认**：`BleClient.onCharacteristicWrite` 中曾硬编码 `gatt.disconnect()`，导致多帧连续传输（配对时的注册帧 + 11 帧图标数据 + 结束帧）时触发竞争条件而过早断开，桌面端因收到早断连接而无法完成图标保存。
- **重构与优化措施**：
  1. **移除强制断开**：移除 `BleClient.onCharacteristicWrite` 中的硬编码 `gatt.disconnect()`，由业务调用方主动控制连接生命周期；新增公共工具方法 `BleClient.disconnectAndClose(gatt)`。
  2. **配对全流程串行化**：`PairingManager` 在后台线程中串行执行注册帧写入、150ms 缓冲延时、全部分片图标帧（0~N）写入、图标结束帧写入、300ms 缓冲延时后显式断开 GATT 连接，随后触发 `onPaired()` 回调。
  3. **通知发送服务生命周期优化**：`BleForegroundService` 单帧通知写入后延时 500ms 优雅断开 GATT，并在 1000ms 后调用 `stopSelf()` 结束服务。
  4. **App 真实名称动态解析**：`BleNotificationSDK.startPairingDirectly` 默认从 `context.packageManager.getApplicationLabel` 动态解析宿主真实显示名称传入配对。
  5. **产物更新**：重新编译 Release 版 `ble-notification-sdk.aar`。详见 `android/progress.md`。

- **根因与优化**：前台服务改用独立静音通道 `getServiceChannelId`（`${packageName}.service`，`IMPORTANCE_LOW` + `setSilent(true)`），彻底杜绝蓝牙推送触发二次铃声；在 `onPaired()` 设备绑定成功时按需创建通道，并在服务启动时兜底。详见 `android/progress.md`。

## 2026-07-31 — MIUI 通知声音排查与 Android SDK 通道配置精简

- **根因确认**：小米 MIUI 对非白名单第三方 App 的通知声音默认关闭，属系统级限制，代码层面无法绕过。AOSP 和模拟器上声音正常。
- **SDK 变更**：移除 `setSound()`/`AudioAttributes`/`enableVibration()`/`enableLights()` 冗余调用；通道 ID 基于包名动态生成；前台服务复用 SDK 默认通道。
- 详见 `android/progress.md`。

## 2026-07-28 — 接入 GitHub Actions 自动化发布工作流

- **Releases 自动化发布**：彻底移除以往在 Git 代码库中直接提交物理二进制大文件的做法，使 Git 仓库回归源码纯净状态。
- **GitHub Action 配置**：创建并升级 `.github/workflows/release.yml`，支持推送 `v*` 版本 tag 时自动在云端虚拟机中打包发布：Windows & Linux 自动编译 Tauri 桌面包；Android 增设 `publish-android` 任务自动编译 Demo APK 与 SDK AAR；macOS 追加 `macos-latest` 平台；支持 `workflow_dispatch` 手动按平台选择性触发。

## 2026-07-24 — 修复同设备多 App 绑定覆盖 Bug

- **主键升级组合键**：重构设备绑定的内存主键为组合键 `format!("{}:{}", device_id, package_name)`，实现同设备不同包名共存显示。
- **命令签名重构**：升级了 `remove_paired_device` 和 `get_device_key` 后端命令，加入 `package_name` 参数；JS 前端列表按钮同步传参 `data-pkg` 并对齐调用。

## 2026-07-24 — sendNotification 开放 notificationId 参数 + AAR 更新

- `sendNotification()` 两个重载新增 `notificationId: Int? = null` 可选参数，集成方可自行控制通知 ID；不传则沿用 title+body 哈希自动生成。
- README（中/英）用法示例与 API 签名同步对齐。重新编译 `sdk-release.aar` 并更新到 `releases/android/`。

## 2026-07-24 — 界面清理与设备解绑重构

- **界面精简**：移除无实际价值的"连接数"记录展示。
- **绑定设备界面重构**：设备列表固定 `110px` 高度，两列网格布局，每项水平单行展示（`[设备名] [包名] [✕]`）。
- **主窗口尺寸优化**：`tauri.conf.json` 中窗口拉宽为 `760px × 560px`。
- **设备单独移除功能**：设备项右侧加入 `✕` 按钮，点击触发 `remove_paired_device` 从内存和系统凭据库擦除密钥；已解绑设备再次发来通知消息时，后端自动静默丢弃。

## 2026-07-23 — 全平台编译验证通过

- Android SDK + Demo：BUILD SUCCESSFUL
- Windows release：通过（`ble-notification-sync.exe`），Windows 安装版：MSI + NSIS 双包
- Linux 预编译：通过（WSL），修复 `notify-rust` 非 Windows 编译错误

## 2026-07-23 — SDK 通知标题默认获取 App 名

- `BleNotificationSDK.kt` 新增 `getAppName()` 公开方法（从 `ApplicationInfo.label` 读取）。
- `sendNotification()` 内 `title.ifBlank { getAppName() }`，标题为空时自动填 App 名。
- Demo 改动：删除写死的 `s_notify_title` 字符串资源，改为调用 `sdk.getAppName()`。

## 2026-07-23 — 通知清理策略与代码质量修复

- **通知防抖清理**：WinRT Toast 展示后 3 分钟通过 `ToastNotificationManager::History.Clear()` 清理，epoch 机制保证期间新通知顺延。
- **死代码修复**（#1）：重构为 `#[cfg]` 函数级分流：`send_notify_winrt` / `send_notify_nix`。
- **sync_to_config 去重**（#2）：删除 `ble.rs` 的 `sync_to_config()`，改为调用 `storage::sync_devices_to_config()`。
- **FragmentBuffer 超时清理**（#3）：加 `created_at` 时间戳 + `cleanup_stale()`，每 100 BLE 事件清理超过 30s 未集齐的分片，防内存泄漏。
- **thread→tokio task**（#4）：清理任务改为 `tokio::spawn` + `tokio::time::sleep`，不再混用线程模型。
- **catch_unwind 加日志**（#5）：WinRT COM 崩溃时 emit log-message。

## 2026-07-23 — 修复 winrt-notification Toast builder 模式编译错误

- **问题**：`Toast` API 是 builder 模式，原代码未接收返回值，导致 `use of moved value` 编译错误（4 个 E0382）。
- **修复**：改为链式调用 `Toast::new(&app_id).title(title).text1(body)`，条件设置图标时赋值 `toast = toast.icon(...)`。

## 2026-07-23 — 移除标识文件 & 对齐 SDK App 图标同步与系统通知展示

- **安装标识清理**：移除 `tauri.conf.json` 中 `"resources": [ ".installed" ]` 项，完全依赖注册表 `InstallLocation` 比对进行安装版判别。
- **Android SDK 对齐**：在 `PairingManager.kt` 绑定流程中添加 `sendAppIcon`，提取应用图标压缩为 96x96 PNG，按 `ICON_DATA` (0x04) 帧分片发送。
- **桌面端图标存储与通知展示**：图标存储目录规范为 `%APPDATA%\ble-notification-sync\icons\<package_name>.png`；通知触发时传入包名，`notify.rs` 优先使用 App 图标作为通知大图标。

## 2026-07-23 — 通知功能优化

- 查询 HKCU 注册表获取安装路径，比较运行路径与安装路径是否一致。
- 安装版使用 notify-rust 原生通知；开发版使用 PowerShell 通知兜底。

## 2026-07-23 — BLE 连接问题修复 + UI 优化

- **修复**：切回 `ble-peripheral-rust` 跨平台库；characteristic 同时配置 `Write` + `WriteWithoutResponse`；服务未启动时禁用扫码绑定按钮；广播状态检测启动后等待 500ms 再检测。
- **项目整理**：移动 `android/demo` → `examples/android-demo`；删除 `windows/`、`macos/`；保留 `third_party/`（被 Android JNI 使用）。

## 2026-07-22 — keyring crate 集成（跨平台安全存储）

- 使用 `keyring` crate 替代 Windows 特定的 `cmdkey`/PowerShell 实现，移除 106 行平台特定代码，替换为 31 行跨平台 API。
- 统一接口：`store_base_key` / `get_base_key` / `delete_base_key`，支持 Windows Credential Manager / macOS Keychain / Linux Secret Service。

## 2026-07-22 — 桌面端设备标识重构（移除 MAC 地址）

- 设备标识从 PC BLE MAC 改为 Android ANDROID_ID（`device_id`）；设备列表显示手机设备名，不再显示 MAC。
- REGISTER 消息支持可选的 `android_id` 和 `device_name` 字段（向后兼容）；QR 码格式移除 `mac=` 参数。

## 2026-07-22 — 桌面端代码审查与安全修复

- 命令注入（config.rs）：PS 脚本改用 `$args[0]` 参数化传递。
- XSS（main.js）：`innerHTML` 改为 `textContent` + `createTextNode`。
- PowerShell 注入（notify.rs）：改用 `-args` 参数化传递。
- 协议验证（protocol.rs）：添加 `total_seq` 和 `seq` 边界校验。

## 2026-07-21 — SDK 权限 API 重构 + BLE 后台扫描排查

- `registerPermissionLaunchers(activity)`：onCreate 注册两段式位置权限 Launcher。
- `ensurePermissions(activity)`：onResume 统一检查 BLE + 位置所有权限，幂等方法。
- 前台服务类型改为 `connectedDevice|location`；添加 `FOREGROUND_SERVICE_LOCATION` + `ACCESS_BACKGROUND_LOCATION` 权限；旧权限加 `maxSdkVersion="30"`；扫描回调改为成员变量防止 GC。

## 2026-07-21 — 通知修复与密钥对齐

- **通知三级回退**：Tauri 跨平台组件 → notify_rust（WinRT Toast / macOS / Linux）→ PowerShell BalloonTip（Windows 兜底），每层失败均有日志输出。
- **密钥 IKM 对齐**：修复 Android 端 `AesGcmCrypto.encrypt` 使用 `NativeCrypto.deriveKey(packageName)` 导致 IKM 缺失 random 的 bug；改为直接使用注册时存储的 baseKey，与桌面端 `HKDF(salt, packageName+random, L=32)` 对齐。
- **Android SDK 接口变更**：`AesGcmCrypto.encrypt/decrypt` 改为接受 `key: ByteArray` 参数，`FrameEncoder.encodeNotify` 同步新增 `key` 参数。

## 2026-07-18 — Android-Windows 联调成功与通知字段对接

- 定位并解决 Android 12+ BLE 扫描权限在某些 ROM 下被静默过滤的问题，成功打通蓝牙扫描并连接。
- 修复了 Windows 凭据管理器由于 `cmdkey` 语法不规范导致密钥实际写入失败的 Bug；重构 `get_base_key` 使用 `CredReadW` 原生 API。
- 修复了双端字段键名不一致（`body` vs `content`）导致 JSON 反序列化失败的 Bug。

## 2026-07-17 — Windows Native WinRT BLE Implementation

- 绕过 `ble-peripheral-rust` 包装器，直接接入 Windows 原生 UWP/WinRT 接口。
- 解决 `BluetoothLEAdvertisementPublisher` 参数错误（0x80070057）：改为使用 `new()` 构造函数后追加 Service UUID。
- 同时启动 `GattServiceProvider` 与 `BluetoothLEAdvertisementPublisher`，解决 Windows 广播不携带 Service UUID 的问题。
- 成功生成 release 二进制 `ble-notification-sync.exe` 以及 `msi`/`nsis` 安装包。

## 2026-07-16 — 跨平台 BLE 外设重构

- 物理删除平台专属的 `ble_winrt.rs`，在 `ble.rs` 中使用 `ble-peripheral-rust` 库重构实现统一的外设与 GATT 服务。
- 在 `BleState` 中引入 `shutdown_tx` 单发通道，在 `stop_service` 时发送信号终止后台轮询任务，支持释放 BLE 外设资源。

## 2026-07-15 — Tauri 桌面端迁移

- 新增 `desktop/` Tauri v2 项目替代旧 `windows/` (C# WinForms) + `macos/` 独立实现。
- Tauri 后端模块：lib.rs（托盘+窗口管理）、ble.rs（BLE 占位）、crypto.rs（AES-GCM+HKDF，含测试）、protocol.rs（帧协议，含测试）、storage.rs（配对）、event_handler.rs（托盘事件分发）。
- 前端 Vanilla JS，中英双语；加密对齐：桌面端使用 Rust 原生 aes-gcm/hkdf crate，Android 端同步改为 AES-GCM。

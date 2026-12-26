# Findings & Decisions

## Requirements
- Android → Windows/macOS/Linux BLE 闹钟通知同步
- 零云端、零账号、纯本地
- 二维码配对，无需 OS 蓝牙配对
- 每次通知独立连接，用完即断
- 支持 APP 图标传输
- AES-GCM 加密（Android 用 LibTomCrypt JNI，桌面用 Rust 原生 crate）

## Research Findings
- BLE GATT 连接耗时约 300ms - 1 秒
- MTU 协商后有效载荷约 244 字节
- 图标 5KB ≈ 21 分片，50KB ≈ 205 分片
- Windows Toast 通知支持图标
- macOS UserNotifications 支持图标
- BLE 广播包最多 31 字节，放不下图标
- Kotlin 和 Java 性能基本一致（都跑在 JVM 上）
- LibTomCrypt 支持 AES-CCM/AES-GCM，跨平台 C 库（仅 Android JNI 使用）
- AES-GCM 加密后密文比明文长 tag 长度（16 字节）

## Technical Decisions
| Decision | Rationale |
|----------|-----------|
| Service UUID: 0000A1B2-... | 自定义基础 UUID，避免冲突 |
| WRITE_NO_RESPONSE | 提升吞吐，应用层做校验 |
| 分片协议: Magic+MsgType+Seq+TotalSeq+Payload | 简单高效，支持大数据传输 |
| 图标在绑定时传输 | 一次性传输，后续通知复用 |
| 独立 GATT Characteristic | 简化服务定义 |
| AES-GCM 加密 | 认证加密，防篡改；Android 用 LibTomCrypt，桌面用 Rust aes-gcm crate（已从 CCM 迁移） |
| 桌面端 Tauri v2 (Rust + Web) | 跨平台统一方案，替代 C# WinForms + Swift 独立实现 |
| 密钥按包名管理 | 绑定时生成，APP 和 GATT Server 分别存储 |
| 扫码三层设计 | 解码层/相机层/UI 层，APP 灵活选择 |
| Android minSdk API 23 | 覆盖 99.2% 设备，避开 Camera2 早期 bug |
| 图标二进制直传 | 不 Base64，省 33% 带宽 |
| winrt-notification Toast builder 模式 | `title()`/`text1()`/`icon()` 均 consume self 返回新 Toast，需链式调用或重新赋值 |
| WinRT Toast 操作中心清理 | 默认会留在操作中心 3 天。通过 `ToastNotificationManager::History.Clear(app_id)` 清理，epoch 防抖机制 3 分钟顺延 |
| macOS 通知图标限制 | `notify-rust` 的 `icon()` 走 `NSUserNotification._identityImage` 私有 API 或 `UNUserNotificationCenter` 的 App Bundle 图标，无法设置单条通知的自定义内容图。需 `UNNotificationAttachment` 另做 |
| 通知标题来源 | SDK 不包含 `NotificationListenerService`，标题由调用方提供。`sendNotification()` 新增 `title.ifBlank { getAppName() }` 默认用 App 名 |
| 图标最大 60KB | 确保 255 帧内完成传输 |

## Technical Decisions (追加)
| Decision | Rationale |
|----------|-----------|
| MIUI 通知声音默认关闭（系统级限制） | 经真机+Google官方demo验证，MIUI对非白名单第三方App的通知声音默认关闭，`setSound()`/`IMPORTANCE_HIGH` 等API调用被系统忽略。代码层面无法绕过，需引导用户手动到系统设置开启"允许发声"。 |
| Decision | Rationale |
|----------|-----------|
| 桌面端迁移到 Tauri v2 | 跨平台统一（Windows/macOS/Linux），Rust 后端复用加密生态，Web 前端快速迭代 |
| 桌面端使用 Rust 原生加密 crate | 替代 LibTomCrypt 桌面集成，减少 C 编译依赖，与 Tauri Rust 后端一致 |
| 密钥 = HKDF(package+random) | 配对时 Android 生成 32B 随机数，双方 HKDF(package+random)→baseKey 持久化。防止反编译包名推算密钥 |
| baseKey 持久化 + nonce 每次生成 | 双层随机：配对级隔离 + 消息级隔离 |
| AES-GCM（原设计） | 对齐桌面 Rust aes-gcm crate，替代原 CCM 实现 |
| HKDF info="" | 对齐桌面 Rust pk.expand(b"") |
| SdkError 密封类替换 String | 调用方可按类型分支处理 |
| 限制 WinRT 代理作用域防止跨 await | 对非 `Send` 的 WinRT 委托代理类型 `TypedEventHandler` 包裹局部作用域以使其在 await 点前被 drop，从而使 async block 符合 `Send` 约束并成功通过编译。 |
| 消息帧字段对齐 | 将桌面端解码的 NotifyData 结构体 field 从 `content` 改为 `body`，完全对齐 Android 端 SDK 构造 of `body` 字段，解决了通知反序列化失败的 Bug。 |
| Windows 凭据命令规范与C#互操作读取 | 修复 `cmdkey` 使用冒号连接参数及使用 `/generic` 创建通用凭据以确保密钥保存成功。并在 PowerShell 中采用 C# 互操作调用原生 `CredReadW` 接口读取密码，避开了对非系统内置的 `Get-StoredCredential` cmdlet 的依赖。 |
| Tauri 官方通知插件与权限校验 | 使用 Tauri v2 官方提供的 `tauri-plugin-notification` 跨平台插件，并在 Rust 异步任务中执行权限检测与动态获取，同时将插件报错引流至前端 UI 终端，以完美兼容多平台通知生命周期。 |
| 前台服务独立静音通道与按需创建 | 前台服务使用独立通道 `getServiceChannelId`（`${packageName}.service`，`IMPORTANCE_LOW` + `setSound(null,null)` + `enableVibration(false)` + `setSilent(true)`），避免蓝牙推送触发二次铃声；在 `onPaired()` 绑定成功时按需创建通道并于服务启动时兜底，保持懒加载且杜绝崩溃。 |
| GATT 写入生命周期与配对串行化 | 移除 `BleClient.onCharacteristicWrite` 中的硬编码 `disconnect()`；在 `PairingManager` 中后台串行化发送 `REGISTER` 帧、分片 `ICON_DATA` 帧及 `ICON_END` 帧，并在 300ms 优雅延时后主动调用 `disconnectAndClose(gatt)` 闭环；`BleForegroundService` 单帧通知写入后延时 500ms 断开 GATT 并于 1000ms 后 `stopSelf()`。 |
| App 真实名称动态解析 | `BleNotificationSDK.startPairingDirectly` 默认通过 `context.packageManager.getApplicationLabel` 动态提取宿主 App 真实显示名称传入配对流程，防止写死硬编码名称。 |
| 前台服务通知临时化与常驻清理 | 针对单次 BLE 推送瞬间任务，移除 `setOngoing(true)` 允许用户划掉；Service 退出时显式调用 `ServiceCompat.stopForeground(STOP_FOREGROUND_REMOVE)` 并取消通知 ID，并在 `onDestroy()` 中双重兜底；`onStartCommand` 返回 `START_NOT_STICKY`；扫描超时优化为 5 秒且在 `onScanFailed` 时即时结束，彻底解决桌面端未开启时通知常驻通知栏的问题。 |
| Windows 开发版托盘通知与自定义大图标 | Tauri 未公开托盘 HWND/uID 与气球通知回调，通过 `EnumWindows` + `Shell_NotifyIconGetRect` 动态探测 `(HWND, uID)`，以 `Shell_NotifyIconW(NIM_MODIFY, NIF_INFO)` 复用已有托盘图标；`NIIF_USER/NIIF_LARGE_ICON` + `hBalloonIcon` 显示自定义图标（PNG 经 `CreateIconFromResourceEx` 直接解析为 256×256 HICON，回退 exe 同目录 `icon.ico`/系统共享信息图标）；HICON 按路径+大小+修改时间做进程级缓存常驻、同来源复用，避免通知风暴下句柄累积与提前销毁。 |
| Android 集成 App 图标提取与 Adaptive 裁切 | `Resources.getDrawableForDensity(..., DENSITY_XXXHIGH, theme)` 取包内最高密度图标，`AdaptiveIconDrawable` 按 108dp→中央 72dp 可见区域 1.5 倍居中裁切渲染为 256×256 PNG；超过协议 255×200B 上限时降级 192/128；不修改宿主 App 图标资源。 |

## Resources
- 设计文档: `docs/superpowers/specs/2026-07-10-ble-notification-sync-design.md`
- SDK 改进设计: `docs/superpowers/specs/2026-07-15-sdk-api-improvements-design.md`
- SDK 改进计划: `docs/superpowers/plans/2026-07-15-sdk-api-improvements.md`
- 原始方案: `docs/reference/original-scheme.md`
- 旧 Windows C# 实现（已废弃）: `windows/`

## Issues Encountered
| Issue | Resolution |
|-------|------------|
| Windows 自定义广播创建时报参数错误 `0x80070057` | 改为使用默认构造函数 `new()` 创建发布器，然后在拿到的 `Advertisement` 实例中追加 `ServiceUuids`。这与 C# 实现完全对齐，避开了 `Create(&adv)` 在部分硬件/环境下的参数校验缺陷。 |
| Windows 广播不携带 Service UUID 导致客户端搜索不到 | 配合 `GattServiceProvider` 再启动一个独立的 `BluetoothLEAdvertisementPublisher`，专门在广告数据包中填充 `ServiceUuids`，使外设扫描过滤能正确发现该设备。 |
| WinRT 代理 `TypedEventHandler` 非 `Send` 导致 `tokio::select!` Await 点编译失败 | 将 `TypedEventHandler` 的创建与注册包裹在局部 block 内，确保该变量在随后的 await point (如 `select!`) 前即被析构（Drop），消除跨 Await 的非 Send 变量限制。 |
| Android 12+ BLE 扫描结果被静默屏蔽 | 由于 Android 12+ 对未声明 `neverForLocation` 的蓝牙扫描有严格的动态位置权限与 GPS 开关校验，导致无过滤扫描结果全部被底层屏蔽。由 Android 端重新申请并获取 `ACCESS_FINE_LOCATION` 与 `BLUETOOTH_SCAN` 权限解决。 |
| 桌面端接收到通知数据但未显示系统通知 | 原因在于双端 JSON 字段名称对齐冲突：Android 发送 `"body"` 键，而桌面 Rust 预期解密出 `"content"` 键。通过修改桌面端的 `NotifyData` 为 `body: String` 解决。 |
| Windows 凭据管理器保存与读取默默失败 | 1. 之前使用 `cmdkey /add` 参数不规范，导致系统返回 exit code 1 写入失败。更正为冒号与 `/generic` 参数。 2. 原 `Get-StoredCredential` cmdlet 在原生 Win10/11 系统中默认未安装，执行抛出 CommandNotFoundException。重构为通过 PowerShell 的 Add-Type 编译 C# 代码，调用 Windows 原生 `CredReadW` API 进行读取。 |
| Win10/11 开发环境下现代 Toast 通知被系统拦截 | Windows 10/11 对 WinRT/UWP 现代通知有硬性安全限制：应用必须在开始菜单（Start Menu）中拥有快捷方式并注册了匹配的 `AppUserModelId` (例如 `com.ble-notification-sync.desktop`)，否则通知会被系统静默丢弃。该问题在通过 MSI / NSIS 安装包安装该应用后会由安装器自动注册并完美显示；在开发调试阶段（`tauri dev`），开发者可通过手动为编译出的 EXE 在 `AppData\Roaming\Microsoft\Windows\Start Menu\Programs` 创建快捷方式并分配 ID 来临时绕过。 |
| 系统通知无法正确展示 App 大图标 | 检查发现 Android SDK 绑定时未实际发送 `ICON_DATA` 与 `ICON_END` 帧，且桌面端原生 Toast 未读取对应的图标路径。通过在 Android 端添加 App 图标压缩分片传输、桌面端接收入 AppData 目录并在 Toast 弹窗时指定对应绝对路径解决。 |

## 桌面双版本（2026-12-26）

### Technical Decisions

| Decision | Rationale |
|----------|-----------|
| `desktop` 为 Cargo workspace：`core` / `src-tauri` / `web-console` | Tauri 窗口版与 Web 控制台版共用接收端业务（BLE GATT 服务、协议、加解密、绑定存储、配置、系统凭据库），两版外壳只负责装配 |
| core 无 UI 框架依赖：异步任务用注入的 `tokio::runtime::Handle`，事件走 `EventBus`（tokio broadcast，容量 256），通知走 `Notifier` trait 与 `NotifyLog` | 两版外壳注入各自的运行时、事件出口与通知实现；订阅方落后（`Lagged`）时按核心当前状态补同步 |
| core 导出面按两版外壳实际使用收窄（`crypto` / `events` / `notify` / `protocol` 私有，`BleState` / `FragmentBuffer` / `handle_full_message` / `StorageState` / `sync_devices_to_config` 等为 `pub(crate)`） | 防止外壳构造内部状态类型；`CoreEvent` / `EventBus` / `Notifier` / `NotifyLog` 由根重导出 |
| `add_paired_device` 对非 32 字节密钥返回 `Err("密钥长度错误: <len>")` | 原实现直接 `copy_from_slice` 会 panic（release 下 `panic = "abort"` 直接终止进程） |
| Tauri 版：自启动注册表写入失败时托盘勾选回退为实际状态；非 Windows 平台 panic 时也写 `crash.log` | 失败路径修正与跨平台补齐，正常流程不变 |
| Web 版单实例：配置目录锁文件 `File::try_lock`（Rust ≥ 1.89）加地址文件（Unix 0600，退出删除） | std 能力即可，无需单实例插件；第二个实例轮询等待地址文件（100ms 间隔、上限 15 秒，覆盖首个实例等待宿主首次就绪的时间）后打开已在运行实例的控制台 |
| Web 版控制台：仅监听 `127.0.0.1`，随机端口与每次启动随机的 64 位 hex 令牌 | 令牌校验（`Authorization: Bearer` 或 `EventSource` 用的查询参数，常量时间比较）加 Host 头精确匹配（`127.0.0.1:<port>` / `localhost:<port>`）双重校验，空令牌拒绝全部 `/api` |
| Web 版 SSE：事件名沿用 `log-message` / `ble-status-sync` / `device-registered`，连接先回放当前状态与最近 200 行日志再接实时流，按事件序号去重 | 控制台打开即可看到历史日志；单连接 `Lagged` 时补发当前状态与设备刷新信号 |
| Web 版页面：原生 HTML/CSS/JS 无构建、编译期内嵌进库；日志 DOM 上限 500 条；手机侧数据一律 `textContent` 渲染；二维码服务 UUID 取自 `/api/device-info` | 与 Tauri 版同源页面风格，交互一致；避免手机可控数据注入页面与 DOM 无限增长 |
| Web 版托盘宿主 v0.1.4（固定版本，protocol v3 兼容）：1/2/4/8/16/30 秒退避重拉，测试可注入时序（`TrayHostTiming` / `start_with_timing`）；退避重置条件为稳定运行满 30 秒再退出才算新故障周期 | 宿主就绪后立刻崩溃时按原字面“就绪即重置”会形成亚秒级紧密重启循环 |
| Web 版托盘客户端：通知与勾选回写以收到宿主 `ack` 为成功；勾选态按菜单顺序重放（重连后、重放期间并发以调用方为准）；写入失败或取消即收回连接并重拉；首个连接不发 `Ready`；宿主 stderr 逐行转为日志事件 | 连接损坏不再被视为可用；重连后菜单勾选与程序状态一致；宿主失败原因可诊断 |
| Web 版启动顺序：绑定 `127.0.0.1:0` 与生成令牌/URL → 读持久化状态写托盘资源 → 拉起宿主并等待首次就绪（15 秒上限）→ 创建 notifier 与 core → 按核心状态回写勾选 → 启动 HTTP → 写地址文件 → 静默模式行为 | `TrayHostNotifier` 依赖已启动的宿主，宿主依赖托盘配置，核心依赖 notifier，顺序由依赖决定 |
| Web 版托盘“启动服务”勾选以核心状态为权威：核心事件循环内处理 `BleStatus`（回写前复读 `core.is_service_running()`），全部 `set_checked` 在主事件循环串行执行 | 静默启动、异步启动失败复位、HTTP 启停路径都能同步，且不存在旧值覆盖 |
| 发布流程：Web 版 `-web` 资产（Windows zip 与 NSIS 安装包、Linux/macOS tar.gz），宿主从 SimpleTrayHost v0.1.4 Release 下载并按 SHA256SUMS 校验；Windows 宿主资产 `simple-tray-host-windows-amd64.bin` 以 `simple-tray-host.bin` 打进包内（保持 `.bin` 防双击），其他平台为 `simple-tray-host` | 程序按可执行文件同目录查找宿主；资产直接采用上游发布物而非源码构建 |
| Web 版安装包（NSIS，按用户安装）与 AUMID | 安装 `ble-notification-sync-web.exe`、`simple-tray-host.bin`、`uninstall.exe` 到 `%LOCALAPPDATA%\Programs\BLE Notification Sync Web`；写 `HKCU\Software\Classes\AppUserModelId\com.ble-notification-sync-st.desktop`（DisplayName、IconUri），并用 IPropertyStore 给开始菜单快捷方式写入同一 AUMID；程序启动时查该注册表键存在才给宿主传 `--aumid`，未注册（绿色包）不传，宿主走经典气泡 |
| Web 版通知在操作中心停留 3 分钟 | Tauri 版在 Toast 后 3 分钟用 PowerShell `History.Clear` 清理；Web 版在 `notify` 消息携带 `expireAfter: 180000`（宿主 protocol v3 字段，仅 WinRT Toast 路径映射为 `ExpirationTime`），不拉起 PowerShell，宿主在其他通知路径忽略该字段 |

### 已知限制

- 两版共用配置目录（`%APPDATA%\ble-notification-sync` 或 `~/.config/ble-notification-sync`）、系统凭据库与自启动注册表项，不设计为同时运行。
- 托盘图标源图两版同为 64×64（仓库内无高分辨率版本），高 DPI 下清晰度受源图限制；`src-tauri/icons` 的 `icon.icns` 与 `Square*.png` 仍为脚手架默认图案（macOS 包图标与 Windows 不一致）。
- “通知已发送”表示宿主已受理并处理，不保证已呈现；宿主派发失败只写 stderr，经 `HostLog` 事件进入控制台日志。
- Web 版绿色包通知走经典托盘气泡、不进入 Windows 操作中心；安装包形态经宿主 WinRT Toast 进入操作中心，约 3 分钟后按 `ExpirationTime` 移除（Tauri 安装版仍为其自身的 WinRT Toast 加 PowerShell 清理）。
- Tauri 壳在 Windows GNU 目标下运行单元测试需复制测试程序到 Windows 本地目录（缺 `WebView2Loader.dll`，且测试目标无应用清单导致 `TaskDialogIndirect` 入口缺失）；`cargo test -p ble-notification-sync --target x86_64-pc-windows-gnu` 必须带 `--lib`（不带时会链接 cdylib 并报 `export ordinal too large`）。
- `tray_host` 退避序列用例对进程创建耗时敏感，并行全量运行时偶发失败，单独运行通过。
- MSVC 资源编译路径未在本机执行（本机无该工具链），由 CI 的 Windows 构建覆盖；NSIS 安装包在 WSL 用 makensis 3.10 编译通过，安装/卸载、快捷方式 AUMID 写入（PowerShell IPropertyStore）与 WinRT Toast 显示待 Windows 实机验证；Web 版实机端到端（真实宿主、浏览器打开、托盘交互、静默模式起 BLE、退出清理）待用户验证。

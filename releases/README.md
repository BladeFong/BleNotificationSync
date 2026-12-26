# 预编译包与 Release 产物目录 (Pre-built Artifacts)

本目录归类存放了当前项目最新编译的各平台运行包、安装包与 SDK 库文件。

> [!IMPORTANT]
> **桌面端安装包已移出 Git 仓库**：为了保持代码库的轻量，Windows 侧（`.msi`/`_setup.exe`/`.zip`）及 Linux 侧（`.tar.gz`）的预编译二进制安装包已不再直接提交和追踪于 Git 源码树中。
> 
> 请前往项目 GitHub 主页右侧的 [**Releases**](https://github.com/BladeFong/BleNotificationSync/releases) 页面，一键下载最新的官方预编译发布包。

---

## 目录与文件结构

```text
releases/
└── android/
    └── ble-notification-sdk.aar                    # Android SDK 编译好的库文件 (AAR, 220KB)
```

---

## 使用说明

### 1. 桌面端 (Windows / Linux / macOS)
请在项目 GitHub 主页右侧的 **Releases** 模块中下载对应平台的正式包，具体文件名以各版本 Release 资产列表为准（文件名包含平台与架构标识）：
- **Windows**：安装版提供 MSI 与 NSIS Setup 安装程序；免安装版提供 zip（解压后直接运行 exe）。Web 控制台版另提供 `..._windows_x64_web_setup.exe`（按用户安装，注册 AppUserModelID `com.ble-notification-sync-st.desktop`，通知经宿主走 WinRT Toast）与 `..._windows_x64_web.zip`（绿色包，含 `ble-notification-sync-web.exe` 与 `simple-tray-host.bin`，解压后直接运行，通知走经典托盘气泡）。
- **Linux**：提供 AppImage、deb、rpm 安装包；免安装版提供 tar.gz（解压后运行 `chmod +x ble-notification-sync` 赋予权限并启动）。Web 控制台版另提供 `..._linux_x64_web.tar.gz`（含 `ble-notification-sync-web` 与 `simple-tray-host`）。
- **macOS**：提供 dmg 与 app.tar.gz 应用包。Web 控制台版另提供 `..._macos_<arch>_web.tar.gz`（含 `ble-notification-sync-web` 与 `simple-tray-host`）。

### 2. Android 端
- **SDK 库文件**：`ble-notification-sdk.aar` 依然保存在当前 Git 物理目录下（`releases/android/`），第三方 Android 项目可在 `build.gradle.kts` 中通过 `implementation(files("libs/ble-notification-sdk.aar"))` 本地引入。
- **Maven/JitPack 依赖**：推荐直接在 `build.gradle.kts` 中通过 JitPack 一行集成：
  ```kotlin
  implementation("com.github.BladeFong:BleNotificationSync:<version>")
  ```
- **演示 App (APK)**：`ble-notification-demo.apk` 已经移出仓库，可在 Releases 发行版页面的 Assets 资源列表中直接下载，或本地通过 `./gradlew assembleDebug` 编译生成。


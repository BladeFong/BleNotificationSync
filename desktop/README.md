# 桌面端

桌面接收端是 Cargo workspace（`desktop/Cargo.toml`），两版共用接收端业务核心：

- `core/`：共享业务 crate `ble-notification-core`（BLE GATT 服务、协议、加解密、绑定存储、配置、系统凭据库；不依赖 UI 框架）
- `src-tauri/` 与 `src/`：Tauri 窗口版（系统托盘、窗口、WinRT Toast / 托盘气球 / PowerShell 通知）
- `web-console/`：Web 控制台版（无 Tauri）
  - `src/`：库与二进制 `ble-notification-sync-web`（托盘宿主客户端、内嵌 HTTP 控制台、启动流程）
  - `web/`：控制台页面（原生 HTML/CSS/JS，编译期内嵌）
  - `icons/`：内嵌图标

## 构建与运行

- Tauri 窗口版：

  ```bash
  cd desktop
  npm install
  npx tauri dev
  ```

- Web 控制台版：

  ```bash
  cd desktop
  cargo build --release -p ble-notification-sync-web
  # 从 SimpleTrayHost v0.1.3 Release 下载对应平台的托盘宿主，
  # 改名为 simple-tray-host（Windows 为 simple-tray-host.exe）放到可执行文件同目录，
  # 或经环境变量 BLE_NOTIFICATION_SYNC_TRAY_HOST 指定路径
  ./target/release/ble-notification-sync-web
  ```

  启动后托盘菜单“打开控制台”或左键单击托盘会在默认浏览器打开控制台（仅监听 127.0.0.1，随机端口与令牌）；静默模式开启时启动即开启 BLE 服务且不打开控制台。

## 测试

```bash
cargo test -p ble-notification-core
cargo test -p ble-notification-sync-web
cargo test -p ble-notification-sync --lib
```

两版共用配置目录、系统凭据库与自启动注册表项，不要同时运行。

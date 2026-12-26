use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

use crate::{config, Core};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedDevice {
    pub device_id: String,
    pub device_name: String,
    pub app_name: String,
    pub package_name: String,
    pub paired_at: String,
}

impl From<config::DeviceEntry> for PairedDevice {
    fn from(e: config::DeviceEntry) -> Self {
        Self {
            device_id: e.device_id,
            device_name: e.device_name,
            app_name: e.app_name,
            package_name: e.package_name,
            paired_at: e.paired_at,
        }
    }
}

pub(crate) struct StorageState {
    pub(crate) devices: Mutex<HashMap<String, PairedDevice>>,
    pub(crate) silent_mode: Mutex<bool>,
    pub(crate) last_registered_package: Mutex<Option<String>>,
}

impl Default for StorageState {
    fn default() -> Self {
        let cfg = config::load_config();
        let devices = cfg
            .devices
            .into_iter()
            .map(|d| {
                let key = format!("{}:{}", d.device_id, d.package_name);
                (key, PairedDevice::from(d))
            })
            .collect();
        Self {
            devices: Mutex::new(devices),
            silent_mode: Mutex::new(cfg.silent_mode),
            last_registered_package: Mutex::new(None),
        }
    }
}

/// 将当前内存状态写回 JSON 配置
pub(crate) fn sync_devices_to_config(state: &StorageState) {
    let devices = state.devices.lock().unwrap();
    let silent = state.silent_mode.lock().unwrap();
    let cfg = config::AppConfig {
        silent_mode: *silent,
        devices: devices
            .values()
            .map(|d| config::DeviceEntry {
                device_id: d.device_id.clone(),
                device_name: d.device_name.clone(),
                app_name: d.app_name.clone(),
                package_name: d.package_name.clone(),
                paired_at: d.paired_at.clone(),
            })
            .collect(),
    };
    let _ = config::save_config(&cfg);
}

impl Core {
    pub fn paired_devices(&self) -> Result<Vec<PairedDevice>, String> {
        let devices = self.storage.devices.lock().map_err(|e| e.to_string())?;
        Ok(devices.values().cloned().collect())
    }

    /// 登记绑定设备，并把 baseKey（hex）写入系统凭据库
    pub fn add_paired_device(
        &self,
        device_id: &str,
        device_name: &str,
        app_name: &str,
        package_name: &str,
        key_hex: &str,
    ) -> Result<String, String> {
        let mut devices = self.storage.devices.lock().map_err(|e| e.to_string())?;

        // Decode baseKey from hex
        let key_bytes = hex::decode(key_hex).map_err(|e| format!("key hex 解码失败: {}", e))?;
        if key_bytes.len() != 32 {
            return Err(format!("密钥长度错误: {}", key_bytes.len()));
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&key_bytes);

        // Store baseKey in Windows Credential Manager
        config::store_base_key(device_id, package_name, &key)?;

        let device = PairedDevice {
            device_id: device_id.to_string(),
            device_name: device_name.to_string(),
            app_name: app_name.to_string(),
            package_name: package_name.to_string(),
            paired_at: chrono::Utc::now().to_rfc3339(),
        };

        let key_str = format!("{}:{}", device_id, package_name);
        devices.insert(key_str, device);
        drop(devices);

        // Persist to JSON config
        sync_devices_to_config(&self.storage);

        Ok(format!("Device {} paired successfully", device_name))
    }

    /// 移除绑定设备，并从系统凭据库擦除其密钥
    pub fn remove_paired_device(&self, device_id: &str, package_name: &str) -> Result<String, String> {
        let mut devices = self.storage.devices.lock().map_err(|e| e.to_string())?;
        let key = format!("{}:{}", device_id, package_name);

        // Delete baseKey from Credential Manager
        if devices.contains_key(&key) {
            let _ = config::delete_base_key(device_id, package_name);
            devices.remove(&key);
        }

        drop(devices);

        // Persist to JSON config
        sync_devices_to_config(&self.storage);

        Ok(format!("Device {} package {} removed", device_id, package_name))
    }

    /// 获取存储的 baseKey（hex 字符串）
    pub fn device_key(&self, device_id: &str, package_name: &str) -> Result<String, String> {
        let devices = self.storage.devices.lock().map_err(|e| e.to_string())?;
        let key = format!("{}:{}", device_id, package_name);
        devices.get(&key).ok_or("Device not found")?;

        config::get_base_key(device_id, package_name)
            .map(|key| hex::encode(key))
    }

    pub fn silent_mode(&self) -> Result<bool, String> {
        let silent = self.storage.silent_mode.lock().map_err(|e| e.to_string())?;
        Ok(*silent)
    }

    /// 设置静默启动开关并持久化
    pub fn set_silent_mode(&self, enabled: bool) -> Result<String, String> {
        {
            let mut silent = self.storage.silent_mode.lock().map_err(|e| e.to_string())?;
            *silent = enabled;
        }
        // 持久化
        sync_devices_to_config(&self.storage);
        Ok(if enabled { "Silent mode enabled" } else { "Silent mode disabled" }.to_string())
    }

    /// 切换静默启动开关并记录结果，返回切换后的状态
    pub fn toggle_silent_mode(&self) -> bool {
        let enabled = {
            let mut silent = self.storage.silent_mode.lock().unwrap();
            *silent = !*silent;
            *silent
        };

        // 持久化
        let _ = config::save_silent_mode(enabled);
        self.log(if enabled { "静默启动服务已开启" } else { "静默启动服务已关闭" });
        enabled
    }

    /// 切换开机自启动并记录结果，返回切换后的实际状态
    pub fn toggle_autostart(&self) -> bool {
        let new = !get_autostart().unwrap_or(false);
        match set_autostart(new) {
            Ok(_) => {
                self.log(if new { "开机自启动已开启" } else { "开机自启动已关闭" });
                new
            }
            Err(e) => {
                self.log(format!("设置失败：{}", e));
                !new
            }
        }
    }
}

/// 读取开机自启动开关（目前仅 Windows：注册表 HKCU\Software\Microsoft\Windows\CurrentVersion\Run）
pub fn get_autostart() -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let app_name = "BLE Notification Sync";

        let output = std::process::Command::new("reg")
            .args(&[
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v", app_name,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| e.to_string())?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.contains(app_name))
    }

    #[cfg(not(target_os = "windows"))]
    Ok(false)
}

/// 写入开机自启动开关（目前仅 Windows：注册表 HKCU\Software\Microsoft\Windows\CurrentVersion\Run）
pub fn set_autostart(enabled: bool) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let app_name = "BLE Notification Sync";

        if enabled {
            let exe_path = std::env::current_exe().map_err(|e| e.to_string())?;
            let cmd = format!("\"{}\"", exe_path.display());

            let output = std::process::Command::new("reg")
                .args(&[
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v", app_name, "/t", "REG_SZ", "/d", &cmd, "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| e.to_string())?;

            if output.status.success() {
                Ok("Autostart enabled".to_string())
            } else {
                Err("Failed to set autostart".to_string())
            }
        } else {
            let output = std::process::Command::new("reg")
                .args(&[
                    "delete",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v", app_name, "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| e.to_string())?;

            if output.status.success() {
                Ok("Autostart disabled".to_string())
            } else {
                // 可能 key 本身就不存在，忽略错误
                Ok("Autostart disabled".to_string())
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
        Err("Autostart is only supported on Windows".to_string())
    }
}

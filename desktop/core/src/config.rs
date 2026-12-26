use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// 获取 AppData 配置目录：%APPDATA%/ble-notification-sync
pub fn config_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var("APPDATA")
            .map_err(|_| "APPDATA not found".to_string())?;
        Ok(PathBuf::from(appdata).join("ble-notification-sync"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        Ok(PathBuf::from(home).join(".config").join("ble-notification-sync"))
    }
}

pub(crate) fn icons_dir() -> Result<PathBuf, String> {
    let dir = config_dir()?.join("icons");
    if !dir.exists() {
        fs::create_dir_all(&dir).map_err(|e| format!("无法创建图标目录: {}", e))?;
    }
    Ok(dir)
}

pub(crate) fn save_app_icon(package_name: &str, data: &[u8]) -> Result<PathBuf, String> {
    let dir = icons_dir()?;
    // sanitize package_name for file path safety
    let safe_pkg = package_name.replace(|c: char| !c.is_alphanumeric() && c != '.' && c != '_', "_");
    let file_path = dir.join(format!("{}.png", safe_pkg));
    fs::write(&file_path, data).map_err(|e| format!("保存图标失败: {}", e))?;
    Ok(file_path)
}

pub fn get_app_icon_path(package_name: &str) -> Option<PathBuf> {
    let dir = icons_dir().ok()?;
    let safe_pkg = package_name.replace(|c: char| !c.is_alphanumeric() && c != '.' && c != '_', "_");
    let file_path = dir.join(format!("{}.png", safe_pkg));
    if file_path.exists() {
        Some(file_path)
    } else {
        None
    }
}

fn config_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("config.json"))
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub(crate) struct AppConfig {
    #[serde(default)]
    pub(crate) silent_mode: bool,
    #[serde(default)]
    pub(crate) devices: Vec<DeviceEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DeviceEntry {
    #[serde(alias = "mac")]
    pub(crate) device_id: String,
    #[serde(default)]
    pub(crate) device_name: String,
    pub(crate) app_name: String,
    pub(crate) package_name: String,
    pub(crate) paired_at: String,
}

/// 读取持久化的静默启动开关，供外壳在创建核心之前生成托盘初始资源
pub fn load_silent_mode() -> bool {
    load_config().silent_mode
}

/// 加载配置，文件不存在时返回默认值
pub(crate) fn load_config() -> AppConfig {
    let path = match config_path() {
        Ok(p) => p,
        Err(_) => return AppConfig::default(),
    };
    match fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => AppConfig::default(),
    }
}

/// 保存静默模式开关到配置（不覆盖设备列表）
pub(crate) fn save_silent_mode(enabled: bool) -> Result<(), String> {
    let mut config = load_config();
    config.silent_mode = enabled;
    save_config(&config)
}

/// 保存配置到 JSON 文件
pub(crate) fn save_config(config: &AppConfig) -> Result<(), String> {
    let dir = config_dir()?;
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建配置目录: {}", e))?;
    let path = config_path()?;
    let content = serde_json::to_string_pretty(config)
        .map_err(|e| format!("序列化配置失败: {}", e))?;
    fs::write(&path, content).map_err(|e| format!("写入配置失败: {}", e))
}

/// 存储 baseKey 到系统安全存储
/// Windows: Credential Manager, macOS: Keychain, Linux: Secret Service
pub(crate) fn store_base_key(device_id: &str, package: &str, key: &[u8; 32]) -> Result<(), String> {
    let key_hex = hex::encode(key);
    let service = "ble-notification-sync";
    let username = format!("{}:{}", device_id, package);
    
    eprintln!("[KEYRING] 存储密钥: service={}, username={}", service, username);
    
    let entry = keyring::Entry::new(service, &username)
        .map_err(|e| format!("创建 keyring 条目失败: {:?}", e))?;
    
    entry.set_password(&key_hex)
        .map_err(|e| format!("存储密钥失败: {:?}", e))
}

/// 从系统安全存储读取 baseKey
pub(crate) fn get_base_key(device_id: &str, package: &str) -> Result<[u8; 32], String> {
    let service = "ble-notification-sync";
    let username = format!("{}:{}", device_id, package);
    
    eprintln!("[KEYRING] 读取密钥: service={}, username={}", service, username);
    
    let entry = keyring::Entry::new(service, &username)
        .map_err(|e| format!("创建 keyring 条目失败: {:?}", e))?;
    
    match entry.get_password() {
        Ok(key_hex) => {
            eprintln!("[KEYRING] 读取成功: len={}", key_hex.len());
            let bytes = hex::decode(&key_hex)
                .map_err(|e| format!("hex 解码失败: {:?}", e))?;
            
            if bytes.len() != 32 {
                return Err(format!("密钥长度错误: {}", bytes.len()));
            }
            
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            Ok(key)
        }
        Err(e) => {
            eprintln!("[KEYRING] 读取失败: {:?}", e);
            Err(format!("获取密钥失败: {:?}", e))
        }
    }
}

/// 从系统安全存储删除 baseKey
pub(crate) fn delete_base_key(device_id: &str, package: &str) -> Result<(), String> {
    let service = "ble-notification-sync";
    let username = format!("{}:{}", device_id, package);
    
    let entry = keyring::Entry::new(service, &username)
        .map_err(|e| format!("创建 keyring 条目失败: {:?}", e))?;
    
    entry.delete_credential()
        .map_err(|e| format!("删除密钥失败: {:?}", e))
}

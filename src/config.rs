use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_TCP_PORT: u16 = 27840;
pub const DISCOVERY_UDP_PORT: u16 = 27841;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppRole {
    /// 插着实体键盘的主电脑
    Master,
    /// 局域网中等待被控制的副电脑
    Client,
}

impl Default for AppRole {
    fn default() -> Self {
        AppRole::Master
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    System,
    Dark,
    Light,
}

impl Default for ThemeMode {
    fn default() -> Self {
        ThemeMode::Dark
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Windows Virtual-Key code (e.g. 0x51 = 'Q', 0x4B = 'K', 0x91 = ScrollLock)
    pub vk: u16,
}

impl Default for Hotkey {
    fn default() -> Self {
        // 默认快捷键：Ctrl + Alt + K
        Self {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            vk: 0x4B, // 'K'
        }
    }
}

impl Hotkey {
    pub fn display_string(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.win {
            parts.push("Win".to_string());
        }
        let key_name = crate::keys::vk_to_name(self.vk);
        if !parts.iter().any(|p| p.eq_ignore_ascii_case(&key_name)) {
            parts.push(key_name);
        }
        parts.join(" + ")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub role: AppRole,
    pub device_name: String,
    pub peer_ip: String,
    pub port: u16,
    pub pairing_key: String,
    pub hotkey: Hotkey,
    pub theme: ThemeMode,
    /// 浮窗显示持续时间（毫秒），默认 2000ms
    pub osd_duration_ms: u32,
    /// 是否自动重连（主控端）
    pub auto_connect: bool,
    /// 关闭主窗口时最小化到系统托盘
    pub minimize_to_tray: bool,
    /// 开机自启动
    pub start_with_windows: bool,
    /// 同步切换并共享鼠标（默认开启）
    pub share_mouse: bool,
    /// 远程鼠标移动灵敏度倍率（0.5 ~ 2.0，默认 1.0）
    pub mouse_speed: f32,
    /// 严格拦截单独触发的快捷键修饰键（如防微信右 Alt 语音弹窗与菜单栏闪烁，仍完整保留 Alt+Tab 等组合键）
    pub strict_hotkey_mod_block: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        let default_name = hostname::get()
            .ok()
            .and_then(|s| s.into_string().ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "我的电脑".to_string());

        Self {
            role: AppRole::Master,
            device_name: default_name,
            peer_ip: String::new(),
            port: DEFAULT_TCP_PORT,
            pairing_key: String::new(),
            hotkey: Hotkey::default(),
            theme: ThemeMode::System,
            osd_duration_ms: 2000,
            auto_connect: true,
            minimize_to_tray: true,
            start_with_windows: false,
            share_mouse: true,
            mouse_speed: 1.0,
            strict_hotkey_mod_block: true,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("KeyBridge").join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(cfg) = serde_json::from_str::<AppConfig>(&raw) {
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("序列化配置失败: {e}"))?;
        fs::write(&path, json).map_err(|e| format!("保存配置失败: {e}"))?;
        Ok(())
    }
}

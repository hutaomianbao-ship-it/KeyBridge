use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_SZ,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{IShellLinkW, ShellExecuteW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 读取 Windows 系统当前是否处于暗黑模式
pub fn is_windows_dark_mode() -> bool {
    unsafe {
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let value_name = to_wide("AppsUseLightTheme");
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return true;
        }

        let mut data: u32 = 0;
        let mut data_size = std::mem::size_of::<u32>() as u32;
        let mut reg_type = REG_DWORD;
        let res = RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        if res.is_ok() {
            data == 0
        } else {
            true
        }
    }
}

/// 设置 Windows 窗口原生标题栏暗黑/浅色主题
pub fn set_window_dark_titlebar(hwnd: HWND, dark: bool) {
    unsafe {
        let value: BOOL = BOOL(if dark { 1 } else { 0 });
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &value as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

fn startup_shortcut_path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join("KeyBridge.lnk"),
    )
}

fn has_registry_autostart() -> bool {
    unsafe {
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let value_name = to_wide("KeyBridge");
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let mut data_size: u32 = 0;
        let res = RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            None,
            None,
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        res.is_ok() && data_size > 2
    }
}

/// 查询当前系统实际的开机自启状态（同时兼容启动文件夹与注册表两种方式）
pub fn is_autostart_enabled() -> bool {
    let has_lnk = startup_shortcut_path()
        .map(|p| p.exists())
        .unwrap_or(false);
    has_lnk || has_registry_autostart()
}

/// 通过原生 COM IShellLinkW 在 Windows 启动文件夹创建自启快捷方式（绕过安全软件对 Run 注册表的拦截）
fn create_startup_shortcut(exe_path: &PathBuf) -> Result<(), String> {
    let lnk_path = startup_shortcut_path()
        .ok_or_else(|| "无法定位 Windows 启动文件夹".to_string())?;
    if let Some(parent) = lnk_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建启动目录失败: {e}"))?;
    }

    unsafe {
        let com_init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = com_init.is_ok();

        let result = (|| -> Result<(), String> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("创建快捷方式对象失败: {e}"))?;

            let exe_w = to_wide(&exe_path.to_string_lossy());
            link.SetPath(PCWSTR(exe_w.as_ptr()))
                .map_err(|e| format!("设置快捷方式路径失败: {e}"))?;

            let args_w = to_wide("--minimized");
            link.SetArguments(PCWSTR(args_w.as_ptr()))
                .map_err(|e| format!("设置启动参数失败: {e}"))?;

            if let Some(dir) = exe_path.parent() {
                let dir_w = to_wide(&dir.to_string_lossy());
                let _ = link.SetWorkingDirectory(PCWSTR(dir_w.as_ptr()));
            }

            let desc_w = to_wide("KeyBridge - 局域网键鼠共享");
            let _ = link.SetDescription(PCWSTR(desc_w.as_ptr()));
            let _ = link.SetIconLocation(PCWSTR(exe_w.as_ptr()), 0);

            let persist: IPersistFile = link
                .cast()
                .map_err(|e| format!("获取快捷方式持久化接口失败: {e}"))?;
            let lnk_w = to_wide(&lnk_path.to_string_lossy());
            persist
                .Save(PCWSTR(lnk_w.as_ptr()), true)
                .map_err(|e| format!("保存启动快捷方式失败: {e}"))?;
            Ok(())
        })();

        if need_uninit {
            CoUninitialize();
        }
        result
    }
}

fn try_set_registry_autostart(exe_path: &PathBuf) -> Result<(), String> {
    unsafe {
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let value_name = to_wide("KeyBridge");
        let mut hkey = HKEY::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_READ,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .map_err(|e| format!("打开注册表失败: {e}"))?;

        let cmd = format!("\"{}\" --minimized", exe_path.display());
        let wide_cmd = to_wide(&cmd);
        let bytes =
            std::slice::from_raw_parts(wide_cmd.as_ptr() as *const u8, wide_cmd.len() * 2);

        let write_res = RegSetValueExW(hkey, PCWSTR(value_name.as_ptr()), 0, REG_SZ, Some(bytes))
            .ok()
            .map_err(|e| format!("写入注册表失败: {e}"));
        let _ = RegCloseKey(hkey);
        write_res?;

        // 写后立即回读验证，防止安全软件静默拦截造成“假成功”
        if !has_registry_autostart() {
            return Err("安全软件拦截了注册表启动项写入".to_string());
        }
        Ok(())
    }
}

fn remove_registry_autostart() {
    unsafe {
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let value_name = to_wide("KeyBridge");
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .is_ok()
        {
            let _ = RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
    }
}

/// 配置 Windows 开机自启：优先使用 Windows 启动文件夹快捷方式（兼容 360 等安全软件），失败再回退注册表
pub fn set_autostart(enabled: bool) -> Result<String, String> {
    if enabled {
        let exe_path =
            std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?;

        // 优先写启动文件夹 .lnk，安全软件一般不会误拦截且在 Windows“启动应用”中原生可见
        match create_startup_shortcut(&exe_path) {
            Ok(()) => {
                // 清理旧注册表项避免开机重复拉起
                remove_registry_autostart();
                Ok("已开启开机自启（Windows 启动文件夹）".to_string())
            }
            Err(lnk_err) => {
                // 回退注册表 Run
                try_set_registry_autostart(&exe_path)
                    .map(|()| "已开启开机自启（系统注册表）".to_string())
                    .map_err(|reg_err| format!("开启失败：{lnk_err}；{reg_err}"))
            }
        }
    } else {
        remove_registry_autostart();
        if let Some(lnk) = startup_shortcut_path() {
            if lnk.exists() {
                std::fs::remove_file(&lnk)
                    .map_err(|e| format!("移除启动文件夹快捷方式失败: {e}"))?;
            }
        }
        if is_autostart_enabled() {
            return Err("关闭开机自启受安全软件限制，请在任务管理器“启动应用”中禁用".to_string());
        }
        Ok("已关闭 Windows 开机自启".to_string())
    }
}

/// 检测当前进程是否正以管理员权限运行
pub fn is_running_as_admin() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut TOKEN_ELEVATION as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

/// 以管理员身份重新启动 KeyBridge（解决以管理员运行的窗口/微信拦截受 UIPI 限制的问题）
pub fn relaunch_as_admin() -> Result<(), String> {
    let exe_path = std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?;
    let exe_w = to_wide(&exe_path.to_string_lossy());
    let args_w = to_wide("--elevated-relaunch");
    unsafe {
        let res = ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(args_w.as_ptr()),
            None,
            SW_SHOWNORMAL,
        );
        if (res.0 as isize) <= 32 {
            return Err("未获得管理员权限或用户取消了授权".to_string());
        }
    }
    Ok(())
}

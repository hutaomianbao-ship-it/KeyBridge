#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod config;
mod hook;
mod inject;
mod keys;
mod network;
mod osd;
mod protocol;
mod tray;
mod ui;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::w;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
};

use crate::config::AppConfig;
use crate::hook::{HookEvent, KeyboardHookController};
use crate::network::{start_engine, EngineCommand, SharedState};
use crate::osd::OsdController;
use crate::tray::{TrayAction, TrayHandle};
use crate::ui::{KeyBridgeApp, MAIN_WINDOW_TITLE};

fn main() -> eframe::Result<()> {
    let start_minimized = std::env::args().any(|a| a == "--minimized");
    let elevated_relaunch = std::env::args().any(|a| a == "--elevated-relaunch");

    // 1. 单实例互斥锁：防止同一台电脑误开多个实例导致钩子冲突
    let _single_instance_guard = unsafe {
        let mut attempts = if elevated_relaunch { 20 } else { 1 };
        let mut acquired = None;
        while attempts > 0 {
            let mutex = CreateMutexW(None, false, w!("Local\\KeyBridgeSingleInstanceMutex_x64"));
            if GetLastError() == ERROR_ALREADY_EXISTS {
                if let Ok(h) = mutex {
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                }
                if elevated_relaunch && attempts > 1 {
                    std::thread::sleep(std::time::Duration::from_millis(120));
                    attempts -= 1;
                    continue;
                }
                if let Ok(hwnd) = FindWindowW(None, w!("KeyBridge · 局域网键鼠共享")) {
                    if !hwnd.0.is_null() {
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    }
                }
                return Ok(());
            }
            acquired = Some(mutex);
            break;
        }
        acquired
    };

    // 2. 加载持久化配置并同步系统真实开机自启状态
    let mut config = AppConfig::load();
    config.start_with_windows = crate::autostart::is_autostart_enabled();
    let initial_hotkey = config.hotkey.clone();
    let initial_share_mouse = config.share_mouse;
    let initial_mouse_speed = config.mouse_speed;
    let initial_strict_mod = config.strict_hotkey_mod_block;
    let state = Arc::new(SharedState::new(config));

    // 3. 启动原生 Direct2D 右上角 2 秒状态浮窗线程
    let osd = OsdController::start();

    // 4. 启动底层 Win32 全局键鼠钩子线程
    let (hook_tx, hook_rx) = crossbeam_channel::unbounded::<HookEvent>();
    let hook = Arc::new(KeyboardHookController::start(
        initial_hotkey,
        initial_share_mouse,
        initial_mouse_speed,
        initial_strict_mod,
        hook_tx,
    ));

    // 5. 启动局域网发现 + TCP 低延迟转发引擎
    let cmd_tx = start_engine(state.clone(), osd.clone(), hook.clone(), hook_rx);

    // 6. 启动现代化暗黑/浅色自绘系统托盘
    let (_tray_handle, tray_rx) = TrayHandle::start(state.clone());
    let force_exit = Arc::new(AtomicBool::new(false));

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(MAIN_WINDOW_TITLE)
            .with_inner_size([640.0, 690.0])
            .with_min_inner_size([560.0, 560.0])
            .with_resizable(true),
        ..Default::default()
    };

    let state_for_ui = state.clone();
    let cmd_for_ui = cmd_tx.clone();
    let hook_for_ui = hook.clone();
    let exit_for_ui = force_exit.clone();

    eframe::run_native(
        MAIN_WINDOW_TITLE,
        native_options,
        Box::new(move |cc| {
            // 后台托盘事件监听线程：即使主窗口隐藏在托盘也能秒级唤醒或退出
            let egui_ctx = cc.egui_ctx.clone();
            let cmd_tray = cmd_for_ui.clone();
            let exit_tray = exit_for_ui.clone();
            std::thread::Builder::new()
                .name("kb-tray-dispatch".to_string())
                .spawn(move || {
                    while let Ok(action) = tray_rx.recv() {
                        match action {
                            TrayAction::ShowWindow => {
                                egui_ctx
                                    .send_viewport_cmd(egui::ViewportCommand::Visible(true));
                                egui_ctx
                                    .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                                egui_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                                egui_ctx.request_repaint();
                                unsafe {
                                    if let Ok(hwnd) =
                                        FindWindowW(None, w!("KeyBridge · 局域网键鼠共享"))
                                    {
                                        if !hwnd.0.is_null() {
                                            let _ = ShowWindow(hwnd, SW_SHOW);
                                            let _ = ShowWindow(hwnd, SW_RESTORE);
                                            let _ = SetForegroundWindow(hwnd);
                                        }
                                    }
                                }
                            }
                            TrayAction::ToggleControl => {
                                let _ = cmd_tray.send(EngineCommand::ToggleControlFromUi);
                            }
                            TrayAction::PreviewOsd => {
                                let _ = cmd_tray.send(EngineCommand::PreviewOsd);
                            }
                            TrayAction::ExitApp => {
                                exit_tray.store(true, Ordering::SeqCst);
                                egui_ctx
                                    .send_viewport_cmd(egui::ViewportCommand::Visible(true));
                                egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                egui_ctx.request_repaint();
                                // 兜底退出，确保托盘点击退出时进程干净结束
                                std::thread::sleep(std::time::Duration::from_millis(250));
                                std::process::exit(0);
                            }
                        }
                    }
                })
                .expect("spawn tray dispatch");

            Ok(Box::new(KeyBridgeApp::new(
                cc,
                state_for_ui,
                cmd_for_ui,
                hook_for_ui,
                exit_for_ui,
                start_minimized,
            )))
        }),
    )
}

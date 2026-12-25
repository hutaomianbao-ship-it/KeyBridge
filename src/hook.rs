use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use parking_lot::{Mutex, RwLock};
use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, SetCursorPos,
    SetTimer, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, SM_CXSCREEN, SM_CYSCREEN,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WNDCLASSW, WM_APP, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_POWERBROADCAST, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::config::Hotkey;
use crate::inject::{release_local_keys, INJECT_MAGIC};
use crate::keys::{
    is_alt_vk, is_ctrl_vk, is_modifier_vk, is_shift_vk, is_win_vk, VK_LCONTROL, VK_LMENU,
    VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use crate::protocol::{KeyEventData, MouseButton, MouseEventData};

const HOTKEY_ID_TOGGLE: i32 = 0x4B42; // "KB"
const WM_HOOK_SYNC_STATE: u32 = WM_APP + 61;
const WM_HOOK_QUIT: u32 = WM_APP + 62;
const WM_HOOK_RELEASE_LOCAL_MODS: u32 = WM_APP + 63;
const WM_HOOK_SCHEDULE_UNHOOK: u32 = WM_APP + 64;

const TIMER_HEALTH_CHECK: usize = 1;
const TIMER_UNHOOK_AFTER_RETURN: usize = 2;

/// 双引擎（RegisterHotKey + WH_KEYBOARD_LL）去重防抖时间窗，杜绝同一次按键来回连切
const TOGGLE_DEBOUNCE_MS: u64 = 220;
/// 被吞掉按键的最长保护有效期，防止丢 KEYUP 后永久卡死
const SWALLOW_EXPIRE_MS: u64 = 1500;
/// 切回主电脑后等待快捷键抬起再卸载低级钩子的宽限时间
const UNHOOK_DELAY_MS: u32 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEngineStatus {
    /// 受控端模式或已停止，未激活快捷键
    Disabled,
    /// Windows 内核原生 RegisterHotKey 已生效（零低级钩子、绝不拦截其他软件快捷键、穿透管理员窗口、永不超时）
    NativeKernel,
    /// 纯单修饰键模式（如单独右 Alt / 右 Ctrl），使用零干扰只读钩子监听
    HookSingleModifier,
    /// 目标快捷键已被系统内其他软件注册，已自动启用只读零干扰钩子兜底
    HookFallbackConflict,
}

#[derive(Debug, Clone)]
pub enum HookEvent {
    /// 需要转发到受控端的键盘事件
    ForwardKey(KeyEventData),
    /// 需要转发到受控端的鼠标事件
    ForwardMouse(MouseEventData),
    /// 通过快捷键即时完成了控制权切换（remote_active 已同步翻转）
    ControlToggled { remote_active: bool },
    /// 用户按下切换快捷键，但当前未连接受控端
    ToggleBlockedDisconnected,
    /// 快捷键录制完成
    RecordedHotkey(Hotkey),
    /// 快捷键注册引擎状态变化（用于日志与 UI 展示）
    EngineStatusChanged(HotkeyEngineStatus),
}

/// 实时物理修饰键快照（来自 GetAsyncKeyState 或单元测试注入，彻底消灭幽灵修饰键卡死）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierSnapshot {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

/// 极简、无修饰键暂存、永不阻拦其他软件快捷键的状态机
#[derive(Debug)]
struct KeyStateMachine {
    hotkey: Hotkey,
    /// 因触发切换或录制而被吞掉的键：vk -> 过期时间（自动超时清理，绝不卡死）
    swallowed_keys: HashMap<u16, Instant>,
    /// 录制模式中支持单按修饰键（如单独右 Alt / 右 Ctrl）
    recording_single_mod: Option<u16>,
    /// 录制模式中当前按下的修饰键集合
    recording_mods: HashMap<u16, bool>,
}

#[derive(Debug, PartialEq, Eq)]
enum KeyDecision {
    /// 100% 原始直通本机系统，绝不干涉任何其他软件的快捷键
    PassThroughLocal,
    /// 拦截并转发到受控端
    ForwardToRemote,
    /// 吞掉本次切换快捷键的按下/抬起，不泄露给本机或受控端
    SwallowOnly,
    /// 触发切换控制权
    Toggle { new_remote_active: bool },
    /// 未连接时按下切换键
    BlockedDisconnected,
    /// 录制到新快捷键
    Recorded(Hotkey),
    /// 取消录制
    RecordingCancelled,
}

impl KeyStateMachine {
    fn new(hotkey: Hotkey) -> Self {
        Self {
            hotkey,
            swallowed_keys: HashMap::new(),
            recording_single_mod: None,
            recording_mods: HashMap::new(),
        }
    }

    fn clear_transient(&mut self) {
        self.swallowed_keys.clear();
        self.recording_single_mod = None;
        self.recording_mods.clear();
    }

    fn prune_expired_swallows(&mut self, now: Instant) {
        self.swallowed_keys.retain(|_, &mut expire_at| expire_at > now);
    }

    fn mark_hotkey_swallowed(&mut self, now: Instant) {
        let expire = now + Duration::from_millis(SWALLOW_EXPIRE_MS);
        self.swallowed_keys.insert(self.hotkey.vk, expire);
        if self.hotkey.ctrl {
            self.swallowed_keys.insert(VK_LCONTROL, expire);
            self.swallowed_keys.insert(VK_RCONTROL, expire);
        }
        if self.hotkey.alt {
            self.swallowed_keys.insert(VK_LMENU, expire);
            self.swallowed_keys.insert(VK_RMENU, expire);
        }
        if self.hotkey.shift {
            self.swallowed_keys.insert(VK_LSHIFT, expire);
            self.swallowed_keys.insert(VK_RSHIFT, expire);
        }
        if self.hotkey.win {
            self.swallowed_keys.insert(VK_LWIN, expire);
            self.swallowed_keys.insert(VK_RWIN, expire);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process_physical_key(
        &mut self,
        vk: u16,
        is_down: bool,
        live_mods: ModifierSnapshot,
        enabled: bool,
        recording: bool,
        peer_connected: bool,
        remote_active: bool,
        native_hotkey_active: bool,
        now: Instant,
    ) -> KeyDecision {
        self.prune_expired_swallows(now);

        // 1. 快捷键录制模式（支持任意组合键、功能单键，以及单独右 Alt / 右 Ctrl）
        if recording {
            if is_modifier_vk(vk) {
                if is_down {
                    self.recording_mods.insert(vk, true);
                    if self.recording_mods.len() == 1 {
                        self.recording_single_mod = Some(vk);
                    } else {
                        self.recording_single_mod = None;
                    }
                    return KeyDecision::SwallowOnly;
                } else {
                    self.recording_mods.remove(&vk);
                    if let Some(single_mod) = self.recording_single_mod.take() {
                        if single_mod == vk {
                            return KeyDecision::Recorded(Hotkey {
                                ctrl: false,
                                alt: false,
                                shift: false,
                                win: false,
                                vk,
                            });
                        }
                    }
                    return KeyDecision::SwallowOnly;
                }
            }

            if is_down {
                if vk == 0x1B {
                    self.recording_single_mod = None;
                    self.recording_mods.clear();
                    return KeyDecision::RecordingCancelled;
                }
                self.recording_single_mod = None;
                let ctrl = self.recording_mods.keys().any(|&k| is_ctrl_vk(k));
                let alt = self.recording_mods.keys().any(|&k| is_alt_vk(k));
                let shift = self.recording_mods.keys().any(|&k| is_shift_vk(k));
                let win = self.recording_mods.keys().any(|&k| is_win_vk(k));
                let recorded = Hotkey {
                    ctrl,
                    alt,
                    shift,
                    win,
                    vk,
                };
                self.mark_hotkey_swallowed_for(&recorded, now);
                self.recording_mods.clear();
                return KeyDecision::Recorded(recorded);
            }

            if self.swallowed_keys.remove(&vk).is_some() {
                return KeyDecision::SwallowOnly;
            }
            return KeyDecision::SwallowOnly;
        }

        if !enabled {
            return KeyDecision::PassThroughLocal;
        }

        // 2. 清理刚触发快捷键产生的重复按下/松开残留（仅吞掉目标键，且自动超时绝不卡死）
        if self.swallowed_keys.contains_key(&vk) {
            if !is_down {
                self.swallowed_keys.remove(&vk);
            }
            return KeyDecision::SwallowOnly;
        }

        // 3. 本地模式 + 内核 RegisterHotKey 已接管：
        // 钩子层 100% 原始直通，绝不碰任何按键、绝不阻拦任何其他软件的快捷键！
        if !remote_active && native_hotkey_active {
            return KeyDecision::PassThroughLocal;
        }

        // 4. 精确匹配切换快捷键（基于操作系统实时物理键态 live_mods，永不幽灵卡死）
        if is_down && matches_hotkey_live(&self.hotkey, vk, live_mods) {
            self.mark_hotkey_swallowed(now);
            if !peer_connected {
                return KeyDecision::BlockedDisconnected;
            }
            return KeyDecision::Toggle {
                new_remote_active: !remote_active,
            };
        }

        // 5. 其余所有按键：远程模式转发给副电脑，本地模式 100% 原样直通！
        if remote_active {
            KeyDecision::ForwardToRemote
        } else {
            KeyDecision::PassThroughLocal
        }
    }

    fn mark_hotkey_swallowed_for(&mut self, hk: &Hotkey, now: Instant) {
        let expire = now + Duration::from_millis(SWALLOW_EXPIRE_MS);
        self.swallowed_keys.insert(hk.vk, expire);
        if hk.ctrl {
            self.swallowed_keys.insert(VK_LCONTROL, expire);
            self.swallowed_keys.insert(VK_RCONTROL, expire);
        }
        if hk.alt {
            self.swallowed_keys.insert(VK_LMENU, expire);
            self.swallowed_keys.insert(VK_RMENU, expire);
        }
        if hk.shift {
            self.swallowed_keys.insert(VK_LSHIFT, expire);
            self.swallowed_keys.insert(VK_RSHIFT, expire);
        }
        if hk.win {
            self.swallowed_keys.insert(VK_LWIN, expire);
            self.swallowed_keys.insert(VK_RWIN, expire);
        }
    }
}

struct MouseState {
    saved_pos: Option<POINT>,
    anchor: POINT,
    rem_x: f32,
    rem_y: f32,
    speed: f32,
}

impl MouseState {
    fn new(speed: f32) -> Self {
        Self {
            saved_pos: None,
            anchor: POINT { x: 0, y: 0 },
            rem_x: 0.0,
            rem_y: 0.0,
            speed: speed.clamp(0.3, 3.0),
        }
    }

    unsafe fn park_cursor_at_center(&mut self) {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            self.saved_pos = Some(pt);
        }
        let cx = (GetSystemMetrics(SM_CXSCREEN) / 2).max(100);
        let cy = (GetSystemMetrics(SM_CYSCREEN) / 2).max(100);
        self.anchor = POINT { x: cx, y: cy };
        self.rem_x = 0.0;
        self.rem_y = 0.0;
        let _ = SetCursorPos(cx, cy);
    }

    unsafe fn restore_cursor(&mut self) {
        self.rem_x = 0.0;
        self.rem_y = 0.0;
        if let Some(pos) = self.saved_pos.take() {
            let _ = SetCursorPos(pos.x, pos.y);
        }
    }
}

struct HookRuntime {
    enabled: AtomicBool,
    remote_active: AtomicBool,
    peer_connected: AtomicBool,
    recording_hotkey: AtomicBool,
    share_mouse: AtomicBool,
    /// 当前是否已成功通过 Windows 内核 RegisterHotKey 注册切换键
    native_hotkey_active: AtomicBool,
    /// 引擎状态，供 UI 展示
    engine_status: RwLock<HotkeyEngineStatus>,
    /// 当前已向 Windows 内核注册的快捷键快照
    registered_hotkey: Mutex<Option<Hotkey>>,
    /// 单调启动基准时间，用于双引擎去重防抖
    epoch: Instant,
    last_toggle_ms: AtomicU64,
    key_sm: Mutex<KeyStateMachine>,
    mouse: Mutex<MouseState>,
    tx: Sender<HookEvent>,
}

impl HookRuntime {
    /// 原子检查并记录切换防抖（220ms 内仅允许触发一次，防止 WM_HOTKEY 与低级钩子重复翻转）
    fn try_acquire_toggle_debounce(&self) -> bool {
        let now_ms = self.epoch.elapsed().as_millis() as u64 + 1000;
        let prev = self.last_toggle_ms.load(Ordering::SeqCst);
        if now_ms.saturating_sub(prev) < TOGGLE_DEBOUNCE_MS {
            return false;
        }
        self.last_toggle_ms
            .compare_exchange(prev, now_ms, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    fn set_engine_status(&self, status: HotkeyEngineStatus) {
        let mut cur = self.engine_status.write();
        if *cur != status {
            *cur = status;
            let _ = self.tx.try_send(HookEvent::EngineStatusChanged(status));
        }
    }
}

static HOOK_RUNTIME: OnceLock<Arc<HookRuntime>> = OnceLock::new();
static mut HOOK_KB_HANDLE: HHOOK = HHOOK(std::ptr::null_mut());
static mut HOOK_MOUSE_HANDLE: HHOOK = HHOOK(std::ptr::null_mut());
static mut HOOK_MSG_HWND: HWND = HWND(std::ptr::null_mut());

pub struct KeyboardHookController {
    runtime: Arc<HookRuntime>,
    msg_hwnd_raw: usize,
}

impl KeyboardHookController {
    pub fn start(
        initial_hotkey: Hotkey,
        share_mouse: bool,
        mouse_speed: f32,
        tx: Sender<HookEvent>,
    ) -> Self {
        let runtime = Arc::new(HookRuntime {
            enabled: AtomicBool::new(false),
            remote_active: AtomicBool::new(false),
            peer_connected: AtomicBool::new(false),
            recording_hotkey: AtomicBool::new(false),
            share_mouse: AtomicBool::new(share_mouse),
            native_hotkey_active: AtomicBool::new(false),
            engine_status: RwLock::new(HotkeyEngineStatus::Disabled),
            registered_hotkey: Mutex::new(None),
            epoch: Instant::now(),
            last_toggle_ms: AtomicU64::new(0),
            key_sm: Mutex::new(KeyStateMachine::new(initial_hotkey)),
            mouse: Mutex::new(MouseState::new(mouse_speed)),
            tx,
        });

        let _ = HOOK_RUNTIME.set(runtime.clone());

        let (hwnd_tx, hwnd_rx) = crossbeam_channel::bounded::<usize>(1);
        thread::Builder::new()
            .name("kb-hotkey-engine".to_string())
            .spawn(move || {
                run_hook_message_loop(hwnd_tx);
            })
            .expect("spawn hotkey engine thread");

        let msg_hwnd_raw = hwnd_rx.recv().unwrap_or(0);
        Self {
            runtime,
            msg_hwnd_raw,
        }
    }

    fn request_sync(&self) {
        if self.msg_hwnd_raw != 0 {
            unsafe {
                let hwnd = HWND(self.msg_hwnd_raw as *mut _);
                let _ = PostMessageW(hwnd, WM_HOOK_SYNC_STATE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// 供用户手动点按钮强制刷新并重新注册快捷键与钩子
    pub fn refresh_hotkey_registration(&self) {
        self.runtime.key_sm.lock().clear_transient();
        self.request_sync();
    }

    pub fn engine_status(&self) -> HotkeyEngineStatus {
        *self.runtime.engine_status.read()
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.runtime.enabled.store(enabled, Ordering::SeqCst);
        if !enabled {
            let was_remote = self.runtime.remote_active.swap(false, Ordering::SeqCst);
            self.runtime.key_sm.lock().clear_transient();
            if was_remote {
                unsafe {
                    self.runtime.mouse.lock().restore_cursor();
                }
            }
        }
        self.request_sync();
    }

    pub fn set_remote_active(&self, active: bool) {
        let prev = self.runtime.remote_active.swap(active, Ordering::SeqCst);
        if prev != active && self.runtime.share_mouse.load(Ordering::SeqCst) {
            unsafe {
                if active {
                    self.runtime.mouse.lock().park_cursor_at_center();
                } else {
                    self.runtime.mouse.lock().restore_cursor();
                }
            }
        }
        self.request_sync();
    }

    pub fn set_peer_connected(&self, connected: bool) {
        self.runtime
            .peer_connected
            .store(connected, Ordering::SeqCst);
        if !connected {
            let was_remote = self.runtime.remote_active.swap(false, Ordering::SeqCst);
            self.runtime.key_sm.lock().clear_transient();
            if was_remote {
                unsafe {
                    self.runtime.mouse.lock().restore_cursor();
                }
            }
            self.request_sync();
        }
    }

    pub fn set_hotkey(&self, hk: Hotkey) {
        {
            let mut sm = self.runtime.key_sm.lock();
            sm.hotkey = hk;
            sm.clear_transient();
        }
        self.request_sync();
    }

    pub fn set_mouse_options(&self, share_mouse: bool, mouse_speed: f32) {
        let prev = self.runtime.share_mouse.swap(share_mouse, Ordering::SeqCst);
        {
            let mut ms = self.runtime.mouse.lock();
            ms.speed = mouse_speed.clamp(0.3, 3.0);
            if self.runtime.remote_active.load(Ordering::SeqCst) {
                unsafe {
                    if !prev && share_mouse {
                        ms.park_cursor_at_center();
                    } else if prev && !share_mouse {
                        ms.restore_cursor();
                    }
                }
            }
        }
        self.request_sync();
    }

    pub fn set_recording_hotkey(&self, recording: bool) {
        self.runtime
            .recording_hotkey
            .store(recording, Ordering::SeqCst);
        self.runtime.key_sm.lock().clear_transient();
        self.request_sync();
    }

    pub fn is_recording_hotkey(&self) -> bool {
        self.runtime.recording_hotkey.load(Ordering::SeqCst)
    }
}

impl Drop for KeyboardHookController {
    fn drop(&mut self) {
        unsafe {
            self.runtime.mouse.lock().restore_cursor();
        }
        if self.msg_hwnd_raw != 0 {
            unsafe {
                let hwnd = HWND(self.msg_hwnd_raw as *mut _);
                let _ = PostMessageW(hwnd, WM_HOOK_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn run_hook_message_loop(hwnd_tx: Sender<usize>) {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("KeyBridgeHotkeyHostWindowClass");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(hook_msg_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        // 使用不可见顶级窗口（非 HWND_MESSAGE），既支持 RegisterHotKey 又可接收休眠唤醒 WM_POWERBROADCAST
        let hwnd = match CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name,
            w!("KeyBridge Hotkey Host"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                let _ = hwnd_tx.send(0);
                return;
            }
        };

        HOOK_MSG_HWND = hwnd;
        sync_kernel_hotkey_and_hooks(hwnd, true);

        // 每 10 秒低频健康检查：仅在开机时 RegisterHotKey 失败的情况下尝试自愈，绝不反复拆装健康钩子
        SetTimer(hwnd, TIMER_HEALTH_CHECK, 10_000, None);

        let _ = hwnd_tx.send(hwnd.0 as usize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(hwnd, TIMER_HEALTH_CHECK);
        let _ = KillTimer(hwnd, TIMER_UNHOOK_AFTER_RETURN);
        unregister_kernel_hotkey(hwnd);
        uninstall_kb_hook();
        uninstall_mouse_hook();
        HOOK_MSG_HWND = HWND(std::ptr::null_mut());
    }
}

unsafe fn unregister_kernel_hotkey(hwnd: HWND) {
    if let Some(rt) = HOOK_RUNTIME.get() {
        let mut reg = rt.registered_hotkey.lock();
        if reg.take().is_some() {
            let _ = UnregisterHotKey(hwnd, HOTKEY_ID_TOGGLE);
        }
        rt.native_hotkey_active.store(false, Ordering::SeqCst);
    }
}

unsafe fn ensure_kb_hook_installed() {
    if HOOK_KB_HANDLE.0.is_null() {
        if let Ok(h) = SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(low_level_keyboard_proc),
            HINSTANCE::default(),
            0,
        ) {
            HOOK_KB_HANDLE = h;
        }
    }
}

unsafe fn uninstall_kb_hook() {
    if !HOOK_KB_HANDLE.0.is_null() {
        let _ = UnhookWindowsHookEx(HOOK_KB_HANDLE);
        HOOK_KB_HANDLE = HHOOK(std::ptr::null_mut());
    }
}

unsafe fn ensure_mouse_hook_installed() {
    if HOOK_MOUSE_HANDLE.0.is_null() {
        if let Ok(h) = SetWindowsHookExW(
            WH_MOUSE_LL,
            Some(low_level_mouse_proc),
            HINSTANCE::default(),
            0,
        ) {
            HOOK_MOUSE_HANDLE = h;
        }
    }
}

unsafe fn uninstall_mouse_hook() {
    if !HOOK_MOUSE_HANDLE.0.is_null() {
        let _ = UnhookWindowsHookEx(HOOK_MOUSE_HANDLE);
        HOOK_MOUSE_HANDLE = HHOOK(std::ptr::null_mut());
    }
}

fn hotkey_to_win32_mods(hk: &Hotkey) -> HOT_KEY_MODIFIERS {
    let mut mods = MOD_NOREPEAT;
    if hk.ctrl {
        mods |= MOD_CONTROL;
    }
    if hk.alt {
        mods |= MOD_ALT;
    }
    if hk.shift {
        mods |= MOD_SHIFT;
    }
    if hk.win {
        mods |= MOD_WIN;
    }
    mods
}

/// 统一同步内核级 RegisterHotKey 与按需低级钩子：
/// - 平时控制主电脑时：只保留内核 RegisterHotKey，彻底卸载键鼠低级钩子（0 干扰、不拦截其他软件快捷键！）
/// - 切到副电脑时：即时挂载全新键鼠低级钩子，转发全部输入并支持同一套快捷键双向切回
unsafe fn sync_kernel_hotkey_and_hooks(hwnd: HWND, force_re_register: bool) {
    let Some(rt) = HOOK_RUNTIME.get() else {
        return;
    };

    let enabled = rt.enabled.load(Ordering::SeqCst);
    let recording = rt.recording_hotkey.load(Ordering::SeqCst);
    let remote_active = rt.remote_active.load(Ordering::SeqCst);
    let share_mouse = rt.share_mouse.load(Ordering::SeqCst);
    let hotkey = rt.key_sm.lock().hotkey.clone();

    // 1. 快捷键录制中：临时注销内核快捷键，挂载键盘钩子捕捉任意按键
    if recording {
        unregister_kernel_hotkey(hwnd);
        uninstall_mouse_hook();
        ensure_kb_hook_installed();
        return;
    }

    // 2. 非主控端 / 停用状态：全部卸载，0 系统资源占用
    if !enabled {
        unregister_kernel_hotkey(hwnd);
        uninstall_kb_hook();
        uninstall_mouse_hook();
        rt.set_engine_status(HotkeyEngineStatus::Disabled);
        return;
    }

    // 3. 同步 Windows 内核级 RegisterHotKey（支持除纯单修饰键外的所有组合键与单键）
    let mut native_ok = rt.native_hotkey_active.load(Ordering::SeqCst);
    if is_modifier_vk(hotkey.vk) {
        unregister_kernel_hotkey(hwnd);
        native_ok = false;
        rt.set_engine_status(HotkeyEngineStatus::HookSingleModifier);
    } else {
        let need_register = force_re_register
            || !native_ok
            || rt.registered_hotkey.lock().as_ref() != Some(&hotkey);
        if need_register {
            unregister_kernel_hotkey(hwnd);
            let mods = hotkey_to_win32_mods(&hotkey);
            if RegisterHotKey(hwnd, HOTKEY_ID_TOGGLE, mods, hotkey.vk as u32).is_ok() {
                *rt.registered_hotkey.lock() = Some(hotkey.clone());
                rt.native_hotkey_active.store(true, Ordering::SeqCst);
                native_ok = true;
                rt.set_engine_status(HotkeyEngineStatus::NativeKernel);
            } else {
                *rt.registered_hotkey.lock() = None;
                rt.native_hotkey_active.store(false, Ordering::SeqCst);
                native_ok = false;
                rt.set_engine_status(HotkeyEngineStatus::HookFallbackConflict);
            }
        }
    }

    // 4. 按需挂载 / 卸载键鼠低级钩子
    if remote_active {
        let _ = KillTimer(hwnd, TIMER_UNHOOK_AFTER_RETURN);
        ensure_kb_hook_installed();
        if share_mouse {
            ensure_mouse_hook_installed();
        } else {
            uninstall_mouse_hook();
        }
    } else {
        uninstall_mouse_hook();
        if native_ok {
            // 核心亮点：平时控制主电脑且内核快捷键已生效时，彻底卸载低级键盘钩子！
            uninstall_kb_hook();
        } else {
            // 仅当单修饰键或目标快捷键被其他软件占用时，启用只读零干扰钩子兜底
            ensure_kb_hook_installed();
        }
    }
}

/// 在异步消息循环中温和释放本机当前按住的修饰键（绝不在低级钩子回调中同步调用 SendInput！）
unsafe fn release_currently_held_local_modifiers() {
    let mut to_release: Vec<(u16, u16, bool)> = Vec::new();
    let candidates = [
        (VK_LCONTROL, 0x1D_u16, false),
        (VK_RCONTROL, 0x1D_u16, true),
        (VK_LMENU, 0x38_u16, false),
        (VK_RMENU, 0x38_u16, true),
        (VK_LSHIFT, 0x2A_u16, false),
        (VK_RSHIFT, 0x36_u16, false),
        (VK_LWIN, 0x5B_u16, true),
        (VK_RWIN, 0x5C_u16, true),
    ];
    for (vk, scan, ext) in candidates {
        if (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 {
            to_release.push((vk, scan, ext));
        }
    }
    if !to_release.is_empty() {
        release_local_keys(&to_release);
    }
}

unsafe fn handle_kernel_wm_hotkey(hwnd: HWND) {
    let Some(rt) = HOOK_RUNTIME.get() else {
        return;
    };
    if !rt.enabled.load(Ordering::SeqCst) || rt.recording_hotkey.load(Ordering::SeqCst) {
        return;
    }
    if !rt.try_acquire_toggle_debounce() {
        return;
    }

    if !rt.peer_connected.load(Ordering::SeqCst) {
        let _ = rt.tx.try_send(HookEvent::ToggleBlockedDisconnected);
        return;
    }

    let prev_remote = rt.remote_active.load(Ordering::SeqCst);
    let new_remote = !prev_remote;
    rt.remote_active.store(new_remote, Ordering::SeqCst);

    rt.key_sm.lock().mark_hotkey_swallowed(Instant::now());

    if rt.share_mouse.load(Ordering::SeqCst) {
        let mut ms = rt.mouse.lock();
        if new_remote {
            ms.park_cursor_at_center();
        } else {
            ms.restore_cursor();
        }
    }

    if new_remote {
        // 切至副电脑：立即安装低级钩子捕获并转发键鼠，并释放本机残留修饰键
        sync_kernel_hotkey_and_hooks(hwnd, false);
        release_currently_held_local_modifiers();
    } else {
        // 切回主电脑：延迟 200ms 卸载钩子，平滑吞掉快捷键松开事件
        release_currently_held_local_modifiers();
        SetTimer(hwnd, TIMER_UNHOOK_AFTER_RETURN, UNHOOK_DELAY_MS, None);
    }

    let _ = rt.tx.try_send(HookEvent::ControlToggled {
        remote_active: new_remote,
    });
}

unsafe extern "system" fn hook_msg_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            if wparam.0 as i32 == HOTKEY_ID_TOGGLE {
                handle_kernel_wm_hotkey(hwnd);
            }
            LRESULT(0)
        }
        WM_HOOK_SYNC_STATE => {
            sync_kernel_hotkey_and_hooks(hwnd, false);
            LRESULT(0)
        }
        WM_HOOK_RELEASE_LOCAL_MODS => {
            release_currently_held_local_modifiers();
            LRESULT(0)
        }
        WM_HOOK_SCHEDULE_UNHOOK => {
            SetTimer(hwnd, TIMER_UNHOOK_AFTER_RETURN, UNHOOK_DELAY_MS, None);
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            // 系统睡眠/休眠唤醒后，重新校验并注册内核级快捷键，防止唤醒后失效
            if let Some(rt) = HOOK_RUNTIME.get() {
                rt.key_sm.lock().clear_transient();
            }
            sync_kernel_hotkey_and_hooks(hwnd, true);
            LRESULT(1)
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_UNHOOK_AFTER_RETURN => {
                    let _ = KillTimer(hwnd, TIMER_UNHOOK_AFTER_RETURN);
                    sync_kernel_hotkey_and_hooks(hwnd, false);
                }
                TIMER_HEALTH_CHECK => {
                    if let Some(rt) = HOOK_RUNTIME.get() {
                        let enabled = rt.enabled.load(Ordering::SeqCst);
                        let recording = rt.recording_hotkey.load(Ordering::SeqCst);
                        let native_ok = rt.native_hotkey_active.load(Ordering::SeqCst);
                        if enabled && !recording && !native_ok {
                            // 仅在之前注册失败（如开机瞬间冲突或未就绪）时温和自愈
                            sync_kernel_hotkey_and_hooks(hwnd, true);
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_HOOK_QUIT | WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn query_live_modifier_snapshot(current_vk: u16, is_down: bool) -> ModifierSnapshot {
    let pressed = |vk: u16| -> bool {
        if vk == current_vk {
            is_down
        } else {
            (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0
        }
    };
    ModifierSnapshot {
        ctrl: pressed(VK_LCONTROL) || pressed(VK_RCONTROL),
        alt: pressed(VK_LMENU) || pressed(VK_RMENU),
        shift: pressed(VK_LSHIFT) || pressed(VK_RSHIFT),
        win: pressed(VK_LWIN) || pressed(VK_RWIN),
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let Some(rt) = HOOK_RUNTIME.get() else {
        return CallNextHookEx(None, code, wparam, lparam);
    };

    let kbd = &*(lparam.0 as *const KBDLLHOOKSTRUCT);

    if kbd.dwExtraInfo == INJECT_MAGIC || (kbd.flags.0 & LLKHF_INJECTED.0) != 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let msg = wparam.0 as u32;
    let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
    if !is_down && !is_up {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let vk = kbd.vkCode as u16;
    let scan = kbd.scanCode as u16;
    let is_extended = (kbd.flags.0 & LLKHF_EXTENDED.0) != 0;

    let enabled = rt.enabled.load(Ordering::SeqCst);
    let recording = rt.recording_hotkey.load(Ordering::SeqCst);
    let peer_connected = rt.peer_connected.load(Ordering::SeqCst);
    let remote_active = rt.remote_active.load(Ordering::SeqCst);
    let native_hotkey_active = rt.native_hotkey_active.load(Ordering::SeqCst);
    let live_mods = query_live_modifier_snapshot(vk, is_down);

    let decision = rt.key_sm.lock().process_physical_key(
        vk,
        is_down,
        live_mods,
        enabled,
        recording,
        peer_connected,
        remote_active,
        native_hotkey_active,
        Instant::now(),
    );

    match decision {
        KeyDecision::PassThroughLocal => CallNextHookEx(None, code, wparam, lparam),
        KeyDecision::SwallowOnly => LRESULT(1),
        KeyDecision::RecordingCancelled => {
            rt.recording_hotkey.store(false, Ordering::SeqCst);
            if !HOOK_MSG_HWND.0.is_null() {
                let _ = PostMessageW(HOOK_MSG_HWND, WM_HOOK_SYNC_STATE, WPARAM(0), LPARAM(0));
            }
            LRESULT(1)
        }
        KeyDecision::Recorded(hk) => {
            rt.recording_hotkey.store(false, Ordering::SeqCst);
            rt.key_sm.lock().hotkey = hk.clone();
            let _ = rt.tx.try_send(HookEvent::RecordedHotkey(hk));
            if !HOOK_MSG_HWND.0.is_null() {
                let _ = PostMessageW(HOOK_MSG_HWND, WM_HOOK_SYNC_STATE, WPARAM(0), LPARAM(0));
            }
            LRESULT(1)
        }
        KeyDecision::BlockedDisconnected => {
            if rt.try_acquire_toggle_debounce() {
                let _ = rt.tx.try_send(HookEvent::ToggleBlockedDisconnected);
            }
            LRESULT(1)
        }
        KeyDecision::Toggle { new_remote_active } => {
            if !rt.try_acquire_toggle_debounce() {
                return LRESULT(1);
            }

            rt.remote_active.store(new_remote_active, Ordering::SeqCst);

            if rt.share_mouse.load(Ordering::SeqCst) {
                let mut ms = rt.mouse.lock();
                if new_remote_active {
                    ms.park_cursor_at_center();
                } else {
                    ms.restore_cursor();
                }
            }

            // 全部在消息线程异步执行，钩子回调零阻塞，永不触发 LowLevelHooksTimeout！
            if !HOOK_MSG_HWND.0.is_null() {
                let _ = PostMessageW(
                    HOOK_MSG_HWND,
                    WM_HOOK_RELEASE_LOCAL_MODS,
                    WPARAM(0),
                    LPARAM(0),
                );
                if new_remote_active {
                    let _ = PostMessageW(HOOK_MSG_HWND, WM_HOOK_SYNC_STATE, WPARAM(0), LPARAM(0));
                } else {
                    let _ = PostMessageW(
                        HOOK_MSG_HWND,
                        WM_HOOK_SCHEDULE_UNHOOK,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }

            let _ = rt.tx.try_send(HookEvent::ControlToggled {
                remote_active: new_remote_active,
            });
            LRESULT(1)
        }
        KeyDecision::ForwardToRemote => {
            let ev = KeyEventData {
                vk,
                scan,
                is_up,
                is_extended,
            };
            let _ = rt.tx.try_send(HookEvent::ForwardKey(ev));
            LRESULT(1)
        }
    }
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let Some(rt) = HOOK_RUNTIME.get() else {
        return CallNextHookEx(None, code, wparam, lparam);
    };

    if !rt.enabled.load(Ordering::SeqCst)
        || !rt.remote_active.load(Ordering::SeqCst)
        || !rt.share_mouse.load(Ordering::SeqCst)
    {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let ms_info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
    if ms_info.dwExtraInfo == INJECT_MAGIC || (ms_info.flags & LLMHF_INJECTED) != 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let msg = wparam.0 as u32;
    let event = match msg {
        WM_MOUSEMOVE => {
            let mut m = rt.mouse.lock();
            let raw_dx = ms_info.pt.x - m.anchor.x;
            let raw_dy = ms_info.pt.y - m.anchor.y;
            if raw_dx == 0 && raw_dy == 0 {
                return LRESULT(1);
            }
            let scaled_x = raw_dx as f32 * m.speed + m.rem_x;
            let scaled_y = raw_dy as f32 * m.speed + m.rem_y;
            let out_dx = scaled_x.trunc() as i32;
            let out_dy = scaled_y.trunc() as i32;
            m.rem_x = scaled_x - out_dx as f32;
            m.rem_y = scaled_y - out_dy as f32;

            if out_dx == 0 && out_dy == 0 {
                return LRESULT(1);
            }
            Some(MouseEventData::Move {
                dx: out_dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                dy: out_dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            })
        }
        WM_LBUTTONDOWN => Some(MouseEventData::Button {
            button: MouseButton::Left,
            is_up: false,
        }),
        WM_LBUTTONUP => Some(MouseEventData::Button {
            button: MouseButton::Left,
            is_up: true,
        }),
        WM_RBUTTONDOWN => Some(MouseEventData::Button {
            button: MouseButton::Right,
            is_up: false,
        }),
        WM_RBUTTONUP => Some(MouseEventData::Button {
            button: MouseButton::Right,
            is_up: true,
        }),
        WM_MBUTTONDOWN => Some(MouseEventData::Button {
            button: MouseButton::Middle,
            is_up: false,
        }),
        WM_MBUTTONUP => Some(MouseEventData::Button {
            button: MouseButton::Middle,
            is_up: true,
        }),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let xbtn = ((ms_info.mouseData >> 16) & 0xFFFF) as u16;
            let btn = match xbtn {
                1 => Some(MouseButton::X1),
                2 => Some(MouseButton::X2),
                _ => None,
            };
            btn.map(|button| MouseEventData::Button {
                button,
                is_up: msg == WM_XBUTTONUP,
            })
        }
        WM_MOUSEWHEEL => {
            let delta = ((ms_info.mouseData >> 16) & 0xFFFF) as i16;
            Some(MouseEventData::Wheel {
                delta,
                horizontal: false,
            })
        }
        WM_MOUSEHWHEEL => {
            let delta = ((ms_info.mouseData >> 16) & 0xFFFF) as i16;
            Some(MouseEventData::Wheel {
                delta,
                horizontal: true,
            })
        }
        _ => None,
    };

    if let Some(ev) = event {
        let _ = rt.tx.try_send(HookEvent::ForwardMouse(ev));
        return LRESULT(1);
    }

    CallNextHookEx(None, code, wparam, lparam)
}

fn matches_hotkey_live(hk: &Hotkey, vk: u16, mods: ModifierSnapshot) -> bool {
    if vk != hk.vk {
        return false;
    }
    let expected_ctrl = hk.ctrl || is_ctrl_vk(hk.vk);
    let expected_alt = hk.alt || is_alt_vk(hk.vk);
    let expected_shift = hk.shift || is_shift_vk(hk.vk);
    let expected_win = hk.win || is_win_vk(hk.vk);

    mods.ctrl == expected_ctrl
        && mods.alt == expected_alt
        && mods.shift == expected_shift
        && mods.win == expected_win
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_blocks_other_apps_hotkeys_in_local_mode() {
        let hk = Hotkey {
            ctrl: false,
            alt: true,
            shift: false,
            win: false,
            vk: 0x5A, // Alt + Z
        };
        let mut sm = KeyStateMachine::new(hk);
        let t0 = Instant::now();
        let alt_mod = ModifierSnapshot {
            alt: true,
            ..Default::default()
        };
        let ctrl_mod = ModifierSnapshot {
            ctrl: true,
            ..Default::default()
        };

        // 即使退化到钩子兜底模式（native_hotkey_active = false），按 Alt、Alt+Tab、Alt+A、Ctrl+C 全都 100% 原样直通！
        assert_eq!(
            sm.process_physical_key(VK_LMENU, true, alt_mod, true, false, true, false, false, t0),
            KeyDecision::PassThroughLocal
        );
        assert_eq!(
            sm.process_physical_key(0x09, true, alt_mod, true, false, true, false, false, t0),
            KeyDecision::PassThroughLocal
        );
        assert_eq!(
            sm.process_physical_key(0x41, true, alt_mod, true, false, true, false, false, t0),
            KeyDecision::PassThroughLocal
        );
        assert_eq!(
            sm.process_physical_key(0x43, true, ctrl_mod, true, false, true, false, false, t0),
            KeyDecision::PassThroughLocal
        );
        // 只有精确按下 Alt + Z 本身才会触发切换
        assert_eq!(
            sm.process_physical_key(0x5A, true, alt_mod, true, false, true, false, false, t0),
            KeyDecision::Toggle {
                new_remote_active: true
            }
        );
    }

    #[test]
    fn same_hotkey_toggles_back_even_after_missed_keyups() {
        let hk = Hotkey {
            ctrl: false,
            alt: true,
            shift: false,
            win: false,
            vk: 0x5A, // Alt + Z
        };
        let mut sm = KeyStateMachine::new(hk);
        let t0 = Instant::now();
        let alt_mod = ModifierSnapshot {
            alt: true,
            ..Default::default()
        };

        // 模拟远程控制中按下 Alt + Z 切回主电脑
        assert_eq!(
            sm.process_physical_key(0x5A, true, alt_mod, true, false, true, true, true, t0),
            KeyDecision::Toggle {
                new_remote_active: false
            }
        );
        // 假设 Z 的 KEYUP 因锁屏/切窗口彻底丢失，2 秒后自动过期，不会永久卡死！
        let t_later = t0 + Duration::from_secs(2);
        assert_eq!(
            sm.process_physical_key(0x5A, true, alt_mod, true, false, true, true, true, t_later),
            KeyDecision::Toggle {
                new_remote_active: false
            }
        );
    }

    #[test]
    fn single_modifier_hotkey_can_be_recorded_and_toggled() {
        let mut sm = KeyStateMachine::new(Hotkey::default());
        let t0 = Instant::now();
        let alt_mod = ModifierSnapshot {
            alt: true,
            ..Default::default()
        };
        let no_mod = ModifierSnapshot::default();

        assert_eq!(
            sm.process_physical_key(VK_RMENU, true, alt_mod, true, true, true, false, false, t0),
            KeyDecision::SwallowOnly
        );
        let recorded = match sm.process_physical_key(
            VK_RMENU, false, no_mod, true, true, true, false, false, t0,
        ) {
            KeyDecision::Recorded(hk) => hk,
            other => panic!("expected Recorded(RAlt), got {other:?}"),
        };
        assert_eq!(recorded.vk, VK_RMENU);

        sm.hotkey = recorded;
        assert_eq!(
            sm.process_physical_key(VK_RMENU, true, alt_mod, true, false, true, false, false, t0),
            KeyDecision::Toggle {
                new_remote_active: true
            }
        );
        assert_eq!(
            sm.process_physical_key(VK_RMENU, false, no_mod, true, false, true, true, false, t0),
            KeyDecision::SwallowOnly
        );
        assert_eq!(
            sm.process_physical_key(VK_RMENU, true, alt_mod, true, false, true, true, false, t0),
            KeyDecision::Toggle {
                new_remote_active: false
            }
        );
    }
}

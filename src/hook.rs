use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, SetCursorPos,
    SetTimer, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, EVENT_OBJECT_FOCUS,
    EVENT_SYSTEM_FOREGROUND, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED,
    LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, SM_CXSCREEN, SM_CYSCREEN, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINDOW_EX_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_DESTROY,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

use crate::config::Hotkey;
use crate::inject::{release_local_keys, send_local_key_events, INJECT_MAGIC};
use crate::keys::{is_alt_vk, is_ctrl_vk, is_modifier_vk, is_shift_vk, is_win_vk};
use crate::protocol::{KeyEventData, MouseButton, MouseEventData};

const WM_HOOK_PROMOTE: u32 = WM_APP + 61;
const WM_HOOK_QUIT: u32 = WM_APP + 62;
const TIMER_PROMOTE_PERIODIC: usize = 1;
const TIMER_FLUSH_DEFERRED: usize = 2;
const TIMER_PROMOTE_FOLLOWUP_1: usize = 3;
const TIMER_PROMOTE_FOLLOWUP_2: usize = 4;

/// 非严格模式下（允许单按/长按 Alt 透传），长按超过 550ms 后放行到当前受控电脑
const DEFER_HOLD_TIMEOUT_MS: u64 = 550;

#[derive(Debug, Clone)]
pub enum HookEvent {
    /// 需要转发到受控端的键盘事件
    ForwardKey(KeyEventData),
    /// 需要转发到受控端的鼠标事件
    ForwardMouse(MouseEventData),
    /// 通过快捷键即时完成了控制权切换（remote_active 已在钩子侧同步翻转）
    ControlToggled { remote_active: bool },
    /// 用户按下切换快捷键，但当前未连接受控端
    ToggleBlockedDisconnected,
    /// 快捷键录制完成
    RecordedHotkey(Hotkey),
}

#[derive(Debug, Clone)]
struct DeferredMod {
    ev: KeyEventData,
    at: Instant,
    for_remote: bool,
}

/// 可单元测试的快捷键、修饰键暂存与双向切换状态机
#[derive(Debug)]
struct KeyStateMachine {
    hotkey: Hotkey,
    /// 当前物理按下的修饰键集合：vk -> (scan, is_extended)
    pressed_modifiers: HashMap<u16, (u16, bool)>,
    /// 已被暂存（尚未发送给本机或远程）的快捷键修饰键，防止 Alt+Z 等触发微信右 Alt 弹窗
    deferred_mods: Vec<DeferredMod>,
    /// 因触发快捷键或录制而被吞掉的键（避免 keyup 泄漏及长按重复触发）
    swallowed_keys: HashSet<u16>,
    /// 录制模式中支持单按修饰键（如单独右 Alt / 右 Ctrl）
    recording_single_mod: Option<u16>,
}

#[derive(Debug, PartialEq, Eq)]
enum KeyDecision {
    /// 正常放行给本机系统
    PassThroughLocal,
    /// 拦截并转发到受控端
    ForwardToRemote,
    /// 先刷新暂存修饰键，再按严格顺序发送到本地（吞掉原始事件并用 SendInput 顺序注入）
    FlushToLocal(Vec<KeyEventData>),
    /// 先刷新暂存修饰键，再按严格顺序转发到远程
    FlushToRemote(Vec<KeyEventData>),
    /// 吞掉此事件，不给本机也不给远程
    SwallowOnly,
    /// 触发切换控制权，并携带新状态及需要在本机释放的“已非暂存”修饰键列表
    Toggle {
        new_remote_active: bool,
        release_local_mods: Vec<(u16, u16, bool)>,
    },
    /// 未连接时按下切换键（吞掉按键并提醒用户）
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
            pressed_modifiers: HashMap::new(),
            deferred_mods: Vec::new(),
            swallowed_keys: HashSet::new(),
            recording_single_mod: None,
        }
    }

    fn clear_swallowed(&mut self) {
        self.swallowed_keys.clear();
        self.deferred_mods.clear();
    }

    fn is_deferred_vk(&self, vk: u16) -> bool {
        self.deferred_mods.iter().any(|d| d.ev.vk == vk)
    }

    /// 定时/鼠标点击时刷新暂存修饰键：
    /// - 严格模式下（strict_mod_block = true），超时不会自动泄漏孤立修饰键；仅在鼠标按键/滚轮组合操作时强制刷新
    fn drain_expired_deferred(
        &mut self,
        now: Instant,
        force_all: bool,
        strict_mod_block: bool,
    ) -> (Vec<KeyEventData>, Vec<KeyEventData>) {
        if self.deferred_mods.is_empty() {
            return (Vec::new(), Vec::new());
        }
        if !force_all && strict_mod_block {
            return (Vec::new(), Vec::new());
        }
        let expired = force_all
            || self.deferred_mods.iter().any(|d| {
                now.saturating_duration_since(d.at) >= Duration::from_millis(DEFER_HOLD_TIMEOUT_MS)
            });
        if !expired {
            return (Vec::new(), Vec::new());
        }

        let mut local_evs = Vec::new();
        let mut remote_evs = Vec::new();
        for d in self.deferred_mods.drain(..) {
            if d.for_remote {
                remote_evs.push(d.ev);
            } else {
                local_evs.push(d.ev);
            }
        }
        (local_evs, remote_evs)
    }

    fn process_physical_key(
        &mut self,
        vk: u16,
        scan: u16,
        is_down: bool,
        is_extended: bool,
        enabled: bool,
        recording: bool,
        peer_connected: bool,
        remote_active: bool,
        strict_mod_block: bool,
        now: Instant,
    ) -> KeyDecision {
        // 1. 始终保持物理修饰键状态与真实键盘同步
        if is_modifier_vk(vk) {
            if is_down {
                self.pressed_modifiers.insert(vk, (scan, is_extended));
            } else {
                self.pressed_modifiers.remove(&vk);
            }
        }

        // 2. 快捷键录制模式（同时支持组合键如 Alt+Z，也支持单按修饰键如右 Alt / 右 Ctrl）
        if recording {
            if is_down {
                if vk == 0x1B {
                    self.recording_single_mod = None;
                    return KeyDecision::RecordingCancelled;
                }
                if is_modifier_vk(vk) {
                    if self.pressed_modifiers.len() == 1 {
                        self.recording_single_mod = Some(vk);
                    } else {
                        self.recording_single_mod = None;
                    }
                    return KeyDecision::SwallowOnly;
                }
                self.recording_single_mod = None;
                let (ctrl, alt, shift, win) = current_modifier_flags(&self.pressed_modifiers);
                let recorded = Hotkey {
                    ctrl,
                    alt,
                    shift,
                    win,
                    vk,
                };
                self.swallowed_keys.insert(vk);
                for &mvk in self.pressed_modifiers.keys() {
                    self.swallowed_keys.insert(mvk);
                }
                return KeyDecision::Recorded(recorded);
            } else {
                if let Some(single_mod) = self.recording_single_mod.take() {
                    if single_mod == vk {
                        let recorded = Hotkey {
                            ctrl: false,
                            alt: false,
                            shift: false,
                            win: false,
                            vk,
                        };
                        return KeyDecision::Recorded(recorded);
                    }
                }
                if self.swallowed_keys.remove(&vk) {
                    return KeyDecision::SwallowOnly;
                }
            }
            return KeyDecision::SwallowOnly;
        }

        if !enabled {
            return KeyDecision::PassThroughLocal;
        }

        // 3. 吞掉因快捷键触发产生的重复按下与抬起事件
        if self.swallowed_keys.contains(&vk) {
            if !is_down {
                self.swallowed_keys.remove(&vk);
            }
            return KeyDecision::SwallowOnly;
        }

        let current_ev = KeyEventData {
            vk,
            scan,
            is_up: !is_down,
            is_extended,
        };

        // 4. 最高优先级检测自定义切换快捷键：
        // 无论当前处于主电脑还是副电脑，同一套快捷键都会在此优先截获并完成双向切换！
        if is_down && matches_hotkey(&self.hotkey, vk, &self.pressed_modifiers) {
            self.swallowed_keys.insert(vk);
            for &mod_vk in self.pressed_modifiers.keys() {
                self.swallowed_keys.insert(mod_vk);
            }

            let deferred_vks: HashSet<u16> =
                self.deferred_mods.iter().map(|d| d.ev.vk).collect();
            self.deferred_mods.clear();

            if !peer_connected {
                return KeyDecision::BlockedDisconnected;
            }

            let new_remote_active = !remote_active;
            let release_local_mods = if new_remote_active {
                self.pressed_modifiers
                    .iter()
                    .filter(|(&mvk, _)| !deferred_vks.contains(&mvk))
                    .map(|(&mvk, &(mscan, mext))| (mvk, mscan, mext))
                    .collect()
            } else {
                Vec::new()
            };

            return KeyDecision::Toggle {
                new_remote_active,
                release_local_mods,
            };
        }

        // 5. 智能暂存属于快捷键前缀的修饰键（例如快捷键为 Alt+Z，按下右 Alt 时先暂存不发给微信！）
        if is_hotkey_prefix_modifier(&self.hotkey, vk) {
            if is_down {
                if self.is_deferred_vk(vk) {
                    return KeyDecision::SwallowOnly;
                }
                if mods_are_subset_of_hotkey(&self.hotkey, &self.pressed_modifiers) {
                    self.deferred_mods.push(DeferredMod {
                        ev: current_ev,
                        at: now,
                        for_remote: remote_active,
                    });
                    return KeyDecision::SwallowOnly;
                }
            } else if self.is_deferred_vk(vk) {
                if strict_mod_block {
                    // 严格防误触模式：单独按下并松开快捷键修饰键（如单独点按/慢按右 Alt），
                    // 直接彻底吞掉而不回放，彻底消除微信弹窗与菜单栏闪烁！
                    // （注：Alt+Tab / Alt+F4 / Alt+点击 等真实组合键在第 6 步会 0 延迟放行）
                    self.deferred_mods.retain(|d| d.ev.vk != vk);
                    return KeyDecision::SwallowOnly;
                }
                // 宽松模式：仅向当前受控电脑回放 [DOWN, UP]
                let mut flushed: Vec<KeyEventData> =
                    self.deferred_mods.drain(..).map(|d| d.ev).collect();
                flushed.push(current_ev);
                return if remote_active {
                    KeyDecision::FlushToRemote(flushed)
                } else {
                    KeyDecision::FlushToLocal(flushed)
                };
            }
        }

        // 6. 用户按下了其他键（例如 Alt + Tab / Alt + F4）：立刻先按顺序刷新暂存修饰键，再送出当前键！
        if !self.deferred_mods.is_empty() {
            let mut flushed: Vec<KeyEventData> =
                self.deferred_mods.drain(..).map(|d| d.ev).collect();
            flushed.push(current_ev);
            return if remote_active {
                KeyDecision::FlushToRemote(flushed)
            } else {
                KeyDecision::FlushToLocal(flushed)
            };
        }

        // 7. 常规按键路由
        if remote_active {
            KeyDecision::ForwardToRemote
        } else {
            KeyDecision::PassThroughLocal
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
    strict_mod_block: AtomicBool,
    key_sm: Mutex<KeyStateMachine>,
    mouse: Mutex<MouseState>,
    tx: Sender<HookEvent>,
}

static HOOK_RUNTIME: OnceLock<Arc<HookRuntime>> = OnceLock::new();
static mut HOOK_KB_HANDLE: HHOOK = HHOOK(std::ptr::null_mut());
static mut HOOK_MOUSE_HANDLE: HHOOK = HHOOK(std::ptr::null_mut());
static mut HOOK_MSG_HWND: HWND = HWND(std::ptr::null_mut());
static mut LAST_PROMOTE_AT: Option<Instant> = None;

pub struct KeyboardHookController {
    runtime: Arc<HookRuntime>,
    msg_hwnd_raw: usize,
}

impl KeyboardHookController {
    pub fn start(
        initial_hotkey: Hotkey,
        share_mouse: bool,
        mouse_speed: f32,
        strict_mod_block: bool,
        tx: Sender<HookEvent>,
    ) -> Self {
        let runtime = Arc::new(HookRuntime {
            enabled: AtomicBool::new(false),
            remote_active: AtomicBool::new(false),
            peer_connected: AtomicBool::new(false),
            recording_hotkey: AtomicBool::new(false),
            share_mouse: AtomicBool::new(share_mouse),
            strict_mod_block: AtomicBool::new(strict_mod_block),
            key_sm: Mutex::new(KeyStateMachine::new(initial_hotkey)),
            mouse: Mutex::new(MouseState::new(mouse_speed)),
            tx,
        });

        let _ = HOOK_RUNTIME.set(runtime.clone());

        let (hwnd_tx, hwnd_rx) = crossbeam_channel::bounded::<usize>(1);
        thread::Builder::new()
            .name("kb-mouse-ll-hook".to_string())
            .spawn(move || {
                run_hook_message_loop(hwnd_tx);
            })
            .expect("spawn input hook thread");

        let msg_hwnd_raw = hwnd_rx.recv().unwrap_or(0);
        Self {
            runtime,
            msg_hwnd_raw,
        }
    }

    /// 主动将键鼠钩子置顶到 Windows 钩子链最前端（抢在微信等应用钩子之前截获按键）
    pub fn promote_to_front(&self) {
        if self.msg_hwnd_raw != 0 {
            unsafe {
                let hwnd = HWND(self.msg_hwnd_raw as *mut _);
                let _ = PostMessageW(hwnd, WM_HOOK_PROMOTE, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.runtime.enabled.store(enabled, Ordering::SeqCst);
        if enabled {
            self.promote_to_front();
        } else {
            let was_remote = self.runtime.remote_active.swap(false, Ordering::SeqCst);
            self.runtime.key_sm.lock().clear_swallowed();
            if was_remote {
                unsafe {
                    self.runtime.mouse.lock().restore_cursor();
                }
            }
        }
    }

    pub fn set_remote_active(&self, active: bool) {
        let prev = self.runtime.remote_active.swap(active, Ordering::SeqCst);
        if active {
            self.promote_to_front();
        }
        if prev == active {
            return;
        }
        if self.runtime.share_mouse.load(Ordering::SeqCst) {
            unsafe {
                if active {
                    self.runtime.mouse.lock().park_cursor_at_center();
                } else {
                    self.runtime.mouse.lock().restore_cursor();
                }
            }
        }
    }

    pub fn set_peer_connected(&self, connected: bool) {
        self.runtime
            .peer_connected
            .store(connected, Ordering::SeqCst);
        if connected {
            self.promote_to_front();
        } else {
            let was_remote = self.runtime.remote_active.swap(false, Ordering::SeqCst);
            self.runtime.key_sm.lock().clear_swallowed();
            if was_remote {
                unsafe {
                    self.runtime.mouse.lock().restore_cursor();
                }
            }
        }
    }

    pub fn set_hotkey(&self, hk: Hotkey) {
        let mut sm = self.runtime.key_sm.lock();
        sm.hotkey = hk;
        sm.clear_swallowed();
    }

    pub fn set_strict_mod_block(&self, strict: bool) {
        self.runtime
            .strict_mod_block
            .store(strict, Ordering::SeqCst);
        self.runtime.key_sm.lock().clear_swallowed();
    }

    pub fn set_mouse_options(&self, share_mouse: bool, mouse_speed: f32) {
        let prev = self.runtime.share_mouse.swap(share_mouse, Ordering::SeqCst);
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

    pub fn set_recording_hotkey(&self, recording: bool) {
        self.runtime
            .recording_hotkey
            .store(recording, Ordering::SeqCst);
        let mut sm = self.runtime.key_sm.lock();
        sm.recording_single_mod = None;
        sm.clear_swallowed();
        if recording {
            drop(sm);
            self.promote_to_front();
        }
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
        let class_name = w!("KeyBridgeHookMsgWindowClass");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(hook_msg_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("KeyBridge Hook Host"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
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
        install_or_promote_hooks(true);

        // 监听前台窗口切换（切聊天软件）与焦点控件切换（切输入框）：
        // 触发瞬间立即 + 65ms + 180ms 三段抢回钩子链头，彻底消灭微信焦点重挂钩空窗期！
        let fg_hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_focus_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        let focus_hook = SetWinEventHook(
            EVENT_OBJECT_FOCUS,
            EVENT_OBJECT_FOCUS,
            None,
            Some(win_event_focus_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );

        // 周期兜底置顶（每 3 秒）与非严格模式暂存刷新定时器
        SetTimer(hwnd, TIMER_PROMOTE_PERIODIC, 3000, None);
        SetTimer(hwnd, TIMER_FLUSH_DEFERRED, 50, None);

        let _ = hwnd_tx.send(hwnd.0 as usize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(hwnd, TIMER_PROMOTE_PERIODIC);
        let _ = KillTimer(hwnd, TIMER_FLUSH_DEFERRED);
        let _ = KillTimer(hwnd, TIMER_PROMOTE_FOLLOWUP_1);
        let _ = KillTimer(hwnd, TIMER_PROMOTE_FOLLOWUP_2);
        if !fg_hook.is_invalid() {
            let _ = UnhookWinEvent(fg_hook);
        }
        if !focus_hook.is_invalid() {
            let _ = UnhookWinEvent(focus_hook);
        }
        if !HOOK_KB_HANDLE.0.is_null() {
            let _ = UnhookWindowsHookEx(HOOK_KB_HANDLE);
            HOOK_KB_HANDLE = HHOOK(std::ptr::null_mut());
        }
        if !HOOK_MOUSE_HANDLE.0.is_null() {
            let _ = UnhookWindowsHookEx(HOOK_MOUSE_HANDLE);
            HOOK_MOUSE_HANDLE = HHOOK(std::ptr::null_mut());
        }
        HOOK_MSG_HWND = HWND(std::ptr::null_mut());
    }
}

/// 窗口切换 / 输入框焦点切换回调（在同一消息线程内直接触发，零跨线程延迟）
unsafe extern "system" fn win_event_focus_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _event_time: u32,
) {
    let Some(rt) = HOOK_RUNTIME.get() else {
        return;
    };
    if !rt.enabled.load(Ordering::SeqCst) {
        return;
    }

    // 1. 立即置顶（防抖 25ms）
    install_or_promote_hooks(false);

    // 2. 分别在 65ms 与 180ms 后再各置顶一次：覆盖微信/Qt/Electron 获得焦点后异步重挂钩子的窗口期！
    if !HOOK_MSG_HWND.0.is_null() {
        SetTimer(HOOK_MSG_HWND, TIMER_PROMOTE_FOLLOWUP_1, 65, None);
        SetTimer(HOOK_MSG_HWND, TIMER_PROMOTE_FOLLOWUP_2, 180, None);
    }
}

/// 无缝置顶钩子：先安装新钩子到链头，再卸载旧钩子（同一消息线程内执行，零空窗、零重复）
unsafe fn install_or_promote_hooks(force: bool) {
    let now = Instant::now();
    if !force {
        if let Some(last) = LAST_PROMOTE_AT {
            if now.saturating_duration_since(last) < Duration::from_millis(25) {
                return;
            }
        }
    }
    LAST_PROMOTE_AT = Some(now);

    if let Ok(new_kb) = SetWindowsHookExW(
        WH_KEYBOARD_LL,
        Some(low_level_keyboard_proc),
        HINSTANCE::default(),
        0,
    ) {
        let old = HOOK_KB_HANDLE;
        HOOK_KB_HANDLE = new_kb;
        if !old.0.is_null() {
            let _ = UnhookWindowsHookEx(old);
        }
    }

    if let Ok(new_mouse) = SetWindowsHookExW(
        WH_MOUSE_LL,
        Some(low_level_mouse_proc),
        HINSTANCE::default(),
        0,
    ) {
        let old = HOOK_MOUSE_HANDLE;
        HOOK_MOUSE_HANDLE = new_mouse;
        if !old.0.is_null() {
            let _ = UnhookWindowsHookEx(old);
        }
    }
}

unsafe extern "system" fn hook_msg_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOOK_PROMOTE => {
            install_or_promote_hooks(true);
            LRESULT(0)
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_PROMOTE_PERIODIC => {
                    if let Some(rt) = HOOK_RUNTIME.get() {
                        if rt.enabled.load(Ordering::SeqCst) {
                            install_or_promote_hooks(true);
                        }
                    }
                }
                TIMER_PROMOTE_FOLLOWUP_1 | TIMER_PROMOTE_FOLLOWUP_2 => {
                    let _ = KillTimer(hwnd, wparam.0);
                    if let Some(rt) = HOOK_RUNTIME.get() {
                        if rt.enabled.load(Ordering::SeqCst) {
                            install_or_promote_hooks(true);
                        }
                    }
                }
                TIMER_FLUSH_DEFERRED => {
                    if let Some(rt) = HOOK_RUNTIME.get() {
                        let strict = rt.strict_mod_block.load(Ordering::SeqCst);
                        let (local_evs, remote_evs) = rt.key_sm.lock().drain_expired_deferred(
                            Instant::now(),
                            false,
                            strict,
                        );
                        if !local_evs.is_empty() {
                            send_local_key_events(&local_evs);
                        }
                        for ev in remote_evs {
                            let _ = rt.tx.try_send(HookEvent::ForwardKey(ev));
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
    let strict_mod_block = rt.strict_mod_block.load(Ordering::SeqCst);

    let decision = rt.key_sm.lock().process_physical_key(
        vk,
        scan,
        is_down,
        is_extended,
        enabled,
        recording,
        peer_connected,
        remote_active,
        strict_mod_block,
        Instant::now(),
    );

    match decision {
        KeyDecision::PassThroughLocal => CallNextHookEx(None, code, wparam, lparam),
        KeyDecision::SwallowOnly => LRESULT(1),
        KeyDecision::FlushToLocal(events) => {
            send_local_key_events(&events);
            LRESULT(1)
        }
        KeyDecision::FlushToRemote(events) => {
            for ev in events {
                let _ = rt.tx.try_send(HookEvent::ForwardKey(ev));
            }
            LRESULT(1)
        }
        KeyDecision::RecordingCancelled => {
            rt.recording_hotkey.store(false, Ordering::SeqCst);
            LRESULT(1)
        }
        KeyDecision::Recorded(hk) => {
            rt.recording_hotkey.store(false, Ordering::SeqCst);
            rt.key_sm.lock().hotkey = hk.clone();
            let _ = rt.tx.try_send(HookEvent::RecordedHotkey(hk));
            LRESULT(1)
        }
        KeyDecision::BlockedDisconnected => {
            let _ = rt.tx.try_send(HookEvent::ToggleBlockedDisconnected);
            LRESULT(1)
        }
        KeyDecision::Toggle {
            new_remote_active,
            release_local_mods,
        } => {
            rt.remote_active.store(new_remote_active, Ordering::SeqCst);

            if !release_local_mods.is_empty() {
                release_local_keys(&release_local_mods);
            }

            if rt.share_mouse.load(Ordering::SeqCst) {
                let mut ms = rt.mouse.lock();
                if new_remote_active {
                    ms.park_cursor_at_center();
                } else {
                    ms.restore_cursor();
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

    let ms_info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
    if ms_info.dwExtraInfo == INJECT_MAGIC || (ms_info.flags & LLMHF_INJECTED) != 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let msg = wparam.0 as u32;
    // 仅在主动按下鼠标键或滚动滚轮时（如 Alt+点击 / Ctrl+滚轮）刷新暂存修饰键，
    // 不在 WM_LBUTTONUP（点击完输入框松手瞬间）误刷出 Alt！
    let is_mouse_combo_trigger = matches!(
        msg,
        WM_LBUTTONDOWN
            | WM_RBUTTONDOWN
            | WM_MBUTTONDOWN
            | WM_XBUTTONDOWN
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
    );
    if is_mouse_combo_trigger && rt.enabled.load(Ordering::SeqCst) {
        let strict = rt.strict_mod_block.load(Ordering::SeqCst);
        let (local_evs, remote_evs) =
            rt.key_sm
                .lock()
                .drain_expired_deferred(Instant::now(), true, strict);
        if !local_evs.is_empty() {
            send_local_key_events(&local_evs);
        }
        for ev in remote_evs {
            let _ = rt.tx.try_send(HookEvent::ForwardKey(ev));
        }
    }

    if !rt.enabled.load(Ordering::SeqCst)
        || !rt.remote_active.load(Ordering::SeqCst)
        || !rt.share_mouse.load(Ordering::SeqCst)
    {
        return CallNextHookEx(None, code, wparam, lparam);
    }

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

fn current_modifier_flags(mods: &HashMap<u16, (u16, bool)>) -> (bool, bool, bool, bool) {
    let ctrl = mods.keys().any(|&k| is_ctrl_vk(k));
    let alt = mods.keys().any(|&k| is_alt_vk(k));
    let shift = mods.keys().any(|&k| is_shift_vk(k));
    let win = mods.keys().any(|&k| is_win_vk(k));
    (ctrl, alt, shift, win)
}

fn is_hotkey_prefix_modifier(hk: &Hotkey, vk: u16) -> bool {
    if is_modifier_vk(hk.vk) {
        return false;
    }
    (hk.ctrl && is_ctrl_vk(vk))
        || (hk.alt && is_alt_vk(vk))
        || (hk.shift && is_shift_vk(vk))
        || (hk.win && is_win_vk(vk))
}

fn mods_are_subset_of_hotkey(hk: &Hotkey, mods: &HashMap<u16, (u16, bool)>) -> bool {
    let (ctrl, alt, shift, win) = current_modifier_flags(mods);
    (!ctrl || hk.ctrl) && (!alt || hk.alt) && (!shift || hk.shift) && (!win || hk.win)
}

fn matches_hotkey(hk: &Hotkey, vk: u16, mods: &HashMap<u16, (u16, bool)>) -> bool {
    if vk != hk.vk {
        return false;
    }
    let (ctrl, alt, shift, win) = current_modifier_flags(mods);
    let expected_ctrl = hk.ctrl || is_ctrl_vk(hk.vk);
    let expected_alt = hk.alt || is_alt_vk(hk.vk);
    let expected_shift = hk.shift || is_shift_vk(hk.vk);
    let expected_win = hk.win || is_win_vk(hk.vk);

    ctrl == expected_ctrl && alt == expected_alt && shift == expected_shift && win == expected_win
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::{VK_LCONTROL, VK_LMENU, VK_RMENU};

    #[test]
    fn strict_mode_swallows_bare_alt_tap_and_slow_alt_z_while_preserving_alt_tab() {
        let hk = Hotkey {
            ctrl: false,
            alt: true,
            shift: false,
            win: false,
            vk: 0x5A, // 'Z'
        };
        let mut sm = KeyStateMachine::new(hk);
        let t0 = Instant::now();
        let t_slow = t0 + Duration::from_secs(2);

        // 1) Bare Right Alt tap is completely swallowed in strict mode (zero WeChat flash!)
        assert_eq!(
            sm.process_physical_key(VK_RMENU, 0x38, true, true, true, false, true, false, true, t0),
            KeyDecision::SwallowOnly
        );
        // Even 2 seconds later, timer does NOT flush in strict mode
        let (loc, rem) = sm.drain_expired_deferred(t_slow, false, true);
        assert!(loc.is_empty() && rem.is_empty());
        // Release Right Alt alone -> swallowed!
        assert_eq!(
            sm.process_physical_key(
                VK_RMENU, 0x38, false, true, true, false, true, false, true, t_slow
            ),
            KeyDecision::SwallowOnly
        );

        // 2) Slow Alt + Z (1.5s gap) STILL switches cleanly with zero leaked Alt!
        assert_eq!(
            sm.process_physical_key(VK_RMENU, 0x38, true, true, true, false, true, false, true, t0),
            KeyDecision::SwallowOnly
        );
        match sm.process_physical_key(0x5A, 0x2C, true, false, true, false, true, false, true, t_slow)
        {
            KeyDecision::Toggle {
                new_remote_active,
                release_local_mods,
            } => {
                assert!(new_remote_active);
                assert!(release_local_mods.is_empty());
            }
            other => panic!("expected clean Toggle on slow Alt+Z, got {other:?}"),
        }
        assert_eq!(
            sm.process_physical_key(0x5A, 0x2C, false, false, true, false, true, true, true, t_slow),
            KeyDecision::SwallowOnly
        );
        assert_eq!(
            sm.process_physical_key(
                VK_RMENU, 0x38, false, true, true, false, true, true, true, t_slow
            ),
            KeyDecision::SwallowOnly
        );

        // 3) Alt + Tab STILL flushes [Alt DOWN, Tab DOWN] in strict order!
        assert_eq!(
            sm.process_physical_key(VK_LMENU, 0x38, true, false, true, false, true, false, true, t0),
            KeyDecision::SwallowOnly
        );
        match sm.process_physical_key(0x09, 0x0F, true, false, true, false, true, false, true, t0) {
            KeyDecision::FlushToLocal(evs) => {
                assert_eq!(evs.len(), 2);
                assert_eq!(evs[0].vk, VK_LMENU);
                assert_eq!(evs[1].vk, 0x09);
            }
            other => panic!("expected FlushToLocal for Alt+Tab, got {other:?}"),
        }
    }

    #[test]
    fn single_right_alt_hotkey_can_be_recorded_and_toggled() {
        let mut sm = KeyStateMachine::new(Hotkey::default());
        let t0 = Instant::now();

        assert_eq!(
            sm.process_physical_key(VK_RMENU, 0x38, true, true, true, true, true, false, true, t0),
            KeyDecision::SwallowOnly
        );
        let recorded = match sm.process_physical_key(
            VK_RMENU, 0x38, false, true, true, true, true, false, true, t0,
        ) {
            KeyDecision::Recorded(hk) => hk,
            other => panic!("expected Recorded(RAlt), got {other:?}"),
        };
        assert_eq!(recorded.vk, VK_RMENU);

        sm.hotkey = recorded;
        assert!(matches!(
            sm.process_physical_key(VK_RMENU, 0x38, true, true, true, false, true, false, true, t0),
            KeyDecision::Toggle {
                new_remote_active: true,
                ..
            }
        ));
        assert_eq!(
            sm.process_physical_key(VK_RMENU, 0x38, false, true, true, false, true, true, true, t0),
            KeyDecision::SwallowOnly
        );
        assert!(matches!(
            sm.process_physical_key(VK_RMENU, 0x38, true, true, true, false, true, true, true, t0),
            KeyDecision::Toggle {
                new_remote_active: false,
                ..
            }
        ));
    }

    #[test]
    fn same_combo_hotkey_toggles_back_and_forth_reliably() {
        let hk = Hotkey {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            vk: 0x4B,
        };
        let mut sm = KeyStateMachine::new(hk);
        let t0 = Instant::now();
        let mut remote = false;

        assert_eq!(
            sm.process_physical_key(
                VK_LCONTROL, 0x1D, true, false, true, false, true, remote, true, t0
            ),
            KeyDecision::SwallowOnly
        );
        assert_eq!(
            sm.process_physical_key(
                VK_LMENU, 0x38, true, false, true, false, true, remote, true, t0
            ),
            KeyDecision::SwallowOnly
        );
        assert!(matches!(
            sm.process_physical_key(0x4B, 0x25, true, false, true, false, true, remote, true, t0),
            KeyDecision::Toggle {
                new_remote_active: true,
                ..
            }
        ));
        remote = true;
        assert_eq!(
            sm.process_physical_key(0x4B, 0x25, true, false, true, false, true, remote, true, t0),
            KeyDecision::SwallowOnly
        );
        assert_eq!(
            sm.process_physical_key(0x4B, 0x25, false, false, true, false, true, remote, true, t0),
            KeyDecision::SwallowOnly
        );
        assert!(matches!(
            sm.process_physical_key(0x4B, 0x25, true, false, true, false, true, remote, true, t0),
            KeyDecision::Toggle {
                new_remote_active: false,
                ..
            }
        ));
    }
}

use std::collections::HashSet;
use std::mem::size_of;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};

use crate::keys::{is_alt_vk, is_win_vk};
use crate::protocol::{KeyEventData, MouseButton, MouseEventData};

/// 标记由 KeyBridge 自身注入的键鼠事件，避免被底层钩子循环拦截
pub const INJECT_MAGIC: usize = 0x4B42_5247; // "KBRG"

/// 无副作用掩码键（AutoHotkey 同款方案），在释放 Alt/Win 前注入，防止触发菜单栏或微信单按 Alt 弹窗
const VK_MENU_MASK: u16 = 0xE8;

const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;

/// 在本机（受控端）注入键盘与鼠标事件，并维护按下状态集合以便随时一键全释放
pub struct InputInjector {
    /// 当前处于按下状态的键盘键：(vk, scan, is_extended)
    pressed_keys: HashSet<(u16, u16, bool)>,
    /// 当前处于按下状态的鼠标按键
    pressed_buttons: HashSet<MouseButton>,
}

impl InputInjector {
    pub fn new() -> Self {
        Self {
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
        }
    }

    pub fn inject_key(&mut self, ev: KeyEventData) {
        if ev.is_up {
            self.pressed_keys.remove(&(ev.vk, ev.scan, ev.is_extended));
        } else {
            self.pressed_keys.insert((ev.vk, ev.scan, ev.is_extended));
        }
        let input = build_key_input(ev.vk, ev.scan, ev.is_up, ev.is_extended);
        unsafe {
            SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }

    pub fn inject_mouse(&mut self, ev: MouseEventData) {
        let input = match ev {
            MouseEventData::Move { dx, dy } => build_mouse_move(dx as i32, dy as i32),
            MouseEventData::Button { button, is_up } => {
                if is_up {
                    self.pressed_buttons.remove(&button);
                } else {
                    self.pressed_buttons.insert(button);
                }
                build_mouse_button(button, is_up)
            }
            MouseEventData::Wheel { delta, horizontal } => {
                build_mouse_wheel(delta, horizontal)
            }
        };
        unsafe {
            SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }

    /// 强制抬起所有由远程按下的键盘键与鼠标键，彻底杜绝切换/断连卡键或卡拖拽
    pub fn release_all(&mut self) {
        let keys: Vec<(u16, u16, bool)> = self.pressed_keys.drain().collect();
        let has_alt_or_win = keys.iter().any(|&(vk, _, _)| is_alt_vk(vk) || is_win_vk(vk));

        let mut inputs: Vec<INPUT> = Vec::new();
        if has_alt_or_win {
            // 在释放 Alt/Win 前插入无害掩码键，打断系统/微信的“单按 Alt”判定
            inputs.push(build_key_input(VK_MENU_MASK, 0, false, false));
            inputs.push(build_key_input(VK_MENU_MASK, 0, true, false));
        }
        for (vk, scan, is_extended) in keys {
            inputs.push(build_key_input(vk, scan, true, is_extended));
        }
        for btn in self.pressed_buttons.drain() {
            inputs.push(build_mouse_button(btn, true));
        }
        if !inputs.is_empty() {
            unsafe {
                SendInput(&inputs, size_of::<INPUT>() as i32);
            }
        }
    }
}

/// 批量释放本机指定的修饰键（在主控端切向远程瞬间抬起本地按住的 Ctrl/Alt/Shift/Win）
pub fn release_local_keys(keys: &[(u16, u16, bool)]) {
    if keys.is_empty() {
        return;
    }
    let has_alt_or_win = keys.iter().any(|&(vk, _, _)| is_alt_vk(vk) || is_win_vk(vk));
    let mut inputs: Vec<INPUT> = Vec::new();
    if has_alt_or_win {
        inputs.push(build_key_input(VK_MENU_MASK, 0, false, false));
        inputs.push(build_key_input(VK_MENU_MASK, 0, true, false));
    }
    for &(vk, scan, is_extended) in keys {
        inputs.push(build_key_input(vk, scan, true, is_extended));
    }
    unsafe {
        SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// 按严格顺序向本机注入一组按键事件（用于回放延迟下发的快捷键修饰键）
pub fn send_local_key_events(events: &[KeyEventData]) {
    if events.is_empty() {
        return;
    }
    let inputs: Vec<INPUT> = events
        .iter()
        .map(|ev| build_key_input(ev.vk, ev.scan, ev.is_up, ev.is_extended))
        .collect();
    unsafe {
        SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

fn build_key_input(vk: u16, scan: u16, is_up: bool, is_extended: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if is_up {
        flags |= KEYEVENTF_KEYUP;
    }

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

fn build_mouse_move(dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

fn build_mouse_button(button: MouseButton, is_up: bool) -> INPUT {
    let (flags, data): (MOUSE_EVENT_FLAGS, u32) = match (button, is_up) {
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::X1, false) => (MOUSEEVENTF_XDOWN, XBUTTON1),
        (MouseButton::X1, true) => (MOUSEEVENTF_XUP, XBUTTON1),
        (MouseButton::X2, false) => (MOUSEEVENTF_XDOWN, XBUTTON2),
        (MouseButton::X2, true) => (MOUSEEVENTF_XUP, XBUTTON2),
    };

    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

fn build_mouse_wheel(delta: i16, horizontal: bool) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: (delta as i32) as u32,
                dwFlags: if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

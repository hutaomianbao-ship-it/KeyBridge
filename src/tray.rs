use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::thread;

use crossbeam_channel::{Receiver, Sender};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP,
    HDC, HGDIOBJ,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW, SetCursor,
    SetForegroundWindow, ShowWindow, SystemParametersInfoW, TranslateMessage, UpdateLayeredWindow,
    CS_HREDRAW, CS_VREDRAW, IDC_ARROW, IDC_HAND, IDI_APPLICATION, MSG, SPI_GETWORKAREA, SW_HIDE,
    SW_SHOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ULW_ALPHA, WA_INACTIVE, WINDOW_EX_STYLE,
    WM_ACTIVATE, WM_APP, WM_DESTROY, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_RBUTTONUP, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_OVERLAPPED, WS_POPUP,
};

use crate::network::SharedState;

const WM_MOUSELEAVE: u32 = 0x02A3;

const WM_TRAY_ICON: u32 = WM_APP + 201;
const WM_TRAY_QUIT: u32 = WM_APP + 202;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    ToggleControl,
    PreviewOsd,
    ExitApp,
}

static TRAY_TX: OnceLock<Sender<TrayAction>> = OnceLock::new();
static TRAY_STATE: OnceLock<Arc<SharedState>> = OnceLock::new();

pub struct TrayHandle {
    hwnd_raw: usize,
}

impl TrayHandle {
    pub fn start(state: Arc<SharedState>) -> (Self, Receiver<TrayAction>) {
        let (tx, rx) = crossbeam_channel::unbounded::<TrayAction>();
        let _ = TRAY_TX.set(tx);
        let _ = TRAY_STATE.set(state);

        let (hwnd_tx, hwnd_rx) = crossbeam_channel::bounded::<usize>(1);
        thread::Builder::new()
            .name("kb-tray".to_string())
            .spawn(move || {
                run_tray_loop(hwnd_tx);
            })
            .expect("spawn tray thread");

        let hwnd_raw = hwnd_rx.recv().unwrap_or(0);
        (Self { hwnd_raw }, rx)
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        if self.hwnd_raw != 0 {
            unsafe {
                let hwnd = HWND(self.hwnd_raw as *mut _);
                let _ = PostMessageW(hwnd, WM_TRAY_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct MenuItemDef {
    label: &'static str,
    action: TrayAction,
    is_danger: bool,
    separator_above: bool,
}

const MENU_ITEMS: &[MenuItemDef] = &[
    MenuItemDef {
        label: "显示主界面",
        action: TrayAction::ShowWindow,
        is_danger: false,
        separator_above: false,
    },
    MenuItemDef {
        label: "切换控制权（主 ↔ 副）",
        action: TrayAction::ToggleControl,
        is_danger: false,
        separator_above: false,
    },
    MenuItemDef {
        label: "预览右上角状态浮窗",
        action: TrayAction::PreviewOsd,
        is_danger: false,
        separator_above: false,
    },
    MenuItemDef {
        label: "退出 KeyBridge",
        action: TrayAction::ExitApp,
        is_danger: true,
        separator_above: true,
    },
];

struct ModernTrayMenu {
    hwnd: HWND,
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    width: i32,
    height: i32,
    dpi_scale: f32,
    anchor_x: i32,
    anchor_y: i32,
    hovered_idx: Option<usize>,
    tracking_mouse: bool,
    visible: bool,
}

impl ModernTrayMenu {
    const LOGICAL_W: f32 = 248.0;
    const LOGICAL_H: f32 = 236.0;
    const CARD_PAD: f32 = 8.0;
    const HEADER_H: f32 = 52.0;
    const ROW_H: f32 = 34.0;
    const SEP_H: f32 = 10.0;

    unsafe fn new(hinstance: windows::Win32::Foundation::HMODULE) -> Option<Self> {
        let class_name = w!("KeyBridgeModernTrayMenuClass");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(menu_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name,
            w!("KeyBridge Menu"),
            WS_POPUP,
            0,
            0,
            248,
            236,
            None,
            None,
            hinstance,
            None,
        )
        .ok()?;

        let d2d_factory: ID2D1Factory =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let dwrite_factory: IDWriteFactory =
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;

        let dpi = GetDpiForWindow(hwnd);
        let dpi_scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let width = (Self::LOGICAL_W * dpi_scale).round() as i32;
        let height = (Self::LOGICAL_H * dpi_scale).round() as i32;

        let mem_dc = CreateCompatibleDC(HDC::default());
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let old_obj = SelectObject(mem_dc, bitmap);

        Some(Self {
            hwnd,
            d2d_factory,
            dwrite_factory,
            mem_dc,
            bitmap,
            old_obj,
            width,
            height,
            dpi_scale,
            anchor_x: 0,
            anchor_y: 0,
            hovered_idx: None,
            tracking_mouse: false,
            visible: false,
        })
    }

    fn item_rect_logical(&self, idx: usize) -> D2D_RECT_F {
        let mut y = Self::CARD_PAD + Self::HEADER_H + 6.0;
        for i in 0..=idx {
            if MENU_ITEMS[i].separator_above {
                y += Self::SEP_H;
            }
            if i == idx {
                return D2D_RECT_F {
                    left: Self::CARD_PAD + 7.0,
                    top: y,
                    right: Self::LOGICAL_W - Self::CARD_PAD - 7.0,
                    bottom: y + Self::ROW_H,
                };
            }
            y += Self::ROW_H + 3.0;
        }
        D2D_RECT_F::default()
    }

    fn hit_test(&self, client_x: i32, client_y: i32) -> Option<usize> {
        let lx = client_x as f32 / self.dpi_scale;
        let ly = client_y as f32 / self.dpi_scale;
        for idx in 0..MENU_ITEMS.len() {
            let r = self.item_rect_logical(idx);
            if lx >= r.left && lx <= r.right && ly >= r.top && ly <= r.bottom {
                return Some(idx);
            }
        }
        None
    }

    unsafe fn show_at_cursor(&mut self) {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);

        let mut work = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );

        let gap = (6.0 * self.dpi_scale).round() as i32;
        let mut x = pt.x - self.width + (24.0 * self.dpi_scale).round() as i32;
        let mut y = pt.y - self.height - gap;

        // 防止超出屏幕工作区边界
        if x + self.width > work.right - 4 {
            x = work.right - self.width - 4;
        }
        if x < work.left + 4 {
            x = work.left + 4;
        }
        if y < work.top + 4 {
            y = pt.y + gap;
        }
        if y + self.height > work.bottom - 4 {
            y = work.bottom - self.height - 4;
        }

        self.anchor_x = x;
        self.anchor_y = y;
        self.hovered_idx = None;
        self.tracking_mouse = false;
        self.visible = true;

        self.render();
        let _ = ShowWindow(self.hwnd, SW_SHOW);
        let _ = SetForegroundWindow(self.hwnd);
    }

    unsafe fn hide(&mut self) {
        if self.visible {
            self.visible = false;
            self.hovered_idx = None;
            self.tracking_mouse = false;
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    unsafe fn render(&self) {
        let (dark_mode, remote_active, hotkey_text) = if let Some(st) = TRAY_STATE.get() {
            let hk = st.config.read().hotkey.display_string();
            (
                st.effective_dark_mode(),
                st.remote_active.load(Ordering::SeqCst),
                hk,
            )
        } else {
            (true, false, "Ctrl + Alt + K".to_string())
        };

        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0 * self.dpi_scale,
            dpiY: 96.0 * self.dpi_scale,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };

        let Ok(rt): Result<ID2D1DCRenderTarget, _> = self.d2d_factory.CreateDCRenderTarget(&props)
        else {
            return;
        };

        let rc = RECT {
            left: 0,
            top: 0,
            right: self.width,
            bottom: self.height,
        };
        if rt.BindDC(self.mem_dc, &rc).is_err() {
            return;
        }

        let card = D2D_RECT_F {
            left: Self::CARD_PAD,
            top: Self::CARD_PAD,
            right: Self::LOGICAL_W - Self::CARD_PAD,
            bottom: Self::LOGICAL_H - Self::CARD_PAD,
        };

        // 现代化深色/浅色主题配色（与主界面完全一致）
        let (
            bg_col,
            border_col,
            sep_col,
            text_pri,
            text_sub,
            hover_bg,
            danger_text,
            danger_hover,
            shadow_alpha,
        ) = if dark_mode {
            (
                D2D1_COLOR_F { r: 0.075, g: 0.094, b: 0.137, a: 0.97 },
                D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.13 },
                D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.09 },
                D2D1_COLOR_F { r: 0.945, g: 0.961, b: 0.976, a: 1.0 },
                D2D1_COLOR_F { r: 0.580, g: 0.639, b: 0.722, a: 1.0 },
                D2D1_COLOR_F { r: 0.231, g: 0.510, b: 0.965, a: 0.22 },
                D2D1_COLOR_F { r: 0.973, g: 0.443, b: 0.443, a: 1.0 },
                D2D1_COLOR_F { r: 0.937, g: 0.267, b: 0.267, a: 0.20 },
                0.34f32,
            )
        } else {
            (
                D2D1_COLOR_F { r: 0.992, g: 0.996, b: 1.0, a: 0.98 },
                D2D1_COLOR_F { r: 0.06, g: 0.09, b: 0.16, a: 0.12 },
                D2D1_COLOR_F { r: 0.06, g: 0.09, b: 0.16, a: 0.08 },
                D2D1_COLOR_F { r: 0.059, g: 0.090, b: 0.165, a: 1.0 },
                D2D1_COLOR_F { r: 0.392, g: 0.455, b: 0.545, a: 1.0 },
                D2D1_COLOR_F { r: 0.145, g: 0.388, b: 0.922, a: 0.12 },
                D2D1_COLOR_F { r: 0.863, g: 0.149, b: 0.149, a: 1.0 },
                D2D1_COLOR_F { r: 0.863, g: 0.149, b: 0.149, a: 0.11 },
                0.18f32,
            )
        };

        let status_accent = if remote_active {
            D2D1_COLOR_F { r: 0.063, g: 0.725, b: 0.506, a: 1.0 } // Emerald
        } else {
            D2D1_COLOR_F { r: 0.231, g: 0.510, b: 0.965, a: 1.0 } // Blue
        };
        let status_glow = D2D1_COLOR_F {
            r: status_accent.r,
            g: status_accent.g,
            b: status_accent.b,
            a: 0.22,
        };

        rt.BeginDraw();
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        rt.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));

        // 柔和外阴影
        for i in 1..=3 {
            let spread = (i as f32) * 2.0;
            let alpha = shadow_alpha * (1.0 - (i as f32) * 0.26);
            if let Ok(sh) = rt.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: alpha,
                },
                None,
            ) {
                let rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: card.left - spread * 0.35,
                        top: card.top + spread * 0.45,
                        right: card.right + spread * 0.35,
                        bottom: card.bottom + spread * 0.95,
                    },
                    radiusX: 12.0 + spread * 0.3,
                    radiusY: 12.0 + spread * 0.3,
                };
                rt.FillRoundedRectangle(&rr, &sh);
            }
        }

        // 主面板背景 + 细描边
        let card_rr = D2D1_ROUNDED_RECT {
            rect: card,
            radiusX: 12.0,
            radiusY: 12.0,
        };
        if let Ok(bg) = rt.CreateSolidColorBrush(&bg_col, None) {
            rt.FillRoundedRectangle(&card_rr, &bg);
        }

        // 顶部状态区（发光状态点 + 当前控制设备 + 快捷键）
        let dot_pt = D2D_POINT_2F {
            x: card.left + 18.0,
            y: card.top + 20.0,
        };
        if let Ok(glow) = rt.CreateSolidColorBrush(&status_glow, None) {
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: dot_pt,
                    radiusX: 7.5,
                    radiusY: 7.5,
                },
                &glow,
            );
        }
        if let Ok(acc) = rt.CreateSolidColorBrush(&status_accent, None) {
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: dot_pt,
                    radiusX: 3.6,
                    radiusY: 3.6,
                },
                &acc,
            );
        }

        if let (Ok(title_fmt), Ok(sub_fmt), Ok(item_fmt)) = (
            self.create_fmt(13.0, DWRITE_FONT_WEIGHT_BOLD),
            self.create_fmt(10.8, DWRITE_FONT_WEIGHT_NORMAL),
            self.create_fmt(12.8, DWRITE_FONT_WEIGHT_SEMI_BOLD),
        ) {
            if let Ok(pri_b) = rt.CreateSolidColorBrush(&text_pri, None) {
                let header_title = if remote_active {
                    "KeyBridge · 控制副电脑"
                } else {
                    "KeyBridge · 控制主电脑"
                };
                let w = to_wide_no_null(header_title);
                rt.DrawText(
                    &w,
                    &title_fmt,
                    &D2D_RECT_F {
                        left: card.left + 32.0,
                        top: card.top + 8.0,
                        right: card.right - 10.0,
                        bottom: card.top + 30.0,
                    },
                    &pri_b,
                    Default::default(),
                    Default::default(),
                );
            }

            if let Ok(sub_b) = rt.CreateSolidColorBrush(&text_sub, None) {
                let sub_str = format!("切换快捷键：{}", hotkey_text);
                let w = to_wide_no_null(&sub_str);
                rt.DrawText(
                    &w,
                    &sub_fmt,
                    &D2D_RECT_F {
                        left: card.left + 32.0,
                        top: card.top + 28.0,
                        right: card.right - 10.0,
                        bottom: card.top + 46.0,
                    },
                    &sub_b,
                    Default::default(),
                    Default::default(),
                );
            }

            // 顶部分割线
            if let Ok(sep_b) = rt.CreateSolidColorBrush(&sep_col, None) {
                let sep_y = card.top + Self::HEADER_H;
                rt.FillRectangle(
                    &D2D_RECT_F {
                        left: card.left + 10.0,
                        top: sep_y,
                        right: card.right - 10.0,
                        bottom: sep_y + 1.0,
                    },
                    &sep_b,
                );
            }

            // 绘制每个菜单项
            let pri_brush = rt.CreateSolidColorBrush(&text_pri, None).ok();
            let danger_brush = rt.CreateSolidColorBrush(&danger_text, None).ok();
            let hover_brush = rt.CreateSolidColorBrush(&hover_bg, None).ok();
            let danger_hover_brush = rt.CreateSolidColorBrush(&danger_hover, None).ok();
            let sep_brush = rt.CreateSolidColorBrush(&sep_col, None).ok();

            for (idx, item) in MENU_ITEMS.iter().enumerate() {
                let r = self.item_rect_logical(idx);
                if item.separator_above {
                    if let Some(sb) = &sep_brush {
                        rt.FillRectangle(
                            &D2D_RECT_F {
                                left: card.left + 10.0,
                                top: r.top - 5.5,
                                right: card.right - 10.0,
                                bottom: r.top - 4.5,
                            },
                            sb,
                        );
                    }
                }

                if self.hovered_idx == Some(idx) {
                    let hbrush = if item.is_danger {
                        danger_hover_brush.as_ref()
                    } else {
                        hover_brush.as_ref()
                    };
                    if let Some(hb) = hbrush {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: r,
                                radiusX: 7.5,
                                radiusY: 7.5,
                            },
                            hb,
                        );
                    }
                }

                let tbrush = if item.is_danger {
                    danger_brush.as_ref()
                } else {
                    pri_brush.as_ref()
                };
                if let Some(tb) = tbrush {
                    let w = to_wide_no_null(item.label);
                    rt.DrawText(
                        &w,
                        &item_fmt,
                        &D2D_RECT_F {
                            left: r.left + 12.0,
                            top: r.top,
                            right: r.right - 10.0,
                            bottom: r.bottom,
                        },
                        tb,
                        Default::default(),
                        Default::default(),
                    );
                }
            }
        }

        if let Ok(border_b) = rt.CreateSolidColorBrush(&border_col, None) {
            rt.DrawRoundedRectangle(&card_rr, &border_b, 1.0, None);
        }

        let _ = rt.EndDraw(None, None);

        let pt_dst = POINT {
            x: self.anchor_x,
            y: self.anchor_y,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            self.hwnd,
            HDC::default(),
            Some(&pt_dst),
            Some(&size),
            self.mem_dc,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
    }

    unsafe fn create_fmt(
        &self,
        size: f32,
        weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    ) -> windows::core::Result<IDWriteTextFormat> {
        let fmt = self.dwrite_factory.CreateTextFormat(
            w!("Microsoft YaHei UI"),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("zh-CN"),
        )?;
        let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        Ok(fmt)
    }
}

impl Drop for ModernTrayMenu {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.mem_dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

static mut MODERN_MENU_PTR: *mut ModernTrayMenu = std::ptr::null_mut();

fn run_tray_loop(hwnd_tx: Sender<usize>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("KeyBridgeTrayWindowClass");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("KeyBridge Tray"),
            WS_OVERLAPPED,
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

        if let Some(menu) = ModernTrayMenu::new(hinstance) {
            MODERN_MENU_PTR = Box::into_raw(Box::new(menu));
        }

        let hicon = LoadIconW(hinstance, PCWSTR(1 as *const u16))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default();

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY_ICON,
            hIcon: hicon,
            ..Default::default()
        };

        let tip: Vec<u16> = "KeyBridge - 局域网键鼠共享".encode_utf16().collect();
        let copy_len = tip.len().min(nid.szTip.len() - 1);
        nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);

        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        let _ = hwnd_tx.send(hwnd.0 as usize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        if !MODERN_MENU_PTR.is_null() {
            drop(Box::from_raw(MODERN_MENU_PTR));
            MODERN_MENU_PTR = std::ptr::null_mut();
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let event = lparam.0 as u32;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    if !MODERN_MENU_PTR.is_null() {
                        (*MODERN_MENU_PTR).hide();
                    }
                    if let Some(tx) = TRAY_TX.get() {
                        let _ = tx.send(TrayAction::ShowWindow);
                    }
                }
                WM_RBUTTONUP => {
                    if !MODERN_MENU_PTR.is_null() {
                        (*MODERN_MENU_PTR).show_at_cursor();
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TRAY_QUIT | WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn menu_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if MODERN_MENU_PTR.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let menu = &mut *MODERN_MENU_PTR;

    match msg {
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let hit = menu.hit_test(x, y);
            if hit.is_some() {
                if let Ok(cur) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(cur);
                }
            } else if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(cur);
            }

            if !menu.tracking_mouse {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                menu.tracking_mouse = true;
            }

            if menu.hovered_idx != hit {
                menu.hovered_idx = hit;
                menu.render();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            menu.tracking_mouse = false;
            if menu.hovered_idx.is_some() {
                menu.hovered_idx = None;
                menu.render();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let hit = menu.hit_test(x, y);
            menu.hide();
            if let Some(idx) = hit {
                if let Some(tx) = TRAY_TX.get() {
                    let _ = tx.send(MENU_ITEMS[idx].action);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == 0x1B {
                // Esc 关闭菜单
                menu.hide();
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                menu.hide();
            }
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            menu.hide();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn to_wide_no_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().collect()
}

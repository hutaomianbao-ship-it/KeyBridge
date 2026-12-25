use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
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
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, KillTimer, PostMessageW,
    RegisterClassW, SetTimer, ShowWindow, SystemParametersInfoW, TranslateMessage,
    UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, MSG, SPI_GETWORKAREA, SW_HIDE, SW_SHOWNOACTIVATE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ULW_ALPHA, WM_APP, WM_DESTROY, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_OSD_SHOW: u32 = WM_APP + 101;
const TIMER_ANIM: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsdAccent {
    /// 主电脑（科技蓝）
    MasterBlue,
    /// 受控电脑（翡翠绿）
    RemoteEmerald,
    /// 提醒/断开（琥珀橙）
    WarningAmber,
}

#[derive(Debug, Clone)]
pub struct OsdPayload {
    pub badge: String,
    pub title: String,
    pub subtitle: String,
    pub accent: OsdAccent,
    pub dark_mode: bool,
    pub duration_ms: u32,
}

struct OsdShared {
    pending: Mutex<Option<OsdPayload>>,
}

static OSD_SHARED: OnceLock<Arc<OsdShared>> = OnceLock::new();

#[derive(Clone)]
pub struct OsdController {
    hwnd_raw: usize,
    shared: Arc<OsdShared>,
}

impl OsdController {
    pub fn start() -> Self {
        let shared = Arc::new(OsdShared {
            pending: Mutex::new(None),
        });
        let _ = OSD_SHARED.set(shared.clone());

        let (tx, rx) = crossbeam_channel::bounded::<usize>(1);
        thread::Builder::new()
            .name("kb-osd-window".to_string())
            .spawn(move || {
                run_osd_loop(tx);
            })
            .expect("spawn osd thread");

        let hwnd_raw = rx.recv().unwrap_or(0);
        Self { hwnd_raw, shared }
    }

    pub fn show(&self, payload: OsdPayload) {
        if self.hwnd_raw == 0 {
            return;
        }
        *self.shared.pending.lock() = Some(payload);
        unsafe {
            let hwnd = HWND(self.hwnd_raw as *mut _);
            let _ = PostMessageW(hwnd, WM_OSD_SHOW, WPARAM(0), LPARAM(0));
        }
    }
}

struct OsdRenderer {
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    width: i32,
    height: i32,
    dpi_scale: f32,
    visible: bool,
    started_at: Instant,
    hold_duration: Duration,
    base_x: i32,
    base_y: i32,
}

impl OsdRenderer {
    unsafe fn new(hwnd: HWND) -> Option<Self> {
        let d2d_factory: ID2D1Factory =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let dwrite_factory: IDWriteFactory =
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;

        let dpi = GetDpiForWindow(hwnd);
        let dpi_scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };

        let width = (344.0 * dpi_scale).round() as i32;
        let height = (96.0 * dpi_scale).round() as i32;

        let mem_dc = CreateCompatibleDC(HDC::default());
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down DIB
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
            d2d_factory,
            dwrite_factory,
            mem_dc,
            bitmap,
            old_obj,
            width,
            height,
            dpi_scale,
            visible: false,
            started_at: Instant::now(),
            hold_duration: Duration::from_millis(2000),
            base_x: 0,
            base_y: 0,
        })
    }

    unsafe fn render_card(&mut self, hwnd: HWND, payload: &OsdPayload) {
        // 重新计算右上角工作区位置（避开任务栏）
        let mut work = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let margin = (20.0 * self.dpi_scale).round() as i32;
        self.base_x = (work.right - self.width - margin).max(work.left + 8);
        self.base_y = work.top + margin;
        self.hold_duration = Duration::from_millis(payload.duration_ms.clamp(800, 10000) as u64);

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

        let w = self.width as f32 / self.dpi_scale;
        let h = self.height as f32 / self.dpi_scale;
        let pad = 8.0f32;
        let card = D2D_RECT_F {
            left: pad,
            top: pad,
            right: w - pad,
            bottom: h - pad,
        };

        let (accent_r, accent_g, accent_b) = match payload.accent {
            OsdAccent::MasterBlue => (0.231, 0.510, 0.965),    // #3B82F6
            OsdAccent::RemoteEmerald => (0.063, 0.725, 0.506), // #10B981
            OsdAccent::WarningAmber => (0.961, 0.620, 0.043),  // #F59E0B
        };

        let (bg_color, border_color, title_color, sub_color, shadow_alpha) = if payload.dark_mode {
            (
                D2D1_COLOR_F { r: 0.075, g: 0.090, b: 0.125, a: 0.93 },
                D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.14 },
                D2D1_COLOR_F { r: 0.96, g: 0.97, b: 0.99, a: 1.0 },
                D2D1_COLOR_F { r: 0.62, g: 0.68, b: 0.77, a: 1.0 },
                0.28f32,
            )
        } else {
            (
                D2D1_COLOR_F { r: 0.985, g: 0.990, b: 0.998, a: 0.95 },
                D2D1_COLOR_F { r: 0.06, g: 0.09, b: 0.16, a: 0.12 },
                D2D1_COLOR_F { r: 0.07, g: 0.09, b: 0.15, a: 1.0 },
                D2D1_COLOR_F { r: 0.36, g: 0.42, b: 0.52, a: 1.0 },
                0.16f32,
            )
        };

        let accent_color = D2D1_COLOR_F {
            r: accent_r,
            g: accent_g,
            b: accent_b,
            a: 1.0,
        };
        let accent_glow = D2D1_COLOR_F {
            r: accent_r,
            g: accent_g,
            b: accent_b,
            a: 0.22,
        };
        let accent_tint = D2D1_COLOR_F {
            r: accent_r,
            g: accent_g,
            b: accent_b,
            a: if payload.dark_mode { 0.14 } else { 0.10 },
        };

        rt.BeginDraw();
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        rt.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));

        // 柔和外阴影（多层扩散圆角矩形）
        for i in 1..=3 {
            let spread = (i as f32) * 2.2;
            let alpha = shadow_alpha * (1.0 - (i as f32) * 0.27);
            if let Ok(shadow_brush) = rt.CreateSolidColorBrush(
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
                        left: card.left - spread * 0.4,
                        top: card.top + spread * 0.5,
                        right: card.right + spread * 0.4,
                        bottom: card.bottom + spread * 1.1,
                    },
                    radiusX: 14.0 + spread * 0.4,
                    radiusY: 14.0 + spread * 0.4,
                };
                rt.FillRoundedRectangle(&rr, &shadow_brush);
            }
        }

        // 主卡片背景
        let card_rr = D2D1_ROUNDED_RECT {
            rect: card,
            radiusX: 14.0,
            radiusY: 14.0,
        };
        if let Ok(bg_brush) = rt.CreateSolidColorBrush(&bg_color, None) {
            rt.FillRoundedRectangle(&card_rr, &bg_brush);
        }

        // 左侧竖向主题色光条
        if let Ok(accent_brush) = rt.CreateSolidColorBrush(&accent_color, None) {
            let bar = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: card.left + 10.0,
                    top: card.top + 14.0,
                    right: card.left + 14.5,
                    bottom: card.bottom - 14.0,
                },
                radiusX: 2.25,
                radiusY: 2.25,
            };
            rt.FillRoundedRectangle(&bar, &accent_brush);
        }

        // 右上角微发光状态图标圆环
        let dot_center = D2D_POINT_2F {
            x: card.right - 22.0,
            y: card.top + 22.0,
        };
        if let Ok(glow_brush) = rt.CreateSolidColorBrush(&accent_glow, None) {
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: dot_center,
                    radiusX: 8.5,
                    radiusY: 8.5,
                },
                &glow_brush,
            );
        }
        if let Ok(accent_brush) = rt.CreateSolidColorBrush(&accent_color, None) {
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: dot_center,
                    radiusX: 4.0,
                    radiusY: 4.0,
                },
                &accent_brush,
            );
        }

        // 顶部小标签背景胶囊
        if let Ok(tint_brush) = rt.CreateSolidColorBrush(&accent_tint, None) {
            let pill = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: card.left + 24.0,
                    top: card.top + 11.0,
                    right: card.left + 146.0,
                    bottom: card.top + 29.0,
                },
                radiusX: 6.0,
                radiusY: 6.0,
            };
            rt.FillRoundedRectangle(&pill, &tint_brush);
        }

        // 卡片细描边
        if let Ok(border_brush) = rt.CreateSolidColorBrush(&border_color, None) {
            rt.DrawRoundedRectangle(&card_rr, &border_brush, 1.0, None);
        }

        // 文字渲染（DirectWrite · Microsoft YaHei UI）
        if let (Ok(badge_fmt), Ok(title_fmt), Ok(sub_fmt)) = (
            self.create_text_format(10.5, DWRITE_FONT_WEIGHT_SEMI_BOLD),
            self.create_text_format(16.0, DWRITE_FONT_WEIGHT_BOLD),
            self.create_text_format(11.0, DWRITE_FONT_WEIGHT_NORMAL),
        ) {
            let text_left = card.left + 26.0;
            let text_right = card.right - 36.0;

            if let Ok(accent_brush) = rt.CreateSolidColorBrush(&accent_color, None) {
                let badge_w = to_wide_no_null(&payload.badge);
                rt.DrawText(
                    &badge_w,
                    &badge_fmt,
                    &D2D_RECT_F {
                        left: card.left + 30.0,
                        top: card.top + 10.5,
                        right: text_right,
                        bottom: card.top + 29.5,
                    },
                    &accent_brush,
                    Default::default(),
                    Default::default(),
                );
            }

            if let Ok(title_brush) = rt.CreateSolidColorBrush(&title_color, None) {
                let title_w = to_wide_no_null(&truncate_chars(&payload.title, 18));
                rt.DrawText(
                    &title_w,
                    &title_fmt,
                    &D2D_RECT_F {
                        left: text_left,
                        top: card.top + 30.0,
                        right: text_right,
                        bottom: card.top + 54.0,
                    },
                    &title_brush,
                    Default::default(),
                    Default::default(),
                );
            }

            if let Ok(sub_brush) = rt.CreateSolidColorBrush(&sub_color, None) {
                let sub_w = to_wide_no_null(&truncate_chars(&payload.subtitle, 28));
                rt.DrawText(
                    &sub_w,
                    &sub_fmt,
                    &D2D_RECT_F {
                        left: text_left,
                        top: card.top + 54.0,
                        right: card.right - 14.0,
                        bottom: card.bottom - 8.0,
                    },
                    &sub_brush,
                    Default::default(),
                    Default::default(),
                );
            }
        }

        let _ = rt.EndDraw(None, None);

        self.started_at = Instant::now();
        self.visible = true;
        self.apply_layered(hwnd, 0, 14);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, TIMER_ANIM, 16, None);
    }

    unsafe fn create_text_format(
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

    unsafe fn tick_animation(&mut self, hwnd: HWND) {
        if !self.visible {
            let _ = KillTimer(hwnd, TIMER_ANIM);
            return;
        }

        let elapsed = self.started_at.elapsed().as_secs_f32();
        let fade_in = 0.18f32;
        let hold = self.hold_duration.as_secs_f32();
        let fade_out = 0.26f32;
        let total = fade_in + hold + fade_out;

        if elapsed >= total {
            self.visible = false;
            let _ = KillTimer(hwnd, TIMER_ANIM);
            let _ = ShowWindow(hwnd, SW_HIDE);
            return;
        }

        let (alpha, x_offset) = if elapsed < fade_in {
            let t = (elapsed / fade_in).clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - t).powi(3);
            let offset = ((1.0 - ease) * 16.0 * self.dpi_scale).round() as i32;
            ((ease * 255.0).round() as u8, offset)
        } else if elapsed < fade_in + hold {
            (255u8, 0)
        } else {
            let t = ((elapsed - fade_in - hold) / fade_out).clamp(0.0, 1.0);
            let ease = 1.0 - t * t;
            let offset = (t * 8.0 * self.dpi_scale).round() as i32;
            ((ease * 255.0).round() as u8, offset)
        };

        self.apply_layered(hwnd, alpha, x_offset);
    }

    unsafe fn apply_layered(&self, hwnd: HWND, alpha: u8, x_offset: i32) {
        let pt_dst = POINT {
            x: self.base_x + x_offset,
            y: self.base_y,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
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
}

impl Drop for OsdRenderer {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

static mut OSD_RENDERER_PTR: *mut OsdRenderer = std::ptr::null_mut();

fn run_osd_loop(tx: crossbeam_channel::Sender<usize>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("KeyBridgeOsdOverlayClass");

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(osd_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            class_name,
            w!("KeyBridge OSD"),
            WS_POPUP,
            0,
            0,
            344,
            96,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                let _ = tx.send(0);
                return;
            }
        };

        if let Some(renderer) = OsdRenderer::new(hwnd) {
            OSD_RENDERER_PTR = Box::into_raw(Box::new(renderer));
        }

        let _ = tx.send(hwnd.0 as usize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !OSD_RENDERER_PTR.is_null() {
            drop(Box::from_raw(OSD_RENDERER_PTR));
            OSD_RENDERER_PTR = std::ptr::null_mut();
        }
    }
}

unsafe extern "system" fn osd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_OSD_SHOW => {
            if let Some(shared) = OSD_SHARED.get() {
                if let Some(payload) = shared.pending.lock().take() {
                    if !OSD_RENDERER_PTR.is_null() {
                        (*OSD_RENDERER_PTR).render_card(hwnd, &payload);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ANIM && !OSD_RENDERER_PTR.is_null() {
                (*OSD_RENDERER_PTR).tick_animation(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn to_wide_no_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().collect()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let prefix: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

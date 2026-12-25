use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Frame, Layout, Margin,
    RichText, Sense, Stroke, StrokeKind, Vec2,
};
use tokio::sync::mpsc::UnboundedSender;
use windows::core::w;
use windows::Win32::UI::WindowsAndMessaging::FindWindowW;

use crate::autostart::{
    is_autostart_enabled, is_running_as_admin, relaunch_as_admin, set_autostart,
    set_window_dark_titlebar,
};
use crate::config::{AppRole, Hotkey, ThemeMode};
use crate::hook::{HotkeyEngineStatus, KeyboardHookController};
use crate::network::{ConnectionState, EngineCommand, SharedState};

pub const MAIN_WINDOW_TITLE: &str = "KeyBridge · 局域网键鼠共享";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Connection,
    HotkeyAndOsd,
    SystemAndLogs,
}

struct Palette {
    canvas: Color32,
    card: Color32,
    card_elevated: Color32,
    border: Color32,
    text_primary: Color32,
    text_secondary: Color32,
    text_muted: Color32,
    accent_blue: Color32,
    accent_emerald: Color32,
    accent_amber: Color32,
    accent_red: Color32,
    pill_bg: Color32,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                canvas: Color32::from_rgb(11, 14, 20),
                card: Color32::from_rgb(19, 24, 35),
                card_elevated: Color32::from_rgb(27, 34, 50),
                border: Color32::from_rgb(38, 47, 66),
                text_primary: Color32::from_rgb(241, 245, 249),
                text_secondary: Color32::from_rgb(166, 180, 200),
                text_muted: Color32::from_rgb(107, 122, 146),
                accent_blue: Color32::from_rgb(59, 130, 246),
                accent_emerald: Color32::from_rgb(16, 185, 129),
                accent_amber: Color32::from_rgb(245, 158, 11),
                accent_red: Color32::from_rgb(239, 68, 68),
                pill_bg: Color32::from_rgb(24, 31, 46),
            }
        } else {
            Self {
                canvas: Color32::from_rgb(243, 246, 251),
                card: Color32::from_rgb(255, 255, 255),
                card_elevated: Color32::from_rgb(241, 245, 249),
                border: Color32::from_rgb(220, 227, 238),
                text_primary: Color32::from_rgb(15, 23, 42),
                text_secondary: Color32::from_rgb(71, 85, 105),
                text_muted: Color32::from_rgb(122, 137, 160),
                accent_blue: Color32::from_rgb(37, 99, 235),
                accent_emerald: Color32::from_rgb(5, 150, 105),
                accent_amber: Color32::from_rgb(217, 119, 6),
                accent_red: Color32::from_rgb(220, 38, 38),
                pill_bg: Color32::from_rgb(235, 240, 248),
            }
        }
    }
}

pub struct KeyBridgeApp {
    state: Arc<SharedState>,
    cmd_tx: UnboundedSender<EngineCommand>,
    hook: Arc<KeyboardHookController>,
    force_exit: Arc<AtomicBool>,
    active_tab: ActiveTab,
    last_dark: Option<bool>,
    last_theme_check: Instant,
    port_input: String,
    feedback_toast: Option<(String, Instant)>,
    start_minimized_applied: bool,
    start_minimized: bool,
}

impl KeyBridgeApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        state: Arc<SharedState>,
        cmd_tx: UnboundedSender<EngineCommand>,
        hook: Arc<KeyboardHookController>,
        force_exit: Arc<AtomicBool>,
        start_minimized: bool,
    ) -> Self {
        setup_chinese_fonts(&cc.egui_ctx);
        let port_input = state.config.read().port.to_string();

        let mut app = Self {
            state,
            cmd_tx,
            hook,
            force_exit,
            active_tab: ActiveTab::Connection,
            last_dark: None,
            last_theme_check: Instant::now(),
            port_input,
            feedback_toast: None,
            start_minimized_applied: false,
            start_minimized,
        };
        app.sync_theme(&cc.egui_ctx, true);
        app
    }

    fn show_feedback(&mut self, msg: impl Into<String>) {
        self.feedback_toast = Some((msg.into(), Instant::now()));
    }

    fn sync_theme(&mut self, ctx: &egui::Context, force: bool) {
        if !force && self.last_theme_check.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_theme_check = Instant::now();
        let dark = self.state.effective_dark_mode();
        if !force && self.last_dark == Some(dark) {
            return;
        }
        self.last_dark = Some(dark);

        let pal = Palette::for_mode(dark);
        let mut visuals = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };

        visuals.panel_fill = pal.canvas;
        visuals.window_fill = pal.card;
        visuals.extreme_bg_color = if dark {
            Color32::from_rgb(13, 17, 26)
        } else {
            Color32::from_rgb(248, 250, 252)
        };
        visuals.faint_bg_color = pal.card_elevated;
        visuals.override_text_color = Some(pal.text_primary);
        visuals.selection.bg_fill = pal.accent_blue.gamma_multiply(0.32);
        visuals.selection.stroke = Stroke::new(1.0_f32, pal.accent_blue);

        visuals.widgets.noninteractive.bg_fill = pal.card;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, pal.border);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(10);

        visuals.widgets.inactive.bg_fill = pal.card_elevated;
        visuals.widgets.inactive.weak_bg_fill = pal.card_elevated;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, pal.border);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(9);

        visuals.widgets.hovered.bg_fill = if dark {
            Color32::from_rgb(36, 46, 68)
        } else {
            Color32::from_rgb(228, 236, 248)
        };
        visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, pal.accent_blue);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(9);

        visuals.widgets.active.bg_fill = pal.accent_blue;
        visuals.widgets.active.weak_bg_fill = pal.accent_blue;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, pal.accent_blue);
        visuals.widgets.active.corner_radius = CornerRadius::same(9);

        ctx.set_visuals(visuals);

        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(14.0, 7.0);
        style.spacing.text_edit_width = 210.0;
        ctx.set_style(style);

        // 同步 Windows 原生窗口标题栏深浅色
        unsafe {
            if let Ok(hwnd) = FindWindowW(None, w!("KeyBridge · 局域网键鼠共享")) {
                if !hwnd.0.is_null() {
                    set_window_dark_titlebar(hwnd, dark);
                }
            }
        }
    }

    fn save_config_and_notify(&mut self) {
        let res = self.state.config.read().save();
        if let Err(e) = res {
            self.show_feedback(e);
        }
    }
}

impl eframe::App for KeyBridgeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.start_minimized && !self.start_minimized_applied {
            self.start_minimized_applied = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // 拦截关闭按钮：若启用最小化到托盘且非托盘强制退出，则隐藏到托盘继续后台工作
        if ctx.input(|i| i.viewport().close_requested()) {
            let minimize = self.state.config.read().minimize_to_tray;
            if minimize && !self.force_exit.load(Ordering::SeqCst) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }

        self.sync_theme(ctx, false);

        let recorded = self.state.just_recorded_hotkey.write().take();
        if let Some(hk) = recorded {
            self.show_feedback(format!("快捷键已设置为 {}", hk.display_string()));
        }

        let dark = self.last_dark.unwrap_or(true);
        let pal = Palette::for_mode(dark);

        // 定时低频刷新（确保连接状态/日志/自动发现实时更新，同时极省 CPU）
        if self.state.ui_repaint_needed.swap(false, Ordering::Relaxed) {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(350));
        }

        // 底部固定反馈栏（位于 ScrollArea 外部，确保任何提示或错误都不会被滚动遮挡）
        let active_toast = self
            .feedback_toast
            .as_ref()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(4))
            .map(|(msg, _)| msg.clone());

        if let Some(msg) = active_toast {
            egui::TopBottomPanel::bottom("feedback_bar")
                .frame(
                    Frame::NONE
                        .fill(pal.canvas)
                        .inner_margin(Margin::symmetric(20, 8)),
                )
                .show(ctx, |ui| {
                    Frame::NONE
                        .fill(pal.accent_blue.gamma_multiply(0.16))
                        .stroke(Stroke::new(1.0_f32, pal.accent_blue.gamma_multiply(0.45)))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(&msg)
                                    .size(12.5)
                                    .color(pal.text_primary),
                            );
                        });
                });
        }

        egui::CentralPanel::default()
            .frame(
                Frame::NONE
                    .fill(pal.canvas)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .show(ctx, |ui| {
                self.render_header(ui, ctx, &pal, dark);
                ui.add_space(12.0);
                self.render_hero_status_card(ui, &pal);
                ui.add_space(14.0);
                self.render_tab_bar(ui, &pal);
                ui.add_space(12.0);

                egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .show(ui, |ui| match self.active_tab {
                        ActiveTab::Connection => self.render_connection_tab(ui, &pal),
                        ActiveTab::HotkeyAndOsd => self.render_hotkey_tab(ui, &pal),
                        ActiveTab::SystemAndLogs => self.render_system_tab(ui, ctx, &pal),
                    });
            });
    }
}

impl KeyBridgeApp {
    fn render_header(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        dark: bool,
    ) {
        ui.horizontal(|ui| {
            // 品牌徽章
            let (rect, _) = ui.allocate_exact_size(Vec2::new(34.0, 34.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, CornerRadius::same(10), pal.accent_blue);
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "KB",
                egui::FontId::proportional(15.0),
                Color32::WHITE,
            );

            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("KeyBridge")
                            .size(18.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    badge_pill(ui, "v1.1.0 · x64 纯 Rust", pal.accent_blue, pal);
                });
                ui.label(
                    RichText::new("局域网单套键鼠控制双机 · 同一快捷键双向瞬切")
                        .size(11.5)
                        .color(pal.text_muted),
                );
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let cur_theme = self.state.config.read().theme;
                let (next_theme, label) = match cur_theme {
                    ThemeMode::System => (
                        ThemeMode::Dark,
                        if dark { "主题: 自动(暗)" } else { "主题: 自动(亮)" },
                    ),
                    ThemeMode::Dark => (ThemeMode::Light, "主题: 暗黑"),
                    ThemeMode::Light => (ThemeMode::System, "主题: 浅色"),
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(label).size(12.0).color(pal.text_secondary),
                        )
                        .fill(pal.card)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(8)),
                    )
                    .clicked()
                {
                    self.state.config.write().theme = next_theme;
                    self.save_config_and_notify();
                    self.sync_theme(ctx, true);
                }
            });
        });
    }

    fn render_hero_status_card(&mut self, ui: &mut egui::Ui, pal: &Palette) {
        let cfg = self.state.config.read().clone();
        let conn = self.state.conn_state.read().clone();
        let remote_active = self.state.remote_active.load(Ordering::SeqCst);
        let keys_count = self.state.keys_forwarded.load(Ordering::Relaxed);
        let last_key = self.state.last_key_label.read().clone();

        let (status_color, status_text, peer_label) = match &conn {
            ConnectionState::Connected {
                peer_name, rtt_ms, ..
            } => {
                let rtt_str = if cfg.role == AppRole::Master {
                    format!("已连接 · 延迟 {} ms", rtt_ms)
                } else {
                    format!("已连接主电脑「{}」", peer_name)
                };
                (pal.accent_emerald, rtt_str, peer_name.clone())
            }
            ConnectionState::Listening { port } => (
                pal.accent_blue,
                format!("等待主电脑连接 · 端口 {}", port),
                "等待主电脑".to_string(),
            ),
            ConnectionState::Connecting { target } => (
                pal.accent_amber,
                format!("正在连接 {} ...", target),
                "连接中".to_string(),
            ),
            ConnectionState::Error(e) => (pal.accent_red, e.clone(), "未连接".to_string()),
            ConnectionState::Idle => (
                pal.text_muted,
                if cfg.role == AppRole::Master {
                    "尚未连接副电脑（请先在下方选择或填写 IP）".to_string()
                } else {
                    "服务未启动".to_string()
                },
                "未连接".to_string(),
            ),
        };

        let active_border = if remote_active {
            pal.accent_emerald.gamma_multiply(0.65)
        } else {
            pal.border
        };

        Frame::NONE
            .fill(pal.card)
            .stroke(Stroke::new(1.2_f32, active_border))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                    ui.painter()
                        .circle_filled(dot_rect.center(), 4.5, status_color);
                    ui.label(
                        RichText::new(&status_text)
                            .size(13.0)
                            .strong()
                            .color(pal.text_primary),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut role_changed = None;
                        for (role, text) in
                            [(AppRole::Client, "副电脑 (受控端)"), (AppRole::Master, "主电脑 (主控端)")]
                        {
                            let selected = cfg.role == role;
                            let fill = if selected {
                                pal.accent_blue
                            } else {
                                pal.card_elevated
                            };
                            let text_col = if selected {
                                Color32::WHITE
                            } else {
                                pal.text_secondary
                            };
                            if ui
                                .add(
                                    egui::Button::new(RichText::new(text).size(12.0).color(text_col))
                                        .fill(fill)
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            if selected {
                                                pal.accent_blue
                                            } else {
                                                pal.border
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(8)),
                                )
                                .clicked()
                                && !selected
                            {
                                role_changed = Some(role);
                            }
                        }
                        if let Some(new_role) = role_changed {
                            self.state.config.write().role = new_role;
                            self.save_config_and_notify();
                            let _ = self.cmd_tx.send(EngineCommand::ApplyConfig);
                            self.show_feedback(match new_role {
                                AppRole::Master => "已切换为主电脑（主控端）模式",
                                AppRole::Client => "已切换为副电脑（受控端）模式",
                            });
                        }
                    });
                });

                ui.add_space(12.0);

                let master_title = if cfg.role == AppRole::Master {
                    format!("{} (本机)", cfg.device_name)
                } else {
                    peer_label.clone()
                };
                let client_title = if cfg.role == AppRole::Client {
                    format!("{} (本机)", cfg.device_name)
                } else {
                    peer_label.clone()
                };

                let master_is_controlled = !remote_active;
                let client_is_controlled = remote_active;

                ui.columns(2, |cols| {
                    device_tile(
                        &mut cols[0],
                        "主电脑 · 默认控制",
                        &master_title,
                        master_is_controlled,
                        pal.accent_blue,
                        pal,
                    );
                    device_tile(
                        &mut cols[1],
                        "副电脑 · 远程受控",
                        &client_title,
                        client_is_controlled,
                        pal.accent_emerald,
                        pal,
                    );
                });

                ui.add_space(12.0);

                ui.horizontal(|ui| {
                    if cfg.role == AppRole::Master {
                        let is_connected = matches!(conn, ConnectionState::Connected { .. });
                        let btn_text = if remote_active {
                            "切回主电脑"
                        } else {
                            "切换至副电脑"
                        };
                        let btn_color = if remote_active {
                            pal.accent_emerald
                        } else {
                            pal.accent_blue
                        };
                        if ui
                            .add_enabled(
                                is_connected,
                                egui::Button::new(
                                    RichText::new(format!(
                                        "{}  ({})",
                                        btn_text,
                                        cfg.hotkey.display_string()
                                    ))
                                    .size(13.0)
                                    .strong()
                                    .color(Color32::WHITE),
                                )
                                .fill(if is_connected {
                                    btn_color
                                } else {
                                    pal.card_elevated
                                })
                                .corner_radius(CornerRadius::same(9)),
                            )
                            .clicked()
                        {
                            let _ = self.cmd_tx.send(EngineCommand::ToggleControlFromUi);
                        }
                    }

                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("预览右上角浮窗")
                                    .size(12.5)
                                    .color(pal.text_primary),
                            )
                            .fill(pal.card_elevated)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(9)),
                        )
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(EngineCommand::PreviewOsd);
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if keys_count > 0 {
                            let label = if last_key.is_empty() {
                                format!("已转发 {} 次按键", keys_count)
                            } else {
                                format!("已转发 {} 键 · 最近: {}", keys_count, last_key)
                            };
                            ui.label(RichText::new(label).size(11.5).color(pal.text_muted));
                        }
                    });
                });
            });
    }

    fn render_tab_bar(&mut self, ui: &mut egui::Ui, pal: &Palette) {
        ui.horizontal(|ui| {
            for (tab, label) in [
                (ActiveTab::Connection, "连接与设备"),
                (ActiveTab::HotkeyAndOsd, "快捷键 · 鼠标与浮窗"),
                (ActiveTab::SystemAndLogs, "系统与日志"),
            ] {
                let selected = self.active_tab == tab;
                let resp = ui.add(
                    egui::Button::new(
                        RichText::new(label)
                            .size(13.0)
                            .strong()
                            .color(if selected {
                                pal.accent_blue
                            } else {
                                pal.text_secondary
                            }),
                    )
                    .fill(if selected {
                        pal.accent_blue.gamma_multiply(0.14)
                    } else {
                        Color32::TRANSPARENT
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if selected {
                            pal.accent_blue.gamma_multiply(0.45)
                        } else {
                            Color32::TRANSPARENT
                        },
                    ))
                    .corner_radius(CornerRadius::same(8)),
                );
                if resp.clicked() {
                    self.active_tab = tab;
                }
            }
        });
    }

    fn render_connection_tab(&mut self, ui: &mut egui::Ui, pal: &Palette) {
        let role = self.state.config.read().role;
        let local_ips = self.state.local_ips.read().clone();

        section_card(ui, "本机标识", pal, |ui| {
            let mut changed = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new("电脑名称").size(13.0).color(pal.text_secondary));
                ui.add_space(6.0);
                let mut name = self.state.config.read().device_name.clone();
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut name)
                            .desired_width(220.0)
                            .hint_text("例如：主力办公机"),
                    )
                    .changed()
                {
                    self.state.config.write().device_name = name;
                    changed = true;
                }
                if changed {
                    self.save_config_and_notify();
                }
            });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("本机局域网 IP：")
                        .size(12.5)
                        .color(pal.text_muted),
                );
                if local_ips.is_empty() {
                    ui.label(RichText::new("未检测到局域网 IP").size(12.5).color(pal.accent_amber));
                } else {
                    for ip in &local_ips {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(format!("{}  (点击复制)", ip))
                                        .size(12.0)
                                        .color(pal.accent_blue),
                                )
                                .fill(pal.accent_blue.gamma_multiply(0.10))
                                .stroke(Stroke::new(1.0_f32, pal.accent_blue.gamma_multiply(0.3)))
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            ui.ctx().copy_text(ip.clone());
                            self.show_feedback(format!("已复制 IP: {}", ip));
                        }
                    }
                }
            });
        });

        ui.add_space(10.0);

        match role {
            AppRole::Master => {
                section_card(ui, "局域网自动发现（在线副电脑）", pal, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("在另一台电脑打开 KeyBridge 并切换为「副电脑」后，会自动出现在下方")
                                .size(12.0)
                                .color(pal.text_muted),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("立即扫描").clicked() {
                                let _ = self.cmd_tx.send(EngineCommand::ScanLan);
                                self.show_feedback("正在扫描局域网内的副电脑...");
                            }
                        });
                    });

                    let peers = self.state.discovered_peers.read().clone();
                    if peers.is_empty() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("暂未发现局域网在线副电脑，也可在下方手动输入 IP 连接。")
                                .size(12.0)
                                .color(pal.text_muted),
                        );
                    } else {
                        ui.add_space(6.0);
                        for peer in peers {
                            Frame::NONE
                                .fill(pal.card_elevated)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.label(
                                                RichText::new(&peer.device_name)
                                                    .size(13.5)
                                                    .strong()
                                                    .color(pal.text_primary),
                                            );
                                            let lock_hint = if peer.requires_key {
                                                " · 需要配对密钥"
                                            } else {
                                                ""
                                            };
                                            ui.label(
                                                RichText::new(format!(
                                                    "{}:{}{}",
                                                    peer.ip, peer.port, lock_hint
                                                ))
                                                .size(11.5)
                                                .color(pal.text_muted),
                                            );
                                        });
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new("连接此设备")
                                                                .size(12.5)
                                                                .color(Color32::WHITE),
                                                        )
                                                        .fill(pal.accent_blue)
                                                        .corner_radius(CornerRadius::same(7)),
                                                    )
                                                    .clicked()
                                                {
                                                    {
                                                        let mut cfg = self.state.config.write();
                                                        cfg.peer_ip = peer.ip.clone();
                                                        cfg.port = peer.port;
                                                    }
                                                    self.port_input = peer.port.to_string();
                                                    self.save_config_and_notify();
                                                    let _ = self
                                                        .cmd_tx
                                                        .send(EngineCommand::ApplyConfig);
                                                }
                                            },
                                        );
                                    });
                                });
                        }
                    }
                });

                ui.add_space(10.0);

                section_card(ui, "手动连接副电脑", pal, |ui| {
                    let mut peer_ip = self.state.config.read().peer_ip.clone();
                    let mut pairing_key = self.state.config.read().pairing_key.clone();
                    let mut auto_conn = self.state.config.read().auto_connect;

                    ui.horizontal(|ui| {
                        ui.label(RichText::new("副电脑 IP").size(13.0).color(pal.text_secondary));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut peer_ip)
                                    .desired_width(175.0)
                                    .hint_text("例如 192.168.1.105"),
                            )
                            .changed()
                        {
                            self.state.config.write().peer_ip = peer_ip;
                        }

                        ui.add_space(8.0);
                        ui.label(RichText::new("端口").size(13.0).color(pal.text_secondary));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut self.port_input)
                                    .desired_width(68.0),
                            )
                            .changed()
                        {
                            if let Ok(p) = self.port_input.trim().parse::<u16>() {
                                if p > 0 {
                                    self.state.config.write().port = p;
                                }
                            }
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("配对密钥")
                                .size(13.0)
                                .color(pal.text_secondary),
                        );
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut pairing_key)
                                    .desired_width(175.0)
                                    .password(true)
                                    .hint_text("可选，须与副电脑一致"),
                            )
                            .changed()
                        {
                            self.state.config.write().pairing_key = pairing_key;
                        }

                        ui.add_space(8.0);
                        if ui.checkbox(&mut auto_conn, "断线自动重连").changed() {
                            self.state.config.write().auto_connect = auto_conn;
                            self.save_config_and_notify();
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("保存并连接")
                                        .size(13.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(pal.accent_blue)
                                .corner_radius(CornerRadius::same(8)),
                            )
                            .clicked()
                        {
                            self.save_config_and_notify();
                            let _ = self.cmd_tx.send(EngineCommand::ApplyConfig);
                            self.show_feedback("正在尝试连接副电脑...");
                        }

                        if ui.button("断开连接").clicked() {
                            let _ = self.cmd_tx.send(EngineCommand::Stop);
                        }
                    });
                });
            }
            AppRole::Client => {
                section_card(ui, "受控端监听设置", pal, |ui| {
                    let mut pairing_key = self.state.config.read().pairing_key.clone();

                    ui.label(
                        RichText::new(
                            "本机当前作为「副电脑（受控端）」运行，会自动响应局域网内主电脑的扫描与连接请求。",
                        )
                        .size(12.5)
                        .color(pal.text_secondary),
                    );
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new("监听端口").size(13.0).color(pal.text_secondary));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut self.port_input)
                                    .desired_width(80.0),
                            )
                            .changed()
                        {
                            if let Ok(p) = self.port_input.trim().parse::<u16>() {
                                if p > 0 {
                                    self.state.config.write().port = p;
                                }
                            }
                        }

                        ui.add_space(12.0);
                        ui.label(RichText::new("配对密钥").size(13.0).color(pal.text_secondary));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut pairing_key)
                                    .desired_width(180.0)
                                    .password(true)
                                    .hint_text("留空表示局域网直接免密连接"),
                            )
                            .changed()
                        {
                            self.state.config.write().pairing_key = pairing_key;
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("保存并重启监听")
                                        .size(13.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(pal.accent_emerald)
                                .corner_radius(CornerRadius::same(8)),
                            )
                            .clicked()
                        {
                            self.save_config_and_notify();
                            let _ = self.cmd_tx.send(EngineCommand::ApplyConfig);
                            self.show_feedback("受控端监听配置已更新");
                        }

                        if ui.button("停止监听").clicked() {
                            let _ = self.cmd_tx.send(EngineCommand::Stop);
                        }
                    });
                });
            }
        }
    }

    fn render_hotkey_tab(&mut self, ui: &mut egui::Ui, pal: &Palette) {
        let hotkey = self.state.config.read().hotkey.clone();
        let is_recording = self.hook.is_recording_hotkey();

        section_card(ui, "自定义控制权切换快捷键（同一套快捷键双向切换）", pal, |ui| {
            ui.label(
                RichText::new("按下该快捷键后，立即在「主电脑」和「副电脑」之间同步切换键盘与鼠标控制权；再次按下同一套快捷键即可切回主电脑。")
                    .size(12.5)
                    .color(pal.text_secondary),
            );
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                Frame::NONE
                    .fill(if is_recording {
                        pal.accent_amber.gamma_multiply(0.18)
                    } else {
                        pal.card_elevated
                    })
                    .stroke(Stroke::new(
                        1.2_f32,
                        if is_recording {
                            pal.accent_amber
                        } else {
                            pal.accent_blue.gamma_multiply(0.5)
                        },
                    ))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        let text = if is_recording {
                            "请按下任意组合键或单键（如 Alt+Z / 右Alt）... Esc 取消".to_string()
                        } else {
                            hotkey.display_string()
                        };
                        ui.label(
                            RichText::new(text)
                                .size(15.0)
                                .strong()
                                .color(if is_recording {
                                    pal.accent_amber
                                } else {
                                    pal.text_primary
                                }),
                        );
                    });

                ui.add_space(6.0);
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(if is_recording {
                                "取消录制"
                            } else {
                                "录制新快捷键"
                            })
                            .size(13.0)
                            .strong()
                            .color(Color32::WHITE),
                        )
                        .fill(if is_recording {
                            pal.accent_amber
                        } else {
                            pal.accent_blue
                        })
                        .corner_radius(CornerRadius::same(9)),
                    )
                    .clicked()
                {
                    let _ = self
                        .cmd_tx
                        .send(EngineCommand::SetRecordingHotkey(!is_recording));
                }
            });

            ui.add_space(10.0);
            let engine_status = self.hook.engine_status();
            let (st_color, st_text) = match engine_status {
                HotkeyEngineStatus::NativeKernel => (
                    pal.accent_emerald,
                    "内核级全局快捷键已生效 · 控制主电脑时零钩子运行 · 绝不阻拦其他软件快捷键",
                ),
                HotkeyEngineStatus::HookSingleModifier => (
                    pal.accent_blue,
                    "单修饰键只读监听已生效 · 绝不阻拦其他软件快捷键",
                ),
                HotkeyEngineStatus::HookFallbackConflict => (
                    pal.accent_amber,
                    "当前快捷键已被其他软件占用，已切换为只读钩子兜底（建议换一个快捷键以获得内核级稳定）",
                ),
                HotkeyEngineStatus::Disabled => (
                    pal.text_muted,
                    "当前为副电脑受控端，快捷键监听未启用",
                ),
            };
            Frame::NONE
                .fill(st_color.gamma_multiply(0.12))
                .stroke(Stroke::new(1.0_f32, st_color.gamma_multiply(0.4)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dot_rect.center(), 4.0, st_color);
                        ui.label(RichText::new(st_text).size(12.0).color(pal.text_primary));
                    });
                });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("快捷预设：").size(12.0).color(pal.text_muted));
                let presets = [
                    ("Ctrl + Alt + K", Hotkey { ctrl: true, alt: true, shift: false, win: false, vk: 0x4B }),
                    ("ScrollLock", Hotkey { ctrl: false, alt: false, shift: false, win: false, vk: 0x91 }),
                    ("Pause", Hotkey { ctrl: false, alt: false, shift: false, win: false, vk: 0x13 }),
                    ("F12", Hotkey { ctrl: false, alt: false, shift: false, win: false, vk: 0x7B }),
                    ("Alt + Z", Hotkey { ctrl: false, alt: true, shift: false, win: false, vk: 0x5A }),
                    ("右 Ctrl", Hotkey { ctrl: false, alt: false, shift: false, win: false, vk: 0xA3 }),
                ];
                for (name, preset) in presets {
                    if ui
                        .add(
                            egui::Button::new(RichText::new(name).size(11.5).color(pal.text_secondary))
                                .fill(pal.pill_bg)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .corner_radius(CornerRadius::same(7)),
                        )
                        .clicked()
                    {
                        self.hook.set_hotkey(preset.clone());
                        self.state.config.write().hotkey = preset;
                        self.save_config_and_notify();
                        self.show_feedback(format!("快捷键已切换为 {name}"));
                    }
                }
            });
        });

        ui.add_space(10.0);

        section_card(ui, "鼠标同步控制设置", pal, |ui| {
            let mut share_mouse = self.state.config.read().share_mouse;
            let mut mouse_speed = self.state.config.read().mouse_speed;

            if ui
                .checkbox(
                    &mut share_mouse,
                    "同步切换并转发鼠标（移动、左右/中/侧键、纵横滚轮，切回时自动还原主屏光标）",
                )
                .changed()
            {
                self.state.config.write().share_mouse = share_mouse;
                self.hook.set_mouse_options(share_mouse, mouse_speed);
                self.save_config_and_notify();
            }

            ui.add_enabled_ui(share_mouse, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("副电脑鼠标灵敏度")
                            .size(13.0)
                            .color(pal.text_secondary),
                    );
                    if ui
                        .add(
                            egui::Slider::new(&mut mouse_speed, 0.5..=2.0)
                                .step_by(0.1)
                                .suffix("x"),
                        )
                        .changed()
                    {
                        self.state.config.write().mouse_speed = mouse_speed;
                        self.hook.set_mouse_options(share_mouse, mouse_speed);
                        self.save_config_and_notify();
                    }
                });
            });
        });

        ui.add_space(10.0);

        section_card(ui, "右上角状态提示浮窗", pal, |ui| {
            ui.label(
                RichText::new("每次切换控制权后，当前受控电脑的屏幕右上角会弹出一个不抢占焦点、支持鼠标穿透的现代化浮窗，提示当前正在控制的电脑名称。")
                    .size(12.5)
                    .color(pal.text_secondary),
            );
            ui.add_space(8.0);

            let mut secs = self.state.config.read().osd_duration_ms as f32 / 1000.0;
            ui.horizontal(|ui| {
                ui.label(RichText::new("显示时长").size(13.0).color(pal.text_secondary));
                if ui
                    .add(
                        egui::Slider::new(&mut secs, 1.0..=5.0)
                            .step_by(0.5)
                            .suffix(" 秒"),
                    )
                    .changed()
                {
                    self.state.config.write().osd_duration_ms = (secs * 1000.0).round() as u32;
                    self.save_config_and_notify();
                }

                ui.add_space(10.0);
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("立即预览浮窗")
                                .size(12.5)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(pal.accent_emerald)
                        .corner_radius(CornerRadius::same(8)),
                    )
                    .clicked()
                {
                    let _ = self.cmd_tx.send(EngineCommand::PreviewOsd);
                }
            });
        });
    }

    fn render_system_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, pal: &Palette) {
        section_card(ui, "外观与系统行为", pal, |ui| {
            let cur_theme = self.state.config.read().theme;
            ui.horizontal(|ui| {
                ui.label(RichText::new("界面主题").size(13.0).color(pal.text_secondary));
                for (mode, label) in [
                    (ThemeMode::System, "跟随 Windows 系统"),
                    (ThemeMode::Dark, "深色模式"),
                    (ThemeMode::Light, "浅色模式"),
                ] {
                    let selected = cur_theme == mode;
                    if ui
                        .selectable_label(selected, RichText::new(label).size(12.5))
                        .clicked()
                    {
                        self.state.config.write().theme = mode;
                        self.save_config_and_notify();
                        self.sync_theme(ctx, true);
                    }
                }
            });

            ui.add_space(4.0);
            let mut min_tray = self.state.config.read().minimize_to_tray;
            if ui
                .checkbox(&mut min_tray, "点击关闭按钮时最小化到系统托盘（后台保持运行）")
                .changed()
            {
                self.state.config.write().minimize_to_tray = min_tray;
                self.save_config_and_notify();
            }

            let mut autostart = self.state.config.read().start_with_windows;
            if ui
                .checkbox(&mut autostart, "随 Windows 开机自动启动（静默驻留托盘）")
                .changed()
            {
                match set_autostart(autostart) {
                    Ok(ok_msg) => {
                        let actual = is_autostart_enabled();
                        self.state.config.write().start_with_windows = actual;
                        self.save_config_and_notify();
                        self.state.push_log(ok_msg.clone());
                        self.show_feedback(ok_msg);
                    }
                    Err(e) => {
                        let actual = is_autostart_enabled();
                        self.state.config.write().start_with_windows = actual;
                        self.state.push_log(e.clone());
                        self.show_feedback(e);
                    }
                }
            }

            ui.add_space(6.0);
            let is_admin = is_running_as_admin();
            ui.horizontal(|ui| {
                if is_admin {
                    badge_pill(ui, "管理员权限运行中", pal.accent_emerald, pal);
                } else {
                    badge_pill(ui, "普通权限运行", pal.text_muted, pal);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("以管理员身份重启")
                                    .size(12.0)
                                    .color(pal.text_primary),
                            )
                            .fill(pal.card_elevated)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(7)),
                        )
                        .clicked()
                    {
                        match relaunch_as_admin() {
                            Ok(()) => {
                                self.force_exit.store(true, Ordering::SeqCst);
                                std::process::exit(0);
                            }
                            Err(e) => self.show_feedback(e),
                        }
                    }
                }

                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("重新注册全局快捷键")
                                .size(12.0)
                                .color(pal.text_secondary),
                        )
                        .fill(pal.card_elevated)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(7)),
                    )
                    .clicked()
                {
                    self.hook.refresh_hotkey_registration();
                    self.show_feedback("已重新向 Windows 内核注册全局快捷键");
                }
            });

            ui.add_space(4.0);
            ui.label(
                RichText::new("提示：主电脑模式下采用 Windows 内核级 RegisterHotKey（不挂低级钩子、不阻拦任何其他软件快捷键、穿透管理员窗口、重启与休眠唤醒后自动恢复），且副电脑 IP 变动时会自动局域网重连。")
                    .size(11.5)
                    .color(pal.text_muted),
            );
        });

        ui.add_space(10.0);

        section_card(ui, "运行日志", pal, |ui| {
            let logs = self.state.logs.read().clone();
            Frame::NONE
                .fill(pal.canvas)
                .stroke(Stroke::new(1.0_f32, pal.border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(155.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if logs.is_empty() {
                                ui.label(
                                    RichText::new("暂无运行日志")
                                        .size(12.0)
                                        .color(pal.text_muted),
                                );
                            } else {
                                for line in &logs {
                                    ui.label(
                                        RichText::new(line)
                                            .size(11.5)
                                            .monospace()
                                            .color(pal.text_secondary),
                                    );
                                }
                            }
                        });
                });
        });
    }
}

fn section_card(
    ui: &mut egui::Ui,
    title: &str,
    pal: &Palette,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    Frame::NONE
        .fill(pal.card)
        .stroke(Stroke::new(1.0_f32, pal.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(title)
                    .size(13.5)
                    .strong()
                    .color(pal.text_primary),
            );
            ui.add_space(6.0);
            add_contents(ui);
        });
}

fn device_tile(
    ui: &mut egui::Ui,
    role_caption: &str,
    name: &str,
    active: bool,
    accent: Color32,
    pal: &Palette,
) {
    let fill = if active {
        accent.gamma_multiply(0.13)
    } else {
        pal.card_elevated
    };
    let stroke = if active {
        Stroke::new(1.5_f32, accent)
    } else {
        Stroke::new(1.0_f32, pal.border)
    };

    Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(role_caption)
                        .size(11.5)
                        .color(if active { accent } else { pal.text_muted }),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if active {
                        badge_pill(ui, "当前受控", accent, pal);
                    }
                });
            });
            ui.add_space(3.0);
            ui.label(
                RichText::new(name)
                    .size(15.0)
                    .strong()
                    .color(pal.text_primary),
            );
        });
}

fn badge_pill(ui: &mut egui::Ui, text: &str, accent: Color32, _pal: &Palette) {
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new((text.chars().count() as f32 * 9.5 + 14.0).max(52.0), 20.0),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(6), accent.gamma_multiply(0.18));
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0_f32, accent.gamma_multiply(0.45)),
        StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(11.0),
        accent,
    );
}

fn setup_chinese_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("zh_sans".to_owned(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "zh_sans".to_owned());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("zh_sans".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

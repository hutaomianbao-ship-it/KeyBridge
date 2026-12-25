use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Receiver;
use parking_lot::RwLock;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;

use crate::autostart::is_windows_dark_mode;
use crate::config::{AppConfig, AppRole, ThemeMode, DISCOVERY_UDP_PORT};
use crate::hook::{HookEvent, HotkeyEngineStatus, KeyboardHookController};
use crate::inject::InputInjector;
use crate::keys::vk_to_name;
use crate::osd::{OsdAccent, OsdController, OsdPayload};
use crate::protocol::{
    read_message, write_message, DiscoveryPacket, KeyEventData, MouseEventData, NetMessage,
    PROTOCOL_VERSION,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Idle,
    Listening { port: u16 },
    Connecting { target: String },
    Connected {
        peer_name: String,
        peer_ip: String,
        rtt_ms: u32,
    },
    Error(String),
}

#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub device_name: String,
    pub ip: String,
    pub port: u16,
    pub requires_key: bool,
    pub last_seen: Instant,
}

#[derive(Debug, Clone)]
pub enum EngineCommand {
    /// 依据最新配置重启网络服务
    ApplyConfig,
    /// 手动断开连接 / 停止监听
    Stop,
    /// 通过 UI 或托盘触发切换控制权（主电脑 <-> 副电脑）
    ToggleControlFromUi,
    /// 底层钩子通过快捷键已完成切换，通知网络侧同步状态与浮窗
    ApplyHookToggle { remote_active: bool },
    /// 未连接时按快捷键的温和提醒
    NotifyDisconnectedToggle,
    /// 立即广播扫描局域网受控端
    ScanLan,
    /// 发送测试浮窗
    PreviewOsd,
    /// 更新快捷键录制状态
    SetRecordingHotkey(bool),
}

enum FastInputEvent {
    Key(KeyEventData),
    Mouse(MouseEventData),
}

pub struct SharedState {
    pub config: RwLock<AppConfig>,
    pub conn_state: RwLock<ConnectionState>,
    /// true 表示键鼠当前正在控制远程电脑（副电脑）；false 表示控制主电脑（默认）
    pub remote_active: AtomicBool,
    pub discovered_peers: RwLock<Vec<DiscoveredPeer>>,
    pub keys_forwarded: AtomicU64,
    pub last_key_label: RwLock<String>,
    pub logs: RwLock<VecDeque<String>>,
    pub local_ips: RwLock<Vec<String>>,
    pub ui_repaint_needed: AtomicBool,
    /// 通知 UI 刚刚录制完成的快捷键
    pub just_recorded_hotkey: RwLock<Option<crate::config::Hotkey>>,
}

impl SharedState {
    pub fn new(config: AppConfig) -> Self {
        let local_ips = collect_local_ipv4s();
        Self {
            config: RwLock::new(config),
            conn_state: RwLock::new(ConnectionState::Idle),
            remote_active: AtomicBool::new(false),
            discovered_peers: RwLock::new(Vec::new()),
            keys_forwarded: AtomicU64::new(0),
            last_key_label: RwLock::new(String::new()),
            logs: RwLock::new(VecDeque::with_capacity(64)),
            local_ips: RwLock::new(local_ips),
            ui_repaint_needed: AtomicBool::new(false),
            just_recorded_hotkey: RwLock::new(None),
        }
    }

    pub fn push_log(&self, msg: impl Into<String>) {
        let mut logs = self.logs.write();
        if logs.len() >= 50 {
            logs.pop_front();
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let h = (secs / 3600 + 8) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        logs.push_back(format!("[{:02}:{:02}:{:02}] {}", h, m, s, msg.into()));
        self.ui_repaint_needed.store(true, Ordering::Relaxed);
    }

    pub fn set_conn_state(&self, st: ConnectionState) {
        *self.conn_state.write() = st;
        self.ui_repaint_needed.store(true, Ordering::Relaxed);
    }

    pub fn effective_dark_mode(&self) -> bool {
        match self.config.read().theme {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => is_windows_dark_mode(),
        }
    }
}

pub fn start_engine(
    state: Arc<SharedState>,
    osd: OsdController,
    hook: Arc<KeyboardHookController>,
    hook_rx: Receiver<HookEvent>,
) -> mpsc::UnboundedSender<EngineCommand> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<EngineCommand>();
    let (input_tx, input_rx) = mpsc::unbounded_channel::<FastInputEvent>();

    // 将低级键鼠钩子的 crossbeam 事件桥接到 tokio 异步通道（无阻塞）
    {
        let cmd_tx_clone = cmd_tx.clone();
        let input_tx_clone = input_tx.clone();
        let state_clone = state.clone();
        let hook_clone = hook.clone();
        std::thread::Builder::new()
            .name("kb-hook-bridge".to_string())
            .spawn(move || {
                while let Ok(ev) = hook_rx.recv() {
                    match ev {
                        HookEvent::ForwardKey(k) => {
                            let _ = input_tx_clone.send(FastInputEvent::Key(k));
                        }
                        HookEvent::ForwardMouse(m) => {
                            let _ = input_tx_clone.send(FastInputEvent::Mouse(m));
                        }
                        HookEvent::ControlToggled { remote_active } => {
                            let _ = cmd_tx_clone.send(EngineCommand::ApplyHookToggle {
                                remote_active,
                            });
                        }
                        HookEvent::ToggleBlockedDisconnected => {
                            let _ = cmd_tx_clone.send(EngineCommand::NotifyDisconnectedToggle);
                        }
                        HookEvent::RecordedHotkey(hk) => {
                            hook_clone.set_hotkey(hk.clone());
                            {
                                let mut cfg = state_clone.config.write();
                                cfg.hotkey = hk.clone();
                                let _ = cfg.save();
                            }
                            *state_clone.just_recorded_hotkey.write() = Some(hk.clone());
                            state_clone.push_log(format!("快捷键已更新为 {}", hk.display_string()));
                        }
                        HookEvent::EngineStatusChanged(status) => {
                            let hk_label = state_clone.config.read().hotkey.display_string();
                            match status {
                                HotkeyEngineStatus::NativeKernel => {
                                    state_clone.push_log(format!(
                                        "内核级全局快捷键 {hk_label} 已就绪（零低级钩子干扰 · 不拦截其他软件）"
                                    ));
                                }
                                HotkeyEngineStatus::HookSingleModifier => {
                                    state_clone.push_log(format!(
                                        "单修饰键快捷键 {hk_label} 已启用只读零干扰监听"
                                    ));
                                }
                                HotkeyEngineStatus::HookFallbackConflict => {
                                    state_clone.push_log(format!(
                                        "提示：快捷键 {hk_label} 已被其他软件注册，已自动启用钩子兜底（建议换键以获内核级稳定）"
                                    ));
                                }
                                HotkeyEngineStatus::Disabled => {}
                            }
                            state_clone.ui_repaint_needed.store(true, Ordering::Relaxed);
                        }
                    }
                }
            })
            .expect("spawn hook bridge thread");
    }

    // 独立 Tokio 多线程运行时驱动网络服务与局域网发现
    let cmd_tx_for_runtime = cmd_tx.clone();
    std::thread::Builder::new()
        .name("kb-tokio-net".to_string())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
                .expect("build tokio runtime");

            rt.block_on(async move {
                run_engine_supervisor(state, osd, hook, &mut cmd_rx, input_rx, cmd_tx_for_runtime)
                    .await;
            });
        })
        .expect("spawn tokio net thread");

    cmd_tx
}

async fn run_engine_supervisor(
    state: Arc<SharedState>,
    osd: OsdController,
    hook: Arc<KeyboardHookController>,
    cmd_rx: &mut mpsc::UnboundedReceiver<EngineCommand>,
    mut input_rx: mpsc::UnboundedReceiver<FastInputEvent>,
    _self_tx: mpsc::UnboundedSender<EngineCommand>,
) {
    let active_net_tx: Arc<RwLock<Option<mpsc::UnboundedSender<NetMessage>>>> =
        Arc::new(RwLock::new(None));

    // 转发高速键鼠事件的常驻协程（对连续 MouseMove 自动合并防延迟堆积）
    {
        let net_tx_ref = active_net_tx.clone();
        let state_ref = state.clone();
        tokio::spawn(async move {
            while let Some(first) = input_rx.recv().await {
                if !state_ref.remote_active.load(Ordering::SeqCst) {
                    continue;
                }
                match first {
                    FastInputEvent::Key(ev) => {
                        if !ev.is_up {
                            state_ref.keys_forwarded.fetch_add(1, Ordering::Relaxed);
                            *state_ref.last_key_label.write() = vk_to_name(ev.vk);
                            state_ref.ui_repaint_needed.store(true, Ordering::Relaxed);
                        }
                        if let Some(tx) = net_tx_ref.read().as_ref() {
                            let _ = tx.send(NetMessage::KeyEvent(ev));
                        }
                    }
                    FastInputEvent::Mouse(MouseEventData::Move { dx, dy }) => {
                        // 若通道中紧接着还有积压的 MouseMove，合并为一个增量包，杜绝高回报率鼠标卡顿
                        let mut acc_dx = dx as i32;
                        let mut acc_dy = dy as i32;
                        let mut trailing: Option<FastInputEvent> = None;

                        while let Ok(next) = input_rx.try_recv() {
                            match next {
                                FastInputEvent::Mouse(MouseEventData::Move {
                                    dx: ndx,
                                    dy: ndy,
                                }) => {
                                    acc_dx += ndx as i32;
                                    acc_dy += ndy as i32;
                                }
                                other => {
                                    trailing = Some(other);
                                    break;
                                }
                            }
                        }

                        if let Some(tx) = net_tx_ref.read().as_ref() {
                            if acc_dx != 0 || acc_dy != 0 {
                                let _ = tx.send(NetMessage::MouseEvent(MouseEventData::Move {
                                    dx: acc_dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                                    dy: acc_dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                                }));
                            }
                            if let Some(tr) = trailing {
                                match tr {
                                    FastInputEvent::Key(k) => {
                                        let _ = tx.send(NetMessage::KeyEvent(k));
                                    }
                                    FastInputEvent::Mouse(m) => {
                                        let _ = tx.send(NetMessage::MouseEvent(m));
                                    }
                                }
                            }
                        }
                    }
                    FastInputEvent::Mouse(ev) => {
                        if let Some(tx) = net_tx_ref.read().as_ref() {
                            let _ = tx.send(NetMessage::MouseEvent(ev));
                        }
                    }
                }
            }
        });
    }

    let mut worker_handle: Option<tokio::task::JoinHandle<()>> = None;
    let mut discovery_handle: Option<tokio::task::JoinHandle<()>> = None;

    start_role_tasks(
        &state,
        &osd,
        &hook,
        &active_net_tx,
        &mut worker_handle,
        &mut discovery_handle,
    );

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            EngineCommand::ApplyConfig => {
                stop_tasks(&mut worker_handle, &mut discovery_handle);
                *active_net_tx.write() = None;
                state.remote_active.store(false, Ordering::SeqCst);
                hook.set_peer_connected(false);
                hook.set_remote_active(false);
                start_role_tasks(
                    &state,
                    &osd,
                    &hook,
                    &active_net_tx,
                    &mut worker_handle,
                    &mut discovery_handle,
                );
            }
            EngineCommand::Stop => {
                stop_tasks(&mut worker_handle, &mut discovery_handle);
                *active_net_tx.write() = None;
                state.remote_active.store(false, Ordering::SeqCst);
                hook.set_enabled(false);
                hook.set_peer_connected(false);
                hook.set_remote_active(false);
                state.set_conn_state(ConnectionState::Idle);
                state.push_log("已断开并停止网络服务");
            }
            EngineCommand::ToggleControlFromUi => {
                let target = !state.remote_active.load(Ordering::SeqCst);
                apply_control_switch(&state, &osd, &hook, &active_net_tx, target, true);
            }
            EngineCommand::ApplyHookToggle { remote_active } => {
                // 底层钩子已同步原子翻转并停泊/恢复光标，此处同步网络通知与浮窗
                apply_control_switch(&state, &osd, &hook, &active_net_tx, remote_active, false);
            }
            EngineCommand::NotifyDisconnectedToggle => {
                let cfg = state.config.read().clone();
                osd.show(OsdPayload {
                    badge: "未连接副电脑".to_string(),
                    title: cfg.device_name,
                    subtitle: "仍控制主电脑 · 请先在主界面连接局域网副电脑".to_string(),
                    accent: OsdAccent::WarningAmber,
                    dark_mode: state.effective_dark_mode(),
                    duration_ms: cfg.osd_duration_ms,
                });
            }
            EngineCommand::ScanLan => {
                let state_c = state.clone();
                tokio::spawn(async move {
                    send_lan_discovery_probe(&state_c).await;
                });
            }
            EngineCommand::PreviewOsd => {
                let cfg = state.config.read().clone();
                let is_remote = state.remote_active.load(Ordering::SeqCst);
                let (badge, title, subtitle, accent) = if cfg.role == AppRole::Client || is_remote {
                    (
                        "当前受控电脑 · 副电脑".to_string(),
                        cfg.device_name.clone(),
                        format!(
                            "浮窗预览 · 按 {} 切回主电脑",
                            cfg.hotkey.display_string()
                        ),
                        OsdAccent::RemoteEmerald,
                    )
                } else {
                    (
                        "当前受控电脑 · 主电脑".to_string(),
                        cfg.device_name.clone(),
                        format!(
                            "浮窗预览 · 按 {} 切换键鼠至副电脑",
                            cfg.hotkey.display_string()
                        ),
                        OsdAccent::MasterBlue,
                    )
                };
                osd.show(OsdPayload {
                    badge,
                    title,
                    subtitle,
                    accent,
                    dark_mode: state.effective_dark_mode(),
                    duration_ms: cfg.osd_duration_ms,
                });
            }
            EngineCommand::SetRecordingHotkey(rec) => {
                hook.set_recording_hotkey(rec);
            }
        }
    }
}

fn stop_tasks(
    worker_handle: &mut Option<tokio::task::JoinHandle<()>>,
    discovery_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    if let Some(h) = worker_handle.take() {
        h.abort();
    }
    if let Some(h) = discovery_handle.take() {
        h.abort();
    }
}

fn start_role_tasks(
    state: &Arc<SharedState>,
    osd: &OsdController,
    hook: &Arc<KeyboardHookController>,
    active_net_tx: &Arc<RwLock<Option<mpsc::UnboundedSender<NetMessage>>>>,
    worker_handle: &mut Option<tokio::task::JoinHandle<()>>,
    discovery_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    let cfg = state.config.read().clone();
    hook.set_hotkey(cfg.hotkey.clone());
    hook.set_mouse_options(cfg.share_mouse, cfg.mouse_speed);

    match cfg.role {
        AppRole::Master => {
            hook.set_enabled(true);
            hook.set_remote_active(false);
            state.remote_active.store(false, Ordering::SeqCst);

            let st_disc = state.clone();
            *discovery_handle = Some(tokio::spawn(async move {
                loop {
                    send_lan_discovery_probe(&st_disc).await;
                    maybe_auto_follow_peer_ip(&st_disc);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }));

            let st = state.clone();
            let osd_c = osd.clone();
            let hook_c = hook.clone();
            let net_tx_ref = active_net_tx.clone();
            *worker_handle = Some(tokio::spawn(async move {
                run_master_loop(st, osd_c, hook_c, net_tx_ref).await;
            }));
        }
        AppRole::Client => {
            hook.set_enabled(false);
            hook.set_peer_connected(false);
            hook.set_remote_active(false);
            state.remote_active.store(false, Ordering::SeqCst);

            let st_disc = state.clone();
            *discovery_handle = Some(tokio::spawn(async move {
                run_client_discovery_responder(st_disc).await;
            }));

            let st = state.clone();
            let osd_c = osd.clone();
            *worker_handle = Some(tokio::spawn(async move {
                run_client_server(st, osd_c).await;
            }));
        }
    }
}

fn apply_control_switch(
    state: &Arc<SharedState>,
    osd: &OsdController,
    hook: &Arc<KeyboardHookController>,
    active_net_tx: &Arc<RwLock<Option<mpsc::UnboundedSender<NetMessage>>>>,
    now_remote: bool,
    sync_hook: bool,
) {
    let cfg = state.config.read().clone();
    if cfg.role != AppRole::Master {
        return;
    }

    let peer_name = match state.conn_state.read().clone() {
        ConnectionState::Connected { peer_name, .. } => peer_name,
        _ => {
            if sync_hook {
                hook.set_remote_active(false);
            }
            state.remote_active.store(false, Ordering::SeqCst);
            osd.show(OsdPayload {
                badge: "未连接副电脑".to_string(),
                title: cfg.device_name,
                subtitle: "仍控制主电脑 · 请先在主界面连接局域网副电脑".to_string(),
                accent: OsdAccent::WarningAmber,
                dark_mode: state.effective_dark_mode(),
                duration_ms: cfg.osd_duration_ms,
            });
            return;
        }
    };

    state.remote_active.store(now_remote, Ordering::SeqCst);
    if sync_hook {
        hook.set_remote_active(now_remote);
    }
    state.ui_repaint_needed.store(true, Ordering::Relaxed);

    if let Some(tx) = active_net_tx.read().as_ref() {
        if !now_remote {
            // 切回主电脑前，通知副电脑释放所有已按下的键盘键与鼠标键
            let _ = tx.send(NetMessage::ReleaseAllInputs);
        }
        let _ = tx.send(NetMessage::ControlState {
            active_on_remote: now_remote,
            controller_name: cfg.device_name.clone(),
            target_name: if now_remote {
                peer_name.clone()
            } else {
                cfg.device_name.clone()
            },
        });
    }

    if now_remote {
        // 切至副电脑：副电脑收到 ControlState 后在其右上角弹出约 2 秒浮窗
        state.push_log(format!("键鼠控制权已切换至副电脑：{peer_name}"));
    } else {
        // 切回主电脑：主电脑成为当前受控电脑，右上角弹出约 2 秒浮窗
        state.push_log(format!("键鼠控制权已切回主电脑：{}", cfg.device_name));
        osd.show(OsdPayload {
            badge: "当前受控电脑 · 主电脑".to_string(),
            title: cfg.device_name,
            subtitle: format!(
                "键鼠已切回 · 按 {} 切换至 {}",
                cfg.hotkey.display_string(),
                peer_name
            ),
            accent: OsdAccent::MasterBlue,
            dark_mode: state.effective_dark_mode(),
            duration_ms: cfg.osd_duration_ms,
        });
    }
}

async fn run_master_loop(
    state: Arc<SharedState>,
    osd: OsdController,
    hook: Arc<KeyboardHookController>,
    active_net_tx: Arc<RwLock<Option<mpsc::UnboundedSender<NetMessage>>>>,
) {
    loop {
        let cfg = state.config.read().clone();
        let peer_ip = cfg.peer_ip.trim().to_string();
        if peer_ip.is_empty() {
            state.set_conn_state(ConnectionState::Idle);
            tokio::time::sleep(Duration::from_millis(800)).await;
            continue;
        }

        let target_addr = format!("{}:{}", peer_ip, cfg.port);
        state.set_conn_state(ConnectionState::Connecting {
            target: target_addr.clone(),
        });
        state.push_log(format!("正在连接副电脑 {target_addr}..."));

        let connect_res =
            tokio::time::timeout(Duration::from_secs(4), TcpStream::connect(&target_addr)).await;

        let stream = match connect_res {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                state.set_conn_state(ConnectionState::Error(format!("连接失败: {e}")));
                if !cfg.auto_connect {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
            Err(_) => {
                state.set_conn_state(ConnectionState::Error(
                    "连接超时，请检查局域网和防火墙".into(),
                ));
                if !cfg.auto_connect {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };

        let _ = stream.set_nodelay(true);
        let (mut reader, mut writer) = stream.into_split();

        let hello = NetMessage::Hello {
            version: PROTOCOL_VERSION,
            device_name: cfg.device_name.clone(),
            pairing_key: cfg.pairing_key.clone(),
        };
        if let Err(e) = write_message(&mut writer, &hello).await {
            state.set_conn_state(ConnectionState::Error(format!("握手发送失败: {e}")));
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }

        let welcome = tokio::time::timeout(Duration::from_secs(4), read_message(&mut reader)).await;
        let peer_name = match welcome {
            Ok(Ok(NetMessage::Welcome {
                accepted,
                device_name,
                reason,
                ..
            })) => {
                if !accepted {
                    state.set_conn_state(ConnectionState::Error(format!("连接被拒绝: {reason}")));
                    state.push_log(format!("连接被副电脑拒绝：{reason}"));
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    continue;
                }
                device_name
            }
            _ => {
                state.set_conn_state(ConnectionState::Error("握手失败或协议不匹配".into()));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        // 连接成功：默认控制主电脑，并记住副电脑设备名用于重启后 IP 变动自动追踪
        {
            let mut cfg_w = state.config.write();
            if cfg_w.last_peer_name != peer_name || cfg_w.peer_ip != peer_ip {
                cfg_w.last_peer_name = peer_name.clone();
                cfg_w.peer_ip = peer_ip.clone();
                let _ = cfg_w.save();
            }
        }
        state.remote_active.store(false, Ordering::SeqCst);
        hook.set_remote_active(false);
        hook.set_peer_connected(true);
        state.set_conn_state(ConnectionState::Connected {
            peer_name: peer_name.clone(),
            peer_ip: peer_ip.clone(),
            rtt_ms: 1,
        });
        state.push_log(format!(
            "已连接副电脑「{peer_name}」({peer_ip})，默认控制主电脑，按 {} 双向切换键鼠",
            cfg.hotkey.display_string()
        ));

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<NetMessage>();
        *active_net_tx.write() = Some(out_tx.clone());

        let write_task = tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                if write_message(&mut writer, &msg).await.is_err() {
                    break;
                }
            }
        });

        let ping_tx = out_tx.clone();
        let ping_task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let now_ms = now_millis();
                if ping_tx.send(NetMessage::Ping(now_ms)).is_err() {
                    break;
                }
            }
        });

        loop {
            match tokio::time::timeout(Duration::from_secs(7), read_message(&mut reader)).await {
                Ok(Ok(NetMessage::Pong(sent_ms))) => {
                    let rtt = now_millis().saturating_sub(sent_ms).min(9999) as u32;
                    let mut st = state.conn_state.write();
                    if let ConnectionState::Connected { rtt_ms, .. } = &mut *st {
                        *rtt_ms = rtt;
                    }
                    state.ui_repaint_needed.store(true, Ordering::Relaxed);
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }

        // 断连清理：若正在控制远程，自动恢复主电脑键鼠并弹出提示
        write_task.abort();
        ping_task.abort();
        *active_net_tx.write() = None;
        let was_remote = state.remote_active.swap(false, Ordering::SeqCst);
        hook.set_peer_connected(false);

        if was_remote {
            let cur_cfg = state.config.read().clone();
            osd.show(OsdPayload {
                badge: "连接断开 · 已切回本机".to_string(),
                title: cur_cfg.device_name,
                subtitle: format!("与「{peer_name}」断开，已自动恢复主电脑键鼠控制"),
                accent: OsdAccent::WarningAmber,
                dark_mode: state.effective_dark_mode(),
                duration_ms: cur_cfg.osd_duration_ms,
            });
        }

        state.push_log(format!("与副电脑「{peer_name}」的连接已断开"));
        state.set_conn_state(ConnectionState::Error("连接已断开，准备重连...".into()));

        if !state.config.read().auto_connect {
            state.set_conn_state(ConnectionState::Idle);
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn run_client_server(state: Arc<SharedState>, osd: OsdController) {
    let port = state.config.read().port;
    let bind_addr = format!("0.0.0.0:{port}");
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            state.set_conn_state(ConnectionState::Error(format!("监听端口 {port} 失败: {e}")));
            state.push_log(format!("监听端口 {port} 失败: {e}"));
            return;
        }
    };

    state.set_conn_state(ConnectionState::Listening { port });
    state.push_log(format!("受控端已就绪，正在监听端口 {port}，等待主电脑连接"));

    loop {
        let Ok((stream, addr)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };

        let _ = stream.set_nodelay(true);
        let peer_ip = addr.ip().to_string();
        let (mut reader, mut writer) = stream.into_split();

        let hello = tokio::time::timeout(Duration::from_secs(4), read_message(&mut reader)).await;
        let master_name = match hello {
            Ok(Ok(NetMessage::Hello {
                version,
                device_name,
                pairing_key,
            })) => {
                let cfg = state.config.read().clone();
                if version != PROTOCOL_VERSION {
                    let _ = write_message(
                        &mut writer,
                        &NetMessage::Welcome {
                            version: PROTOCOL_VERSION,
                            accepted: false,
                            device_name: cfg.device_name,
                            reason: "两台电脑 KeyBridge 版本不一致，请更新到同一版本".into(),
                        },
                    )
                    .await;
                    continue;
                }
                if !cfg.pairing_key.is_empty() && cfg.pairing_key != pairing_key {
                    let _ = write_message(
                        &mut writer,
                        &NetMessage::Welcome {
                            version: PROTOCOL_VERSION,
                            accepted: false,
                            device_name: cfg.device_name,
                            reason: "配对密钥不正确".into(),
                        },
                    )
                    .await;
                    state.push_log(format!("拒绝来自 {peer_ip} 的连接（配对密钥不匹配）"));
                    continue;
                }
                let _ = write_message(
                    &mut writer,
                    &NetMessage::Welcome {
                        version: PROTOCOL_VERSION,
                        accepted: true,
                        device_name: cfg.device_name,
                        reason: String::new(),
                    },
                )
                .await;
                device_name
            }
            _ => continue,
        };

        state.remote_active.store(false, Ordering::SeqCst);
        state.set_conn_state(ConnectionState::Connected {
            peer_name: master_name.clone(),
            peer_ip: peer_ip.clone(),
            rtt_ms: 0,
        });
        state.push_log(format!("主电脑「{master_name}」({peer_ip}) 已连接，等待切换控制权"));

        let mut injector = InputInjector::new();

        loop {
            match tokio::time::timeout(Duration::from_secs(8), read_message(&mut reader)).await {
                Ok(Ok(NetMessage::KeyEvent(ev))) => {
                    injector.inject_key(ev);
                    if !ev.is_up {
                        state.keys_forwarded.fetch_add(1, Ordering::Relaxed);
                        *state.last_key_label.write() = vk_to_name(ev.vk);
                        state.ui_repaint_needed.store(true, Ordering::Relaxed);
                    }
                }
                Ok(Ok(NetMessage::MouseEvent(ev))) => {
                    injector.inject_mouse(ev);
                }
                Ok(Ok(NetMessage::ReleaseAllInputs)) => {
                    injector.release_all();
                }
                Ok(Ok(NetMessage::ControlState {
                    active_on_remote,
                    controller_name,
                    ..
                })) => {
                    state.remote_active.store(active_on_remote, Ordering::SeqCst);
                    state.ui_repaint_needed.store(true, Ordering::Relaxed);

                    if active_on_remote {
                        let cfg = state.config.read().clone();
                        state.push_log(format!("已获得键鼠控制权（来自主电脑 {controller_name}）"));
                        // 切换后，在当前受控电脑右上角弹出约 2 秒浮窗！
                        osd.show(OsdPayload {
                            badge: "当前受控电脑 · 副电脑".to_string(),
                            title: cfg.device_name,
                            subtitle: format!("正由 {controller_name} 键鼠控制"),
                            accent: OsdAccent::RemoteEmerald,
                            dark_mode: state.effective_dark_mode(),
                            duration_ms: cfg.osd_duration_ms,
                        });
                    } else {
                        injector.release_all();
                        state.push_log("键鼠控制权已切回主电脑");
                    }
                }
                Ok(Ok(NetMessage::Ping(ts))) => {
                    if write_message(&mut writer, &NetMessage::Pong(ts))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }

        // 断开连接时务必释放所有按下键与鼠标键，杜绝卡键/卡拖拽
        injector.release_all();
        state.remote_active.store(false, Ordering::SeqCst);
        state.set_conn_state(ConnectionState::Listening { port });
        state.push_log(format!("主电脑「{master_name}」已断开，继续监听端口 {port}"));
    }
}

async fn run_client_discovery_responder(state: Arc<SharedState>) {
    let Ok(sock) = UdpSocket::bind(("0.0.0.0", DISCOVERY_UDP_PORT)).await else {
        return;
    };
    let mut buf = [0u8; 1024];
    loop {
        let Ok((len, src)) = sock.recv_from(&mut buf).await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        if let Ok(DiscoveryPacket::DiscoverRequest { .. }) =
            serde_json::from_slice::<DiscoveryPacket>(&buf[..len])
        {
            let cfg = state.config.read().clone();
            let resp = DiscoveryPacket::DiscoverResponse {
                device_name: cfg.device_name,
                tcp_port: cfg.port,
                requires_key: !cfg.pairing_key.is_empty(),
            };
            if let Ok(bytes) = serde_json::to_vec(&resp) {
                let _ = sock.send_to(&bytes, src).await;
            }
        }
    }
}

async fn send_lan_discovery_probe(state: &Arc<SharedState>) {
    // 每次探测前刷新本机 IPv4 列表，防止开机瞬间网卡未就绪导致一直缺少广播子网
    let fresh_ips = collect_local_ipv4s();
    *state.local_ips.write() = fresh_ips.clone();

    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
        return;
    };
    if sock.set_broadcast(true).is_err() {
        return;
    }

    let req = DiscoveryPacket::DiscoverRequest {
        from_name: state.config.read().device_name.clone(),
    };
    let Ok(bytes) = serde_json::to_vec(&req) else {
        return;
    };

    let broadcast_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), DISCOVERY_UDP_PORT);
    let _ = sock.send_to(&bytes, broadcast_addr).await;

    let local_ips_snapshot = fresh_ips;
    for ip_str in &local_ips_snapshot {
        if let Ok(ipv4) = ip_str.parse::<Ipv4Addr>() {
            let oct = ipv4.octets();
            let subnet_bcast = Ipv4Addr::new(oct[0], oct[1], oct[2], 255);
            let _ = sock
                .send_to(
                    &bytes,
                    SocketAddr::new(IpAddr::V4(subnet_bcast), DISCOVERY_UDP_PORT),
                )
                .await;
        }
    }

    let deadline = Instant::now() + Duration::from_millis(900);
    let mut buf = [0u8; 1024];

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, sock.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                let src_ip = src.ip().to_string();
                if local_ips_snapshot.contains(&src_ip) {
                    continue;
                }
                if let Ok(DiscoveryPacket::DiscoverResponse {
                    device_name,
                    tcp_port,
                    requires_key,
                }) = serde_json::from_slice::<DiscoveryPacket>(&buf[..len])
                {
                    let mut peers = state.discovered_peers.write();
                    if let Some(existing) = peers.iter_mut().find(|p| p.ip == src_ip) {
                        existing.device_name = device_name;
                        existing.port = tcp_port;
                        existing.requires_key = requires_key;
                        existing.last_seen = Instant::now();
                    } else {
                        peers.push(DiscoveredPeer {
                            device_name,
                            ip: src_ip,
                            port: tcp_port,
                            requires_key,
                            last_seen: Instant::now(),
                        });
                    }
                    state.ui_repaint_needed.store(true, Ordering::Relaxed);
                }
            }
            _ => break,
        }
    }

    let mut peers = state.discovered_peers.write();
    peers.retain(|p| p.last_seen.elapsed() < Duration::from_secs(20));
}

/// 当主电脑因重启/重连 Wi-Fi 导致副电脑 IP 变化而连不上旧 IP 时，
/// 自动通过局域网发现追踪同名副电脑（或局域网唯一可用副电脑）的新 IP 并无缝重连。
fn maybe_auto_follow_peer_ip(state: &Arc<SharedState>) {
    let is_connected = matches!(*state.conn_state.read(), ConnectionState::Connected { .. });
    if is_connected {
        return;
    }
    let cfg = state.config.read().clone();
    if cfg.role != AppRole::Master || !cfg.auto_connect {
        return;
    }

    let peers = state.discovered_peers.read().clone();
    if peers.is_empty() {
        return;
    }

    let matched = if !cfg.last_peer_name.is_empty() {
        peers
            .iter()
            .find(|p| p.device_name.eq_ignore_ascii_case(&cfg.last_peer_name))
            .cloned()
    } else if peers.len() == 1 && (!peers[0].requires_key || !cfg.pairing_key.is_empty()) {
        Some(peers[0].clone())
    } else {
        None
    };

    if let Some(peer) = matched {
        if peer.ip != cfg.peer_ip || peer.port != cfg.port {
            {
                let mut cfg_w = state.config.write();
                cfg_w.peer_ip = peer.ip.clone();
                cfg_w.port = peer.port;
                cfg_w.last_peer_name = peer.device_name.clone();
                let _ = cfg_w.save();
            }
            state.push_log(format!(
                "检测到副电脑「{}」新地址 {}:{}，已自动切换并重连",
                peer.device_name, peer.ip, peer.port
            ));
            state.ui_repaint_needed.store(true, Ordering::Relaxed);
        }
    }
}

fn collect_local_ipv4s() -> Vec<String> {
    let mut ips = Vec::new();
    if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
        for (_, ip) in ifaces {
            if let IpAddr::V4(v4) = ip {
                if !v4.is_loopback() && !v4.is_link_local() {
                    let s = v4.to_string();
                    if !ips.contains(&s) {
                        ips.push(s);
                    }
                }
            }
        }
    }
    if ips.is_empty() {
        if let Ok(IpAddr::V4(v4)) = local_ip_address::local_ip() {
            ips.push(v4.to_string());
        }
    }
    ips
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

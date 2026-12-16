//! 主控服务:对某台被控设备建立端口映射会话,驱动本地规则监听。
//!
//! 会话生命周期(单设备单会话,由 TUI `c` 键启停):
//! join 房间 → 信令 Controller → connect 帧 → Peer offer/ICE →
//! FILE+PB 就绪 → 按 host.json…(规则文件 `~/.config/uunet/rules/<device>.json`)
//! 中 enabled 的规则启动本地监听。规则文件变化在 500ms 内生效。

mod metrics;
mod preference;
use crate::network::{self, Mode};
pub(crate) use preference::load as preferred_mode;

use crate::backend::{
    identity,
    nrd::{self, CallError},
    session,
};
use crate::forward::{self, Rule};
use crate::peer::controller::ControllerPeer;
#[allow(unused_imports)]
use crate::signal::{self, SignalFailure, SignalRole, SignalSession};
use anyhow::{Result, anyhow};
use std::{
    collections::HashMap,
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};
use tokio_util::sync::CancellationToken;

// ---- 规则存取 ----

fn rules_path(device_id: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(format!(".config/uunet/rules/{device_id}.json"))
}

pub(crate) fn load_rules(device_id: &str) -> Vec<Rule> {
    std::fs::read_to_string(rules_path(device_id))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub(crate) fn save_rules(device_id: &str, rules: &[Rule]) -> Result<()> {
    let path = rules_path(device_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(rules)?)?;
    Ok(())
}

pub(crate) fn next_rule_id(rules: &[Rule]) -> u64 {
    rules.iter().map(|r| r.id).max().unwrap_or(0) + 1
}

pub(crate) fn validate_rule(rule: &Rule) -> Result<(), String> {
    if rule.name.trim().is_empty() {
        return Err("名称不能为空".into());
    }
    if rule.local_port == 0 {
        return Err("本地端口应为 1–65535".into());
    }
    if rule.target.is_unspecified() || rule.target.is_multicast() {
        return Err("目标必须为单播 IP 地址".into());
    }
    if rule.remote_port == 0 {
        return Err("目标端口应为 1–65535".into());
    }
    Ok(())
}

// ---- 会话状态(供 TUI 轮询) ----

/// 断线自动重连:最多重连次数与间隔。
const MAX_RECONNECTS: usize = 3;
const RECONNECT_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

/// 重试无意义的错误:需要用户介入(重新扫码/人工接管)而非网络抖动。
#[derive(Debug)]
struct NonRetryable(anyhow::Error);

impl std::fmt::Display for NonRetryable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for NonRetryable {}

#[derive(Clone, Default)]
pub struct MappingStatus {
    pub state: String,
    pub error: Option<String>,
    pub network: Option<network::Handle>,
}

fn statuses() -> &'static Mutex<HashMap<String, MappingStatus>> {
    static S: OnceLock<Mutex<HashMap<String, MappingStatus>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn set_status(device_id: &str, status: MappingStatus) {
    statuses()
        .lock()
        .unwrap()
        .insert(device_id.to_string(), status);
}

pub(crate) fn mapping_status(device_id: &str) -> MappingStatus {
    statuses()
        .lock()
        .unwrap()
        .get(device_id)
        .cloned()
        .unwrap_or_default()
}

fn cancels() -> &'static Mutex<HashMap<String, CancellationToken>> {
    static C: OnceLock<Mutex<HashMap<String, CancellationToken>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

static SCREEN_WARMUP: OnceLock<ScreenMode> = OnceLock::new();

#[derive(Clone, Copy, PartialEq)]
enum ScreenMode {
    Feedback,
    Timed,
    Continuous,
}

pub(crate) fn enable_screen_warmup(continuous: bool, feedback_only: bool) {
    let _ = SCREEN_WARMUP.set(if feedback_only {
        ScreenMode::Feedback
    } else if continuous {
        ScreenMode::Continuous
    } else {
        ScreenMode::Timed
    });
    tracing::info!(
        continuous,
        feedback_only,
        "media feedback enabled for manual mapping connections only"
    );
}

/// Give live sessions a chance to send the stop request before Tokio exits.
pub(crate) async fn shutdown_warmups() {
    if SCREEN_WARMUP.get().is_none() {
        return;
    }
    for token in cancels().lock().unwrap().values() {
        token.cancel();
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !cancels().lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
}

/// 启动某设备的映射会话(已在运行则忽略)。
pub fn connect(device_id: &str, mode: Mode) -> Result<()> {
    if crate::backend::mock_mode() {
        return Err(anyhow!("mock 模式不支持建立映射会话"));
    }
    let mut cancels = cancels().lock().unwrap();
    if cancels.contains_key(device_id) {
        return Ok(());
    }
    let cancel = CancellationToken::new();
    cancels.insert(device_id.to_string(), cancel.clone());
    drop(cancels);
    let device = device_id.to_string();
    tokio::spawn(async move {
        let mut attempt = 0usize;
        let mut plan = preference::Plan::new(&device, mode);
        loop {
            let state = if attempt == 0 {
                "连接中".to_string()
            } else {
                format!("重连中({attempt}/{MAX_RECONNECTS})")
            };
            set_status(
                &device,
                MappingStatus {
                    state,
                    ..Default::default()
                },
            );
            // Never reactivate capture on an unattended reconnect.
            let warmup = SCREEN_WARMUP.get().copied().filter(|_| attempt == 0);
            let outcome = run_session(&device, cancel.clone(), &mut plan, warmup).await;

            // 用户主动断开,或会话无错结束:不重试。
            if cancel.is_cancelled() || outcome.is_ok() {
                crate::controller::drop_cancel(&device);
                set_status(
                    &device,
                    MappingStatus {
                        state: "已断开".into(),
                        ..Default::default()
                    },
                );
                break;
            }
            let error = match outcome {
                Err(error) => error,
                Ok(()) => unreachable!("上方已处理 Ok"),
            };
            // 需要用户介入(重新扫码/人工接管):重试无意义。
            if error.downcast_ref::<NonRetryable>().is_some() {
                crate::controller::drop_cancel(&device);
                set_status(
                    &device,
                    MappingStatus {
                        state: "失败".into(),
                        error: Some(format!("{error:#}")),
                        network: None,
                    },
                );
                break;
            }
            attempt += 1;
            if attempt > MAX_RECONNECTS {
                tracing::error!(
                    "主控映射会话失败(target={device},已重连 {} 次):{error:#}",
                    MAX_RECONNECTS
                );
                crate::controller::drop_cancel(&device);
                set_status(
                    &device,
                    MappingStatus {
                        state: "失败".into(),
                        error: Some(format!("{error:#}")),
                        network: None,
                    },
                );
                break;
            }
            let first_line = format!("{error:#}")
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            tracing::warn!(
                "主控映射会话中断(target={device}),{RECONNECT_DELAY:?} 后第 {attempt}/{MAX_RECONNECTS} 次重连:{error:#}"
            );
            set_status(
                &device,
                MappingStatus {
                    state: format!("重连中({attempt}/{MAX_RECONNECTS})"),
                    error: Some(first_line),
                    network: None,
                },
            );
            tokio::select! {
                _ = tokio::time::sleep(RECONNECT_DELAY) => {}
                _ = cancel.cancelled() => {
                    crate::controller::drop_cancel(&device);
                    set_status(&device, MappingStatus { state: "已断开".into(), ..Default::default() });
                    break;
                }
            }
        }
    });
    Ok(())
}

/// 停止某设备的映射会话。
pub fn disconnect(device_id: &str) {
    if let Some(cancel) = cancels().lock().unwrap().get(device_id) {
        cancel.cancel();
    }
}

pub(crate) fn drop_cancel(device_id: &str) {
    cancels().lock().unwrap().remove(device_id);
}

pub(crate) fn is_running(device_id: &str) -> bool {
    cancels().lock().unwrap().contains_key(device_id)
}

// ---- 会话主体 ----

async fn run_session(
    device_id: &str,
    cancel: CancellationToken,
    plan: &mut preference::Plan,
    warmup: Option<ScreenMode>,
) -> Result<()> {
    let stored = match session::load() {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            return Err(anyhow::Error::new(NonRetryable(anyhow!(
                "未登录:没有已保存的会话"
            ))));
        }
        Err(error) => return Err(anyhow::Error::new(NonRetryable(error))),
    };
    let identity = identity::ensure_registered().await?;
    let my_device_id = identity.device_id.clone();
    let mut client = nrd::NrdClient::new(identity)?;
    client.set_account(&stored.user_id, &stored.token);

    // 会员名称仅用于显示，不能取代服务端签发的具体权益。
    let profile = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.get::<serde_json::Value>(nrd::USER_INFO_PATH, nrd::Scope::AccountDevice),
    );
    let (rights, profile) = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        pair = async { tokio::join!(client.query_rights(), profile) } => pair,
    };
    let tier = match profile
        .ok()
        .and_then(Result::ok)
        .filter(|p| p["user_id"].as_str() == Some(&stored.user_id))
        .and_then(|p| p["member_type"].as_u64())
    {
        Some(0) => "免费版",
        Some(1) => "VIP",
        Some(2) => "全球VIP",
        _ => "会员未知",
    };
    let rights = rights
        .inspect_err(|error| {
            tracing::warn!(%error, "mapping rights unavailable; no entitlement snapshot");
        })
        .ok();
    let allowed = |name| rights.as_ref().and_then(|r| r.enabled(name));
    let request_relay = plan.mode.requires_relay();
    let relay_right = allowed("relay_connection");
    tracing::info!(tier, verified = rights.is_some(), international = ?allowed("international_connect"), relay = ?relay_right, request_relay, "mapping rights");
    let room = match client.join_device(device_id, false).await {
        Ok(room) => room,
        Err(CallError::Business(ref business)) if business.code == 1136 => {
            return Err(anyhow::Error::new(NonRetryable(anyhow!(
                "目标设备正被其他主控占用,需要接管(暂未实现)"
            ))));
        }
        Err(CallError::Business(ref business)) if HostClient_invalid(business.code) => {
            session::clear();
            return Err(anyhow::Error::new(NonRetryable(anyhow!(
                "登录态已失效({}),请重新扫码",
                business.code
            ))));
        }
        Err(error) => return Err(anyhow!("{error}")),
    };
    room.validate()?;
    let international = room.international_connect;
    let frames = crate::pb::build_port_mapping_connect_frames(&my_device_id, 2, rights.as_ref())?;
    let mut signal_session =
        SignalSession::connect_observed(room, SignalRole::Controller, &cancel, None).await?;

    let control = tokio::select! {
        result = signal_session.start_control(frames) => result,
        _ = cancel.cancelled() => Err(anyhow!("连接已取消")),
    };
    let info = match control {
        Ok(info) => info,
        Err(error) => {
            let _ = signal_session.close().await;
            return Err(error);
        }
    };
    // A stored preference is not authorization. Re-check each room, and use
    // the server's ordinary policy if a preferred route isn't available.
    // A UDP-only comparison must never silently become a TLS run.
    if plan.mode == Mode::Udp && (relay_right != Some(true) || plan.mode.servers(&info).is_err()) {
        let _ = signal_session.close().await;
        return Err(NonRetryable(anyhow!(
            "UDP 中转不可用：请确认中转权益和 TURN/UDP 地址，按 r 选择其他策略"
        ))
        .into());
    }
    let fallback = plan.fallback
        || (request_relay && (relay_right != Some(true) || plan.mode.servers(&info).is_err()));
    let mode = if fallback { Mode::Auto } else { plan.mode };
    if fallback {
        tracing::warn!(preferred=?plan.mode, "mapping fallback to server defaults");
    }
    let rights = rights.map(std::sync::Arc::new);
    let mut network = network::Session::new(&info, mode, rights.clone());
    network.configure_smart(&info, international, fallback);
    let handle = network.handle.clone();
    tracing::info!(
        ?international,
        forced = info.force_relay,
        ?mode,
        "mapping route policy"
    );
    let servers = match mode.servers(&info) {
        Ok(servers) => servers,
        Err(error) => {
            let _ = signal_session.close().await;
            return Err(NonRetryable(error).into());
        }
    };
    // If startup fails before FILE + PB are ready, the next attempt must not
    // repeatedly try the same failing TLS-only configuration.
    plan.fallback = mode == Mode::Tls;
    let session_cancel = cancel.child_token();
    let (peer, mut candidates) = ControllerPeer::new(
        servers,
        info.force_relay || mode.requires_relay(),
        warmup.is_some(),
        session_cancel.clone(),
    )
    .await?;
    let ready: Result<()> = tokio::select! {
        result = signal_session.negotiate(&info, &peer, &mut candidates) => result,
        _ = cancel.cancelled() => Err(anyhow!("连接已取消")),
    };
    if let Err(error) = ready {
        let _ = peer.close().await;
        let _ = signal_session.close().await;
        return Err(error);
    }
    // Continue trickling ICE and answering pings while DCEP and PB settle.
    let keep_alive_shutdown = tokio::sync::oneshot::channel();
    let alive = signal_session.keep_alive_controller(
        keep_alive_shutdown.1,
        &peer,
        candidates,
        info,
        network,
    );
    tokio::pin!(alive);
    let ready = tokio::select! {
        result = peer.wait_forwarding() => result,
        _ = cancel.cancelled() => Err(anyhow!("连接已取消")),
        result = &mut alive => {
            let _ = peer.close().await;
            return result.and(Err(anyhow!("握手完成前信令已断开")));
        }
    };
    if let Err(error) = ready {
        let _ = keep_alive_shutdown.0.send(());
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), &mut alive).await;
        let _ = peer.close().await;
        return Err(error);
    }
    let version = crate::backend::uu::cached_version(device_id);
    let supported = version
        .as_ref()
        .is_some_and(|(platform, v)| crate::peer::rights::supported(*platform, v));
    tracing::info!(supported,platform=?version.as_ref().map(|v|v.0),"mapping entitlement sync compatibility");
    let (tx, first) = tokio::sync::oneshot::channel();
    let capture_limits = rights.as_ref().and_then(|r| r.capture_limits());
    let sync = peer.rights.clone();
    let updates = handle.clone();
    let worker = session_cancel.child_token();
    let _stop_updates = worker.clone().drop_guard();
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _=worker.cancelled()=>{},
            _=sync.run(client,rights,updates,Some(tx),supported)=>{},
        }
    });
    // Keep consuming signaling while waiting; missing ACKs must not block forwarding.
    tokio::select! {
        _=session_cancel.cancelled()=>{let _=peer.close().await;return Err(anyhow!("权益同步期间连接已结束"));},
        result=&mut alive=>{let _=peer.close().await;return result.and(Err(anyhow!("权益同步期间信令已断开")));},
        _=tokio::time::timeout(std::time::Duration::from_secs(2),first)=>{},
    }
    if let Some(screen) = &peer.warmup
        && warmup != Some(ScreenMode::Feedback)
    {
        set_status(
            device_id,
            MappingStatus {
                state: "屏幕预热：等待远端显示器和轨道确认…".into(),
                ..Default::default()
            },
        );
        let result = tokio::select! {
            biased;
            _=session_cancel.cancelled()=>{
                let _=peer.close().await;
                return Err(anyhow!("预热期间连接已结束"));
            },
            result=&mut alive=>{
                let _=peer.close().await;
                return result.and(Err(anyhow!("预热期间信令已断开")));
            },
            result=screen.start(warmup == Some(ScreenMode::Continuous),capture_limits)=>result,
        };
        if let Err(error) = result {
            tracing::warn!(%error,"screen warmup skipped; using mapping only");
            if screen.stop().await.is_err() {
                let _ = peer.close().await;
                return Err(NonRetryable(anyhow!("无法确认屏幕请求状态，已关闭会话")).into());
            }
        }
    }
    tracing::info!(target = %device_id, "controller forwarding ready");
    plan.fallback = false;
    if !fallback {
        plan.remember(device_id, mode);
    }

    set_status(
        device_id,
        MappingStatus {
            state: "已连接".into(),
            ..Default::default()
        },
    );

    // 规则监听管理:500ms 轮询规则文件,对齐期望集合。
    let transport = peer.transport();
    let mut listeners: HashMap<u64, (Rule, CancellationToken, Arc<Mutex<forward::RuleStatus>>)> =
        HashMap::new();
    let mut metrics = metrics::Metrics::new();
    let dtls = peer.dtls();
    let region = match international {
        Some(true) => "跨境",
        Some(false) => "境内",
        None => "区域未知",
    };
    let outcome = loop {
        if let Some(screen) = &peer.warmup {
            handle.update_media(screen.is_active(), screen.diagnostics());
            if let Some(enable) = handle.take_screen_request() {
                tracing::info!(enable, "manual screen toggle on existing mapping");
                let change = async {
                    if enable {
                        screen.start(true, handle.capture_limits()).await
                    } else {
                        screen.stop().await
                    }
                };
                let result = tokio::select! {
                    biased;
                    _=session_cancel.cancelled()=>break if cancel.is_cancelled(){Ok(())}else{Err(anyhow!("切换屏幕时连接已结束"))},
                    result=&mut alive=>break result,
                    result=change=>result,
                };
                if let Err(error) = result {
                    tracing::warn!(%error,enable,"manual screen toggle failed");
                    if !enable || screen.stop().await.is_err() {
                        break Err(NonRetryable(anyhow!("屏幕停止请求失败，已断开会话")).into());
                    }
                    handle.finish_screen(false, Some(error.to_string()));
                } else {
                    handle.finish_screen(screen.is_active(), None);
                }
            }
        }
        let deadline = peer.warmup.as_ref().and_then(|screen| screen.deadline());
        let warmup_status = peer
            .warmup
            .as_ref()
            .map(|screen| screen.status())
            .unwrap_or_default();
        if let Some(choice) = handle.take_choice() {
            plan.remember(device_id, choice);
        }
        let desired: Vec<Rule> = load_rules(device_id)
            .into_iter()
            .filter(|r| r.enabled)
            .collect();
        // 移除不再期望的监听
        let desired_ids: std::collections::HashSet<u64> = desired.iter().map(|r| r.id).collect();
        let stale: Vec<u64> = listeners
            .keys()
            .filter(|id| !desired_ids.contains(id))
            .copied()
            .collect();
        for id in stale {
            if let Some((_, stop, _)) = listeners.remove(&id) {
                stop.cancel();
            }
        }
        // 补齐新期望的监听
        for rule in desired {
            if listeners.contains_key(&rule.id) {
                continue;
            }
            let stop = cancel.child_token();
            let status = Arc::new(Mutex::new(forward::RuleStatus::default()));
            let probe = Arc::new(tokio::sync::Notify::new());
            let probe_for_task = probe.clone();
            let rule_for_task = rule.clone();
            let transport = transport.clone();
            let status_for_task = status.clone();
            let stop_for_task = stop.clone();
            tokio::spawn(async move {
                forward::run_rule(
                    rule_for_task,
                    transport,
                    stop_for_task,
                    status_for_task,
                    probe_for_task,
                )
                .await;
            });
            listeners.insert(rule.id, (rule, stop, status));
            drop(probe);
        }
        metrics
            .sample(
                dtls.ice_transport(),
                &handle,
                listeners.values().map(|(_, _, status)| status),
            )
            .await;
        let listening = listeners
            .values()
            .filter(|(_, _, status)| lock_status(status).listening)
            .count();
        let error = listeners
            .values()
            .find_map(|(_, _, status)| lock_status(status).error.clone());
        set_status(
            device_id,
            MappingStatus {
                state: format!(
                    "{warmup_status}{tier} {region} {} 监听{listening} {}",
                    handle.snapshot().policy,
                    metrics.line
                ),
                error,
                network: Some(handle.clone()),
            },
        );
        tokio::select! {
            biased;
            _ = async {if let Some(at)=deadline {tokio::time::sleep_until(at).await} else {std::future::pending::<()>().await}} => {
                if let Some(screen)=&peer.warmup && let Err(error)=screen.stop().await {
                    tracing::warn!(%error,"screen warmup: stop failed; closing session");
                    break Err(NonRetryable(anyhow!("屏幕停止请求失败，已断开会话")).into());
                }
            }
            _ = session_cancel.cancelled() => {
                if let Some(screen)=&peer.warmup {let _ = screen.stop().await;}
                let _ = keep_alive_shutdown.0.send(());
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), &mut alive).await;
                break if cancel.is_cancelled() { Ok(()) } else { Err(anyhow!("转发通道已断开")) };
            }
            result = &mut alive => {
                break result;
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
        }
    };
    for (_, (_, stop, _)) in listeners.drain() {
        stop.cancel();
    }
    if let Some(choice) = handle.take_choice() {
        plan.remember(device_id, choice);
    }
    if handle.snapshot().tls_in_flight && !cancel.is_cancelled() {
        plan.fallback = true;
    }
    let _ = peer.close().await;
    outcome
}

// 名称沿用 omarchyuu `HostClient::invalid` 的移植痕迹,保留原拼写以便对照。
#[allow(non_snake_case)]
fn HostClient_invalid(code: i32) -> bool {
    matches!(code, 1001 | 1002 | 1120)
}

fn lock_status(
    status: &Arc<Mutex<forward::RuleStatus>>,
) -> std::sync::MutexGuard<'_, forward::RuleStatus> {
    status.lock().unwrap_or_else(|e| e.into_inner())
}

/// 供 UI 构造规则时的默认本地地址。
pub(crate) const DEFAULT_LOCAL_ADDR: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

//! Per-mapping route control. Only the signaling owner can start an ICE restart.
//! Switch semantics: OpenUUYC main 7922e25c, transport/{signal,rtc/peer}.
use crate::{
    backend::nrd::entitlements::VerifiedRights, peer::controller::ControllerPeer,
    signal::ControlSessionInfo,
};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use webrtc::ice_transport::{
    ice_candidate_pair::RTCIceCandidatePair, ice_candidate_type::RTCIceCandidateType,
    ice_server::RTCIceServer,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Auto,
    Relay,
    Tls,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Relay, Self::Tls];
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "智能",
            Self::Relay => "普通中转",
            Self::Tls => "TLS 中转",
        }
    }
    pub fn servers(self, info: &ControlSessionInfo) -> Result<Vec<RTCIceServer>> {
        let mut servers = info.ice_servers_struct();
        if self == Self::Tls {
            for server in &mut servers {
                server.urls.retain(|url| scheme(url, "turns"));
            }
            servers.retain(|server| !server.urls.is_empty());
            ensure!(!servers.is_empty(), "服务端未提供 TURNS");
        }
        if self != Self::Auto || info.force_relay {
            ensure!(
                servers
                    .iter()
                    .flat_map(|s| &s.urls)
                    .any(|s| scheme(s, "turn") || scheme(s, "turns")),
                "服务端未提供中转服务器"
            );
        }
        Ok(servers)
    }
}
fn scheme(url: &str, name: &str) -> bool {
    url.split_once(':')
        .is_some_and(|(s, rest)| s.eq_ignore_ascii_case(name) && !rest.is_empty())
}

#[derive(Clone, Default)]
pub(crate) struct View {
    pub policy: String,
    pub preference: Mode,
    pub tls_in_flight: bool,
    pub options: String,
    pub route: String,
    pub sctp: String,
    pub reports: String,
    pub notice: String,
}

#[derive(Default)]
struct Shared {
    view: View,
    queued: Option<Mode>,
    busy: bool,
    confirmed_choice: Option<Mode>,
}

#[derive(Clone, Default)]
pub(crate) struct Handle(Arc<Mutex<Shared>>);
impl Handle {
    pub fn snapshot(&self) -> View {
        self.0.lock().unwrap().view.clone()
    }
    pub fn take_choice(&self) -> Option<Mode> {
        self.0.lock().unwrap().confirmed_choice.take()
    }
    pub fn request(&self, mode: Mode) -> Result<()> {
        let mut shared = self.0.lock().unwrap();
        ensure!(
            !shared.busy && shared.queued.is_none(),
            "已有切换请求，请稍候"
        );
        shared.queued = Some(mode);
        shared.view.notice = "等待信令处理…".into();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Switch {
    pub mode: Mode,
    pub kind: u8,
}
impl Switch {
    fn manual(mode: Mode, forced: bool) -> Self {
        // Restoring the default in a forced room must never enable direct ICE.
        Self {
            mode,
            kind: if mode == Mode::Auto && !forced { 3 } else { 1 },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Switch(Switch),
    Sender(usize),
    Capability(usize),
}
fn parse(args: &[Value], info: &ControlSessionInfo) -> Option<Event> {
    let envelope = args.first()?;
    if envelope
        .get("client_id")
        .is_some_and(|v| v.as_str() != Some(&info.client_id))
    {
        return None;
    }
    let data = &envelope["data"];
    if data
        .get("app_control_id")
        .is_some_and(|id| id.as_str() != Some(&info.app_control_id))
    {
        return None;
    }
    let kind = data["type"].as_str()?;
    let payload = data.get(kind)?;
    if kind == "device_capability" {
        let caps: crate::capability::DeviceCapability =
            serde_json::from_value(payload.clone()).ok()?;
        if !caps.ice_id.is_empty() && caps.ice_id != info.ice_id {
            return None;
        }
        return Some(Event::Capability(caps.display_info.len()));
    }
    if payload["ice_id"].as_str()? != info.ice_id {
        return None;
    }
    match kind {
        "sender_para_info" => Some(Event::Sender(
            payload["sender_media_infos"].as_array()?.len(),
        )),
        "switch_network_notify" => {
            let kind = u8::try_from(payload["transport_type"].as_u64()?).ok()?;
            let attempt = payload
                .get("attempt_switch_type")
                .map_or(Some(0), Value::as_u64)?;
            let mode = match (kind, attempt) {
                (1 | 2, 2) => Mode::Tls,
                (1 | 2, 0 | 1) => Mode::Relay,
                (3, 0 | 3) if !info.force_relay => Mode::Auto,
                _ => return None,
            };
            Some(Event::Switch(Switch { mode, kind }))
        }
        _ => None,
    }
}

struct Pending {
    request: Switch,
    previous_generation: Option<u32>,
    answered: bool,
    start: Instant,
}

pub(crate) fn protocol(pair: &RTCIceCandidatePair) -> &'static str {
    if pair.local.typ != RTCIceCandidateType::Relay {
        return "非中转";
    }
    match pair.local.relay_protocol.to_ascii_lowercase().as_str() {
        "udp" => "TURN/UDP",
        "tcp" => "TURN/TCP",
        "tls" => "TURNS/TLS",
        _ => "中转协议未知",
    }
}

fn confirmed(pending: &Pending, pair: &RTCIceCandidatePair) -> bool {
    if !pending.answered
        || pending
            .previous_generation
            .is_some_and(|g| pair.local.generation <= g)
    {
        return false;
    }
    if pending.request.kind == 3 {
        return true;
    }
    pair.local.typ == RTCIceCandidateType::Relay
        && (pending.request.mode != Mode::Tls
            || pair.local.relay_protocol.eq_ignore_ascii_case("tls"))
}

// Use the observed route, not merely the presence of a TURN URL. A working
// direct connection must not be displaced by automatic TLS selection.
fn upgrade_candidate(pair: &RTCIceCandidatePair) -> bool {
    (pair.local.typ == RTCIceCandidateType::Relay || pair.remote.typ == RTCIceCandidateType::Relay)
        && !pair.local.relay_protocol.eq_ignore_ascii_case("tls")
}

pub(crate) struct Session {
    smart_eligible: bool,
    smart_untried: bool,
    relay_selected: bool,
    tls_selected: bool,
    manual_choice: Option<Mode>,
    pub handle: Handle,
    rights: Option<VerifiedRights>,
    last: Option<Instant>,
    pending: Option<Pending>,
    remote: Option<Switch>,
    notices: u64,
    tracks: Option<usize>,
    displays: Option<usize>,
    next_sample: Instant,
    forced: bool,
}
impl Session {
    pub fn new(info: &ControlSessionInfo, mode: Mode, rights: Option<VerifiedRights>) -> Self {
        let handle = Handle::default();
        let turn = info
            .ice_servers
            .iter()
            .filter(|s| scheme(&s.urls, "turn"))
            .count();
        let turns = info
            .ice_servers
            .iter()
            .filter(|s| scheme(&s.urls, "turns"))
            .count();
        let auto = match info.auto_switch_network {
            Some(true) => "开启",
            Some(false) => "关闭",
            None => "未知",
        };
        let forced = info.force_relay;
        tracing::info!(turn, turns, auto, forced, ?mode, "mapping network options");
        handle.0.lock().unwrap().view = View {
            preference: mode,
            policy: policy(mode, forced),
            options: format!("TURN {turn}  TURNS {turns}  自动切换 {auto}"),
            notice: "未请求切换".into(),
            ..View::default()
        };
        Self {
            smart_eligible: false,
            smart_untried: false,
            relay_selected: false,
            tls_selected: false,
            manual_choice: None,
            handle,
            rights,
            last: None,
            pending: None,
            remote: None,
            notices: 0,
            tracks: None,
            displays: None,
            next_sample: Instant::now(),
            forced,
        }
    }
    pub fn configure_smart(
        &mut self,
        info: &ControlSessionInfo,
        international: Option<bool>,
        fallback: bool,
    ) {
        let mut shared = self.handle.0.lock().unwrap();
        self.smart_eligible = international == Some(true)
            && info.auto_switch_network != Some(false)
            && info
                .ice_servers
                .iter()
                .any(|server| scheme(&server.urls, "turns"));
        self.smart_untried =
            !fallback && shared.view.preference == Mode::Auto && self.smart_eligible;
        if fallback {
            shared.view.notice = "已回退服务端默认线路，保留原偏好".into();
        }
    }
    pub fn forward(&mut self, args: &[Value], info: &ControlSessionInfo) {
        match parse(args, info) {
            Some(Event::Switch(request)) => {
                self.notices += 1;
                tracing::info!(?request, "mapping switch_network_notify");
                if info.auto_switch_network == Some(false) {
                    tracing::debug!("ignoring automatic switch disabled by session policy");
                } else if self.pending.is_none() {
                    self.remote = Some(request);
                }
            }
            Some(Event::Sender(count)) => self.tracks = Some(count),
            Some(Event::Capability(count)) => self.displays = Some(count),
            None => {}
        }
    }
    pub fn take_request(&mut self) -> Option<Switch> {
        let allowed = |name| self.rights.as_ref().and_then(|r| r.enabled(name)) == Some(true);
        self.select_request(
            allowed("relay_connection"),
            allowed("international_connect"),
        )
    }
    fn select_request(
        &mut self,
        relay_allowed: bool,
        cross_border_allowed: bool,
    ) -> Option<Switch> {
        if self.pending.is_some() {
            return None;
        }
        let prefer_tls = self.smart_eligible && relay_allowed && cross_border_allowed;
        let smart = self.smart_untried && prefer_tls && self.relay_selected;
        let manual = {
            let mut shared = self.handle.0.lock().unwrap();
            if shared.queued.is_none() && self.remote.is_none() && !smart {
                return None;
            }
            if shared.queued.is_none()
                && self
                    .last
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            {
                return None;
            }
            shared.busy = true;
            shared.queued.take()
        };
        if self
            .last
            .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            if manual.is_some() {
                self.fail("切换间隔至少 5 秒");
            }
            return None;
        }
        let request = if let Some(mode) = manual {
            if mode != Mode::Auto && !relay_allowed {
                self.fail("中转权益未验证或已过期，请重新连接");
                return None;
            }
            self.remote = None;
            // An already-confirmed TLS route can be pinned or returned to
            // smart control without disturbing any TCP streams.
            if self.tls_selected && (mode == Mode::Tls || (mode == Mode::Auto && prefer_tls)) {
                self.smart_untried = false;
                let mut shared = self.handle.0.lock().unwrap();
                shared.view.preference = mode;
                shared.view.policy = policy(mode, self.forced);
                shared.view.notice = "已沿用当前 TLS 线路，偏好已更新".into();
                shared.confirmed_choice = Some(mode);
                shared.busy = false;
                return None;
            }
            self.manual_choice = Some(mode);
            let target = if mode == Mode::Auto && prefer_tls && self.relay_selected {
                Mode::Tls
            } else {
                mode
            };
            Switch::manual(target, self.forced)
        } else if let Some(request) = self.remote.take() {
            request
        } else {
            tracing::info!("mapping smart route: upgrading cross-border relay to TURNS");
            Switch::manual(Mode::Tls, self.forced)
        };
        self.smart_untried = false;
        self.last = Some(Instant::now());
        Some(request)
    }
    pub fn submitted(&mut self, request: Switch, previous_generation: Option<u32>) {
        self.pending = Some(Pending {
            request,
            previous_generation,
            answered: false,
            start: Instant::now(),
        });
        let mut shared = self.handle.0.lock().unwrap();
        shared.view.tls_in_flight = request.mode == Mode::Tls;
        shared.view.notice = "已发出 ICE 重协商，等待新线路…".into();
        tracing::info!(?request, "mapping restart submitted");
    }
    pub fn answered(&mut self) {
        if let Some(p) = &mut self.pending {
            p.answered = true;
        }
    }
    pub fn fail(&mut self, reason: &str) {
        tracing::warn!(reason, "mapping switch not confirmed");
        self.pending = None;
        self.manual_choice = None;
        let mut shared = self.handle.0.lock().unwrap();
        shared.busy = false;
        shared.view.tls_in_flight = false;
        shared.view.notice = reason.to_owned();
    }
    pub async fn sample(&mut self, peer: &ControllerPeer) {
        if self.next_sample > Instant::now() {
            return;
        }
        self.next_sample = Instant::now() + Duration::from_secs(1);
        let sctp = peer.sctp();
        let pair = sctp
            .transport()
            .ice_transport()
            .get_selected_candidate_pair()
            .await;
        self.relay_selected =
            peer.ready_for_restart() && pair.as_ref().is_some_and(upgrade_candidate);
        self.tls_selected = peer.ready_for_restart()
            && pair.as_ref().is_some_and(|p| {
                p.local.typ == RTCIceCandidateType::Relay
                    && p.local.relay_protocol.eq_ignore_ascii_case("tls")
            });
        let diag = sctp.sender_diagnostics().await;
        let route = match &pair {
            Some(p) => format!(
                "{}/{}  本地 {}  ICE 代次 {}",
                p.local.typ,
                p.remote.typ,
                protocol(p),
                p.local.generation
            ),
            None => "等待候选对".into(),
        };
        let mut shared = self.handle.0.lock().unwrap();
        if shared.view.route != route {
            tracing::info!(%route, "mapping selected transport");
            shared.view.route = route;
        }
        if let Some(d) = diag {
            tracing::debug!(
                cwnd = d.cwnd_bytes,
                fast_retransmits = d.fast_retransmits,
                t3 = d.t3_timeouts,
                "mapping local SCTP sender"
            );
            shared.view.sctp = format!(
                "本端 SCTP  cwnd {} B  快重传 {}  T3 超时 {}",
                d.cwnd_bytes, d.fast_retransmits, d.t3_timeouts
            );
        }
        let count = |n: Option<usize>| n.map_or_else(|| "--".into(), |v| v.to_string());
        shared.view.reports = format!(
            "切换通知 {}  远端媒体轨 {}  显示器 {}",
            self.notices,
            count(self.tracks),
            count(self.displays)
        );
        if let Some(p) = &self.pending {
            if peer.connected() && pair.as_ref().is_some_and(|pair| confirmed(p, pair)) {
                if let Some(mode) = self.manual_choice.take() {
                    shared.view.preference = mode;
                    shared.confirmed_choice = Some(mode);
                }
                shared.view.tls_in_flight = false;
                shared.view.policy = policy(shared.view.preference, self.forced);
                shared.view.notice = "已确认新线路".into();
                tracing::info!(request=?p.request, "mapping switch confirmed");
                shared.busy = false;
                self.pending = None;
            } else if p.start.elapsed() > Duration::from_secs(15) {
                drop(shared);
                self.fail("未确认新线路，沿用当前可用线路");
            }
        }
    }
}
#[cfg(test)]
mod tests;

fn policy(mode: Mode, forced: bool) -> String {
    if forced {
        format!("强制中转·{}", mode.label())
    } else {
        mode.label().into()
    }
}

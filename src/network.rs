//! Per-mapping route control. Only the signaling owner can start an ICE restart.
//! Switch semantics: OpenUUYC main 7922e25c, transport/{signal,rtc/peer}.
use crate::{
    backend::nrd::entitlements::VerifiedRights, peer::controller::ControllerPeer,
    signal::ControlSessionInfo,
};
mod layers;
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
    Official,
    Relay,
    Udp,
    Tls,
}

impl Mode {
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::Official,
        Self::Relay,
        Self::Udp,
        Self::Tls,
    ];
    pub fn requires_relay(self) -> bool {
        matches!(self, Self::Relay | Self::Udp | Self::Tls)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "智能",
            Self::Official => "官方默认",
            Self::Relay => "普通中转",
            Self::Udp => "UDP 中转",
            Self::Tls => "TLS 中转",
        }
    }
    pub fn servers(self, info: &ControlSessionInfo) -> Result<Vec<RTCIceServer>> {
        let mut servers = info.ice_servers_struct();
        if self == Self::Udp {
            for server in &mut servers {
                server.urls.retain(|url| udp_turn(url));
            }
            servers.retain(|server| !server.urls.is_empty());
            ensure!(!servers.is_empty(), "本次会话未提供 TURN/UDP，未切换");
        } else if self.requires_relay() || info.force_relay {
            filter_relay_servers(&mut servers, self == Self::Tls)?;
        }
        Ok(servers)
    }
}
pub(crate) fn filter_relay_servers(servers: &mut Vec<RTCIceServer>, tls_only: bool) -> Result<()> {
    for server in servers.iter_mut() {
        server
            .urls
            .retain(|url| scheme(url, "turns") || (!tls_only && scheme(url, "turn")));
    }
    servers.retain(|server| !server.urls.is_empty());
    ensure!(
        !servers.is_empty(),
        "服务端未提供 {}",
        if tls_only { "TURNS" } else { "中转服务器" }
    );
    Ok(())
}
// Use the ICE stack's actual URL semantics. No transport query on turn: means UDP.
fn udp_turn(raw: &str) -> bool {
    use webrtc::ice::url::{ProtoType, SchemeType, Url};
    Url::parse_url(raw)
        .is_ok_and(|url| url.scheme == SchemeType::Turn && url.proto == ProtoType::Udp)
}
fn scheme(url: &str, name: &str) -> bool {
    url.split_once(':')
        .is_some_and(|(s, rest)| s.eq_ignore_ascii_case(name) && !rest.is_empty())
}

use webrtc::sctp::association::AckMode;

fn next_ack(mode: AckMode) -> AckMode {
    match mode {
        AckMode::Normal => AckMode::Fast,
        AckMode::Fast => AckMode::NoDelay,
        AckMode::NoDelay => AckMode::Normal,
    }
}

#[derive(Clone, Default)]
pub(crate) struct View {
    pub ack: AckMode,
    pub ack_pending: bool,
    pub media: Option<Vec<String>>,
    pub screen_active: bool,
    pub screen_pending: bool,
    pub screen_error: Option<String>,
    pub policy: String,
    pub preference: Mode,
    pub tls_in_flight: bool,
    pub options: String,
    pub route: String,
    pub endpoints: String,
    pub quality: String,
    pub rates: String,
    pub receiver: String,
    pub sctp: String,
    pub timers: String,
    pub queues: String,
    pub reports: String,
    pub entitlement_sync: &'static str,
    pub layers: Vec<String>,
    pub notice: String,
}

#[derive(Default)]
struct Shared {
    screen_request: Option<bool>,
    rights: Option<Arc<VerifiedRights>>,
    view: View,
    queued: Option<Mode>,
    busy: bool,
    confirmed_choice: Option<Mode>,
}

#[derive(Clone, Default)]
pub(crate) struct Handle(Arc<Mutex<Shared>>);
impl Handle {
    pub fn update_rights(&self, rights: Arc<VerifiedRights>) {
        self.0.lock().unwrap().rights = Some(rights);
    }
    pub fn sync_status(&self, status: &'static str) {
        self.0.lock().unwrap().view.entitlement_sync = status;
    }
    pub fn capture_limits(&self) -> Option<(i32, i32)> {
        self.0.lock().unwrap().rights.as_ref()?.capture_limits()
    }
    pub fn update_media(&self, active: bool, lines: Vec<String>) {
        let mut s = self.0.lock().unwrap();
        s.view.media = Some(lines);
        s.view.screen_active = active;
    }
    pub fn request_screen(&self) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        anyhow::ensure!(
            s.view.media.is_some(),
            "请以 --media-feedback 或屏幕模式重新连接"
        );
        anyhow::ensure!(!s.view.screen_pending, "屏幕请求处理中");
        s.screen_request = Some(!s.view.screen_active);
        s.view.screen_pending = true;
        s.view.screen_error = None;
        Ok(())
    }
    pub fn take_screen_request(&self) -> Option<bool> {
        let mut s = self.0.lock().unwrap();
        let expected = s.screen_request.take()?;
        // A timed stop can win a race with a queued stop. Never turn it into a start.
        if expected == s.view.screen_active {
            s.view.screen_pending = false;
            return None;
        }
        Some(expected)
    }
    pub fn finish_screen(&self, active: bool, error: Option<String>) {
        let mut s = self.0.lock().unwrap();
        s.view.screen_active = active;
        s.view.screen_pending = false;
        s.view.screen_error = error;
    }
    pub fn cycle_ack(&self) {
        self.0.lock().unwrap().view.ack_pending = true;
    }
    async fn apply_ack(&self, peer: &ControllerPeer) -> bool {
        let mode = {
            let shared = self.0.lock().unwrap();
            if !shared.view.ack_pending {
                return false;
            }
            next_ack(shared.view.ack)
        };
        let applied = peer.sctp().set_ack_mode(mode).await;
        let mut shared = self.0.lock().unwrap();
        shared.view.ack_pending = false;
        if applied {
            shared.view.ack = mode;
            tracing::info!(ack = %mode, limit_ms = mode.delay_limit_ms(), "mapping ACK policy applied");
        } else {
            shared.view.notice = "SCTP 尚未就绪，ACK 模式未改变".into();
        }
        applied
    }
    pub fn snapshot(&self) -> View {
        self.0.lock().unwrap().view.clone()
    }
    pub fn set_metrics(&self, quality: String, rates: String) -> AckMode {
        let mut state = self.0.lock().unwrap();
        state.view.quality = quality;
        state.view.rates = rates;
        state.view.ack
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
    // OpenUUYC 02f608b5: restart type 1 asks the answerer for TLS;
    // type 3 restores All. Neither is a safe synonym for fresh UDP relay.
    fn live(mode: Mode, forced: bool) -> Option<Self> {
        let kind = match mode {
            Mode::Tls => 1,
            Mode::Auto | Mode::Official if !forced => 3,
            _ => return None,
        };
        Some(Self { mode, kind })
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

use webrtc::ice_transport::ice_candidate::RTCIceCandidate;

// A fresh keyed hash per process allows A/B comparisons without storing addresses.
// Relay candidate IPs identify allocations' public addresses, not physical nodes.
fn fingerprint(candidate: &RTCIceCandidate) -> String {
    use std::{
        hash::{BuildHasher, RandomState},
        sync::OnceLock,
    };
    static KEY: OnceLock<RandomState> = OnceLock::new();
    if candidate.typ != RTCIceCandidateType::Relay {
        return "--".into();
    }
    let Ok(ip) = candidate.address.parse::<std::net::IpAddr>() else {
        return "--".into();
    };
    let hash = KEY
        .get_or_init(RandomState::new)
        .hash_one(ip.to_canonical());
    format!("{:08x}", hash as u32)
}

pub(crate) fn protocol(pair: &RTCIceCandidatePair) -> &'static str {
    if pair.local.typ == RTCIceCandidateType::Relay {
        relay_protocol(&pair.local)
    } else if pair.remote.typ == RTCIceCandidateType::Relay {
        "远端中转"
    } else {
        "直连"
    }
}
fn relay_protocol(candidate: &RTCIceCandidate) -> &'static str {
    if candidate.typ != RTCIceCandidateType::Relay {
        return "非中转";
    }
    match candidate.relay_protocol.to_ascii_lowercase().as_str() {
        "udp" => "TURN/UDP",
        "tcp" => "TURN/TCP",
        "tls" => "TURNS/TLS",
        _ => "中转协议未知",
    }
}

fn tls_status(pair: &RTCIceCandidatePair) -> &'static str {
    if relay_protocol(&pair.local) != "TURNS/TLS" {
        return "";
    }
    match relay_protocol(&pair.remote) {
        "TURNS/TLS" => "双端 TLS",
        "中转协议未知" => "本端 TLS，远端未知",
        _ => "仅本端 TLS",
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
        && match pending.request.mode {
            Mode::Tls => pair.local.relay_protocol.eq_ignore_ascii_case("tls"),
            Mode::Udp => pair.local.relay_protocol.eq_ignore_ascii_case("udp"),
            _ => true,
        }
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
    last: Option<Instant>,
    pending: Option<Pending>,
    remote: Option<Switch>,
    notices: u64,
    tracks: Option<usize>,
    displays: Option<usize>,
    next_sample: Instant,
    last_diag: Option<Instant>,
    layers: layers::Layers,
    max_data_gap_ms: u64,
    max_pending: usize,
    max_unacked: usize,
    max_t3_interval: u64,
    forced: bool,
}
impl Session {
    pub fn new(info: &ControlSessionInfo, mode: Mode, rights: Option<Arc<VerifiedRights>>) -> Self {
        let handle = Handle::default();
        handle.0.lock().unwrap().rights = rights;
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
        let udp = info
            .ice_servers
            .iter()
            .filter(|s| udp_turn(&s.urls))
            .count();
        let auto = match info.auto_switch_network {
            Some(true) => "开启",
            Some(false) => "关闭",
            None => "未知",
        };
        let forced = info.force_relay;
        tracing::info!(
            turn,
            udp,
            turns,
            auto,
            forced,
            ?mode,
            "mapping network options"
        );
        handle.0.lock().unwrap().view = View {
            preference: mode,
            policy: policy(mode, forced),
            options: format!("TURN {turn} (UDP {udp})  TURNS {turns}  自动切换 {auto}"),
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
            last: None,
            pending: None,
            remote: None,
            notices: 0,
            tracks: None,
            displays: None,
            next_sample: Instant::now(),
            last_diag: None,
            layers: layers::Layers::default(),
            max_data_gap_ms: 0,
            max_pending: 0,
            max_unacked: 0,
            max_t3_interval: 0,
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
                let preference = self.handle.0.lock().unwrap().view.preference;
                if matches!(preference, Mode::Udp | Mode::Tls) && preference != request.mode {
                    tracing::info!("mapping retained pinned relay protocol");
                } else if info.auto_switch_network == Some(false) {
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
        let rights = self.handle.0.lock().unwrap().rights.clone();
        let allowed = |name| rights.as_ref().and_then(|r| r.enabled(name)) == Some(true);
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
            if mode.requires_relay() && !relay_allowed {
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
            let target = if mode == Mode::Auto && prefer_tls && self.relay_selected {
                Mode::Tls
            } else {
                mode
            };
            let Some(request) = Switch::live(target, self.forced) else {
                self.fail("此模式需新会话：按 c 断开（会中断传输），再按 Enter 建连");
                return None;
            };
            self.manual_choice = Some(mode);
            request
        } else if let Some(request) = self.remote.take() {
            request
        } else {
            tracing::info!("mapping smart route: upgrading cross-border relay to TURNS");
            Switch {
                mode: Mode::Tls,
                kind: 1,
            }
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
        if self.handle.apply_ack(peer).await {
            self.next_sample = Instant::now();
            self.last_diag = None;
            self.layers.reset_interval();
            self.max_data_gap_ms = 0;
            self.max_pending = 0;
            self.max_unacked = 0;
            self.max_t3_interval = 0;
        }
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
        let diag = sctp.transport_diagnostics().await;
        let endpoints = pair
            .as_ref()
            .map(|p| {
                format!(
                    "本端 {} #{}  远端 {} #{}",
                    relay_protocol(&p.local),
                    fingerprint(&p.local),
                    relay_protocol(&p.remote),
                    fingerprint(&p.remote)
                )
            })
            .unwrap_or_default();
        let route = match &pair {
            Some(p) => format!(
                "{}/{}  ICE 代次 {}  {}",
                p.local.typ,
                p.remote.typ,
                p.local.generation,
                tls_status(p)
            ),
            None => "等待候选对".into(),
        };
        let changed = {
            let shared = self.handle.0.lock().unwrap();
            shared.view.route != route || shared.view.endpoints != endpoints
        };
        let lines = if let Some(d) = &diag {
            self.layers.sample(peer, d, changed).await
        } else {
            vec!["SCTP 忙，等待下一次采样…".into()]
        };
        let mut shared = self.handle.0.lock().unwrap();
        shared.view.layers = lines;
        if changed {
            tracing::info!(%route, %endpoints, "mapping selected transport");
            shared.view.route = route;
            shared.view.endpoints = endpoints;
            self.last_diag = None;
            self.max_data_gap_ms = 0;
            self.max_pending = 0;
            self.max_unacked = 0;
            self.max_t3_interval = 0;
        }
        if let Some(d) = diag {
            self.max_data_gap_ms = self.max_data_gap_ms.max(d.max_data_gap_ms);
            self.max_pending = self.max_pending.max(d.pending_bytes);
            self.max_unacked = self.max_unacked.max(d.unacked_bytes);
            self.max_t3_interval = self.max_t3_interval.max(d.t3_interval_ms);
            if self
                .last_diag
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
            {
                tracing::info!(
                    ack = %d.ack_mode, ack_limit_ms=d.ack_mode.delay_limit_ms(),
                    ack_expirations=d.delayed_ack_expirations, sacks_sent=d.sent_sacks,
                    rwnd = d.advertised_rwnd,
                    max_rwnd = d.max_rwnd,
                    zero_sacks = d.zero_window_sacks,
                    data = d.received_data,
                    out_of_order = d.out_of_order_data,
                    cwnd = d.cwnd_bytes,
                    fast_retransmits = d.fast_retransmits,
                    t3 = d.t3_timeouts,
                    srtt_ms = d.srtt_ms, rto_ms = d.rto_ms, t3_interval_ms = d.t3_interval_ms,
                    peak_t3_ms = self.max_t3_interval, unacked_bytes = d.unacked_bytes,
                    pending_bytes = d.pending_bytes, peak_unacked = self.max_unacked,
                    peak_pending = self.max_pending, max_data_gap_ms = self.max_data_gap_ms,
                    last_data_age_ms = ?d.last_data_age_ms,
                    "mapping SCTP"
                );
                self.last_diag = Some(Instant::now());
                self.max_data_gap_ms = 0;
                self.max_pending = 0;
                self.max_unacked = 0;
                self.max_t3_interval = 0;
            }
            let srtt = if d.srtt_ms == 0 {
                "--".into()
            } else {
                format!("{}ms", d.srtt_ms)
            };
            let t3 = if d.t3_interval_ms == 0 {
                "空闲".into()
            } else {
                format!("{}ms", d.t3_interval_ms)
            };
            let age = d
                .last_data_age_ms
                .map_or_else(|| "--".into(), |ms| format!("{ms}ms"));
            shared.view.timers = format!("SRTT {srtt}  RTO {}ms  T3 周期 {t3}", d.rto_ms);
            shared.view.queues = format!(
                "未确认 {} B  待发 {} B  DATA 最大间隔 {}ms  距上次 {age}",
                d.unacked_bytes, d.pending_bytes, d.max_data_gap_ms
            );
            shared.view.receiver = format!(
                "接收窗 {}/{} KiB  零窗 {}  DATA {}  乱序 {}",
                d.advertised_rwnd / 1024,
                d.max_rwnd / 1024,
                d.zero_window_sacks,
                d.received_data,
                d.out_of_order_data
            );
            shared.view.ack = d.ack_mode;
            shared.view.sctp = format!(
                "本端 cwnd {} B  快重传 {}  T3 超时 {}  SACK {}  延时到期 {}",
                d.cwnd_bytes,
                d.fast_retransmits,
                d.t3_timeouts,
                d.sent_sacks,
                d.delayed_ack_expirations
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
                shared.view.notice = match p.request.mode {
                    Mode::Tls => "已确认本端 TLS，远端见下方",
                    Mode::Udp => "已确认本端 UDP，远端见下方",
                    _ => "已确认新线路",
                }
                .into();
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

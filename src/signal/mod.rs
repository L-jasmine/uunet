//! Controller and host signaling (Engine.IO v4 / Socket.IO v4 over WSS).
//! Adapted from omarchyuu and OpenUUYC. The controller keep-alive loop owns
//! both trickle ICE and route changes; no second socket reader is started.

use crate::backend::nrd::RoomSession;
use anyhow::{Context as _, Result, anyhow, bail};

pub(crate) use negotiation::{ControlIceServer, ControlSessionInfo};
use serde_json::Value;
use std::collections::VecDeque;
use std::future::pending;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use transport::SignalTransport;
pub(crate) use transport::{SignalFailure, SocketState};
pub use wire::{EnginePacket, SocketPacket, encode_event, encode_pong};
pub(crate) use wire::{encode_binary_event, gzip_sdp};

// 三个头名保留自 omarchyuu 的主控/重连路径,uunet 当前未走这些入口。
#[allow(dead_code)]
pub const AUTH_HEADER: &str = "X-NRD-AUTH";
#[allow(dead_code)]
pub const RECONNECT_HEADER: &str = "X-NRD-RECONN-KEY";
#[allow(dead_code)]
pub const CONTROLLING_HEADER: &str = "X-NRD-CONTROLLING";
const STREAMER_VERSION_HEADER: &str = "streamer_version";
const STREAMER_FLAG_HEADER: &str = "streamer_flag";
/// omarchyuu `protocol::official_version::SDK`.
const STREAMER_VERSION: &str = "V4.16.1";
const STREAMER_FLAG: &str = r#"{"sdp_flags":{"gzip_sdp":true}}"#;
const ROOM_INFO_ACK_ID: u64 = 1;
const CONTROL_ACK_ID: u64 = 2;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const WEBRTC_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const ROOM_INFO_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_KEY_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const RECONNECT_KEY_MAX_AGE: Duration = Duration::from_secs(300);
const RECONNECT_KEY_ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// SDP 上限(omarchyuu signal/mod.rs:42)。
pub(crate) const MAX_SDP_BYTES: u64 = 1024 * 1024;

pub(crate) mod host;
mod negotiation;
mod tls;
mod transport;
mod wire;

/// Installs the process-wide rustls crypto provider once. Idempotent; a
/// manually installed provider wins.
pub fn init_tls() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub struct SignalSession {
    transport: SignalTransport,
    room_info: Value,
    reconnect_key: Option<String>,
    last_reconnect_key_refresh: Option<Instant>,
    next_refresh_ack_id: u64,
    deferred: VecDeque<EnginePacket>,
}

// Owned by the socket worker, never by a cancellable caller's read future.
pub(crate) struct PendingBinaryEvent {
    namespace: String,
    id: Option<u64>,
    event: String,
    args: Vec<Value>,
    expected_attachments: usize,
    attachments: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalRole {
    Host,
    Controller,
}

pub(crate) type SignalPushHandler = std::sync::Arc<dyn Fn(&Value) + Send + Sync>;

impl SignalSession {
    pub(crate) fn socket_state(&self) -> tokio::sync::watch::Receiver<SocketState> {
        self.transport.state_receiver()
    }

    /// 入口封装;uunet 实际走 connect_observed(push 事件回传)。
    #[allow(dead_code)]
    pub async fn connect(room: RoomSession, role: SignalRole) -> Result<Self> {
        Self::connect_cancellable(room, role, &tokio_util::sync::CancellationToken::new()).await
    }

    #[allow(dead_code)]
    pub(crate) async fn connect_cancellable(
        room: RoomSession,
        role: SignalRole,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Self> {
        Self::connect_observed(room, role, cancel, None).await
    }

    pub(crate) async fn connect_observed(
        room: RoomSession,
        role: SignalRole,
        cancel: &tokio_util::sync::CancellationToken,
        push: Option<SignalPushHandler>,
    ) -> Result<Self> {
        room.validate()?;
        let connect_timeout = Duration::from_millis(room.ws_connect_timeout_ms.max(100) as u64);
        let mut session = Self {
            transport: SignalTransport::spawn(room, role, push),
            room_info: Value::Null,
            reconnect_key: None,
            last_reconnect_key_refresh: None,
            next_refresh_ack_id: 3,
            deferred: VecDeque::new(),
        };
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(anyhow!("signaling connection cancelled")),
            result = async {
            timeout(connect_timeout, session.wait_namespace())
                .await.map_err(|_| SignalFailure::Socket("initial connection deadline expired (2009)".into()))??;
            timeout(ROOM_INFO_TIMEOUT, session.login_room())
                .await.map_err(|_| SignalFailure::Socket("room_info ACK timed out (2012)".into()))??;
            Ok(())
            } => result,
        };
        if let Err(error) = result {
            let _ = session.graceful_close().await;
            return Err(error);
        }
        tracing::debug!(?role, "signaling room login complete");
        Ok(session)
    }

    async fn wait_namespace(&mut self) -> Result<()> {
        loop {
            match self.transport.next_packet().await? {
                EnginePacket::Message(SocketPacket::Connect { namespace, .. })
                    if namespace == "/" =>
                {
                    return Ok(());
                }
                packet => self.deferred.push_back(packet),
            }
        }
    }

    async fn login_room(&mut self) -> Result<()> {
        self.send_text(encode_event("room_info", &[], Some(ROOM_INFO_ACK_ID))?)
            .await?;
        loop {
            match self.transport.next_packet().await? {
                EnginePacket::Message(SocketPacket::Ack { id, args, .. })
                    if id == ROOM_INFO_ACK_ID =>
                {
                    let info = args
                        .first()
                        .and_then(Value::as_object)
                        .filter(|info| !info.is_empty())
                        .ok_or_else(|| {
                            SignalFailure::Socket("room_info ACK is empty or invalid (2011)".into())
                        })?;
                    self.room_info = Value::Object(info.clone());
                    return Ok(());
                }
                packet => self.deferred.push_back(packet),
            }
        }
    }

    /// 发起端口映射控制握手:发 `control` 帧并等待服务端 ACK。
    pub(crate) async fn start_control(
        &mut self,
        frames: crate::pb::ControlFrames,
    ) -> Result<ControlSessionInfo> {
        self.send_binary_packet(frames.header, frames.attachment)?;
        let mut info = timeout(CONTROL_TIMEOUT, self.wait_control_ack())
            .await
            .context("信令控制握手超时（10 秒内未收到 control ACK）")??;
        info.app_control_id = frames.app_control_id;
        tracing::debug!(
            ice_server_count = info.ice_servers.len(),
            force_relay = info.force_relay,
            "control handshake accepted"
        );
        Ok(info)
    }

    async fn wait_control_ack(&mut self) -> Result<ControlSessionInfo> {
        loop {
            match self.transport.next_packet().await? {
                EnginePacket::Message(SocketPacket::Ack { id, args, .. })
                    if id == CONTROL_ACK_ID =>
                {
                    if args.len() < 2 || args[0].as_str() != Some("success") {
                        bail!("目标设备拒绝了控制握手");
                    }
                    let info: ControlSessionInfo =
                        serde_json::from_value(args[1].clone()).context("控制握手 ACK 载荷异常")?;
                    if info.code != 0
                        || info.client_id.is_empty()
                        || info.ice_id.is_empty()
                        || info.ice_servers.is_empty()
                    {
                        bail!("控制握手 ACK 缺少可用的会话配置");
                    }
                    return Ok(info);
                }
                EnginePacket::Message(SocketPacket::ConnectError { .. }) => {
                    bail!("信令服务器拒绝了控制握手")
                }
                EnginePacket::Ping(payload) => self.send_text(encode_pong(&payload)).await?,
                packet => self.deferred.push_back(packet),
            }
        }
    }

    /// 发 offer 并完成 ICE 交换,直到 PeerConnection 进入 Connected。
    pub(crate) async fn negotiate(
        &mut self,
        info: &ControlSessionInfo,
        peer: &crate::peer::controller::ControllerPeer,
        candidates: &mut tokio::sync::mpsc::UnboundedReceiver<
            webrtc::ice_transport::ice_candidate::RTCIceCandidateInit,
        >,
    ) -> Result<()> {
        let offer = peer.offer().await?;
        self.send_offer(info, &offer, 3, false)?;
        self.exchange_ice(info, peer, candidates).await
    }

    fn send_offer(
        &mut self,
        info: &ControlSessionInfo,
        offer: &str,
        kind: u8,
        restart: bool,
    ) -> Result<()> {
        tracing::debug!(restart, network_type = kind, "mapping SOAC offer");
        let attachment = wire::gzip_sdp(offer)?;
        let payload = serde_json::json!({
            "client_id": info.client_id,
            "data": {
                "app_control_id": info.app_control_id,
                "gzip_sdp": { "_placeholder": true, "num": 0 },
                "ice_id": info.ice_id,
                "ice_network_type": kind,
                "sdp": "",
                "type": if restart { "restart_ice" } else { "offer" }
            }
        });
        self.send_binary_packet(
            wire::encode_binary_event("soac", &[payload], None, 1)?,
            attachment,
        )?;
        Ok(())
    }

    async fn exchange_ice(
        &mut self,
        info: &ControlSessionInfo,
        peer: &crate::peer::controller::ControllerPeer,
        candidates: &mut tokio::sync::mpsc::UnboundedReceiver<
            webrtc::ice_transport::ice_candidate::RTCIceCandidateInit,
        >,
    ) -> Result<()> {
        tracing::debug!("controller offer sent; exchanging ICE");
        // Don't put packets back into next_packet's queue until negotiation ends.
        let mut settings = VecDeque::new();
        let result = timeout(WEBRTC_CONNECT_TIMEOUT, async {
            loop {
                if peer.connected() {
                    self.transport.set_controlling(true);
                    return Ok(());
                }
                tokio::select! {
                    candidate = candidates.recv() => match candidate {
                        Some(candidate) => {
                            let Some(candidate) = peer.local_candidate(candidate).await else {
                                continue;
                            };
                            let payload = serde_json::json!({"client_id": info.client_id, "data": {
                                "app_control_id": info.app_control_id, "ice_id": info.ice_id,
                                "ice_network_type": 0, "type": "candidate", "candidate": candidate}});
                            self.send_text(encode_event("soac", &[payload], None)?).await?;
                        }
                        None => bail!("ICE 候选通道已关闭")
                    },
                    packet = self.next_packet() => match packet? {
                        packet if matches!(&packet, EnginePacket::Message(SocketPacket::Event { event, .. }) if event == "forward_setting") => {
                            if settings.len() == 32 { settings.pop_front(); }
                            settings.push_back(packet);
                        }
                        EnginePacket::Message(SocketPacket::Event { event, args, .. })
                            if event == "soac" =>
                        {
                            let soac = match negotiation::parse_remote_soac(&args, Some(info)) {
                                Ok(soac) => soac,
                                Err(error) => {
                                    tracing::warn!(%error, "discarded invalid SOAC event");
                                    continue;
                                }
                            };
                            match soac {
                                Some(negotiation::RemoteSoac::Answer { sdp, restart_ice }) => {
                                    if let Err(error) =
                                        peer.set_remote_answer(sdp).await
                                    {
                                        tracing::warn!(%error, restart_ice, "remote answer rejected");
                                        continue;
                                    }
                                    tracing::debug!("controller installed remote answer");
                                }
                                Some(negotiation::RemoteSoac::Candidate(candidate)) =>
                                {
                                    if let Err(error) =
                                        peer.add_remote_candidate(candidate).await
                                    {
                                        tracing::warn!(%error, "discarded rejected remote ICE candidate");
                                    }
                                }
                                None => {}
                            }
                        }
                        EnginePacket::Ping(payload) => self.send_text(encode_pong(&payload)).await?,
                        EnginePacket::Close
                        | EnginePacket::Message(SocketPacket::Disconnect { .. }) => {
                            bail!("信令服务器在协商期间关闭了连接")
                        }
                        EnginePacket::Message(SocketPacket::ConnectError { .. }) => {
                            bail!("信令服务器拒绝了协商")
                        }
                        _ => {}
                    },
                    _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                        if peer.connected() {
                            self.transport.set_controlling(true);
                            return Ok(());
                        }
                    }
                }
            }
        })
        .await;
        match result {
            Ok(inner) => {
                inner?;
                settings.append(&mut self.deferred);
                self.deferred = settings;
                tracing::info!("controller negotiation complete");
                Ok(())
            }
            Err(_) => {
                let selected = peer
                    .dtls()
                    .ice_transport()
                    .get_selected_candidate_pair()
                    .await
                    .is_some();
                tracing::warn!(
                    selected,
                    ended = peer.ended(),
                    "mapping WebRTC negotiation timeout"
                );
                if selected {
                    bail!("WebRTC 连接超时（12 秒，ICE 已选路）")
                }
                bail!("ICE 选路超时（12 秒，未选中候选对）")
            }
        }
    }

    /// Controller-side keep-alive: reconnect-key refresh, ping/pong, late
    /// SOAC events from the controlled side, and local candidate draining.
    pub(crate) async fn keep_alive_controller(
        mut self,
        shutdown: oneshot::Receiver<()>,
        peer: &crate::peer::controller::ControllerPeer,
        mut candidates: tokio::sync::mpsc::UnboundedReceiver<
            webrtc::ice_transport::ice_candidate::RTCIceCandidateInit,
        >,
        info: ControlSessionInfo,
        mut network: crate::network::Session,
    ) -> Result<()> {
        let mut network_tick = tokio::time::interval(Duration::from_millis(250));
        network_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_key_check = tokio::time::Instant::now() + RECONNECT_KEY_CHECK_INTERVAL;
        let mut pending_key_refresh: Option<(u64, tokio::time::Instant)> = None;
        let signal_result = tokio::select! {
            biased;
            _ = shutdown => Ok(()),
            result = async {
            loop {
            tokio::select! {
                _ = network_tick.tick() => {
                    if !peer.handshake_connected() || !peer.file_ready() {continue;}
                    network.sample(peer).await;
                    let Some(request) = network.take_request() else {continue;};
                    if !self.transport.is_connected() || !peer.ready_for_restart() {
                        network.fail("线路尚未就绪，请稍后重试");
                        continue;
                    }
                    let servers = match request.mode.servers(&info) {
                        Ok(list) => list,
                        Err(error) => { network.fail(&error.to_string()); continue; }
                    };
                    let previous = peer.dtls().ice_transport().get_selected_candidate_pair().await.map(|p| p.local.generation);
                    match peer.restart_offer(servers, info.force_relay || request.kind != 3).await {
                        Ok(offer) => {
                            self.send_offer(&info, &offer, request.kind, true)?;
                            network.submitted(request, previous);
                        }
                        Err(error) => {
                            tracing::warn!(%error, "ICE restart failed");
                            network.fail("无法发起重协商，请检查当前线路");
                        }
                    }
                }
                candidate = candidates.recv() => match candidate {
                    Some(candidate) => {
                        let Some(candidate) = peer.local_candidate(candidate).await else {
                            continue;
                        };
                        let payload = serde_json::json!({"client_id": info.client_id, "data": {
                            "app_control_id": info.app_control_id, "ice_id": info.ice_id,
                            "ice_network_type": 0, "type": "candidate", "candidate": candidate}});
                        self.send_text(encode_event("soac", &[payload], None)?).await?;
                    }
                    // 通道关闭 = Peer 已死;此前 continue 会全速空转烧满一核。
                    None => break Err(anyhow!("peer candidate channel closed")),
                },
                _ = tokio::time::sleep_until(next_key_check), if pending_key_refresh.is_none() => {
                    if self.transport.is_connected() && self.last_reconnect_key_refresh.is_none_or(|last| last.elapsed() > RECONNECT_KEY_MAX_AGE) {
                        let ack_id = self.next_refresh_ack_id;
                        self.next_refresh_ack_id = ack_id.wrapping_add(1).max(3);
                        let refresh = encode_event("refresh_reconnect_key", &[], Some(ack_id))?;
                        if let Err(error) = self.send_text(refresh).await {
                            tracing::warn!(%error, "refresh_reconnect_key request failed");
                        } else {
                            pending_key_refresh = Some((ack_id, tokio::time::Instant::now() + RECONNECT_KEY_ACK_TIMEOUT));
                        }
                    }
                    next_key_check = tokio::time::Instant::now() + RECONNECT_KEY_CHECK_INTERVAL;
                }
                _ = async {
                    if let Some((_, deadline)) = pending_key_refresh {
                        tokio::time::sleep_until(deadline).await;
                    } else { pending::<()>().await; }
                } => {
                    pending_key_refresh = None;
                    next_key_check = tokio::time::Instant::now() + RECONNECT_KEY_CHECK_INTERVAL;
                }
                packet = self.next_packet() => {
                    match packet {
                        Err(error) => break Err(error),
                        Ok(EnginePacket::Message(SocketPacket::Event { event, args, binary, .. })) if event == "forward_setting" => {
                            if let Some(w)=&peer.warmup && let Some(env)=args.first() && env.get("client_id").is_none_or(|v| v.as_str()==Some(&info.client_id)) {
                                let data=&env["data"];
                                match data["type"].as_str() {
                                    Some("signal_app_data") => {
                                        let field=&data["signal_app_data"]["binary_data"];
                                        if field["_placeholder"]==true && let Some(bytes)=field["num"].as_u64().and_then(|i|usize::try_from(i).ok()).and_then(|i|binary.get(i)) {w.observe(bytes);}
                                    }
                                    Some("device_capability") => {
                                        if let Ok(caps)=serde_json::from_value::<crate::capability::DeviceCapability>(data["device_capability"].clone()) && caps.ice_id==info.ice_id {
                                            w.capability(caps.display_info.iter().any(|d| d.id>=0));
                                        }
                                    }
                                    _=>{}
                                }
                            }
                            network.forward(&args, &info);
                        }
                        Ok(EnginePacket::Message(SocketPacket::Event { event, args, .. }))
                            if event == "soac" =>
                        {
                            let soac = match negotiation::parse_remote_soac(&args, Some(&info)) {
                                Ok(soac) => soac,
                                Err(error) => {
                                    tracing::warn!(%error, "discarded invalid SOAC event");
                                    continue;
                                }
                            };
                            match soac {
                                Some(negotiation::RemoteSoac::Answer { sdp, .. }) => {
                                    if let Err(error) = peer.set_remote_answer(sdp).await {
                                        tracing::warn!(%error, "remote answer rejected; session retained");
                                    } else {
                                        network.answered();
                                    }
                                }
                                Some(negotiation::RemoteSoac::Candidate(candidate)) => {
                                    if let Err(error) = peer.add_remote_candidate(candidate).await {
                                        tracing::warn!(%error, "discarded rejected remote ICE candidate; session retained");
                                    }
                                }
                                None => {}
                            }
                        }
                        Ok(EnginePacket::Message(SocketPacket::Ack { id, args, .. }))
                            if pending_key_refresh.is_some_and(|(pending_id, _)| id == pending_id) =>
                        {
                            if args.len() >= 2
                                && args[0].as_str() == Some("success")
                                && let Some(value) = args[1].get("reconnect_key")
                                && let Some(key) = value.as_str().filter(|key| !key.is_empty())
                            {
                                self.reconnect_key = Some(key.to_owned());
                                self.transport.set_reconnect_key(self.reconnect_key.clone());
                                self.last_reconnect_key_refresh = Some(Instant::now());
                            }
                            pending_key_refresh = None;
                            next_key_check = tokio::time::Instant::now() + RECONNECT_KEY_CHECK_INTERVAL;
                        }
                        Ok(EnginePacket::Ping(payload)) => {
                            self.send_text(encode_pong(&payload)).await?;
                        }
                        Ok(EnginePacket::Close)
                        | Ok(EnginePacket::Message(SocketPacket::Disconnect { .. })) => {
                            break Err(SignalFailure::NamespaceClosed.into());
                        }
                        Ok(EnginePacket::Message(SocketPacket::ConnectError { .. })) => {
                            break Err(anyhow!("signaling server rejected the room session"));
                        }
                        _ => {}
                    }
                }
            }
        }} => result,
        };
        self.transport.set_controlling(false);
        let socket_result = self.graceful_close().await;
        signal_result.and(socket_result)
    }

    /// Host-side keep-alive: reconnect-key refresh, ping/pong, and host event
    /// dispatch. The controller path from omarchyuu is not carried over.
    pub(crate) async fn keep_alive_host(
        mut self,
        shutdown: oneshot::Receiver<()>,
        mut host: host::Session,
    ) -> Result<()> {
        let mut next_key_check = tokio::time::Instant::now() + RECONNECT_KEY_CHECK_INTERVAL;
        let mut pending_key_refresh: Option<(u64, tokio::time::Instant)> = None;
        let signal_result = tokio::select! {
            biased;
            _ = shutdown => Ok(()),
            result = async {
            loop {
            tokio::select! {
                host_event = host.next() => {
                    // 候选通道关闭 = Peer 已死,会话结束(外层 presence 走重建)。
                    if matches!(host_event, crate::signal::host::Event::Closed) {
                        break Err(SignalFailure::Peer("peer channel closed".into()).into());
                    }
                    host.apply(host_event, &mut self).await?;
                }
                _ = tokio::time::sleep_until(next_key_check), if pending_key_refresh.is_none() => {
                    // UU's loop starts with an expired refresh age, checks
                    // after 30s, and waits another 30s after each operation
                    // completes. Header receipt is not a successful refresh.
                    if self.transport.is_connected() && self.last_reconnect_key_refresh.is_none_or(|last| last.elapsed() > RECONNECT_KEY_MAX_AGE) {
                        let ack_id = self.next_refresh_ack_id;
                        self.next_refresh_ack_id = ack_id.wrapping_add(1).max(3);
                        let refresh = encode_event(
                            "refresh_reconnect_key",
                            &[],
                            Some(ack_id),
                        )?;
                        if let Err(error) = self.send_text(refresh).await {
                            tracing::warn!(%error, "refresh_reconnect_key request failed; waiting for the socket state machine");
                        } else {
                            pending_key_refresh = Some((ack_id, tokio::time::Instant::now() + RECONNECT_KEY_ACK_TIMEOUT));
                            tracing::debug!(ack_id, "requested signaling reconnect key refresh");
                        }
                    }
                    next_key_check = tokio::time::Instant::now() + RECONNECT_KEY_CHECK_INTERVAL;
                }
                _ = async {
                    if let Some((_, deadline)) = pending_key_refresh {
                        tokio::time::sleep_until(deadline).await;
                    } else { pending::<()>().await; }
                } => {
                    tracing::warn!("refresh_reconnect_key ACK timed out; keeping the current signaling socket");
                    pending_key_refresh = None;
                    next_key_check = tokio::time::Instant::now() + RECONNECT_KEY_CHECK_INTERVAL;
                }
                packet = self.next_packet() => {
                    match packet {
                        Err(error) => break Err(error),
                        Ok(EnginePacket::Message(SocketPacket::Connect { .. })) => {
                            host.signaling_restored(&mut self).await?;
                        }
                        Ok(EnginePacket::Message(SocketPacket::Event { event, args, binary, .. })) => {
                            if let Err(error) = host.event(&event, &args, &binary, &mut self).await {
                                tracing::warn!(%error, "host signaling event rejected");
                            }
                        }
                        Ok(EnginePacket::Message(SocketPacket::Ack { id, args, .. }))
                            if pending_key_refresh.is_some_and(|(pending_id, _)| id == pending_id) =>
                        {
                            if args.len() < 2 || args[0].as_str() != Some("success") {
                                tracing::warn!("refresh_reconnect_key ACK was rejected");
                            } else {
                                if let Some(value) = args[1].get("reconnect_key") {
                                    self.reconnect_key = value.as_str().filter(|key| !key.is_empty()).map(str::to_owned);
                                }
                                // Official success may omit the field when
                                // an existing non-empty key remains valid.
                                if self.reconnect_key.is_some() {
                                    self.transport.set_reconnect_key(self.reconnect_key.clone());
                                    self.last_reconnect_key_refresh = Some(Instant::now());
                                    tracing::debug!(ack_id = id, "signaling reconnect key refreshed");
                                } else {
                                    tracing::warn!(ack_id = id, "refresh_reconnect_key ACK left an empty key");
                                }
                            }
                            pending_key_refresh = None;
                            next_key_check = tokio::time::Instant::now() + RECONNECT_KEY_CHECK_INTERVAL;
                        }
                        Ok(EnginePacket::Ping(payload)) => {
                            self.send_text(encode_pong(&payload)).await?;
                        }
                        Ok(EnginePacket::Close)
                        | Ok(EnginePacket::Message(SocketPacket::Disconnect { .. })) => {
                            break Err(SignalFailure::NamespaceClosed.into());
                        }
                        Ok(EnginePacket::Message(SocketPacket::ConnectError { .. })) => {
                            break Err(anyhow!("signaling server rejected the room session"));
                        }
                        _ => {}
                    }
                }
            }
        }} => result,
        };
        host.close().await;
        self.transport.set_controlling(false);
        let socket_result = self.graceful_close().await;
        signal_result.and(socket_result)
    }

    /// 优雅关闭;当前断线直接 drop,保留显式入口。
    #[allow(dead_code)]
    pub(crate) async fn close(mut self) -> Result<()> {
        self.graceful_close().await
    }

    async fn next_packet(&mut self) -> Result<EnginePacket> {
        if let Some(packet) = self.deferred.pop_front() {
            return Ok(packet);
        }
        self.transport.next_packet().await
    }

    async fn send_text(&mut self, value: impl Into<String>) -> Result<()> {
        self.transport
            .send(vec![Message::Text(value.into().into())])
    }

    pub(crate) fn send_binary_packet(&mut self, header: String, attachment: Vec<u8>) -> Result<()> {
        let mut packet = Vec::with_capacity(attachment.len() + 1);
        packet.push(0x04);
        packet.extend_from_slice(&attachment);
        self.transport.send(vec![
            Message::Text(header.into()),
            Message::Binary(packet.into()),
        ])
    }

    async fn graceful_close(&mut self) -> Result<()> {
        self.transport.close().await
    }
}

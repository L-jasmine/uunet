//! Opt-in, session-scoped receive-only screen exercise. Wire format adapted from
//! OpenUUYC 02f608b5 features/stream_control/{tracks,wire}. No video decoder.
use crate::pb::{PbControlMessage, PbPayload, PbSimpleAction, PbSimpleActionParams};
use anyhow::{Context, Result, ensure};
use prost::Message;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;
use webrtc::{
    data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState},
    peer_connection::{RTCPeerConnection, sdp::session_description::RTCSessionDescription},
    rtp_transceiver::rtp_codec::RTPCodecType,
};

mod settings;
mod statistics;
#[cfg(test)]
mod tests;

const WINDOW: Duration = Duration::from_secs(20);
const RPC_ID: i64 = 1;

#[derive(Clone, PartialEq, Message)]
struct Sources {
    #[prost(message, repeated, tag = "1")]
    screens: Vec<Screen>,
    #[prost(int32, tag = "2")]
    current: i32,
}
#[derive(Clone, PartialEq, Message)]
struct Screen {
    #[prost(int32, tag = "1")]
    id: i32,
    #[prost(bool, tag = "7")]
    primary: bool,
}
impl Sources {
    fn selected(&self) -> Option<i32> {
        let mut valid = self.screens.iter().filter(|s| s.id >= 0);
        valid
            .clone()
            .find(|s| s.id == self.current)
            .or_else(|| valid.clone().find(|s| s.primary))
            .or_else(|| valid.next())
            .map(|s| s.id)
    }
}
#[derive(Clone, PartialEq, Message)]
struct Header {
    #[prost(int64, tag = "1")]
    id: i64,
}
#[derive(Clone, PartialEq, Message)]
struct Tracks {
    #[prost(int32, repeated, tag = "1")]
    ids: Vec<i32>,
}
#[derive(Clone, PartialEq, Message)]
struct Register {
    #[prost(message, optional, tag = "1")]
    header: Option<Header>,
    #[prost(message, optional, tag = "15")]
    tracks: Option<Tracks>,
}
#[derive(Clone, PartialEq, Message)]
struct Reply {
    #[prost(message, optional, tag = "1")]
    header: Option<Header>,
    #[prost(message, optional, tag = "11")]
    result: Option<TrackResult>,
}
#[derive(Clone, PartialEq, Message)]
struct TrackResult {
    #[prost(int32, tag = "1")]
    code: i32,
}

fn registration(ids: Vec<i32>, base: i64) -> Vec<u8> {
    let rpc = Register {
        header: Some(Header { id: base + RPC_ID }),
        tracks: Some(Tracks { ids }),
    };
    PbControlMessage {
        seq: base + RPC_ID,
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64,
        payload: Some(PbPayload::RpcRequest(rpc.encode_to_vec())),
    }
    .encode_to_vec()
}
fn capture(id: i32, active: bool, base: i64) -> Vec<u8> {
    PbControlMessage {
        seq: base + if active { 3 } else { 4 },
        timestamp: 0,
        payload: Some(PbPayload::SimpleAction(PbSimpleAction {
            action: if active { 8 } else { 7 },
            args: serde_json::json!({"screen_id":id}).to_string(),
            params: None,
        })),
    }
    .encode_to_vec()
}

#[derive(Default)]
struct Negotiated {
    screen: Option<i32>,
    sources_received: bool,
    no_display: bool,
    supported: bool,
    tracks: Vec<i32>,
    codec: Option<i32>,
    settings: Option<tokio::sync::oneshot::Sender<i32>>,
    base: i64,
    registering: bool,
    result: Option<i32>,
}
impl Negotiated {
    fn no_display(&self) -> bool {
        self.no_display || (self.sources_received && self.screen.is_none())
    }
    fn selection(&self) -> Option<i32> {
        // Static display capabilities alone cannot establish that a live source exists.
        if self.no_display || !self.sources_received {
            None
        } else {
            self.screen
        }
    }
    fn observe(&mut self, data: &[u8]) {
        let Ok(message) = PbControlMessage::decode(data) else {
            return;
        };
        match message.payload {
            Some(PbPayload::Screens(bytes)) => {
                if let Ok(sources) = Sources::decode(bytes.as_slice()) {
                    self.sources_received = true;
                    self.screen = sources.selected();
                    tracing::debug!(
                        count = sources.screens.len(),
                        "screen warmup: screen list received"
                    );
                }
            }
            Some(PbPayload::SimpleAction(action)) if matches!(action.action, 0 | 1) => {
                if let Some(PbSimpleActionParams::FeatureFlag(flags)) = action.params {
                    self.supported = flags.capture_setting >= 1;
                }
            }
            Some(PbPayload::RpcResponse(bytes)) => {
                if self.settings.is_some()
                    && let Some(code) = settings::response(&bytes, self.base)
                    && let Some(tx) = self.settings.take()
                {
                    let _ = tx.send(code);
                }
                if self.registering
                    && let Ok(reply) = Reply::decode(bytes.as_slice())
                    && reply.header.is_some_and(|h| h.id == self.base + RPC_ID)
                    && let Some(result) = reply.result
                {
                    self.result = Some(result.code);
                    self.registering = false;
                }
            }
            _ => {}
        }
    }
}

pub(crate) struct Warmup {
    text: Arc<RTCDataChannel>,
    state: Arc<Mutex<Negotiated>>,
    packets: Arc<AtomicU64>,
    stats: Arc<statistics::Stats>,
    active: Mutex<Option<(i32, Instant)>>,
    timing: super::rtcp_timing::RtcpTiming,
    stop_guard: Arc<Mutex<Option<Instant>>>,
}
impl Warmup {
    pub fn install(
        pc: &RTCPeerConnection,
        text: Arc<RTCDataChannel>,
        streamer: Arc<RTCDataChannel>,
        timing: super::rtcp_timing::RtcpTiming,
        cancel: CancellationToken,
    ) -> Self {
        let state = Arc::new(Mutex::new(Negotiated::default()));

        let packets = Arc::new(AtomicU64::new(0));
        let counter = packets.clone();
        let stop_guard = Arc::new(Mutex::new(None));
        let guard = stop_guard.clone();
        let stats = Arc::new(statistics::Stats::default());
        stats.install(streamer, cancel.clone());
        timing.monitor(cancel.clone());
        let monitor = timing.clone();
        let incoming = stats.clone();
        pc.on_track(Box::new(move |track, receiver,_| {
            let video=track.kind()==RTPCodecType::Video;
            let index=track.id().strip_prefix("video_").and_then(|v|v.parse::<i32>().ok()).filter(|v|(0..5).contains(v));
            if video {timing.select_video(track.ssrc());tracing::debug!(?index,codec=%track.codec().capability.mime_type,"screen RTP track");}
            let feedback=timing.clone();
            let metrics=incoming.clone();
            let count=counter.clone();
            let stopped=guard.clone();
            let end=cancel.clone();
            let rtcp_end=end.clone();
            tokio::spawn(async move {
                tokio::select!{ _=rtcp_end.cancelled()=>{}, _=async {while receiver.read_rtcp().await.is_ok() {}}=>{} }
            });
            tokio::spawn(async move {
                let mut buf=[0u8;2048];
                loop {
                    tokio::select! {
                        _=end.cancelled()=>break,
                        result=track.read(&mut buf)=>{
                            let Ok((packet,_))=result else{break;};
                            feedback.record_rtp(video,packet.payload.len());
                            if video {
                                if let Some(i)=index {
                                    let h=&packet.header;
                                    // UU primary payload IDs from rtc/negotiation.rs. RED can wrap FEC.
                                    let primary=matches!(h.payload_type,96|98|104|106) || (h.payload_type==100 && packet.payload.first().is_some_and(|pt|matches!(*pt,96|98|104|106)));
                                    metrics.record(i,h.ssrc,h.sequence_number,primary,packet.payload.len());
                                }
                                if count.fetch_add(1,Ordering::Relaxed)==0 {tracing::info!("screen warmup: first video RTP discarded");}
                                if stopped.lock().unwrap().is_some_and(|at|Instant::now()>=at) {
                                    tracing::warn!("screen warmup: video continued after stop; closing peer");
                                    end.cancel();
                                    break;
                                }
                            }
                        }
                    }
                }
            });
            Box::pin(async {})
        }));
        Self {
            text,
            state,
            packets,
            stats,
            active: Mutex::new(None),
            timing: monitor,
            stop_guard,
        }
    }
    pub fn observe(&self, data: &[u8]) {
        self.state.lock().unwrap().observe(data);
    }
    pub fn capability(&self, has_display: bool) {
        self.state.lock().unwrap().no_display = !has_display;
    }
    pub fn no_display(&self) -> bool {
        self.state.lock().unwrap().no_display()
    }
    pub fn answer(&self, answer: &RTCSessionDescription) {
        let Ok(desc) = answer.unmarshal() else { return };
        let mut ids = Vec::new();
        let mut codec = None;
        for media in desc.media_descriptions {
            if media.media_name.media != "video" || media.media_name.port.value == 0 {
                continue;
            }
            for attr in media.attributes {
                if attr.key == "rtpmap"
                    && let Some(name) = attr
                        .value
                        .as_deref()
                        .and_then(|v| v.split_ascii_whitespace().nth(1))
                        .and_then(|v| v.split('/').next())
                {
                    if name.eq_ignore_ascii_case("H265") {
                        codec = Some(2);
                    } else if name.eq_ignore_ascii_case("H264") && codec.is_none() {
                        codec = Some(1);
                    }
                }
                let Some(value) = attr.value else { continue };
                let mut fields = value.split_ascii_whitespace();
                let id = match attr.key.as_str() {
                    "msid" => fields.nth(1),
                    "ssrc" if fields.nth(1).is_some_and(|v| v.starts_with("msid:")) => {
                        fields.next()
                    }
                    _ => None,
                };
                if let Some(index) = id
                    .and_then(|v| v.strip_prefix("video_"))
                    .and_then(|v| v.parse::<i32>().ok())
                    .filter(|v| (0..5).contains(v))
                {
                    ids.push(index);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        let mut state = self.state.lock().unwrap();
        state.tracks = ids;
        state.codec = codec;
    }
    async fn send(&self, data: Vec<u8>) -> Result<()> {
        timeout(
            Duration::from_secs(2),
            self.text.send_text_bytes(&data.into()),
        )
        .await
        .context("TEXT 发送超时")??;
        Ok(())
    }
    pub async fn start(&self, limits: Option<(i32, i32)>) -> Result<()> {
        ensure!(!self.is_active(), "屏幕采集已启动");
        let ready = timeout(Duration::from_secs(3), async {
            loop {
                {
                    let mut state = self.state.lock().unwrap();
                    if state.no_display() {
                        break None;
                    }
                    if let Some(screen) = state.selection()
                        && state.supported
                        && !state.tracks.is_empty()
                        && self.text.ready_state() == RTCDataChannelState::Open
                    {
                        state.base += 4;
                        state.result = None;
                        state.registering = true;
                        break Some((screen, state.tracks.clone(), state.base));
                    }
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        let Ok(Some((screen, ids, base))) = ready else {
            tracing::debug!("screen warmup skipped: no confirmed live display or media support");
            return Ok(());
        };
        // A host can start RTP before the explicit start action. Cover registration,
        // settings timeouts and cancellation with the same bounded stop request.
        *self.active.lock().unwrap() = Some((screen, Instant::now() + WINDOW));
        self.send(registration(ids.clone(), base)).await?;
        let code = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(code) = self.state.lock().unwrap().result {
                    break code;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("视频轨道注册未确认")?;
        ensure!(code == 0, "视频轨道注册被拒绝 ({code})");
        ensure!(
            self.state.lock().unwrap().selection() == Some(screen),
            "显示器已改变"
        );
        if let Err(error) = self.configure(limits, base).await {
            self.state.lock().unwrap().settings.take();
            tracing::warn!(%error,"CaptureSetting unconfirmed; continuing with remote settings");
        }
        {
            let state = self.state.lock().unwrap();
            ensure!(
                state.supported && state.selection() == Some(screen) && state.tracks == ids,
                "显示器已改变"
            );
        }
        self.send(capture(screen, true, base)).await?;
        self.stats.enable(true);
        tracing::info!("screen warmup: start submitted, discard only");
        Ok(())
    }
    pub fn is_active(&self) -> bool {
        self.active.lock().unwrap().is_some()
    }
    pub fn diagnostics(&self) -> Vec<String> {
        self.timing.diagnostics()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.active.lock().unwrap().map(|(_, deadline)| deadline)
    }
    pub fn status(&self) -> String {
        let Some((_, deadline)) = *self.active.lock().unwrap() else {
            return String::new();
        };
        let seconds = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f32()
            .ceil() as u32;
        let phase = if self.packets.load(Ordering::Relaxed) > 0 {
            "丢弃中"
        } else {
            "等待视频"
        };
        format!("屏幕预热 {phase} {seconds}s ")
    }
    pub async fn stop(&self) -> Result<()> {
        let active = *self.active.lock().unwrap();
        if let Some((id, _)) = active {
            self.stats.enable(false);
            let base = self.state.lock().unwrap().base;
            self.send(capture(id, false, base)).await?;
            *self.active.lock().unwrap() = None;
            tracing::info!(
                packets = self.packets.load(Ordering::Relaxed),
                "screen warmup: stop submitted"
            );
            *self.stop_guard.lock().unwrap() = Some(Instant::now() + Duration::from_secs(3));
        }
        Ok(())
    }
}

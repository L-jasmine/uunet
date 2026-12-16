//! UserEntitlementSync wire and retries adapted from OpenUUYC 02f608b5
//! features/stream_control/{wire,entitlements}. Only signed NRD snapshots.
use crate::{
    backend::nrd::{NrdClient, entitlements::VerifiedRights},
    network::Handle,
    pb::{PbControlMessage, PbPayload},
};
use anyhow::{Context, Result, ensure};
use prost::Message;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
};
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};

#[derive(Clone, PartialEq, Message)]
struct Header {
    #[prost(int64, tag = "1")]
    id: i64,
}
#[derive(Clone, PartialEq, Message)]
struct Snapshot {
    #[prost(string, tag = "1")]
    data: String,
    #[prost(int64, tag = "2")]
    time: i64,
}
#[derive(Clone, PartialEq, Message)]
struct Request {
    #[prost(message, optional, tag = "1")]
    header: Option<Header>,
    #[prost(message, optional, tag = "30")]
    snapshot: Option<Snapshot>,
}
#[derive(Clone, PartialEq, Message)]
struct Ack {
    #[prost(int32, tag = "1")]
    code: i32,
}
#[derive(Clone, PartialEq, Message)]
struct Response {
    #[prost(message, optional, tag = "1")]
    header: Option<Header>,
    #[prost(message, optional, tag = "27")]
    ack: Option<Ack>,
}
fn encode(id: i64, data: String, time: i64) -> Vec<u8> {
    let rpc = Request {
        header: Some(Header { id }),
        snapshot: Some(Snapshot { data, time }),
    };
    PbControlMessage {
        seq: id,
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64,
        payload: Some(PbPayload::RpcRequest(rpc.encode_to_vec())),
    }
    .encode_to_vec()
}

// OpenUUYC account/official_features.json. Unknown versions are not evidence of support.
pub(crate) fn supported(platform: i32, version: &str) -> bool {
    let min = match platform {
        1 => 47,
        4 => 46,
        _ => return false,
    };
    let mut parts = version.trim().trim_start_matches(['v', 'V']).split('.');
    let mut next = || parts.next()?.parse::<u32>().ok();
    matches!((next(),next(),next()),(Some(a),Some(b),Some(c)) if (a,b,c)>=(4,min,0))
}

#[derive(Default)]
pub(crate) struct Pending(Mutex<Option<(i64, oneshot::Sender<i32>)>>);
impl Pending {
    fn register(&self, id: i64) -> oneshot::Receiver<i32> {
        let (tx, rx) = oneshot::channel();
        *self.0.lock().unwrap() = Some((id, tx));
        rx
    }
    pub fn observe(&self, bytes: &[u8]) {
        if self.0.lock().unwrap().is_none() {
            return;
        }
        let Ok(message) = PbControlMessage::decode(bytes) else {
            return;
        };
        let Some(PbPayload::RpcResponse(raw)) = message.payload else {
            return;
        };
        let Ok(Response {
            header: Some(header),
            ack: Some(ack),
        }) = Response::decode(raw.as_slice())
        else {
            return;
        };
        let mut pending = self.0.lock().unwrap();
        if pending.as_ref().is_some_and(|(id, _)| *id == header.id)
            && let Some((_, tx)) = pending.take()
        {
            let _ = tx.send(ack.code);
        }
    }
}

#[derive(Clone)]
pub(crate) struct SyncClient {
    pub text: Arc<RTCDataChannel>,
    pub pending: Arc<Pending>,
}
impl SyncClient {
    async fn attempt(&self, id: i64, rights: &VerifiedRights) -> Result<()> {
        while self.text.ready_state() != RTCDataChannelState::Open {
            sleep(Duration::from_millis(50)).await;
        }
        let (data, time) = rights.wire()?;
        let bytes = encode(id, data, time.try_into()?);
        let reply = self.pending.register(id);
        self.text
            .send_text_bytes(&bytes.into())
            .await
            .context("TEXT 发送失败")?;
        tracing::debug!(request_id = id, "entitlement synchronization sent");
        let code = reply.await?;
        ensure!(code == 0, "对端拒绝权益同步 ({code})");
        tracing::info!(request_id = id, "entitlement synchronization acknowledged");
        Ok(())
    }
    pub async fn run(
        self,
        client: NrdClient,
        mut rights: Option<Arc<VerifiedRights>>,
        handle: Handle,
        mut first: Option<oneshot::Sender<()>>,
        supported: bool,
    ) {
        // Keep account updates separate from the screen RPC and action IDs.
        let mut id = 1i64 << 30;
        loop {
            if !supported {
                handle.sync_status("版本不支持或未知");
            } else if let Some(table) = rights.as_ref().filter(|r| r.wire().is_ok()) {
                for delay in [0, 1, 2, 4] {
                    if delay > 0 {
                        sleep(Duration::from_secs(delay)).await;
                    }
                    handle.sync_status("等待确认");
                    let result = timeout(Duration::from_secs(5), self.attempt(id, table))
                        .await
                        .context("TEXT 或权益确认超时")
                        .and_then(|r| r);
                    self.pending.0.lock().unwrap().take();
                    id += 1;
                    match result {
                        Ok(()) => {
                            handle.sync_status("已确认");
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(%error,"entitlement synchronization failed");
                            handle.sync_status(if delay == 4 { "未确认" } else { "重试中" });
                        }
                    }
                }
            } else {
                handle.sync_status("无有效验签数据");
            }
            if let Some(tx) = first.take() {
                let _ = tx.send(());
            }
            let mut delay = rights
                .as_ref()
                .map_or(Duration::from_secs(30), |r| r.refresh_after());
            loop {
                sleep(delay).await;
                match client.query_rights().await {
                    Ok(table) => {
                        let table = Arc::new(table);
                        tracing::debug!(international=?table.enabled("international_connect"),relay=?table.enabled("relay_connection"),"mapping rights refreshed and verified");
                        handle.update_rights(table.clone());
                        rights = Some(table);
                        break;
                    }
                    Err(_) => {
                        tracing::warn!(
                            "mapping rights refresh failed; no unverified snapshot sent"
                        );
                        if rights.as_ref().is_none_or(|r| r.wire().is_err()) {
                            handle.sync_status("权益失效，等待刷新");
                        }
                        delay = Duration::from_secs(30);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_gates() {
        assert!(supported(4, "4.46.0.100"));
        assert!(!supported(1, "4.46.9"));
        assert!(supported(1, "V4.47.0"));
        assert!(!supported(4, ""));
        assert!(!supported(2, "5.0.0"));
    }
    #[test]
    fn wire_tags_and_clock() {
        let message = PbControlMessage::decode(encode(4, "{}".into(), 123).as_slice()).unwrap();
        let Some(PbPayload::RpcRequest(bytes)) = message.payload else {
            panic!()
        };
        assert_eq!(bytes, [10, 2, 8, 4, 242, 1, 6, 10, 2, 123, 125, 16, 123]);
    }
    #[test]
    fn only_matching_entitlement_reply_completes_request() {
        let pending = Pending::default();
        let mut rx = pending.register(4);
        let reply = |raw: Vec<u8>| {
            PbControlMessage {
                payload: Some(PbPayload::RpcResponse(raw)),
                ..Default::default()
            }
            .encode_to_vec()
        };
        pending.observe(&reply(vec![10, 2, 8, 3, 218, 1, 0]));
        pending.observe(&reply(vec![10, 2, 8, 4, 90, 0]));
        assert!(rx.try_recv().is_err());
        pending.observe(&reply(vec![10, 2, 8, 4, 218, 1, 2, 8, 7]));
        assert_eq!(rx.try_recv().unwrap(), 7);
        let mut rx = pending.register(5);
        pending.observe(&reply(vec![10, 2, 8, 5, 218, 1, 0]));
        assert_eq!(rx.try_recv().unwrap(), 0);
    }
}

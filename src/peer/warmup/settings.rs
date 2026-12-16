//! CaptureSetting subset from OpenUUYC 02f608b5 features/stream_control/{wire,settings}.
use super::*;

const ID: i64 = 2;
#[derive(Clone, PartialEq, Message)]
struct Request {
    #[prost(message, optional, tag = "1")]
    header: Option<Header>,
    #[prost(message, optional, tag = "2")]
    settings: Option<Settings>,
}
#[derive(Clone, PartialEq, Message)]
struct Settings {
    #[prost(int32, tag = "1")]
    fps: i32,
    #[prost(int32, tag = "2")]
    quality: i32,
    #[prost(bool, tag = "3")]
    cursor: bool,
    #[prost(int32, tag = "4")]
    screen: i32,
    #[prost(int32, tag = "5")]
    width: i32,
    #[prost(int32, tag = "6")]
    height: i32,
    #[prost(int32, tag = "7")]
    chroma: i32,
    #[prost(int32, tag = "10")]
    resolution_type: i32,
    #[prost(int32, tag = "12")]
    auto_quality: i32,
    #[prost(int32, tag = "13")]
    codec: i32,
    #[prost(int32, tag = "14")]
    max_width: i32,
    #[prost(int32, tag = "15")]
    max_height: i32,
    #[prost(int32, tag = "18")]
    fps_count: i32,
}
#[derive(Clone, PartialEq, Message)]
struct Response {
    #[prost(message, optional, tag = "1")]
    header: Option<Header>,
    #[prost(message, optional, tag = "2")]
    result: Option<Outcome>,
}
#[derive(Clone, PartialEq, Message)]
struct Outcome {
    #[prost(message, repeated, tag = "1")]
    errors: Vec<Issue>,
}
#[derive(Clone, PartialEq, Message)]
struct Issue {
    #[prost(int32, tag = "1")]
    code: i32,
}

fn encode(rate: i32, tier: i32, codec: i32, base: i64) -> Result<Vec<u8>> {
    let fps = match rate {
        30 => 1,
        60 => 2,
        90 => 3,
        144 => 4,
        _ => anyhow::bail!("未知帧率"),
    };
    ensure!(
        (2..=4).contains(&tier) && matches!(codec, 1 | 2),
        "不支持的串流参数"
    );
    // Existing tracks only. Negative physical dimensions and omitted DPI leave
    // the remote desktop mode alone. No custom bitrate, HDR or decoder claims.
    let settings = Settings {
        fps,
        quality: 5,
        cursor: true,
        screen: -2,
        width: -1,
        height: -1,
        chroma: 1,
        resolution_type: 1,
        auto_quality: tier,
        codec,
        max_width: 3840,
        max_height: 2160,
        fps_count: rate,
    };
    let rpc = Request {
        header: Some(Header { id: base + ID }),
        settings: Some(settings),
    };
    Ok(PbControlMessage {
        seq: base + ID,
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64,
        payload: Some(PbPayload::RpcRequest(rpc.encode_to_vec())),
    }
    .encode_to_vec())
}

pub(super) fn response(bytes: &[u8], base: i64) -> Option<i32> {
    let reply = Response::decode(bytes).ok()?;
    if reply.header?.id != base + ID {
        return None;
    }
    Some(
        reply
            .result?
            .errors
            .into_iter()
            .map(|e| e.code)
            .find(|&c| c != 0)
            .unwrap_or(0),
    )
}

impl Warmup {
    pub(super) async fn configure(&self, limits: Option<(i32, i32)>, base: i64) -> Result<()> {
        let (rate, tier) = limits.context("无可验证的帧率或画质范围")?;
        let codec = self
            .state
            .lock()
            .unwrap()
            .codec
            .context("未协商 H264/H265")?;
        let data = encode(rate, tier, codec, base)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().settings = Some(tx);
        self.send(data).await?;
        tracing::info!(rate, tier, codec, "CaptureSetting sent");
        let code = timeout(Duration::from_secs(3), rx)
            .await
            .context("CaptureSetting 确认超时")??;
        ensure!(code == 0, "CaptureSetting 返回非零状态 ({code})");
        tracing::info!("CaptureSetting acknowledged");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settings_leave_monitor_unchanged() {
        let Some(PbPayload::RpcRequest(raw)) =
            PbControlMessage::decode(encode(144, 4, 2, 0).unwrap().as_slice())
                .unwrap()
                .payload
        else {
            panic!()
        };
        let s = Request::decode(raw.as_slice()).unwrap().settings.unwrap();
        assert_eq!((s.screen, s.width, s.height), (-2, -1, -1));
        assert_eq!(
            (s.fps, s.fps_count, s.quality, s.auto_quality, s.codec),
            (4, 144, 5, 4, 2)
        );
        assert!(encode(120, 4, 2, 0).is_err());
    }
    #[test]
    fn only_accept_matching_setting_reply() {
        assert_eq!(response(&[10, 2, 8, 2, 18, 0], 0), Some(0));
        assert_eq!(response(&[10, 2, 8, 2, 18, 4, 10, 2, 8, 7], 0), Some(7));
        assert_eq!(response(&[10, 2, 8, 2, 18, 0], 4), None);
        assert_eq!(response(&[10, 2, 8, 2, 90, 0], 0), None);
    }
}

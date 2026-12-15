//! Same-poll receive pipeline observations. No payloads, headers or addresses.
use crate::peer::controller::ControllerPeer;
use std::time::{Duration, Instant};
use webrtc::{mux::MuxSample, sctp::association::TransportDiagnostics};

#[derive(Default)]
pub(super) struct Layers {
    since: Option<Instant>,
    previous: Option<(u64, u64, u64)>,
    last_log: Option<Instant>,
    active_until: Option<Instant>,
    unmatched: [u64; 4],
}

fn age(value: Option<u64>) -> String {
    value.map_or_else(|| "--".into(), |ms| ms.to_string())
}
fn row(label: &str, s: MuxSample, seconds: f64) -> String {
    format!(
        "{label:<6} {:>8.1} KiB/s  {:>5} 包  间隔 {:>5}ms  距今 {}ms",
        s.bytes as f64 / seconds / 1024.0,
        s.packets,
        s.gap_ms,
        age(s.age_ms)
    )
}

impl Layers {
    // Discard the interval spanning two acknowledgement policies.
    pub(super) fn reset_interval(&mut self) {
        self.previous = None;
        self.last_log = None;
    }
    pub async fn sample(
        &mut self,
        peer: &ControllerPeer,
        d: &TransportDiagnostics,
        changed: bool,
    ) -> Vec<String> {
        let ice = peer
            .dtls()
            .ice_transport()
            .take_mux_sample()
            .await
            .unwrap_or_default();
        let plain = peer.sctp().take_mux_sample().await.unwrap_or_default();
        let rx = peer.transport().take_receive_stats();
        let now = Instant::now();
        let elapsed = self.since.replace(now).map(|t| now.duration_since(t));
        let counters = (d.data_payload_bytes, d.received_data, d.sent_sacks);
        let previous = self.previous.replace(counters);
        for (sum, n) in self.unmatched.iter_mut().zip([
            ice.unmatched_c0_cf,
            plain.unmatched_c0_cf,
            ice.unmatched_pck2,
            plain.unmatched_pck2,
        ]) {
            *sum += n;
        }
        if ice.unmatched + plain.unmatched + ice.dropped + plain.dropped > 0 {
            tracing::info!(
                ice_unmatched = ice.unmatched,
                ice_c0_cf = ice.unmatched_c0_cf,
                ice_pck2 = ice.unmatched_pck2,
                ice_drops = ice.dropped,
                dtls_unmatched = plain.unmatched,
                dtls_c0_cf = plain.unmatched_c0_cf,
                dtls_pck2 = plain.unmatched_pck2,
                dtls_drops = plain.dropped,
                "mapping mux"
            );
        }
        // Drain the setup / transition interval rather than charging it to the new path.
        let (Some(elapsed), Some((bytes, data, sacks))) = (elapsed, previous) else {
            return vec!["采样中…".into()];
        };
        if changed {
            self.last_log = None;
            return vec!["线路变化，重新采样…".into()];
        }
        let seconds = elapsed.as_secs_f64().max(0.001);
        let payload = d.data_payload_bytes.saturating_sub(bytes);
        let chunks = d.received_data.saturating_sub(data);
        let sent = d.sent_sacks.saturating_sub(sacks);
        let file = rx.file;
        let frame = rx.payload;
        if payload > 4096 || frame.bytes > 0 {
            self.active_until = Some(now + Duration::from_secs(5));
        }
        if self.active_until.is_some_and(|t| now < t)
            || self
                .last_log
                .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(10))
        {
            tracing::info!(ack=%d.ack_mode,elapsed_ms=elapsed.as_millis() as u64,ice_bytes=ice.bytes,ice_gap=ice.gap_ms,ice_age=?ice.age_ms,
                dtls_bytes=plain.bytes,dtls_gap=plain.gap_ms,dtls_age=?plain.age_ms,
                data_bytes=payload,chunks,data_gap=d.max_data_gap_ms,data_age=?d.last_data_age_ms,sacks_sent=sent,
                reassembly=?d.reassembly, file_bytes=file.bytes,file_count=file.count,file_gap=file.gap_ms,file_age=?file.age_ms,file_sizes=?file.sizes,
                frame_bytes=frame.bytes,frame_count=frame.count,frame_gap=frame.gap_ms,frame_age=?frame.age_ms,frame_sizes=?frame.sizes,"mapping layers");
            self.last_log = Some(now);
        }
        let queue = d.reassembly.map_or_else(
            || "重组队列忙，未采样".into(),
            |(total, waiting)| format!("重组队列 {total} B  其中暂不可读 {waiting} B"),
        );
        let [ic, dc, ik, dk] = self.unmatched;
        vec![
            row("ICE", ice, seconds),
            row("DTLS", plain, seconds),
            format!(
                "DATA   {:>8.1} KiB/s  {chunks:>5} 块  间隔 {:>5}ms  距今 {}ms",
                payload as f64 / seconds / 1024.0,
                d.max_data_gap_ms,
                age(d.last_data_age_ms)
            ),
            format!(
                "FILE   {:>8.1} KiB/s  {:>5} 条  间隔 {:>5}ms  距今 {}ms",
                file.bytes as f64 / seconds / 1024.0,
                file.count,
                file.gap_ms,
                age(file.age_ms)
            ),
            format!(
                "映射   {:>8.1} KiB/s  {:>5} 帧  间隔 {:>5}ms  距今 {}ms",
                frame.bytes as f64 / seconds / 1024.0,
                frame.count,
                frame.gap_ms,
                age(frame.age_ms)
            ),
            format!("{queue}  发出 SACK {sent}"),
            "大小分布：≤4K / <64K / =64K / 64K+1~128B / 更大".into(),
            format!("FILE {:?}  映射 {:?}", file.sizes, frame.sizes),
            format!("未匹配累计 ICE/解密后：192–207 {ic}/{dc}  PCK2 {ik}/{dk}"),
            format!(
                "缓冲丢弃 ICE/解密后：{}/{}  采样 {:.1}s（间隔含空闲）",
                ice.dropped, plain.dropped, seconds
            ),
        ]
    }
}

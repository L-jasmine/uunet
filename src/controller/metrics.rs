//! TCP payload throughput, not SCTP/IP traffic or probe bytes. Never log endpoints.
use crate::forward::RuleStatus;
use std::time::{Duration, Instant};
use webrtc::ice_transport::RTCIceTransport;

pub(super) struct Metrics {
    since: Instant,
    last_log: Instant,
    route: String,
    window_up: u64,
    window_down: u64,
    pub line: String,
}

impl Metrics {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            since: now,
            last_log: now,
            route: String::new(),
            window_up: 0,
            window_down: 0,
            line: String::new(),
        }
    }

    pub async fn sample<'a>(
        &mut self,
        ice: &RTCIceTransport,
        stats: impl Iterator<Item = &'a std::sync::Arc<std::sync::Mutex<RuleStatus>>>,
    ) {
        let elapsed = self.since.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        self.since = Instant::now();
        let mut up = 0;
        let mut down = 0;
        for status in stats {
            let mut s = super::lock_status(status);
            up += s.sent.saturating_sub(s.total_sent);
            down += s.received.saturating_sub(s.total_received);
            s.total_sent = s.sent;
            s.total_received = s.received;
        }
        self.window_up += up;
        self.window_down += down;
        let route = match ice.get_selected_candidate_pair().await {
            Some(pair) => {
                let family = match pair.local.address.parse::<std::net::IpAddr>() {
                    Ok(ip) if ip.is_ipv6() => "IPv6",
                    Ok(_) => "IPv4",
                    _ => "IP",
                };
                format!(
                    "{} {family} {}/{}",
                    crate::network::protocol(&pair),
                    pair.local.typ,
                    pair.remote.typ
                )
            }
            None => "未选路".into(),
        };
        let rtt = ice
            .selected_pair_rtt()
            .await
            .map(|v| format!("{}ms", v.as_millis()))
            .unwrap_or_else(|| "--ms".into());
        if route != self.route || self.last_log.elapsed() >= Duration::from_secs(10) {
            let seconds = self.last_log.elapsed().as_secs_f64();
            tracing::info!(%route, %rtt, up_bytes = self.window_up, down_bytes = self.window_down,
                up_kib_s = self.window_up as f64 / seconds / 1024.0,
                down_kib_s = self.window_down as f64 / seconds / 1024.0, "mapping sample");
            self.window_up = 0;
            self.window_down = 0;
            self.last_log = Instant::now();
        }
        self.line = format!(
            "{rtt} {route}\n下载 {}   上传 {}",
            speed(down, elapsed),
            speed(up, elapsed)
        );
        self.route = route;
    }
}

fn speed(bytes: u64, elapsed: Duration) -> String {
    let rate = bytes as f64 / elapsed.as_secs_f64();
    if rate < 1024.0 {
        format!("{rate:.0} B/s")
    } else if rate < 1048576.0 {
        format!("{:.1} KiB/s", rate / 1024.0)
    } else {
        format!("{:.2} MiB/s", rate / 1048576.0)
    }
}

#[test]
fn displays_small_and_large_payload_rates() {
    let interval = Duration::from_secs(2);
    assert_eq!(speed(100, interval), "50 B/s");
    assert_eq!(speed(120 * 1024, interval), "60.0 KiB/s");
    assert_eq!(speed(3 * 1024 * 1024, interval), "1.50 MiB/s");
}

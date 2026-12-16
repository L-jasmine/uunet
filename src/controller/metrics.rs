//! TCP payload throughput, not SCTP/IP traffic or probe bytes. Never log endpoints.
use crate::{forward::RuleStatus, network::Handle};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use webrtc::ice_transport::RTCIceTransport;

#[derive(Default)]
struct Latency {
    idle: VecDeque<u64>,
    previous: Option<u64>,
    jitter: Option<f64>,
}

impl Latency {
    // ICE RTT samples are not RTP packets. Report smoothed absolute differences,
    // not an RTP jitter estimate. Require two consecutive idle intervals.
    fn observe(&mut self, rtt: Option<u64>, idle: bool) -> String {
        let Some(ms) = rtt else {
            self.previous = None;
            return "RTT 暂无样本".into();
        };
        if let Some(previous) = self.previous.replace(ms) {
            let delta = ms.abs_diff(previous) as f64;
            self.jitter = Some(self.jitter.map_or(delta, |j| j + (delta - j) / 8.0));
        }
        if idle {
            if self.idle.len() == 30 {
                self.idle.pop_front();
            }
            self.idle.push_back(ms);
        }
        let base = self.idle.iter().min().map_or_else(
            || "空闲 --".into(),
            |&base| format!("空闲 {base}ms  差值 {:+}ms", ms as i128 - base as i128),
        );
        let jitter = self
            .jitter
            .map_or_else(|| "--".into(), |v| format!("{v:.0}ms"));
        format!("{base}  抖动 {jitter}")
    }
}

#[derive(Default)]
struct Rate {
    bytes: u64,
    peak: f64,
}
impl Rate {
    fn record(&mut self, bytes: u64, elapsed: Duration) -> f64 {
        self.bytes += bytes;
        let current = bytes as f64 / elapsed.as_secs_f64();
        self.peak = self.peak.max(current);
        current
    }
    fn summary(&self, seconds: f64) -> String {
        format!(
            "{}/{}",
            speed(self.bytes as f64 / seconds),
            speed(self.peak)
        )
    }
}

pub(super) struct Metrics {
    started: Instant,
    since: Instant,
    last_log: Instant,
    route: String,
    generation: Option<u32>,
    ack: webrtc::sctp::association::AckMode,
    latency: Latency,
    was_idle: bool,
    upload: Rate,
    download: Rate,
    window_up: u64,
    window_down: u64,
    window_peak: f64,
    window_connections: usize,
    max_write: Duration,
    pub line: String,
}
impl Metrics {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            since: now,
            last_log: now,
            route: String::new(),
            generation: None,
            ack: Default::default(),
            latency: Latency::default(),
            was_idle: false,
            upload: Rate::default(),
            download: Rate::default(),
            window_up: 0,
            window_down: 0,
            window_peak: 0.0,
            window_connections: 0,
            max_write: Duration::ZERO,
            line: String::new(),
        }
    }

    pub async fn sample<'a>(
        &mut self,
        ice: &RTCIceTransport,
        handle: &Handle,
        stats: impl Iterator<Item = &'a std::sync::Arc<std::sync::Mutex<RuleStatus>>>,
    ) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.since);
        if elapsed < Duration::from_secs(1) {
            return;
        }
        self.since = now;
        let (mut up, mut down) = (0, 0);
        let mut write = Duration::ZERO;
        let mut connections = 0;
        let mut pending = 0;
        for status in stats {
            let mut s = super::lock_status(status);
            connections += s.connections;
            up += s.sent.saturating_sub(s.total_sent);
            down += s.received.saturating_sub(s.total_received);
            s.total_sent = s.sent;
            s.total_received = s.received;
            write = write.max(std::mem::take(&mut s.slowest_write));
            pending += s.writing.len();
            if let Some(oldest) = s.writing.values().min() {
                write = write.max(oldest.elapsed());
            }
        }
        self.max_write = self.max_write.max(write);
        self.window_up += up;
        self.window_down += down;
        let pair = ice.get_selected_candidate_pair().await;
        let generation = pair.as_ref().map(|p| p.local.generation);
        let (route, key) = if let Some(p) = &pair {
            let family = match p.local.address.parse::<std::net::IpAddr>() {
                Ok(ip) if ip.is_ipv6() => "IPv6",
                Ok(_) => "IPv4",
                _ => "IP",
            };
            let label = format!(
                "{} {family} {}/{}",
                crate::network::protocol(p),
                p.local.typ,
                p.remote.typ
            );
            let key = format!("{} {} {}", label, p.local.stats_id, p.remote.stats_id);
            (label, key)
        } else {
            ("未选路".into(), String::new())
        };
        let changed = key != self.route || generation != self.generation;
        if changed {
            self.latency = Latency::default();
            self.was_idle = false;
            self.route = key;
            self.generation = generation;
        }
        let ms = ice.selected_pair_rtt().await.map(|d| d.as_millis() as u64);
        let idle = up == 0 && down == 0 && pending == 0 && pair.is_some();
        let quality = self.latency.observe(ms, idle && self.was_idle);
        self.was_idle = idle;
        let rtt = ms.map_or_else(|| "--ms".into(), |v| format!("{v}ms"));
        let upload = self.upload.record(up, elapsed);
        let download = self.download.record(down, elapsed);
        self.window_connections = self.window_connections.max(connections);
        self.window_peak = self.window_peak.max(download);
        let seconds = now.duration_since(self.started).as_secs_f64();
        let rates = format!(
            "会话均值/峰值  ↓{}  ↑{}",
            self.download.summary(seconds),
            self.upload.summary(seconds)
        );
        let ack = handle.set_metrics(
            format!(
                "{quality}  本地写入最长 {}ms  等待 {pending}",
                write.as_millis()
            ),
            rates.clone(),
        );
        let ack_transition = ack != self.ack;
        self.ack = ack;
        if changed || ack_transition || now.duration_since(self.last_log) >= Duration::from_secs(10)
        {
            let interval = now.duration_since(self.last_log).as_secs_f64();
            tracing::debug!(%route,%rtt,%quality,%rates,%ack,ack_transition,write_max_ms=self.max_write.as_millis() as u64,pending,
                up_bytes=self.window_up,down_bytes=self.window_down,
                sampled_connections_max=self.window_connections,peak_down_kib_s=self.window_peak/1024.0,
                up_kib_s=self.window_up as f64/interval/1024.0,down_kib_s=self.window_down as f64/interval/1024.0,"mapping sample");
            self.last_log = now;
            self.window_up = 0;
            self.window_down = 0;
            self.window_peak = 0.0;
            self.window_connections = 0;
            self.max_write = Duration::ZERO;
        }
        self.line = format!(
            "{rtt} {route}\n下载 {}   上传 {}",
            speed(download),
            speed(upload)
        );
    }
}

fn speed(rate: f64) -> String {
    if rate < 1024.0 {
        format!("{rate:.0} B/s")
    } else if rate < 1048576.0 {
        format!("{:.1} KiB/s", rate / 1024.0)
    } else {
        format!("{:.2} MiB/s", rate / 1048576.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn displays_small_and_large_payload_rates() {
        let mut rate = Rate::default();
        let interval = Duration::from_secs(2);
        assert_eq!(speed(rate.record(100, interval)), "50 B/s");
        assert_eq!(speed(rate.record(120 * 1024, interval)), "60.0 KiB/s");
        assert_eq!(speed(rate.record(3 * 1024 * 1024, interval)), "1.50 MiB/s");
        rate.record(0, interval);
        assert_eq!(rate.summary(8.0), "399.0 KiB/s/1.50 MiB/s");
    }
    #[test]
    fn busy_samples_do_not_change_idle_baseline() {
        let mut l = Latency::default();
        assert!(l.observe(Some(100), false).contains("空闲 --"));
        l.observe(Some(70), true);
        let line = l.observe(Some(420), false);
        assert!(line.contains("+350ms"));
        assert!(line.contains("抖动 70ms"));
        for _ in 0..30 {
            l.observe(Some(90), true);
        }
        assert!(l.observe(Some(100), false).contains("+10ms"));
    }
}

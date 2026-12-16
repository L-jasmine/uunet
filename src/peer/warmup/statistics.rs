//! STREAMER event shape adapted from OpenUUYC 02f608b5 transport/rtc/statistics.rs.
//! No decoded/rendered frames. Never infer complete frames from RTP markers.
use super::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

const PERIOD: Duration = Duration::from_secs(30);
#[derive(Default)]
struct Sequence {
    last: Option<u16>,
    seen: u128,
    missing: u128,
    lost: u64,
}
impl Sequence {
    // Defer loss until a gap leaves the 128-packet reorder window.
    fn accept(&mut self, seq: u16) -> bool {
        let Some(last) = self.last else {
            self.last = Some(seq);
            self.seen = 1;
            return true;
        };
        let delta = seq.wrapping_sub(last) as i16;
        if delta <= 0 {
            let Some(bit) = 1u128.checked_shl(delta.unsigned_abs() as u32) else {
                return false;
            };
            if self.seen & bit != 0 {
                return false;
            }
            self.seen |= bit;
            self.missing &= !bit;
        } else {
            let shift = delta as u32;
            let old = self.missing;
            self.missing = old.checked_shl(shift).unwrap_or(0);
            self.lost += u64::from(old.count_ones() - self.missing.count_ones());
            if shift <= 3000 {
                self.lost += u64::from(shift.saturating_sub(128));
                self.missing |= 1u128.checked_shl(shift).unwrap_or(0).wrapping_sub(2);
            }
            self.seen = self.seen.checked_shl(shift).unwrap_or(0) | 1;
            self.last = Some(seq);
        }
        true
    }
}
#[derive(Default)]
struct Track {
    ssrc: u32,
    sequence: Sequence,
    previous_loss: u64,
    received: u64,
    bytes: u64,
    reported: u64,
    reported_bytes: u64,
}
#[derive(Default)]
pub(super) struct Stats {
    tracks: Mutex<BTreeMap<i32, Track>>,
    enabled: AtomicBool,
    pub sent: AtomicU64,
}
impl Stats {
    pub fn enable(&self, yes: bool) {
        self.enabled.store(yes, Ordering::Release);
    }
    pub fn record(&self, index: i32, ssrc: u32, seq: u16, primary: bool, bytes: usize) {
        if !self.enabled.load(Ordering::Acquire) || !(0..5).contains(&index) {
            return;
        }
        let mut tracks = self.tracks.lock().unwrap();
        let t = tracks.entry(index).or_default();
        if ssrc != t.ssrc {
            t.previous_loss += t.sequence.lost;
            t.sequence = Sequence::default();
            t.ssrc = ssrc;
        }
        if t.sequence.accept(seq) && primary {
            t.received += 1;
            t.bytes += bytes as u64;
        }
    }
    fn event(&self) -> Option<Value> {
        if !self.enabled.load(Ordering::Acquire) {
            return None;
        }
        let mut records = Vec::new();
        for (&index, t) in self.tracks.lock().unwrap().iter_mut() {
            if t.reported == t.received {
                continue;
            }
            let lost = t.previous_loss + t.sequence.lost;
            tracing::debug!(
                index,
                packets = t.received,
                lost,
                period_bytes = t.bytes - t.reported_bytes,
                "screen RTP statistics"
            );
            t.reported = t.received;
            t.reported_bytes = t.bytes;
            records.push(json!({"video_track_index":index,"renderer_impl":"none","decoder_impl":"none",
                "total_packets_received":t.received as u32,"total_packets_lost":lost as u32,
                "total_decoded_frames":0,"total_actual_rendered_frames":0,"total_key_frames_decoded":0,
                "avg_decode_fps":0,"avg_render_fps":0}));
        }
        (!records.is_empty())
            .then(|| json!({"connection_period_stats_event":{"media_inbounds":records}}))
    }
    pub fn install(self: &Arc<Self>, channel: Arc<RTCDataChannel>, cancel: CancellationToken) {
        let weak = Arc::downgrade(&channel);
        let stats = self.clone();
        channel.on_open(Box::new(move || {
            Box::pin(async move {
                tracing::debug!("screen STREAMER open; reporting interval 30s");
                let mut timer = tokio::time::interval_at(Instant::now() + PERIOD, PERIOD);
                timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {biased;_=cancel.cancelled()=>break,_=timer.tick()=>{}}
                    let Some(channel) = weak.upgrade() else { break };
                    if channel.ready_state() != RTCDataChannelState::Open {
                        break;
                    }
                    let Some(event) = stats.event() else {
                        if stats.enabled.load(Ordering::Acquire) {
                            tracing::debug!(
                                "STREAMER skipped: no new primary video packets on known tracks"
                            );
                        }
                        continue;
                    };
                    match timeout(Duration::from_secs(2), channel.send_text(event.to_string()))
                        .await
                    {
                        Ok(Ok(bytes)) => {
                            stats.sent.fetch_add(1, Ordering::Relaxed);
                            tracing::debug!(bytes, "sent connection_period_stats_event");
                        }
                        _ => tracing::warn!("STREAMER statistics send failed or timed out"),
                    }
                }
            })
        }));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sequence_wrap_reordering_duplicates_and_final_loss() {
        let mut s = Sequence::default();
        for n in [65534, 0, 65535, 2] {
            assert!(s.accept(n));
        }
        assert!(!s.accept(65535));
        assert_eq!(s.lost, 0);
        for n in 3..=129 {
            s.accept(n);
        }
        assert_eq!(s.lost, 1);
    }
    #[test]
    fn simulated_good_link_offline_only() {
        // 30 seconds, 300 packets/s, one missing packet, sequence wrap.
        let stats = Stats::default();
        stats.enable(true);
        for n in 0..9000u16 {
            if n != 4021 {
                stats.record(0, 42, 64000u16.wrapping_add(n), true, 1000);
            }
        }
        let event = stats.event().unwrap();
        let record = &event["connection_period_stats_event"]["media_inbounds"][0];
        assert_eq!(record["total_packets_received"], 8999);
        assert_eq!(record["total_packets_lost"], 1);
        assert_eq!(record["total_actual_rendered_frames"], 0);
        println!("offline STREAMER example: {event}");
    }
    #[test]
    fn only_report_active_real_tracks() {
        let s = Stats::default();
        s.enable(true);
        assert!(s.event().is_none());
        s.record(2, 1, 1, true, 100);
        s.record(2, 1, 1, true, 100);
        s.record(2, 1, 2, false, 30);
        let event = s.event().unwrap();
        let r = &event["connection_period_stats_event"]["media_inbounds"][0];
        assert_eq!(r["video_track_index"], 2);
        assert_eq!(r["total_packets_received"], 1);
        assert_eq!(r["total_decoded_frames"], 0);
        assert!(r.get("total_received_frames").is_none());
        assert!(s.event().is_none());
        s.record(2, 1, 3, true, 20);
        s.enable(false);
        assert!(s.event().is_none());
    }
}

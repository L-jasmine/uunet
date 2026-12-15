//! Per-mux, bounded metadata counters. Do not retain datagrams or endpoint addresses.
use std::time::Instant;

#[derive(Debug, Default, Clone, Copy)]
pub struct MuxSample {
    pub packets: u64,
    pub bytes: u64,
    pub gap_ms: u64,
    pub age_ms: Option<u64>,
    pub unmatched: u64,
    pub unmatched_c0_cf: u64,
    pub unmatched_pck2: u64,
    pub dropped: u64,
}

#[derive(Default)]
pub(super) struct Meter {
    last: Option<Instant>,
    sample: MuxSample,
}
impl Meter {
    pub(super) fn observe(&mut self, now: Instant, packet: &[u8], matched: bool) {
        let s = &mut self.sample;
        s.packets += 1;
        s.bytes += packet.len() as u64;
        if let Some(last) = self.last.replace(now) {
            s.gap_ms = s
                .gap_ms
                .max(now.saturating_duration_since(last).as_millis() as u64);
        }
        if !matched {
            s.unmatched += 1;
            s.unmatched_c0_cf += u64::from(matches!(packet.first(), Some(192..=207)));
            s.unmatched_pck2 += u64::from(packet.starts_with(b"PCK\x02"));
        }
    }
    pub(super) fn drop_packet(&mut self) {
        self.sample.dropped += 1;
    }
    pub(super) fn take(&mut self) -> MuxSample {
        let mut sample = std::mem::take(&mut self.sample);
        sample.age_ms = self.last.map(|t| t.elapsed().as_millis() as u64);
        sample
    }
}

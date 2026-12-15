//! Lengths and timing only; never retain HTTP data or protocol payloads.
use std::time::Instant;

#[derive(Default)]
pub(crate) struct ReceiveStats {
    pub file: Messages,
    pub payload: Messages,
}

#[derive(Default)]
pub(crate) struct Messages {
    pub count: u64,
    pub bytes: u64,
    pub gap_ms: u64,
    pub age_ms: Option<u64>,
    // <=4KiB, <64KiB, =64KiB, 64KiB + 1..128 (possible framing), larger
    pub sizes: [u64; 5],
    last: Option<Instant>,
}
impl Messages {
    pub(super) fn record(&mut self, len: usize) {
        let now = Instant::now();
        if let Some(last) = self.last.replace(now) {
            self.gap_ms = self.gap_ms.max(now.duration_since(last).as_millis() as u64);
        }
        self.count += 1;
        self.bytes += len as u64;
        self.sizes[match len {
            0..=4096 => 0,
            4097..=65535 => 1,
            65536 => 2,
            65537..=65664 => 3,
            _ => 4,
        }] += 1;
    }
    fn take(&mut self) -> Self {
        let mut sample = std::mem::take(self);
        self.last = sample.last;
        sample.age_ms = self.last.map(|at| at.elapsed().as_millis() as u64);
        sample
    }
}
impl ReceiveStats {
    pub(super) fn take(&mut self) -> Self {
        Self {
            file: self.file.take(),
            payload: self.payload.take(),
        }
    }
}

#[test]
fn file_envelope_and_tcp_payload_are_measured_separately() {
    use super::{Frame, Transport};
    use prost::Message;
    let t = Transport::default();
    for (kind, len) in [(2, 65536), (2, 1), (3, 1)] {
        let frame = Frame {
            kind,
            payload: vec![0; len].into(),
            ..Default::default()
        };
        t.receive(&crate::pb::encode_port_mapping(frame.encode_to_vec()))
            .unwrap();
    }
    let stats = t.take_receive_stats();
    assert_eq!(stats.file.sizes, [2, 0, 0, 1, 0]);
    assert_eq!(stats.payload.sizes, [1, 0, 1, 0, 0]);
    assert_eq!(stats.payload.bytes, 65537);
    let empty = t.take_receive_stats();
    assert_eq!(empty.payload.count, 0);
    assert!(empty.payload.age_ms.is_some());
}

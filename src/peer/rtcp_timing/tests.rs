use super::*;
use webrtc::interceptor::{RTCPWriterFn, RTPReaderFn, stream_info::RTCPFeedback};

#[tokio::test]
async fn report_and_twcc_use_receiver_identity_and_count_accepted_packets() {
    let timing = RtcpTiming::new();
    let info = StreamInfo {
        ssrc: 99,
        mime_type: "video/H265".into(),
        rtcp_feedback: vec![RTCPFeedback {
            typ: "rrtr".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let _ = timing
        .bind_remote_stream(
            &info,
            Arc::new(RTPReaderFn(Box::new(|_, _| unreachable!()))),
        )
        .await;
    timing.select_video(99);
    let writer = timing
        .bind_rtcp_writer(Arc::new(RTCPWriterFn(Box::new(|packets, _| {
            for p in packets {
                if let Some(rr) = p.as_any().downcast_ref::<ReceiverReport>() {
                    assert_eq!(rr.ssrc, 1);
                }
                if let Some(fb) = p.as_any().downcast_ref::<TransportLayerCc>() {
                    assert_eq!(fb.sender_ssrc, 1);
                }
            }
            Box::pin(async { Ok(40) })
        }))))
        .await;
    let mut a = Attributes::new();
    a.insert(RECEIVER_REPORT_MEDIA_SSRC, 99);
    writer
        .write(&[Box::new(ReceiverReport::default())], &a)
        .await
        .unwrap();
    writer
        .write(
            &[Box::new(TransportLayerCc {
                packet_status_count: 5,
                ..Default::default()
            })],
            &Attributes::new(),
        )
        .await
        .unwrap();
    let s = timing.0.lock().unwrap().sent;
    assert_eq!((s.rr, s.xr, s.twcc, s.statuses, s.bytes), (1, 1, 1, 5, 80));
    assert!(timing.publish_rtt().is_none());
}

#[tokio::test]
async fn rejected_write_is_not_reported_as_sent() {
    let timing = RtcpTiming::new();
    let writer = timing
        .bind_rtcp_writer(Arc::new(RTCPWriterFn(Box::new(|_, _| {
            Box::pin(async { Ok(0) })
        }))))
        .await;
    assert!(
        writer
            .write(&[Box::new(ReceiverReport::default())], &Attributes::new())
            .await
            .is_err()
    );
    let s = timing.0.lock().unwrap().sent;
    assert_eq!((s.rr, s.bytes, s.failures), (0, 0, 1));
}

#[test]
fn feedback_interval_follows_peer_state_budget() {
    use crate::rtc::negotiation::{UU_LOCAL_SEND_START_BPS, uu_transport_feedback_interval};
    assert_eq!(
        uu_transport_feedback_interval(UU_LOCAL_SEND_START_BPS),
        Duration::from_millis(50)
    );
    assert_eq!(
        uu_transport_feedback_interval(0),
        Duration::from_millis(250)
    );
}

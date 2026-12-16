use super::*;

fn wrapped(payload: PbPayload) -> Vec<u8> {
    PbControlMessage {
        payload: Some(payload),
        ..Default::default()
    }
    .encode_to_vec()
}

#[test]
fn no_display_and_removed_monitors_cannot_start() {
    let mut state = Negotiated::default();
    assert_eq!(state.selection(), None);
    assert!(!state.no_display());
    state.no_display = true;
    assert!(state.no_display());
    state.no_display = false;
    assert_eq!(state.selection(), None);
    let removed = Sources {
        screens: vec![Screen {
            id: -1,
            primary: true,
        }],
        current: -1,
    };
    state.observe(&wrapped(PbPayload::Screens(removed.encode_to_vec())));
    assert_eq!(state.selection(), None);
    let sources = Sources {
        screens: vec![
            Screen {
                id: 7,
                primary: true,
            },
            Screen {
                id: 36,
                primary: false,
            },
        ],
        current: 36,
    };
    state.observe(&wrapped(PbPayload::Screens(sources.encode_to_vec())));
    assert_eq!(state.selection(), Some(36));
    state.no_display = true;
    assert_eq!(state.selection(), None);
    assert!(!state.supported);
}

#[test]
fn registration_only_accepts_matching_response() {
    let bytes = registration(vec![0, 1, 2, 3, 4], 0);
    let Some(PbPayload::RpcRequest(raw)) =
        PbControlMessage::decode(bytes.as_slice()).unwrap().payload
    else {
        panic!()
    };
    let request = Register::decode(raw.as_slice()).unwrap();
    assert_eq!(request.tracks.unwrap().ids, [0, 1, 2, 3, 4]);
    let reply = |id, code| {
        wrapped(PbPayload::RpcResponse(
            Reply {
                header: Some(Header { id }),
                result: Some(TrackResult { code }),
            }
            .encode_to_vec(),
        ))
    };
    let mut state = Negotiated::default();
    state.observe(&reply(RPC_ID, 0));
    assert_eq!(state.result, None);
    state.registering = true;
    state.observe(&reply(RPC_ID + 1, 0));
    assert_eq!(state.result, None);
    state.observe(&reply(RPC_ID, 42));
    state.observe(&reply(RPC_ID, 0));
    assert_eq!(state.result, Some(42));
    state.base += 4;
    state.result = None;
    state.registering = true;
    state.observe(&reply(RPC_ID, 0));
    assert_eq!(state.result, None);
    state.observe(&reply(RPC_ID + 4, 0));
    assert_eq!(state.result, Some(0));
}

#[test]
fn start_and_stop_target_only_the_same_screen() {
    assert_eq!(WINDOW, Duration::from_secs(20));
    for (enabled, action) in [(true, 8), (false, 7)] {
        let msg = PbControlMessage::decode(capture(36, enabled, 0).as_slice()).unwrap();
        let Some(PbPayload::SimpleAction(a)) = msg.payload else {
            panic!()
        };
        assert_eq!(a.action, action);
        assert_eq!(a.args, r#"{"screen_id":36}"#);
        assert!(a.params.is_none());
    }
}

#[tokio::test]
async fn controller_can_offer_receive_only_video_for_warmup() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (peer, _candidates) =
        crate::peer::controller::ControllerPeer::new(vec![], false, true, CancellationToken::new())
            .await
            .unwrap();
    let offer = peer.offer().await.unwrap();
    assert_eq!(offer.matches("m=video ").count(), 5);
    assert!(offer.contains("m=application"));
    let warmup = peer.warmup.as_ref().unwrap();
    warmup.capability(false);
    tokio::time::timeout(Duration::from_millis(100), warmup.start(None))
        .await
        .unwrap()
        .unwrap();
    assert!(!warmup.state.lock().unwrap().registering);
    assert!(warmup.deadline().is_none());
    assert!(warmup.status().is_empty());
    let deadline = Instant::now() + WINDOW;
    *warmup.active.lock().unwrap() = Some((36, deadline));
    assert_eq!(warmup.deadline(), Some(deadline));
    assert!(warmup.status().contains("等待视频"));
    warmup.packets.store(123, Ordering::Relaxed);
    assert!(warmup.status().contains("丢弃中"));
    *warmup.active.lock().unwrap() = None;
    let answer=RTCSessionDescription::answer("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=msid:v video_0\r\na=ssrc:10 msid:v video_0\r\na=ssrc:20 msid:v video_2\r\nm=video 0 UDP/TLS/RTP/SAVPF 96\r\na=msid:v video_3\r\n".to_string()).unwrap();
    warmup.answer(&answer);
    assert_eq!(warmup.state.lock().unwrap().tracks, [0, 2]);
    peer.close().await.unwrap();
}

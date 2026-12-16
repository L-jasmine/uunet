use super::*;
use serde_json::json;

#[test]
fn endpoint_diagnostics_are_redacted_and_distinguish_partial_tls() {
    let relay = RTCIceCandidate {
        typ: RTCIceCandidateType::Relay,
        relay_protocol: "tls".into(),
        address: "192.0.2.1".into(),
        port: 1234,
        ..Default::default()
    };
    let mut pair = RTCIceCandidatePair::new(relay.clone(), relay);
    assert_eq!(tls_status(&pair), "双端 TLS");
    let id = fingerprint(&pair.local);
    assert_eq!(id.len(), 8);
    assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    pair.remote.port = 4567;
    assert_eq!(id, fingerprint(&pair.remote));
    pair.remote.relay_protocol.clear();
    assert_eq!(tls_status(&pair), "本端 TLS，远端未知");
    pair.remote.relay_protocol = "udp".into();
    assert_eq!(tls_status(&pair), "仅本端 TLS");
    pair.remote.typ = RTCIceCandidateType::Host;
    assert_eq!(fingerprint(&pair.remote), "--");
}

#[test]
fn ack_cycle_is_session_local_and_returns_to_default() {
    let handle = Handle::default();
    let mode = handle.snapshot().ack;
    assert_eq!(mode, AckMode::Normal);
    assert_eq!(mode.delay_limit_ms(), 50);
    assert_eq!(next_ack(mode).delay_limit_ms(), 10);
    assert_eq!(next_ack(next_ack(mode)).delay_limit_ms(), 0);
    assert_eq!(next_ack(next_ack(next_ack(mode))), mode);
    handle.cycle_ack();
    assert!(handle.snapshot().ack_pending);
    assert!(!Handle::default().snapshot().ack_pending);
}

#[tokio::test]
async fn live_ack_modes_on_one_sctp_stream() {
    use webrtc::sctp::{
        association::{Association, Config},
        chunk::chunk_payload_data::PayloadProtocolIdentifier,
    };
    use webrtc::util::Conn;
    let config = |net_conn: Arc<dyn Conn + Send + Sync>| Config {
        net_conn,
        max_receive_buffer_size: 0,
        max_message_size: 524288,
        mtu: 0,
        local_port: 5000,
        remote_port: 5000,
        name: "ack-test".into(),
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        let (a, b) = webrtc::util::conn::conn_pipe::pipe();
        let (tx, rx) = tokio::try_join!(
            Association::client(config(Arc::new(a))),
            Association::server(config(Arc::new(b)))
        )
        .unwrap();
        let sender = tx
            .open_stream(1, PayloadProtocolIdentifier::Binary)
            .await
            .unwrap();
        let receiver = rx
            .open_stream(1, PayloadProtocolIdentifier::Binary)
            .await
            .unwrap();
        let mut expirations = 0;
        for (i, mode) in [
            AckMode::Normal,
            AckMode::Fast,
            AckMode::NoDelay,
            AckMode::Normal,
        ]
        .into_iter()
        .enumerate()
        {
            rx.set_ack_mode(mode).await;
            sender
                .write(&bytes::Bytes::from_static(b"ack"))
                .await
                .unwrap();
            let mut buffer = [0; 16];
            let n = receiver.read(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..n], b"ack");
            if mode != AckMode::NoDelay {
                expirations += 1;
            }
            loop {
                if let Some(stats) = rx.transport_diagnostics()
                    && stats.sent_sacks > i as u64
                {
                    assert_eq!(stats.ack_mode, mode);
                    assert_eq!(stats.delayed_ack_expirations, expirations);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        let _ = tokio::join!(tx.close(), rx.close());
    })
    .await
    .expect("SCTP acknowledgement test timed out");
}

fn room() -> ControlSessionInfo {
    serde_json::from_value(json!({
        "client_id":"controller", "ice_id":"generation", "app_control_id":"mapping", "code":0,
        "iceServers":[{"urls":"stun:example.invalid"}, {"urls":"turn:example.invalid"},
                       {"urls":"turns:example.invalid", "username":"u", "credential":"test"}]
    }))
    .unwrap()
}
fn notify(kind: u8, attempt: u8) -> Value {
    json!({"client_id":"controller", "data":{"type":"switch_network_notify", "switch_network_notify":{
        "transport_type":kind,"attempt_switch_type":attempt,"ice_id":"generation"}}})
}

#[test]
fn smart_waits_for_a_cross_border_relay_then_restarts_only_once() {
    let mut info = room();
    info.force_relay = true;
    info.auto_switch_network = Some(true);
    let mut session = Session::new(&info, Mode::Auto, None);
    session.configure_smart(&info, Some(true), false);
    assert!(session.select_request(true, true).is_none());
    session.relay_selected = true;
    assert!(session.select_request(false, true).is_none());
    assert!(session.select_request(true, false).is_none());
    let switch = session.select_request(true, true).unwrap();
    assert_eq!(
        switch,
        Switch {
            mode: Mode::Tls,
            kind: 1
        }
    );
    session.submitted(switch, Some(0));
    assert!(session.handle.snapshot().tls_in_flight);
    session.fail("no route");
    session.last = None;
    assert!(session.select_request(true, true).is_none());
    assert_eq!(session.handle.take_choice(), None);
    assert_eq!(session.handle.snapshot().preference, Mode::Auto);
}

#[test]
fn smart_skips_domestic_unknown_disabled_missing_tls_fallback_and_manual() {
    for (region, auto, tls, fallback, mode) in [
        (Some(false), true, true, false, Mode::Auto),
        (None, true, true, false, Mode::Auto),
        (Some(true), false, true, false, Mode::Auto),
        (Some(true), true, false, false, Mode::Auto),
        (Some(true), true, true, true, Mode::Auto),
        (Some(true), true, true, false, Mode::Relay),
    ] {
        let mut info = room();
        if !tls {
            info.ice_servers.pop();
        }
        info.auto_switch_network = Some(auto);
        let mut session = Session::new(&info, mode, None);
        session.configure_smart(&info, region, fallback);
        session.relay_selected = true;
        assert!(session.select_request(true, true).is_none());
    }
}

#[test]
fn smart_preserves_direct_and_existing_tls_paths() {
    let mut pair = RTCIceCandidatePair::new(Default::default(), Default::default());
    pair.local.typ = RTCIceCandidateType::Host;
    pair.remote.typ = RTCIceCandidateType::Host;
    assert!(!upgrade_candidate(&pair));
    pair.local.typ = RTCIceCandidateType::Relay;
    pair.local.relay_protocol = "udp".into();
    assert!(upgrade_candidate(&pair));
    pair.local.relay_protocol = "tls".into();
    assert!(!upgrade_candidate(&pair));
    let info = room();
    let mut session = Session::new(&info, Mode::Auto, None);
    session.configure_smart(&info, Some(true), false);
    session.tls_selected = true;
    for mode in [Mode::Tls, Mode::Auto] {
        session.handle.request(mode).unwrap();
        assert!(session.select_request(true, true).is_none());
        assert_eq!(session.handle.take_choice(), Some(mode));
        assert_eq!(session.handle.snapshot().preference, mode);
    }
}

#[test]
fn udp_only_uses_real_udp_turn_addresses() {
    let mut info = room();
    let udp = Mode::Udp.servers(&info).unwrap();
    assert_eq!(udp.len(), 1);
    assert_eq!(udp[0].urls, ["turn:example.invalid"]);
    info.ice_servers[1].urls = "turn:[2001:db8::1]:3478?transport=udp".into();
    assert_eq!(Mode::Udp.servers(&info).unwrap().len(), 1);
    for url in [
        "turn:example.invalid?transport=tcp",
        "turns:example.invalid?transport=udp",
        "stun:example.invalid",
        "turn:example.invalid?transport=bad",
    ] {
        info.ice_servers[1].urls = url.into();
        assert!(Mode::Udp.servers(&info).is_err());
    }
    assert!(Mode::Udp.requires_relay());
    for forced in [true, false] {
        assert!(Switch::live(Mode::Udp, forced).is_none());
        assert!(Switch::live(Mode::Relay, forced).is_none());
        assert_eq!(Switch::live(Mode::Tls, forced).unwrap().kind, 1);
    }
}

#[test]
fn official_default_respects_forced_rooms_without_smart_upgrade() {
    let mut info = room();
    for forced in [true, false] {
        info.force_relay = forced;
        let mut session = Session::new(&info, Mode::Official, None);
        session.configure_smart(&info, Some(true), false);
        session.relay_selected = true;
        assert!(session.select_request(true, true).is_none());
        session.handle.request(Mode::Official).unwrap();
        assert_eq!(
            session.select_request(false, false).map(|s| s.kind),
            if forced { None } else { Some(3) }
        );
        assert_eq!(
            Mode::Official.servers(&info).unwrap().len(),
            if forced { 2 } else { 3 }
        );
    }
}

#[test]
fn local_udp_choice_never_requests_remote_tls_or_overwrites_live_preference() {
    let mut info = room();
    info.force_relay = true;
    for mode in [Mode::Udp, Mode::Relay, Mode::Official] {
        let mut session = Session::new(&info, Mode::Tls, None);
        session.handle.request(mode).unwrap();
        assert!(session.select_request(true, true).is_none());
        assert!(session.handle.snapshot().notice.contains("新会话"));
        assert_eq!(session.handle.snapshot().preference, Mode::Tls);
        assert!(session.handle.take_choice().is_none());
        assert!(session.handle.request(Mode::Auto).is_ok());
    }
}

#[test]
fn pinned_udp_does_not_silently_upgrade() {
    let info = room();
    let mut session = Session::new(&info, Mode::Udp, None);
    session.forward(&[notify(1, 2)], &info);
    assert!(session.take_request().is_none());
    assert_eq!(session.handle.snapshot().preference, Mode::Udp);
}

#[test]
fn tls_only_uses_provided_urls_and_preserves_credentials() {
    let mut info = room();
    let tls = Mode::Tls.servers(&info).unwrap();
    assert_eq!(tls.len(), 1);
    assert_eq!(tls[0].urls, ["turns:example.invalid"]);
    assert_eq!(tls[0].username, "u");
    assert_eq!(tls[0].credential, "test");
    assert_eq!(Mode::Relay.servers(&info).unwrap().len(), 2);
    assert_eq!(Mode::Auto.servers(&info).unwrap().len(), 3);
    info.force_relay = true;
    assert_eq!(Mode::Auto.servers(&info).unwrap().len(), 2);
    info.force_relay = false;
    info.ice_servers.pop();
    assert!(Mode::Tls.servers(&info).is_err());
    info.ice_servers.pop();
    assert!(Mode::Relay.servers(&info).is_err());
    assert!(Mode::Auto.servers(&info).is_ok());
    info.force_relay = true;
    assert!(Mode::Auto.servers(&info).is_err());
}

#[test]
fn filters_stale_or_invalid_switch_events() {
    let info = room();
    let mut other = notify(1, 2);
    other["client_id"] = json!("other");
    assert!(parse(&[other], &info).is_none());
    let mut stale = notify(1, 2);
    stale["data"]["switch_network_notify"]["ice_id"] = json!("old");
    assert!(parse(&[stale], &info).is_none());
    assert!(parse(&[notify(0, 2)], &info).is_none());
    assert!(parse(&[notify(1, 99)], &info).is_none());
    assert_eq!(
        parse(&[notify(1, 2)], &info),
        Some(Event::Switch(Switch {
            mode: Mode::Tls,
            kind: 1
        }))
    );
}

#[test]
fn auto_never_downgrades_a_forced_room() {
    let mut info = room();
    info.force_relay = true;
    assert!(parse(&[notify(3, 3)], &info).is_none());
    assert!(Switch::live(Mode::Auto, true).is_none());
    assert_eq!(Switch::live(Mode::Auto, false).unwrap().kind, 3);
}

#[test]
fn disabled_automatic_policy_ignores_notifications() {
    let mut info = room();
    info.auto_switch_network = Some(false);
    let mut session = Session::new(&info, Mode::Auto, None);
    session.forward(&[notify(1, 1)], &info);
    assert!(session.take_request().is_none());
    info.auto_switch_network = Some(true);
    session.forward(&[notify(1, 1)], &info);
    assert_eq!(session.take_request().unwrap().mode, Mode::Relay);
}

#[test]
fn media_controls_require_opt_in_and_ignore_stale_stops() {
    let handle = Handle::default();
    assert!(handle.request_screen().is_err());
    handle.update_media(false, vec![]);
    handle.request_screen().unwrap();
    assert!(handle.request_screen().is_err());
    assert_eq!(handle.take_screen_request(), Some(true));
    handle.finish_screen(true, None);
    handle.request_screen().unwrap();
    handle.update_media(false, vec![]);
    assert_eq!(handle.take_screen_request(), None);
    assert!(!handle.snapshot().screen_pending);
    handle.update_media(true, vec![]);
    handle.request_screen().unwrap();
    assert_eq!(handle.take_screen_request(), Some(false));
}

#[test]
fn duplicate_requests_cooldown_and_missing_rights() {
    let mut session = Session::new(&room(), Mode::Auto, None);
    let handle = session.handle.clone();
    handle.request(Mode::Tls).unwrap();
    assert!(session.take_request().is_none());
    assert!(handle.snapshot().notice.contains("权益"));
    handle.request(Mode::Auto).unwrap();
    assert!(handle.request(Mode::Auto).is_err());
    let request = session.take_request().unwrap();
    session.submitted(request, Some(0));
    assert!(handle.request(Mode::Auto).is_err());
    session.fail("测试失败");
    handle.request(Mode::Auto).unwrap();
    assert!(session.take_request().is_none());
    assert!(handle.snapshot().notice.contains("间隔"));
}

#[test]
fn confirmation_needs_answer_new_generation_and_correct_protocol() {
    let mut pending = Pending {
        request: Switch::live(Mode::Tls, true).unwrap(),
        previous_generation: Some(1),
        answered: false,
        start: Instant::now(),
    };
    let mut pair = RTCIceCandidatePair::new(
        RTCIceCandidate {
            typ: RTCIceCandidateType::Relay,
            generation: 2,
            relay_protocol: "tls".into(),
            ..Default::default()
        },
        Default::default(),
    );
    assert!(!confirmed(&pending, &pair));
    pending.answered = true;
    assert!(confirmed(&pending, &pair));
    pair.local.generation = 1;
    assert!(!confirmed(&pending, &pair));
    pair.local.generation = 2;
    pair.local.relay_protocol = "udp".into();
    assert!(!confirmed(&pending, &pair));
    assert_eq!(protocol(&pair), "TURN/UDP");
    pending.request = Switch {
        mode: Mode::Udp,
        kind: 1,
    };
    assert!(confirmed(&pending, &pair));
    pair.local.relay_protocol = "tls".into();
    assert!(!confirmed(&pending, &pair));
    pending.request = Switch {
        mode: Mode::Relay,
        kind: 1,
    };
    assert!(confirmed(&pending, &pair));
}

#[test]
fn sender_and_capability_reports_are_scoped_to_session() {
    let info = room();
    let mut session = Session::new(&info, Mode::Auto, None);
    session.forward(&[json!({"data":{"type":"sender_para_info","sender_para_info":{"ice_id":"generation","sender_media_infos":[{},{}]}}})],&info);
    session.forward(&[json!({"data":{"type":"device_capability","device_capability":{"ice_id":"generation","display_info":[{}]}}})],&info);
    assert_eq!(session.tracks, Some(2));
    assert_eq!(session.displays, Some(1));
}

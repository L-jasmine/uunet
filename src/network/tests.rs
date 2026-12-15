use super::*;
use serde_json::json;
use webrtc::ice_transport::ice_candidate::RTCIceCandidate;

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
fn tls_only_uses_provided_urls_and_preserves_credentials() {
    let mut info = room();
    let tls = Mode::Tls.servers(&info).unwrap();
    assert_eq!(tls.len(), 1);
    assert_eq!(tls[0].urls, ["turns:example.invalid"]);
    assert_eq!(tls[0].username, "u");
    assert_eq!(tls[0].credential, "test");
    assert_eq!(Mode::Relay.servers(&info).unwrap().len(), 3);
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
    assert_eq!(Switch::manual(Mode::Auto, true).kind, 1);
    assert_eq!(Switch::manual(Mode::Auto, false).kind, 3);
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
        request: Switch::manual(Mode::Tls, true),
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
    pending.request = Switch::manual(Mode::Relay, true);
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

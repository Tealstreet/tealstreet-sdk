use safe_cex_native::{HttpRoute, RoutingPlan, WsRoute};

#[test]
fn credential_fields_never_reach_routing_debug() {
    let key = concat!("fixture-", "route-key");
    let http = HttpRoute {
        prefix: format!("https://venue.invalid/?api_key={key}"),
        headers: [("Authorization".into(), key.into())].into(),
        ..Default::default()
    };
    let ws = WsRoute {
        direct_urls: vec![format!("wss://venue.invalid/?api_key={key}")],
        ..Default::default()
    };
    let plan = RoutingPlan {
        http: http.clone(),
        ws_headers: [("X-API-KEY".into(), key.into())].into(),
        ..Default::default()
    };
    for shown in [format!("{http:?}"), format!("{ws:?}"), format!("{plan:?}")] {
        assert!(!shown.contains(key), "credential reached routing Debug");
    }
}

#[test]
fn credential_fields_never_reach_transport_event_debug() {
    let key = concat!("fixture-", "event-key");
    let event = safe_cex_native::HostEvent::WsMessage(safe_cex_engine::SocketId(1), key.into());
    assert!(
        !format!("{event:?}").contains(key),
        "credential reached transport event Debug"
    );
}

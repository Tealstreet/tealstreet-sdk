//! TEAL-807 (TEALSTREET-NEXT-F1F): a Bybit inverse amend whose tunnel dropped.
//! A failure before release is NotSent; a reply lost after release is Unknown and
//! is settled only by the order census, never by resending the amend.
mod support;
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Command, ErrorKind, Event, Method, Notice, Outcome, VenueError};
use safe_cex_venue_bybit::Variant;
use support::{Harness, Options};

const EMPTY: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#;
const ORDER_ID: &str = "inverse-order";
const OPEN: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"inverse-order","orderLinkId":"inverse-link","symbol":"BTCUSD","price":"60000.0","qty":"100","side":"Buy","positionIdx":0,"orderStatus":"New","avgPrice":"0","leavesQty":"100","cumExecQty":"0","timeInForce":"GTC","orderType":"Limit","stopOrderType":"","triggerPrice":"0","takeProfit":"","stopLoss":"","reduceOnly":false,"closeOnTrigger":false,"createdTime":"1684738540559","updatedTime":"1684738540561"}],"nextPageCursor":"","category":"inverse"}}"#;
const SITES: [Option<&str>; 2] = [None, Some("BRA_BTL")];

fn ready(site: Option<&str>) -> Harness {
    let mut h = Harness::started(Options {
        variant: Variant::Inverse,
        key: Some("key".into()),
        secret: Some("secret".into()),
        bybit_site_id: site.map(Into::into),
        ..Options::default()
    });
    if h.has_request("/v5/account/info") {
        h.respond("/v5/account/info", 200, support::ACCOUNT_INFO);
    }
    for path in ["/v5/account/fee-rate", "status=PreLaunch"] {
        if h.has_request(path) {
            h.respond(path, 200, EMPTY);
        }
    }
    let inverse = |text: &str| {
        text.replace("BTCUSDT", "BTCUSD")
            .replace("ETHUSDT", "ETHUSD")
            .replace("LinearPerpetual", "InversePerpetual")
            .replace("\"USDT\"", "\"USD\"")
            .replace("1190.000", "10")
            .replace("0.001", "1")
    };
    h.respond(
        "/v5/market/instruments-info",
        200,
        &inverse(support::INSTRUMENTS),
    );
    h.respond("/v5/market/tickers", 200, &inverse(support::TICKERS));
    let public: Vec<_> = h
        .sockets
        .iter()
        .filter(|(_, url)| url.contains("/v5/public"))
        .map(|(socket, _)| *socket)
        .collect();
    for socket in public {
        h.event(Event::WsOpened { socket });
    }
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    h.message(
        "/v5/private",
        r#"{"success":true,"ret_msg":"","op":"auth","conn_id":"inverse"}"#,
    );
    while h.has_request("/v5/order/realtime") {
        h.respond("/v5/order/realtime", 200, OPEN);
    }
    h.requests.clear();
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().price, 60000.0);
    h
}

/// Sends the amend through its position-mode read; the amend is next to prepare.
fn amend(h: &mut Harness, command: u32) {
    h.command(Command::AmendOrder {
        command,
        id: ORDER_ID.into(),
        price: Some(61000.0),
        amount: None,
    });
    if h.has_request("/v5/position/list") {
        h.respond(
            "/v5/position/list",
            200,
            r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSD","positionIdx":0}]}}"#,
        );
    }
}

fn failure(h: &Harness, command: u32) -> &VenueError {
    h.notices
        .iter()
        .find_map(|notice| match notice {
            Notice::CommandFailed { command: id, error } if *id == command => Some(error),
            _ => None,
        })
        .expect("a failed amend")
}

fn amends_sent(h: &Harness) -> usize {
    h.requests
        .iter()
        .filter(|request| request.method == Method::Post && request.url.contains("/v5/order/amend"))
        .count()
}

#[test]
fn a_tunnel_drop_before_release_is_not_sent_and_asks_for_no_census() {
    for site in SITES {
        let mut h = ready(site);
        h.refuse_preparation = Some("/v5/order/amend");
        amend(&mut h, 7);
        let error = failure(&h, 7);
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{site:?}");
        assert_eq!(error.kind, Some(ErrorKind::Network), "{site:?}");
        // Nothing was handed to the transport: no amend, no Unknown journal, no census.
        assert_eq!(amends_sent(&h), 0, "{site:?}");
        assert!(
            error.elements.as_ref().is_none_or(|elements| elements
                .iter()
                .all(|element| matches!(element.result, ElementResult::NotSent { .. }))),
            "{site:?}: {error:?}"
        );
        h.advance(3_000.0);
        assert!(!h.has_request("/v5/order/realtime"), "{site:?}");
        assert_eq!(h.engine.store().order(ORDER_ID).unwrap().price, 60000.0);
        // A NotSent amend may be sent again by the caller; this one goes out.
        amend(&mut h, 8);
        assert_eq!(amends_sent(&h), 1, "{site:?}");
    }
}

#[test]
fn a_reply_lost_after_release_is_unknown_and_settled_by_the_census_alone() {
    for (site, landed) in SITES
        .into_iter()
        .flat_map(|site| [(site, true), (site, false)])
    {
        let mut h = ready(site);
        amend(&mut h, 7);
        let request = h.take("/v5/order/amend");
        assert_eq!(
            request.body.as_deref(),
            Some(
                r#"{"category":"inverse","symbol":"BTCUSD","orderId":"inverse-order","price":"61000"}"#
            )
        );
        h.event(Event::HttpFailed {
            request: request.id,
            error: "HTTP transport request failed (cause: disconnect)",
        });
        let error = failure(&h, 7);
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{site:?}");
        // One write, one Unknown element: no element landed, so nothing partly landed.
        let elements = error.elements.as_ref().expect("the Unknown journal stays");
        assert_eq!(elements.len(), 1);
        assert!(matches!(elements[0].result, ElementResult::Unknown { .. }));
        assert!(
            error.partial.is_none() && error.protection.is_none(),
            "{error:?}"
        );

        // The census is the readback, keyed by the amended order's own ID. One lost
        // census (the tunnel still down) is read again, never answered by a resend.
        let census = h.take("/v5/order/realtime");
        assert!(census.url.contains("category=inverse"), "{}", census.url);
        h.event(Event::HttpFailed {
            request: census.id,
            error: "HTTP transport request failed (cause: disconnect)",
        });
        h.advance(1_000.0);
        let venue = if landed {
            OPEN.replace("60000.0", "61000.0")
        } else {
            OPEN.to_owned()
        };
        h.respond("/v5/order/realtime", 200, &venue);
        let row = h.engine.store().order(ORDER_ID).unwrap();
        assert_eq!(
            row.price,
            if landed { 61000.0 } else { 60000.0 },
            "{site:?}"
        );
        h.advance(3_000.0);
        while h.has_request("/v5/order/realtime") {
            h.respond("/v5/order/realtime", 200, &venue);
        }
        assert_eq!(amends_sent(&h), 0, "{site:?}: the lost amend was resent");
        assert_eq!(h.result(7).map(Result::is_err), Some(true));
    }
}

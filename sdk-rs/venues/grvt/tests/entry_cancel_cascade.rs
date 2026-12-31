//! Entry-cancel TP/SL cascade (TEAL-19 option c, TEAL-183). GRVT leaves a
//! bracket's standalone legs open when only the entry is cancelled (live check
//! on TEAL-183), so cancelling an unfilled linked entry cancels its legs too.
use safe_cex_engine::model::*;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Outcome, Response, SocketChannel,
    SocketId, TimerId,
};
use safe_cex_venue_grvt::{Grvt, Options};
use serde_json::Value;
use std::collections::VecDeque;

const NOW: f64 = 1_700_000_000_000.;
const ACCOUNT: &str = "9007199254740993";
const CATALOG: &str = r#"{"r":[{"i":"BTC_USDT_Perp","ih":"0x030501","b":"BTC","q":"USDT","k":"PERPETUAL","ts":"0.1","ms":"0.001","mp":"1000","bd":9,"qd":6},{"i":"ETH_USDT_Perp","ih":"0x030401","b":"ETH","q":"USDT","k":"PERPETUAL","ts":"0.01","ms":"0.001","mp":"1000","bd":9,"qd":6}]}"#;
const AUTHORIZED: &str = r#"{"results":[{"builder_account_id":"0xee8f3559f298fffa79b8253437969d15b5dccff3","max_futures_fee_rate":"0.03"}]}"#;
/// `71`, a 15-digit stem, then the entry's `1` and its mark (`3`: both legs).
const ENTRY: &str = "7112345678901234513";
const SL: &str = "7112345678901234520";
const TP: &str = "7112345678901234530";
const SL_NATIVE: &str = "0x0103010403f51eb200000000000438a1";
const TP_NATIVE: &str = "0x0103010403e4073500000000000438a2";
const ACK: &str = r#"{"r":{"a":true}}"#;
/// GRVT's documented lite order signature (`trading_api.md`, Get Order). Every
/// real order row carries it as `s`, the key a fill uses for its size.
const SIGNATURE: &str = r#"{"s":"0xc73c0c2538fd9b833d20933ccc88fdaa74fcb0d0","r":"0xb788d96fee91c7cdc35918e0441b756d4000ec1d07d900c73347d9abbc20acc8","s1":"0x3d786193125f7c29c958647da64d0e2875ece2c3f845a591bdd7dae8c475e26d","v":28,"e":"1697788800000000000","n":1234567890,"ci":"325"}"#;
/// A lite fill's signer, sent as `s1`: the key an order uses for its state.
const SIGNER: &str = "0xc73c0c2538fd9b833d20933ccc88fdaa74fcb0d0";

fn drain(e: &mut Engine<Grvt>) -> Vec<Action> {
    safe_cex_engine::test_support::prepared_actions(e, NOW + 3.)
}
/// Boots with a live private stream: every cascade relies on it to see fills.
fn boot() -> Engine<Grvt> {
    authenticated().0
}
/// Boots with the private socket open and authenticated, so account frames land.
fn authenticated() -> (Engine<Grvt>, SocketId) {
    authenticated_on(CATALOG)
}
fn authenticated_on(catalog: &str) -> (Engine<Grvt>, SocketId) {
    let (mut e, socket) = boot_on(catalog);
    e.handle(NOW + 1., Event::WsOpened { socket });
    e.handle(
        NOW + 1.,
        Event::WsMessage {
            socket,
            text: r#"{"type":"auth_success"}"#,
        },
    );
    let mut pending: VecDeque<HttpRequest> = http_of(drain(&mut e)).collect();
    while let Some(request) = pending.pop_front() {
        let body = if request.url.ends_with("aggregated_account_summary") {
            r#"{"r":{"te":"1000","ts2":"1000","tu":"0","sas":[{"si":"9007199254740993"}]}}"#
        } else {
            r#"{"r":[]}"#
        };
        e.handle(
            NOW + 1.,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status: 200,
                    headers: "",
                    body,
                },
            },
        );
        pending.extend(http_of(drain(&mut e)));
    }
    (e, socket)
}
fn frame(e: &mut Engine<Grvt>, socket: SocketId, text: &str) {
    e.handle(NOW + 3., Event::WsMessage { socket, text });
    drain(e);
}
fn boot_with_socket() -> (Engine<Grvt>, SocketId) {
    boot_on(CATALOG)
}
fn boot_on(catalog: &str) -> (Engine<Grvt>, SocketId) {
    let options = Options {
        key: Some("grvt-test-key".into()),
        secret: Some(format!("0x{}", "01".repeat(32))),
        trading_account_id: Some(ACCOUNT.into()),
        session_proxy: true,
        ..Options::default()
    };
    let mut e = safe_cex_engine::test_support::seeded_engine(Grvt::new(options));
    e.start(NOW);
    let mut private = None;
    let mut actions = drain(&mut e);
    let mut pending: VecDeque<HttpRequest> = VecDeque::new();
    for _ in 0..30 {
        for action in actions {
            match action {
                Action::Http(request) | Action::BoundedHttp { request, .. } => {
                    pending.push_back(request)
                }
                Action::WsConnect {
                    socket,
                    channel: Some(SocketChannel::Private),
                    ..
                } => private = Some(socket),
                _ => {}
            }
        }
        let Some(request) = pending.pop_front() else {
            break;
        };
        let (headers, body) = if request.url.ends_with("all_instruments") {
            ("", catalog)
        } else if request.url.ends_with("auth/api_key/login") {
            (
                "Set-Cookie: gravity=test-session; Path=/\nX-Grvt-Account-Id: test-account",
                r#"{"sub_account_id":"9007199254740993"}"#,
            )
        } else if request.url.ends_with("aggregated_account_summary") {
            (
                "",
                r#"{"r":{"te":"1000","ts2":"1000","tu":"0","sas":[{"si":"9007199254740993"}]}}"#,
            )
        } else if request.url.ends_with("get_authorized_builders") {
            ("", AUTHORIZED)
        } else if request.url.ends_with("get_all_initial_leverage") {
            ("", r#"{"r":[{"i":"BTC_USDT_Perp","l":"10"}]}"#)
        } else {
            ("", r#"{"r":[]}"#)
        };
        e.handle(
            NOW + 1.,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status: 200,
                    headers,
                    body,
                },
            },
        );
        actions = drain(&mut e);
    }
    (e, private.expect("GRVT private socket"))
}
fn http_of(actions: Vec<Action>) -> impl Iterator<Item = HttpRequest> {
    actions.into_iter().filter_map(|a| match a {
        Action::Http(r) | Action::BoundedHttp { request: r, .. } => Some(r),
        _ => None,
    })
}
fn command(e: &mut Engine<Grvt>, c: Command) -> Vec<Action> {
    e.handle(NOW + 2., Event::Command(c));
    drain(e)
}
fn cancel(e: &mut Engine<Grvt>, ids: &[&str]) -> Vec<Action> {
    command(
        e,
        Command::CancelOrders {
            command: 9,
            ids: ids.iter().map(|id| id.to_string()).collect(),
        },
    )
}
/// The first request in `actions` whose URL ends with `suffix`.
fn http(actions: &[Action], suffix: &str) -> HttpRequest {
    try_http(actions, suffix).unwrap_or_else(|| panic!("Missing request {suffix}"))
}
fn try_http(actions: &[Action], suffix: &str) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) | Action::BoundedHttp { request: r, .. } if r.url.ends_with(suffix) => {
            Some(r.clone())
        }
        _ => None,
    })
}
fn reply(e: &mut Engine<Grvt>, r: &HttpRequest, status: u16, body: &str) -> Vec<Action> {
    e.handle(
        NOW + 3.,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    drain(e)
}
fn finished(actions: &[Action]) -> Option<Result<String, safe_cex_engine::VenueError>> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command: 9, result }) => Some(Ok(result.clone())),
        Action::Notice(Notice::CommandFailed { command: 9, error }) => Some(Err(error.clone())),
        _ => None,
    })
}
fn failure(actions: &[Action]) -> safe_cex_engine::VenueError {
    match finished(actions) {
        Some(Err(error)) => error,
        other => panic!("expected a failed cancel, got {other:?}"),
    }
}
fn body(r: &HttpRequest) -> Value {
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}
fn seed_entry(e: &mut Engine<Grvt>, id: &str, client: Option<&str>, filled: f64) {
    e.store_mut().upsert_order(Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTC_USDT_PERP".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 100.,
        amount: 1.,
        filled,
        remaining: 1. - filled,
        reduce_only: false,
        close: None,
        client_order_id: client.map(str::to_owned),
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: NOW,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    });
}
fn seed_plain(e: &mut Engine<Grvt>, id: &str) {
    seed_entry(e, id, Some(id), 0.);
}
fn entry_row(co: &str, status: &str, traded: &str) -> String {
    format!(
        r#"{{"r":{{"oi":"0x01010104037b0e3a0000000137dc9494","sa":"{ACCOUNT}","im":false,"ti":"GOOD_TILL_TIME","po":false,"ro":false,"l":[{{"i":"BTC_USDT_Perp","s":"1","lp":"100","ib":true}}],"s":{SIGNATURE},"m":{{"co":"{co}","ct":"1699999999000000000","b":"UNSPECIFIED"}},"s1":{{"s":"{status}","rr":"UNSPECIFIED","bs":["1"],"ts":["{traded}"],"ut":"1700000000002000000","af":["100"]}}}}}}"#
    )
}
struct Leg<'a> {
    co: &'a str,
    oi: &'a str,
    trigger: &'a str,
    reduce_only: bool,
    buying: bool,
    instrument: &'a str,
    status: &'a str,
}
fn sl_leg() -> Leg<'static> {
    Leg {
        co: SL,
        oi: SL_NATIVE,
        trigger: "STOP_LOSS",
        reduce_only: true,
        buying: false,
        instrument: "BTC_USDT_Perp",
        status: "PENDING",
    }
}
fn tp_leg() -> Leg<'static> {
    Leg {
        co: TP,
        oi: TP_NATIVE,
        trigger: "TAKE_PROFIT",
        ..sl_leg()
    }
}
fn leg(l: &Leg<'_>) -> String {
    format!(
        r#"{{"sa":"{ACCOUNT}","oi":"{}","im":true,"ti":"GOOD_TILL_TIME","po":false,"ro":{},"l":[{{"i":"{}","s":"1","lp":"0","ib":{}}}],"s":{SIGNATURE},"m":{{"co":"{}","ct":"1699999999000000000","t":{{"tt":"{}","t":{{"tb":"LAST","tp":"90","cp":false,"is":false}}}},"b":"UNSPECIFIED"}},"s1":{{"s":"{}","rr":"UNSPECIFIED","bs":["1"],"ts":["0"],"ut":"1700000000000000000","af":["0"]}}}}"#,
        l.oi, l.reduce_only, l.instrument, l.buying, l.co, l.trigger, l.status
    )
}
fn open_orders(legs: &[String]) -> String {
    format!(r#"{{"r":[{}]}}"#, legs.join(","))
}
/// Cancels the linked entry and answers its cancel and read-back; returns the
/// actions after the read-back reply.
fn cancel_entry_cancelled_unfilled(e: &mut Engine<Grvt>, ids: &[&str]) -> Vec<Action> {
    let actions = cancel(e, ids);
    let entry_cancel = http(&actions, "cancel_order");
    assert_eq!(
        body(&entry_cancel),
        serde_json::json!({"sa": ACCOUNT, "co": ENTRY})
    );
    let actions = reply(e, &entry_cancel, 200, ACK);
    let read = http(&actions, "v1/order");
    assert_eq!(body(&read), serde_json::json!({"sa": ACCOUNT, "co": ENTRY}));
    reply(e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0"))
}

fn place_bracket(stop_loss: Option<f64>, take_profit: Option<f64>) -> Vec<Value> {
    let mut e = boot();
    let opts = PlaceOrderOpts {
        symbol: "BTC_USDT_PERP".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        amount: 1.,
        price: Some(100.),
        trigger_price: None,
        stop_loss,
        take_profit,
        reduce_only: Some(false),
        time_in_force: Some(TimeInForce::GoodTillCancel),
        trigger_type: None,
        tp_trigger_type: None,
        sl_trigger_type: None,
        client_order_id: None,
        max_slippage_pct: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        close: None,
        stp_mode: None,
        attached_stop_scope: None,
        replaces_order_id: None,
    };
    let mut actions = command(
        &mut e,
        Command::PlaceOrders {
            command: 4,
            orders: vec![opts],
        },
    );
    let mut bodies = vec![];
    while let Some(create) = try_http(&actions, "create_order") {
        bodies.push(body(&create));
        actions = reply(&mut e, &create, 200, r#"{"r":{"oi":"0x00"}}"#);
    }
    bodies
}
fn client(order: &Value) -> String {
    order["o"]["m"]["co"].as_str().unwrap().to_owned()
}

#[test]
fn a_bracket_entry_and_its_legs_share_one_link() {
    let orders = place_bracket(Some(90.), Some(120.));
    let [entry, sl, tp] = &orders[..] else {
        panic!("entry, stop-loss and take-profit")
    };
    let (entry, sl, tp) = (client(entry), client(sl), client(tp));
    for id in [&entry, &sl, &tp] {
        assert_eq!(id.len(), 19, "{id}");
        assert!(id.starts_with("71"), "{id}");
        assert!(id.bytes().all(|b| b.is_ascii_digit()), "{id}");
    }
    assert_eq!(&entry[..17], &sl[..17]);
    assert_eq!(&entry[..17], &tp[..17]);
    assert_eq!(&entry[17..], "13");
    assert_eq!(&sl[17..], "20");
    assert_eq!(&tp[17..], "30");
    assert_eq!(orders[1]["o"]["m"]["t"]["tt"], "STOP_LOSS");
    assert_eq!(orders[2]["o"]["m"]["t"]["tt"], "TAKE_PROFIT");
}

#[test]
fn a_single_leg_bracket_names_only_its_leg() {
    let orders = place_bracket(Some(90.), None);
    assert_eq!(orders.len(), 2);
    assert_eq!(&client(&orders[0])[17..], "11");
    assert_eq!(&client(&orders[1])[17..], "20");
    let orders = place_bracket(None, Some(120.));
    assert_eq!(orders.len(), 2);
    assert_eq!(&client(&orders[0])[17..], "12");
    assert_eq!(&client(&orders[1])[17..], "30");
}

#[test]
fn a_plain_order_stays_out_of_the_link_namespace() {
    let orders = place_bracket(None, None);
    let [plain] = &orders[..] else {
        panic!("one plain order")
    };
    let id = client(plain);
    assert!(!(id.len() == 19 && id.starts_with("71")), "{id}");
}

#[test]
fn a_caller_id_in_the_link_namespace_is_refused_before_any_write() {
    let mut e = boot();
    let opts = PlaceOrderOpts {
        symbol: "BTC_USDT_PERP".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        amount: 1.,
        price: Some(100.),
        trigger_price: None,
        stop_loss: None,
        take_profit: None,
        reduce_only: Some(false),
        time_in_force: Some(TimeInForce::GoodTillCancel),
        trigger_type: None,
        tp_trigger_type: None,
        sl_trigger_type: None,
        client_order_id: Some("7100000000000000000".into()),
        max_slippage_pct: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        close: None,
        stp_mode: None,
        attached_stop_scope: None,
        replaces_order_id: None,
    };
    let actions = command(
        &mut e,
        Command::PlaceOrders {
            command: 9,
            orders: vec![opts],
        },
    );
    let error = failure(&actions);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(try_http(&actions, "create_order").is_none());
}

#[test]
fn cancelling_an_unfilled_linked_entry_cancels_both_legs() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let read = http(&actions, "open_orders");
    assert_eq!(body(&read), serde_json::json!({"sa": ACCOUNT}));
    let actions = reply(
        &mut e,
        &read,
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let first = http(&actions, "cancel_order");
    assert_eq!(
        body(&first),
        serde_json::json!({"sa": ACCOUNT, "oi": SL_NATIVE})
    );
    let actions = reply(&mut e, &first, 200, ACK);
    let second = http(&actions, "cancel_order");
    assert_eq!(
        body(&second),
        serde_json::json!({"sa": ACCOUNT, "oi": TP_NATIVE})
    );
    let actions = reply(&mut e, &second, 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))));
}

#[test]
fn a_partly_filled_entry_in_the_store_keeps_its_legs() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.2);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))));
    assert!(try_http(&actions, "v1/order").is_none());
    assert!(try_http(&actions, "cancel_order").is_none());
}

#[test]
fn a_fill_seen_only_in_the_read_back_keeps_its_legs() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    let actions = reply(&mut e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0.3"));
    assert!(matches!(finished(&actions), Some(Ok(_))));
    assert!(try_http(&actions, "cancel_order").is_none());
}

#[test]
fn an_entry_not_confirmed_cancelled_names_its_legs() {
    for (status, answer) in [
        (200, entry_row(ENTRY, "OPEN", "0")),
        (
            404,
            r#"{"code":1004,"message":"Data Not Found","status":404}"#.to_owned(),
        ),
        (200, entry_row("7112345678901234511", "CANCELLED", "0")),
    ] {
        let mut e = boot();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let read = http(&actions, "v1/order");
        let actions = reply(&mut e, &read, status, &answer);
        let error = failure(&actions);
        assert!(error.message.contains(ENTRY), "{}", error.message);
        assert!(
            error.message.contains("may still be open"),
            "{}",
            error.message
        );
        // The entry's own cancel took effect.
        assert_eq!(error.outcome, None, "{}", error.message);
        assert!(try_http(&actions, "cancel_order").is_none());
    }
}

#[test]
fn a_refused_leg_cancel_names_the_leg_and_the_cascade_continues() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let actions = reply(
        &mut e,
        &http(&actions, "cancel_order"),
        400,
        r#"{"code":2001,"message":"refused","status":400}"#,
    );
    let second = http(&actions, "cancel_order");
    assert_eq!(body(&second)["oi"], TP_NATIVE);
    let actions = reply(&mut e, &second, 200, ACK);
    let error = failure(&actions);
    assert!(
        error
            .message
            .contains(&format!("stop-loss {SL} of cancelled entry {ENTRY}")),
        "{}",
        error.message
    );
    assert!(error.message.contains("may still be open"));
    assert!(!error.message.contains(TP), "{}", error.message);
    assert_eq!(error.outcome, None);
}

#[test]
fn a_lost_leg_cancel_keeps_its_unknown_outcome_and_names_the_leg() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 503, "unavailable");
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let error = failure(&actions);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let text = format!(
        "{} {}",
        error.message,
        error.venue_message.as_deref().unwrap_or_default()
    );
    assert!(text.contains(SL), "{text}");
    assert!(text.contains("may still be open"), "{text}");
}

#[test]
fn a_leg_row_failing_any_identity_check_is_never_cancelled() {
    let cases = [
        Leg {
            reduce_only: false,
            ..sl_leg()
        },
        Leg {
            buying: true,
            ..sl_leg()
        },
        Leg {
            instrument: "ETH_USDT_Perp",
            ..sl_leg()
        },
        Leg {
            trigger: "TAKE_PROFIT",
            ..sl_leg()
        },
    ];
    for bad in cases {
        let mut e = boot();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
        let actions = reply(
            &mut e,
            &http(&actions, "open_orders"),
            200,
            &open_orders(&[leg(&bad), leg(&tp_leg())]),
        );
        let only = http(&actions, "cancel_order");
        assert_eq!(body(&only)["oi"], TP_NATIVE);
        let actions = reply(&mut e, &only, 200, ACK);
        let error = failure(&actions);
        assert!(
            error
                .message
                .contains(&format!("stop-loss of cancelled entry {ENTRY}")),
            "{}",
            error.message
        );
        assert!(error.message.contains("may still be open"));
    }
}

#[test]
fn a_leg_missing_from_open_orders_is_named_never_assumed_gone() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg())]),
    );
    let only = http(&actions, "cancel_order");
    assert_eq!(body(&only)["oi"], SL_NATIVE);
    let actions = reply(&mut e, &only, 200, ACK);
    let error = failure(&actions);
    assert!(
        error
            .message
            .contains(&format!("take-profit of cancelled entry {ENTRY}")),
        "{}",
        error.message
    );
}

#[test]
fn a_failed_leg_read_names_every_leg() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        400,
        r#"{"code":2001,"message":"refused","status":400}"#,
    );
    let error = failure(&actions);
    assert!(error.message.contains("stop-loss"), "{}", error.message);
    assert!(error.message.contains("take-profit"), "{}", error.message);
    assert!(try_http(&actions, "cancel_order").is_none());
}

#[test]
fn a_leg_this_command_cancels_anyway_is_cancelled_once() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    seed_plain(&mut e, SL);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY, SL]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE);
    let actions = reply(&mut e, &tp, 200, ACK);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own), serde_json::json!({"sa": ACCOUNT, "co": SL}));
    let actions = reply(&mut e, &own, 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))));
}

#[test]
fn an_unlinked_entry_cancels_alone() {
    let mut e = boot();
    seed_plain(&mut e, "42");
    let actions = cancel(&mut e, &["42"]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))));
    assert!(try_http(&actions, "v1/order").is_none());
}

#[test]
fn an_entry_known_only_by_native_id_is_read_back_once() {
    const NATIVE: &str = "0x01010104037b0e3a0000000137dc9494";
    // Read-back carries a link: the cascade continues from it.
    let mut e = boot();
    seed_entry(&mut e, NATIVE, None, 0.);
    let actions = cancel(&mut e, &[NATIVE]);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own), serde_json::json!({"sa": ACCOUNT, "oi": NATIVE}));
    let actions = reply(&mut e, &own, 200, ACK);
    let read = http(&actions, "v1/order");
    assert_eq!(
        body(&read),
        serde_json::json!({"sa": ACCOUNT, "oi": NATIVE})
    );
    let actions = reply(&mut e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0"));
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))));

    // A plain client ID rules a bracket out.
    let mut e = boot();
    seed_entry(&mut e, NATIVE, None, 0.);
    let actions = cancel(&mut e, &[NATIVE]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    let actions = reply(&mut e, &read, 200, &entry_row("42", "CANCELLED", "0"));
    // Done at once; the open-orders read here is the routine post-command refresh.
    assert!(matches!(finished(&actions), Some(Ok(_))));
    assert!(try_http(&actions, "cancel_order").is_none());

    // A read-back without a client ID can't rule it out.
    let mut e = boot();
    seed_entry(&mut e, NATIVE, None, 0.);
    let actions = cancel(&mut e, &[NATIVE]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    let row = entry_row("42", "CANCELLED", "0").replace(r#""co":"42","#, "");
    let error = failure(&reply(&mut e, &read, 200, &row));
    assert!(error.message.contains(NATIVE), "{}", error.message);
    assert!(error.message.contains("may still be open"));

    // A failed read-back can't rule it out.
    let mut e = boot();
    seed_entry(&mut e, NATIVE, None, 0.);
    let actions = cancel(&mut e, &[NATIVE]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    let actions = reply(
        &mut e,
        &read,
        404,
        r#"{"code":1004,"message":"Data Not Found","status":404}"#,
    );
    let error = failure(&actions);
    assert!(error.message.contains(NATIVE), "{}", error.message);
    assert!(error.message.contains("may still be open"));
}

#[test]
fn a_later_failure_still_names_unresolved_legs_and_unattempted_cancels() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    seed_plain(&mut e, "42");
    seed_plain(&mut e, "43");
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY, "42", "43"]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg())]),
    );
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own)["co"], "42");
    let actions = reply(
        &mut e,
        &own,
        400,
        r#"{"code":2001,"message":"refused","status":400}"#,
    );
    let error = failure(&actions);
    assert!(
        error
            .message
            .contains(&format!("take-profit of cancelled entry {ENTRY}")),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("Not cancelled, because an earlier cancel failed"),
        "{}",
        error.message
    );
    assert!(error.message.contains("43"), "{}", error.message);
}

#[test]
fn a_leg_the_command_cancelled_first_is_not_reported_missing() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    seed_plain(&mut e, SL);
    let actions = cancel(&mut e, &[SL, ENTRY]);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own)["co"], SL);
    let actions = reply(&mut e, &own, 200, ACK);
    let entry_cancel = http(&actions, "cancel_order");
    assert_eq!(body(&entry_cancel)["co"], ENTRY);
    let actions = reply(&mut e, &entry_cancel, 200, ACK);
    let read = http(&actions, "v1/order");
    let actions = reply(&mut e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0"));
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&tp_leg())]),
    );
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE);
    let actions = reply(&mut e, &tp, 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))));
}

#[test]
fn an_unreadable_client_id_never_rules_a_bracket_out() {
    const NATIVE: &str = "0x01010104037b0e3a0000000137dc9494";
    for (stored, replied) in [
        (None, " "),
        (Some(" "), ENTRY),
        (Some("7100000000000000099"), ENTRY),
        (Some(" "), " "),
    ] {
        let mut e = boot();
        seed_entry(&mut e, NATIVE, stored, 0.);
        let actions = cancel(&mut e, &[NATIVE]);
        let own = http(&actions, "cancel_order");
        assert_eq!(body(&own)["oi"], NATIVE);
        let actions = reply(&mut e, &own, 200, ACK);
        let read = http(&actions, "v1/order");
        assert_eq!(
            body(&read),
            serde_json::json!({"sa": ACCOUNT, "oi": NATIVE})
        );
        let actions = reply(&mut e, &read, 200, &entry_row(replied, "CANCELLED", "0"));
        if replied == ENTRY {
            // The read-back's link cascades.
            assert!(try_http(&actions, "open_orders").is_some());
            assert!(finished(&actions).is_none());
        } else {
            let error = failure(&actions);
            assert!(error.message.contains(NATIVE), "{}", error.message);
            assert!(error.message.contains("may still be open"));
        }
    }
}

#[test]
fn a_refused_entry_cancel_leaves_the_entry_open() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(
        &mut e,
        &http(&actions, "cancel_order"),
        400,
        r#"{"code":2001,"message":"refused","status":400}"#,
    );
    assert!(failure(&actions).message.contains("refused"));
    assert!(try_http(&actions, "v1/order").is_none());
    assert_eq!(e.store().order(ENTRY).unwrap().status, OrderStatus::Open);
}

const ENTRY_NATIVE: &str = "0x01010104037b0e3a0000000137dc9494";
/// The entry's own `v1.order` frame, as its account stream reports it.
fn entry_frame(status: &str, traded: &str, updated_ns: &str) -> String {
    entry_row(ENTRY, status, traded)
        .replacen(r#"{"r":"#, r#"{"s":"v1.order","f":"#, 1)
        .replace("1700000000002000000", updated_ns)
}

#[test]
fn a_fill_frame_during_the_read_back_outranks_its_zero_fill() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    frame(
        &mut e,
        socket,
        &entry_frame("OPEN", "0.2", "1700000000003000000"),
    );
    assert_eq!(e.store().order(ENTRY).unwrap().filled, 0.2);
    // The read-back is older than the fill and reports none.
    let actions = reply(&mut e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0"));
    // Done at once, legs kept; any open-orders read is the routine refresh.
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
    assert!(try_http(&actions, "cancel_order").is_none());
}

#[test]
fn a_fill_frame_between_leg_cancels_keeps_the_other_leg() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let sl = http(&actions, "cancel_order");
    assert_eq!(body(&sl)["oi"], SL_NATIVE);
    frame(
        &mut e,
        socket,
        &format!(
            r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.2","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"77","oi":"{ENTRY_NATIVE}","v":"ORDERBOOK","co":"{ENTRY}","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
        ),
    );
    let actions = reply(&mut e, &sl, 200, ACK);
    assert!(try_http(&actions, "cancel_order").is_none());
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "Entry {ENTRY} filled during the cancel, so its take-profit was kept, but its stop-loss was already cancelled"
        )),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, None);
}

#[test]
fn a_refused_own_leg_cancel_names_the_leg_after_the_cascade() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    seed_plain(&mut e, SL);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY, SL]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE);
    let actions = reply(&mut e, &tp, 200, ACK);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own), serde_json::json!({"sa": ACCOUNT, "co": SL}));
    let actions = reply(
        &mut e,
        &own,
        400,
        r#"{"code":2001,"message":"refused","status":400}"#,
    );
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "stop-loss {SL} of cancelled entry {ENTRY} may still be open"
        )),
        "{}",
        error.message
    );
    assert!(error.presents);
    // The entry and its take-profit were cancelled.
    assert_eq!(error.outcome, None);
}

#[test]
fn a_lost_own_leg_cancel_names_the_leg_and_stays_unknown() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    seed_plain(&mut e, SL);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY, SL]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own)["co"], SL);
    let actions = reply(&mut e, &own, 503, "unavailable");
    let error = failure(&actions);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let text = format!(
        "{} {}",
        error.message,
        error.venue_message.as_deref().unwrap_or_default()
    );
    assert!(
        text.contains(&format!(
            "stop-loss {SL} of cancelled entry {ENTRY} may still be open"
        )),
        "{text}"
    );
}

fn entry_fill(e: &mut Engine<Grvt>, socket: SocketId, co: &str) {
    frame(
        e,
        socket,
        &format!(
            r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.2","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"77","oi":"{ENTRY_NATIVE}","v":"ORDERBOOK","co":"{co}","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
        ),
    );
}
fn assert_unprotected(error: &safe_cex_engine::VenueError, cut: &str) {
    assert!(
        error.message.contains(&format!(
            "Entry {ENTRY} filled during the cancel, but its {cut} already cancelled, so that position may be unprotected"
        )),
        "{}",
        error.message
    );
    assert!(error.presents);
    assert!(
        error.message.contains(NX_UNKNOWN_ORDER_OUTCOME),
        "{}",
        error.message
    );
    // Both legs were cancelled, so the opening clause never says otherwise.
    assert!(
        error.message.starts_with(
            "GRVT cancelled the entry, but a fill during the cancel may have left its position unprotected"
        ),
        "{}",
        error.message
    );
    // The entry and its legs were cancelled.
    assert_eq!(error.outcome, None, "{}", error.message);
}

#[test]
fn a_fill_during_the_final_leg_cancel_names_both_cancelled_legs() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE);
    entry_fill(&mut e, socket, ENTRY);
    let actions = reply(&mut e, &tp, 200, ACK);
    assert_unprotected(&failure(&actions), "stop-loss and take-profit were");
}

#[test]
fn an_order_frame_fill_before_a_later_own_cancel_names_the_cancelled_legs() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    seed_plain(&mut e, "42");
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY, "42"]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own)["co"], "42");
    frame(
        &mut e,
        socket,
        &entry_frame("CANCELLED", "0.2", "1700000000003000000"),
    );
    let actions = reply(&mut e, &own, 200, ACK);
    assert_unprotected(&failure(&actions), "stop-loss and take-profit were");
}

#[test]
fn a_fill_during_a_single_leg_cancel_names_that_leg() {
    const SL_ONLY: &str = "7112345678901234511";
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, SL_ONLY, Some(SL_ONLY), 0.);
    let actions = cancel(&mut e, &[SL_ONLY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(
        &mut e,
        &http(&actions, "v1/order"),
        200,
        &entry_row(SL_ONLY, "CANCELLED", "0"),
    );
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg())]),
    );
    let sl = http(&actions, "cancel_order");
    assert_eq!(body(&sl)["oi"], SL_NATIVE);
    entry_fill(&mut e, socket, SL_ONLY);
    let error = failure(&reply(&mut e, &sl, 200, ACK));
    assert!(
        error.message.contains(&format!(
            "Entry {SL_ONLY} filled during the cancel, but its stop-loss was already cancelled, so that position may be unprotected. Place it again"
        )),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, None);
}

#[test]
fn a_fill_during_the_cascade_leg_cancel_names_it_beside_an_own_leg_cancel() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    seed_plain(&mut e, SL);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY, SL]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE);
    entry_fill(&mut e, socket, ENTRY);
    let actions = reply(&mut e, &tp, 200, ACK);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own)["co"], SL);
    let actions = reply(&mut e, &own, 200, ACK);
    assert_unprotected(&failure(&actions), "take-profit was");
}

/// Fills for orders no cascade can act on, enough to evict the fill-dedup queue
/// and, with an unreadable client ID, to prune the retained entry fills.
fn unrelated_fills(e: &mut Engine<Grvt>, socket: SocketId, co: &str) {
    for n in 0..1_500 {
        frame(
            e,
            socket,
            &format!(
                r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.01","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"9{n}","oi":"0x09{n:030}","v":"ORDERBOOK","co":"{co}","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
            ),
        );
    }
}

/// Answers the read-back cancelled with zero fill, and any leg read with both
/// legs open: a retained fill means no leg cancel is sent.
fn assert_legs_kept(e: &mut Engine<Grvt>, read: &HttpRequest, case: &str) {
    let actions = reply(e, read, 200, &entry_row(ENTRY, "CANCELLED", "0"));
    // Done at once, legs kept; any open-orders read is the routine refresh.
    let actions = match (finished(&actions), try_http(&actions, "open_orders")) {
        (None, Some(legs)) => reply(
            e,
            &legs,
            200,
            &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
        ),
        _ => actions,
    };
    assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
    assert!(
        matches!(finished(&actions), Some(Ok(_))),
        "{case}: {actions:?}"
    );
}

#[test]
fn entry_fill_evidence_outlives_fill_dedup_eviction() {
    for (co, stored) in [("42", true), ("0", true), ("0", false)] {
        let (mut e, socket) = authenticated();
        if stored {
            seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        }
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let read = http(&actions, "v1/order");
        entry_fill(&mut e, socket, ENTRY);
        // Only the running cascade holds the unstored entry's fill.
        unrelated_fills(&mut e, socket, co);
        assert_legs_kept(&mut e, &read, &format!("co {co}, stored {stored}"));
    }
}

#[test]
fn an_entry_fill_before_the_cancel_outlives_fill_dedup_eviction() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    entry_fill(&mut e, socket, ENTRY);
    unrelated_fills(&mut e, socket, "0");
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert_legs_kept(
        &mut e,
        &http(&actions, "v1/order"),
        "fill before the cancel",
    );
}

#[test]
fn a_lost_cancel_by_native_id_never_calls_the_order_an_entry() {
    let mut e = boot();
    let actions = cancel(&mut e, &[SL_NATIVE]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 503, "unavailable");
    let error = failure(&actions);
    let text = format!(
        "{} {}",
        error.message,
        error.venue_message.as_deref().unwrap_or_default()
    );
    assert!(!text.contains(&format!("entry {SL_NATIVE}")), "{text}");
    assert!(
        text.contains(&format!(
            "order {SL_NATIVE} was cancelled unfilled (not confirmed), so if it was a bracket entry"
        )),
        "{text}"
    );
}

/// Codex #3989 probe 1, and Claude's evicted-native case: an entry fill carrying
/// only its native ID arrives before the read-back names that ID, then a flood
/// of unattributed fills. The running cascade keeps it whatever is pruned.
#[test]
fn a_native_only_entry_fill_outlives_a_flood_during_the_read_back() {
    for stored in [false, true] {
        let (mut e, socket) = authenticated();
        if stored {
            // Its native ID is unknown to the session, as after identity eviction.
            seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        }
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let read = http(&actions, "v1/order");
        entry_fill(&mut e, socket, "0");
        unrelated_fills(&mut e, socket, "0");
        assert_legs_kept(&mut e, &read, &format!("stored {stored}"));
    }
}

/// Past its cap the cascade can no longer rule a fill out, so it cancels no leg
/// and names them instead.
#[test]
fn a_fill_the_cascade_cannot_rule_out_keeps_and_names_the_legs() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    unrelated_fills(&mut e, socket, "0");
    let actions = reply(&mut e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0"));
    assert!(try_http(&actions, "cancel_order").is_none());
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled (too many fills arrived during the cancel to rule one out), so any stop-loss or take-profit placed with it may still be open"
        )),
        "{}",
        error.message
    );
}

/// Codex #3989 probe 2: a census removes the cancelled entry while its final leg
/// cancel is in flight, so its tombstone drops the delayed fill frame. The
/// cascade saw that execution before the gate, so the command can't succeed.
#[test]
fn a_census_during_the_cascade_never_hides_the_entrys_delayed_fill() {
    let (mut e, socket) = authenticated();
    e.handle(
        NOW + 3.,
        Event::WsMessage {
            socket,
            text: &entry_frame("OPEN", "0", "1700000000001000000"),
        },
    );
    let timers: Vec<TimerId> = drain(&mut e)
        .into_iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, .. } => Some(timer),
            _ => None,
        })
        .collect();
    assert_eq!(e.store().order(ENTRY).unwrap().status, OrderStatus::Open);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(
        &mut e,
        &http(&actions, "v1/order"),
        200,
        &entry_row(ENTRY, "CANCELLED", "0"),
    );
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE);
    let mut census = Vec::new();
    for timer in timers {
        e.handle(NOW + 1005., Event::TimerFired { timer });
        census.extend(drain(&mut e));
    }
    reply(&mut e, &http(&census, "open_orders"), 200, r#"{"r":[]}"#);
    assert!(
        e.store().order(ENTRY).is_none(),
        "the census removed the entry"
    );
    frame(
        &mut e,
        socket,
        &entry_frame("CANCELLED", "0.2", "1700000000004000000"),
    );
    let actions = reply(&mut e, &tp, 200, ACK);
    assert_unprotected(&failure(&actions), "stop-loss and take-profit were");
}

/// Codex #3989 probe 3: twenty entries each fill during their final leg cancel.
/// Their detail overflows the budget, and the compact form still warns that
/// those positions may be unprotected, without claiming a leg is still open.
#[test]
fn a_compacted_bulk_cancel_keeps_the_unprotected_warning() {
    let (mut e, socket) = authenticated();
    let entries: Vec<String> = (0..20u64)
        .map(|n| format!("71{:015}13", 100_000_000_000_000 + n))
        .collect();
    for id in &entries {
        seed_entry(&mut e, id, Some(id), 0.);
    }
    let ids: Vec<&str> = entries.iter().map(String::as_str).collect();
    let mut actions = cancel(&mut e, &ids);
    for (n, id) in entries.iter().enumerate() {
        let stem = &id[..17];
        let native = format!("0x01010104037b0e3a00000001{n:08x}");
        let (sl, tp) = (format!("{stem}20"), format!("{stem}30"));
        let sl_native = format!("0x0103010403f51eb20000000{:09x}", 2 * n);
        let tp_native = format!("0x0103010403f51eb20000000{:09x}", 2 * n + 1);
        let own = http(&actions, "cancel_order");
        assert_eq!(body(&own)["co"], id.as_str());
        let step = reply(&mut e, &own, 200, ACK);
        let row = entry_row(id, "CANCELLED", "0").replace(ENTRY_NATIVE, &native);
        let step = reply(&mut e, &http(&step, "v1/order"), 200, &row);
        let legs = [
            leg(&Leg {
                co: &sl,
                oi: &sl_native,
                ..sl_leg()
            }),
            leg(&Leg {
                co: &tp,
                oi: &tp_native,
                ..tp_leg()
            }),
        ];
        let step = reply(
            &mut e,
            &http(&step, "open_orders"),
            200,
            &open_orders(&legs),
        );
        let step = reply(&mut e, &http(&step, "cancel_order"), 200, ACK);
        let last = http(&step, "cancel_order");
        assert_eq!(body(&last)["oi"], tp_native.as_str());
        frame(
            &mut e,
            socket,
            &format!(
                r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.2","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"8{n}","oi":"{native}","v":"ORDERBOOK","co":"{id}","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
            ),
        );
        actions = reply(&mut e, &last, 200, ACK);
    }
    let error = failure(&actions);
    let text = &error.message;
    assert!(text.contains(&format!("Entries {}", entries[0])), "{text}");
    assert!(
        text.contains("so those positions may be unprotected. Check which of their stop-loss and take-profit orders remain, and place again only those that are gone"),
        "{text}"
    );
    assert!(!text.contains("may still be open"), "{text}");
    assert!(
        text.contains(&format!(
            "{NX_UNKNOWN_ORDER_OUTCOME} Entries {}",
            entries[0]
        )),
        "{text}"
    );
    assert!(
        text.starts_with(
            "GRVT cancelled the entry, but a fill during the cancel may have left its position unprotected"
        ),
        "{text}"
    );
    assert!(error.presents);
    assert_eq!(error.outcome, None);
}

/// The entry as one order row, at `updated_ns`, with `native` as its order ID.
fn entry_order(co: &str, native: &str, status: &str, traded: &str, updated_ns: &str) -> String {
    let row = entry_row(co, status, traded)
        .replace(ENTRY_NATIVE, native)
        .replace("1700000000002000000", updated_ns);
    row[r#"{"r":"#.len()..row.len() - 1].to_owned()
}

/// Codex #3989 round 4, probe 1: the cascade's own open-orders reply reports the
/// entry's execution. It reaches the watch before the legs are checked.
#[test]
fn an_entry_fill_in_the_cascades_own_leg_read_keeps_its_legs() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let filled = entry_order(ENTRY, ENTRY_NATIVE, "OPEN", "0.2", "1700000000003000000");
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg()), filled]),
    );
    assert!(try_http(&actions, "cancel_order").is_none(), "{actions:?}");
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
}

/// Codex #3989 round 4, probe 2: a later entry's leg read reports an earlier
/// entry's execution after that entry's legs were cancelled. It is named.
#[test]
fn an_earlier_entrys_fill_in_a_later_leg_read_is_named() {
    const SECOND: &str = "7198765432109876513";
    const SECOND_NATIVE: &str = "0x01010104037b0e3a0000000137dc9495";
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    seed_entry(&mut e, SECOND, Some(SECOND), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY, SECOND]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let own = http(&actions, "cancel_order");
    assert_eq!(body(&own)["co"], SECOND);
    let actions = reply(&mut e, &own, 200, ACK);
    let row = format!(
        r#"{{"r":{}}}"#,
        entry_order(
            SECOND,
            SECOND_NATIVE,
            "CANCELLED",
            "0",
            "1700000000002000000"
        )
    );
    let actions = reply(&mut e, &http(&actions, "v1/order"), 200, &row);
    let (second_sl, second_tp) = ("7198765432109876520", "7198765432109876530");
    let legs = [
        leg(&Leg {
            co: second_sl,
            oi: "0x0103010403f51eb200000000000438b1",
            ..sl_leg()
        }),
        leg(&Leg {
            co: second_tp,
            oi: "0x0103010403e4073500000000000438b2",
            ..tp_leg()
        }),
        entry_order(
            ENTRY,
            ENTRY_NATIVE,
            "CANCELLED",
            "0.2",
            "1700000000003000000",
        ),
    ];
    let mut actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&legs),
    );
    while let Some(leg_cancel) = try_http(&actions, "cancel_order") {
        actions = reply(&mut e, &leg_cancel, 200, ACK);
    }
    assert_unprotected(&failure(&actions), "stop-loss and take-profit were");
}

/// Codex #3989 round 4, probe 3: a leg cancel answered without an
/// acknowledgement is not known to have landed, so the command is Unknown.
#[test]
fn a_leg_cancel_without_an_acknowledgement_is_unknown() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = reply(
        &mut e,
        &http(&actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    let sl = http(&actions, "cancel_order");
    assert_eq!(body(&sl)["oi"], SL_NATIVE);
    let actions = reply(&mut e, &sl, 200, r#"{"r":{}}"#);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "stop-loss {SL} of cancelled entry {ENTRY} may still be open"
        )),
        "{}",
        error.message
    );
    assert!(error.presents);
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{}", error.message);
}

fn sequenced_fill(co: &str, native: &str, trade: &str, sequence: u64) -> String {
    format!(
        r#"{{"s":"v1.fill","sn":"{sequence}","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.2","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"{trade}","oi":"{native}","v":"ORDERBOOK","co":"{co}","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
    )
}

/// Claude #3989 round 4: the entry's fill arrives one frame past a lost one
/// during the final leg cancel. The sequence gate reconnects, but the cascade
/// saw the execution first. Sequence 2 is the no-gap control.
#[test]
fn an_entry_fill_past_a_sequence_gap_is_named() {
    for sequence in [2, 3] {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        frame(&mut e, socket, &sequenced_fill("42", "0x0901", "61", 1));
        let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
        let actions = reply(
            &mut e,
            &http(&actions, "open_orders"),
            200,
            &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
        );
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let tp = http(&actions, "cancel_order");
        assert_eq!(body(&tp)["oi"], TP_NATIVE);
        frame(
            &mut e,
            socket,
            &sequenced_fill(ENTRY, ENTRY_NATIVE, "77", sequence),
        );
        let actions = reply(&mut e, &tp, 200, ACK);
        assert_unprotected(&failure(&actions), "stop-loss and take-profit were");
    }
}

/// Claude #3989 round 4: the private stream gaps on an unrelated frame, or
/// closes, during the final leg cancel, so the entry's fill never arrives. The
/// cascade can't rule it out and names the cancelled legs.
#[test]
fn a_private_stream_break_during_the_cascade_names_the_cancelled_legs() {
    for close in [false, true] {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        frame(&mut e, socket, &sequenced_fill("42", "0x0901", "61", 1));
        let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
        let actions = reply(
            &mut e,
            &http(&actions, "open_orders"),
            200,
            &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
        );
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let tp = http(&actions, "cancel_order");
        if close {
            e.handle(NOW + 3., Event::WsClosed { socket, code: 1006 });
            drain(&mut e);
        } else {
            frame(&mut e, socket, &sequenced_fill("42", "0x0901", "62", 3));
            // Dropped: the gap retired this socket.
            frame(
                &mut e,
                socket,
                &sequenced_fill(ENTRY, ENTRY_NATIVE, "77", 4),
            );
        }
        let error = failure(&reply(&mut e, &tp, 200, ACK));
        assert!(
            error.message.contains(&format!(
                "Entry {ENTRY} may have filled (GRVT’s private stream dropped updates) during the cancel, but its stop-loss and take-profit were already cancelled, so if it filled that position may be unprotected"
            )),
            "close {close}: {}",
            error.message
        );
        assert!(error.presents);
        assert_eq!(error.outcome, None, "{}", error.message);
    }
}

/// NX keeps a toast on screen only when its text holds one of these phrases
/// (`UNMANAGED_ORDER_PHRASES` and `UNKNOWN_ORDER_OUTCOME_MESSAGE` in
/// tealstreet-next's `unmanagedOrderRisk.ts`). Every cascade warning must.
const NX_UNKNOWN_ORDER_OUTCOME: &str =
    "We couldn’t confirm this order. Check Open Orders and Positions before trying again.";
fn assert_nx_keeps(message: &str) {
    assert!(
        message.contains("may still be open") || message.contains(NX_UNKNOWN_ORDER_OUTCOME),
        "{message}"
    );
}

/// The entry's legs are both open; answers the leg read and returns the actions.
fn answer_legs(e: &mut Engine<Grvt>, actions: &[Action]) -> Vec<Action> {
    reply(
        e,
        &http(actions, "open_orders"),
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    )
}

/// Codex #3989 round 5, finding 4: an unprotected-only warning opens its note
/// with NX's exact unknown-outcome text, and only an unprotected one does.
#[test]
fn every_cascade_warning_keeps_its_nx_persistence_phrase() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = answer_legs(&mut e, &actions);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let tp = http(&actions, "cancel_order");
    entry_fill(&mut e, socket, ENTRY);
    let error = failure(&reply(&mut e, &tp, 200, ACK));
    assert!(
        !error.message.contains("may still be open"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains(&format!(
            "{NX_UNKNOWN_ORDER_OUTCOME} Entry {ENTRY} filled during the cancel"
        )),
        "{}",
        error.message
    );

    // A leg that may still be open says so, and claims no unknown outcome.
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = answer_legs(&mut e, &actions);
    let actions = reply(
        &mut e,
        &http(&actions, "cancel_order"),
        400,
        r#"{"code":2001,"message":"refused","status":400}"#,
    );
    let error = failure(&reply(&mut e, &http(&actions, "cancel_order"), 200, ACK));
    assert_nx_keeps(&error.message);
    assert!(
        !error.message.contains(NX_UNKNOWN_ORDER_OUTCOME),
        "{}",
        error.message
    );
}

/// Codex #3989 round 5, finding 1: a census turns the entry into a lost order
/// and tombstone, so its lifecycle gate drops the CANCELLED/0.2 frame before any
/// command runs. That execution was retained before the gate, so a later
/// cancel's stale zero-fill read-back can't cancel the legs.
#[test]
fn an_execution_a_gate_dropped_before_the_cancel_keeps_its_legs() {
    let (mut e, socket) = authenticated();
    e.handle(
        NOW + 3.,
        Event::WsMessage {
            socket,
            text: &entry_frame("OPEN", "0", "1700000000001000000"),
        },
    );
    let timers: Vec<TimerId> = drain(&mut e)
        .into_iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, .. } => Some(timer),
            _ => None,
        })
        .collect();
    let mut census = Vec::new();
    for timer in timers {
        e.handle(NOW + 1005., Event::TimerFired { timer });
        census.extend(drain(&mut e));
    }
    reply(&mut e, &http(&census, "open_orders"), 200, r#"{"r":[]}"#);
    assert!(e.store().order(ENTRY).is_none(), "the census removed it");
    frame(
        &mut e,
        socket,
        &entry_frame("CANCELLED", "0.2", "1700000000003000000"),
    );
    // Control: the tombstone dropped the frame, as on master.
    assert_eq!(e.store().lost_order(ENTRY).map(|o| o.filled), Some(0.));
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert_legs_kept(
        &mut e,
        &http(&actions, "v1/order"),
        "gated before the cancel",
    );
}

/// A fill frame for the entry whose price is missing: its IDs and size are
/// readable, so it names the entry without proving its fill.
fn fill_without_price(co: &str) -> String {
    format!(
        r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.2","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"77","oi":"{ENTRY_NATIVE}","v":"ORDERBOOK","co":"{co}","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
    )
}

/// Codex #3989 round 5, finding 2: an execution report that can't be read in
/// full puts the cascade in doubt, never reads as no fill. A readable fill is
/// the control.
#[test]
fn an_unreadable_execution_report_puts_the_cascade_in_doubt() {
    let ambiguous = "GRVT reported a fill that couldn’t be matched to it for certain";
    let unreadable = "GRVT sent an execution update that couldn’t be read";
    for (report, reason) in [
        (fill_without_price(ENTRY), ambiguous),
        (
            r#"{"s":"v1.fill","f":{"i":"BTC_USDT_Perp","co":{},"s":"0.2","s1":"0xc73c0c2538fd9b833d20933ccc88fdaa74fcb0d0"}}"#.to_owned(),
            unreadable,
        ),
        (
            entry_frame("CANCELLED", "x", "1700000000003000000"),
            unreadable,
        ),
    ] {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
        let actions = answer_legs(&mut e, &actions);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let tp = http(&actions, "cancel_order");
        assert_eq!(body(&tp)["oi"], TP_NATIVE);
        frame(&mut e, socket, &report);
        let error = failure(&reply(&mut e, &tp, 200, ACK));
        assert!(
            error.message.contains(&format!(
                "{NX_UNKNOWN_ORDER_OUTCOME} Entry {ENTRY} may have filled ({reason}) during the cancel, but its stop-loss and take-profit were already cancelled, so if it filled that position may be unprotected"
            )),
            "{report}: {}",
            error.message
        );
        assert_eq!(error.outcome, None, "{}", error.message);
    }
}

/// Finding 2 between commands: an unreadable report before the cancel keeps
/// the next cascade from ruling a fill out until a census on the live stream
/// has read the account again; then the cascade runs as usual.
#[test]
fn an_unreadable_report_before_the_cancel_holds_until_a_census() {
    let ambiguous = "GRVT reported a fill that couldn’t be matched to it for certain";
    let unreadable = "GRVT sent an execution update that couldn’t be read";
    for (report, reason) in [
        (fill_without_price(ENTRY), ambiguous),
        (
            r#"{"s":"v1.fill","f":{"i":"BTC_USDT_Perp","co":{},"s":"0.2","s1":"0xc73c0c2538fd9b833d20933ccc88fdaa74fcb0d0"}}"#.to_owned(),
            unreadable,
        ),
    ] {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        frame(&mut e, socket, &report);
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let read = http(&actions, "v1/order");
        let actions = reply(&mut e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0"));
        assert!(try_http(&actions, "cancel_order").is_none());
        let error = failure(&actions);
        assert!(
            error.message.contains(&format!(
                "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled ({reason}), so any stop-loss or take-profit placed with it may still be open"
            )),
            "{report}: {}",
            error.message
        );
    }

    // A census on the live stream reads what the unreadable frame may have hidden.
    let (mut e, socket) = authenticated();
    frame(
        &mut e,
        socket,
        r#"{"s":"v1.fill","f":{"i":"BTC_USDT_Perp","co":{},"s":"0.2","s1":"0xc73c0c2538fd9b833d20933ccc88fdaa74fcb0d0"}}"#,
    );
    e.handle(
        NOW + 3.,
        Event::WsMessage {
            socket,
            text: &entry_frame("OPEN", "0", "1700000000001000000"),
        },
    );
    let timers: Vec<TimerId> = drain(&mut e)
        .into_iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, .. } => Some(timer),
            _ => None,
        })
        .collect();
    let mut census = Vec::new();
    for timer in timers {
        e.handle(NOW + 1005., Event::TimerFired { timer });
        census.extend(drain(&mut e));
    }
    let row = entry_row(ENTRY, "OPEN", "0");
    reply(
        &mut e,
        &http(&census, "open_orders"),
        200,
        &format!("{{\"r\":[{}]}}", &row[r#"{"r":"#.len()..row.len() - 1]),
    );
    assert_eq!(e.store().order(ENTRY).map(|o| o.filled), Some(0.));
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(
        &mut e,
        &http(&actions, "v1/order"),
        200,
        &entry_row(ENTRY, "CANCELLED", "0"),
    );
    let actions = answer_legs(&mut e, &actions);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
}

/// The deferred stream option: a cascade that starts without a live private
/// stream, never connected or already closed, can't see a fill during the
/// cancel, so it keeps and names the legs. A plain cancel is unaffected.
#[test]
fn a_cascade_without_a_live_private_stream_keeps_and_names_the_legs() {
    for closed in [false, true] {
        let mut e = if closed {
            let (mut e, socket) = authenticated();
            e.handle(NOW + 2., Event::WsClosed { socket, code: 1006 });
            drain(&mut e);
            e
        } else {
            boot_with_socket().0
        };
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let actions = reply(
            &mut e,
            &http(&actions, "v1/order"),
            200,
            &entry_row(ENTRY, "CANCELLED", "0"),
        );
        assert!(try_http(&actions, "cancel_order").is_none());
        let error = failure(&actions);
        assert!(
            error.message.contains(&format!(
                "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled (GRVT’s private stream wasn’t live), so any stop-loss or take-profit placed with it may still be open"
            )),
            "closed {closed}: {}",
            error.message
        );
        assert_eq!(error.outcome, None, "{}", error.message);
    }
    let mut e = boot_with_socket().0;
    seed_plain(&mut e, "42");
    let actions = cancel(&mut e, &["42"]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
}

/// The entry's order frame as `account` reports it: `native`, an older creation
/// time, 0.2 traded, and `selector` when given.
fn other_lifecycle(account: Option<&str>, selector: Option<&str>, native: &str) -> String {
    let row = entry_order(ENTRY, native, "CANCELLED", "0.2", "1700000000003000000")
        .replace("1699999999000000000", "1699999998000000000");
    let row = match account {
        Some(account) => row.replace(
            &format!(r#""sa":"{ACCOUNT}""#),
            &format!(r#""sa":"{account}""#),
        ),
        None => row.replace(&format!(r#""sa":"{ACCOUNT}","#), ""),
    };
    match selector {
        Some(selector) => format!(r#"{{"s":"v1.order","s1":"{selector}","f":{row}}}"#),
        None => format!(r#"{{"s":"v1.order","f":{row}}}"#),
    }
}

/// Codex #3989 round 5, finding 3: an order frame reusing the entry's client
/// ID arrives before the leg read. Another subaccount's, by `sa` or selector,
/// is never this entry's fill, so the cascade cancels both legs. One this
/// account owns under another native ID, or one whose account is contradictory,
/// may be, so it keeps and names the legs.
#[test]
fn only_this_accounts_report_of_this_entry_counts_as_its_fill() {
    const OTHER: &str = "9007199254740994";
    const OTHER_NATIVE: &str = "0x01010104037b0e3a0000000137dc0001";
    let foreign = format!("{OTHER}-BTC_USDT_Perp");
    let ours = format!("{ACCOUNT}-BTC_USDT_Perp");
    for (report, cancelled) in [
        (other_lifecycle(Some(OTHER), None, OTHER_NATIVE), true),
        (other_lifecycle(None, Some(&foreign), OTHER_NATIVE), true),
        (
            other_lifecycle(Some(OTHER), Some(&foreign), ENTRY_NATIVE),
            true,
        ),
        (other_lifecycle(Some(ACCOUNT), None, OTHER_NATIVE), false),
        (other_lifecycle(None, Some(&ours), OTHER_NATIVE), false),
        (
            other_lifecycle(Some(ACCOUNT), Some(&foreign), ENTRY_NATIVE),
            false,
        ),
    ] {
        let (mut e, socket) = authenticated();
        frame(
            &mut e,
            socket,
            &entry_frame("OPEN", "0", "1700000000001000000"),
        );
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let actions = reply(
            &mut e,
            &http(&actions, "v1/order"),
            200,
            &entry_row(ENTRY, "CANCELLED", "0"),
        );
        let legs = http(&actions, "open_orders");
        frame(&mut e, socket, &report);
        // Control: the lifecycle gate left the entry unfilled.
        assert_eq!(
            e.store()
                .order(ENTRY)
                .or(e.store().lost_order(ENTRY))
                .map(|o| o.filled),
            Some(0.),
            "{report}"
        );
        let actions = reply(
            &mut e,
            &legs,
            200,
            &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
        );
        if cancelled {
            let sl = http(&actions, "cancel_order");
            assert_eq!(body(&sl)["oi"], SL_NATIVE, "{report}");
            let actions = reply(&mut e, &sl, 200, ACK);
            let tp = http(&actions, "cancel_order");
            assert_eq!(body(&tp)["oi"], TP_NATIVE, "{report}");
            let actions = reply(&mut e, &tp, 200, ACK);
            assert!(
                matches!(finished(&actions), Some(Ok(_))),
                "{report}: {actions:?}"
            );
        } else {
            assert!(try_http(&actions, "cancel_order").is_none(), "{report}");
            let error = failure(&actions);
            assert!(
                error.message.contains(&format!(
                    "stop-loss {SL} of cancelled entry {ENTRY} wasn’t cancelled, so it may still be open: the entry may have filled (GRVT reported a fill that couldn’t be matched to it for certain)"
                )),
                "{report}: {}",
                error.message
            );
            assert!(error.message.contains(TP), "{}", error.message);
        }
    }
}

/// The same row without GRVT's signature: the shape the fixtures had before.
fn unsigned(row: String) -> String {
    row.replace(&format!(r#""s":{SIGNATURE},"#), "")
}
/// Cancels the linked entry with its read-back and both legs' rows passed
/// through `rows`; returns the actions after the final leg cancel's ACK.
fn cascade_with(e: &mut Engine<Grvt>, rows: fn(String) -> String, case: &str) -> Vec<Action> {
    let actions = cancel(e, &[ENTRY]);
    let actions = reply(e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    let actions = reply(e, &read, 200, &rows(entry_row(ENTRY, "CANCELLED", "0")));
    let legs = rows(open_orders(&[leg(&sl_leg()), leg(&tp_leg())]));
    let actions = reply(e, &http(&actions, "open_orders"), 200, &legs);
    let sl = http(&actions, "cancel_order");
    assert_eq!(body(&sl)["oi"], SL_NATIVE, "{case}");
    let actions = reply(e, &sl, 200, ACK);
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE, "{case}");
    reply(e, &tp, 200, ACK)
}
/// A plain order's fill, as GRVT's lite `v1.fill` documents it.
fn plain_fill(signed: bool) -> String {
    let signer = if signed {
        format!(r#","s1":"{SIGNER}""#)
    } else {
        String::new()
    };
    format!(
        r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.2","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"4242","oi":"0x0101010403000000000000000000002a","v":"ORDERBOOK","co":"42"{signer},"b":"UNSPECIFIED","ir1":false}}}}"#
    )
}

/// Claude #3989 round 6: GRVT's lite rows reuse `s` and `s1`, an order's
/// signature and state but a fill's size and signer. On realistic signed rows
/// a routine cancel and a healthy-stream cascade succeed as on master, whatever
/// signed frame came first. Probes 1–3 and their two controls.
#[test]
fn signed_lite_rows_cancel_as_on_master() {
    let signature = format!(r#""s":{SIGNATURE}"#);
    assert!(entry_row(ENTRY, "CANCELLED", "0").contains(&signature));
    assert!(leg(&sl_leg()).contains(&signature));
    assert!(plain_fill(true).contains(&format!(r#""s1":"{SIGNER}""#)));

    // A routine cancel of a plain order.
    let mut e = boot();
    seed_plain(&mut e, "42");
    let actions = cancel(&mut e, &["42"]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");

    type Before = fn(&mut Engine<Grvt>, SocketId);
    type Rows = fn(String) -> String;
    let cases: [(&str, Before, Rows); 5] = [
        ("signed read-back and legs", |_, _| {}, |row| row),
        (
            "a signed plain order frame first",
            |e, socket| {
                let row = entry_row("42", "OPEN", "0")
                    .replace(ENTRY_NATIVE, "0x0101010403000000000000000000002a")
                    .replacen(r#"{"r":"#, r#"{"s":"v1.order","f":"#, 1);
                assert!(row.contains(&format!(r#""s":{SIGNATURE}"#)));
                frame(e, socket, &row);
                // Control: the store accepted it.
                assert_eq!(e.store().order("42").unwrap().status, OrderStatus::Open);
            },
            |row| row,
        ),
        (
            "a documented plain fill with its signer first",
            |e, socket| {
                seed_plain(e, "42");
                frame(e, socket, &plain_fill(true));
            },
            |row| row,
        ),
        (
            "control: the plain fill without a signer",
            |e, socket| {
                seed_plain(e, "42");
                frame(e, socket, &plain_fill(false));
            },
            |row| row,
        ),
        ("control: unsigned rows", |_, _| {}, unsigned),
    ];
    for (case, before, rows) in cases {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        before(&mut e, socket);
        let actions = cascade_with(&mut e, rows, case);
        assert!(
            matches!(finished(&actions), Some(Ok(_))),
            "{case}: {actions:?}"
        );
    }
}

/// Claude #3989 round 6: a signed report of the entry's own execution still
/// proves its fill, by order frame or by fill frame.
#[test]
fn a_signed_entry_execution_still_reads_as_filled() {
    let fill = |e: &mut Engine<Grvt>, socket: SocketId| entry_fill(e, socket, ENTRY);
    let order = |e: &mut Engine<Grvt>, socket: SocketId| {
        frame(
            e,
            socket,
            &entry_frame("CANCELLED", "0.2", "1700000000003000000"),
        )
    };
    let reports: [fn(&mut Engine<Grvt>, SocketId); 2] = [fill, order];
    for report in reports {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
        let actions = answer_legs(&mut e, &actions);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let tp = http(&actions, "cancel_order");
        report(&mut e, socket);
        assert_unprotected(
            &failure(&reply(&mut e, &tp, 200, ACK)),
            "stop-loss and take-profit were",
        );
    }
}

/// A readable fill naming the entry's exact native ID under another order's
/// client ID: it can't be the entry's fill, nor ruled out.
fn contradicting_fill(co: &str, native: &str) -> String {
    format!(
        r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.2","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"7878","oi":"{native}","v":"ORDERBOOK","co":"{co}","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
    )
}

/// Codex #3989 round 6, finding 1: a report naming the entry's native ID under
/// a client ID that rules a bracket out contradicts itself, so it raises doubt
/// rather than proving nothing. `co="0"` is the native-only control; another
/// order's native and a leg's own fill stay ignored.
#[test]
fn a_report_contradicting_the_entrys_identity_raises_doubt() {
    let ambiguous = "GRVT reported a fill that couldn’t be matched to it for certain";
    // During the final leg cancel.
    for (co, reason) in [("42", ambiguous), ("0", "")] {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
        let actions = answer_legs(&mut e, &actions);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let tp = http(&actions, "cancel_order");
        frame(&mut e, socket, &contradicting_fill(co, ENTRY_NATIVE));
        let error = failure(&reply(&mut e, &tp, 200, ACK));
        if reason.is_empty() {
            assert_unprotected(&error, "stop-loss and take-profit were");
        } else {
            assert!(
                error.message.contains(&format!(
                    "{NX_UNKNOWN_ORDER_OUTCOME} Entry {ENTRY} may have filled ({reason}) during the cancel, but its stop-loss and take-profit were already cancelled, so if it filled that position may be unprotected"
                )),
                "co {co}: {}",
                error.message
            );
        }
    }
    // Before the leg read answers: no leg is cancelled.
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let legs = http(&actions, "open_orders");
    frame(&mut e, socket, &contradicting_fill("42", ENTRY_NATIVE));
    let actions = reply(
        &mut e,
        &legs,
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    assert!(try_http(&actions, "cancel_order").is_none());
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "stop-loss {SL} of cancelled entry {ENTRY} wasn’t cancelled, so it may still be open: the entry may have filled ({ambiguous})"
        )),
        "{}",
        error.message
    );
    // Controls: another order's fill, and the take-profit's own fill during
    // the stop-loss cancel, prove nothing of the entry.
    for report in [
        contradicting_fill("42", "0x0101010403000000000000000000002a"),
        contradicting_fill(TP, TP_NATIVE),
    ] {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
        let actions = answer_legs(&mut e, &actions);
        let sl = http(&actions, "cancel_order");
        frame(&mut e, socket, &report);
        let actions = reply(&mut e, &sl, 200, ACK);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        assert!(
            matches!(finished(&actions), Some(Ok(_))),
            "{report}: {actions:?}"
        );
    }
}

/// Codex #3989 round 6, finding 1 between commands: the contradicting report
/// arrives before the cancel, while the entry is known by its native ID.
#[test]
fn a_contradicting_report_before_the_cancel_keeps_the_legs() {
    let (mut e, socket) = authenticated();
    frame(
        &mut e,
        socket,
        &entry_frame("OPEN", "0", "1700000000001000000"),
    );
    frame(&mut e, socket, &contradicting_fill("42", ENTRY_NATIVE));
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(
        &mut e,
        &http(&actions, "v1/order"),
        200,
        &entry_row(ENTRY, "CANCELLED", "0"),
    );
    assert!(try_http(&actions, "cancel_order").is_none());
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled (GRVT reported a fill that couldn’t be matched to it for certain)"
        )),
        "{}",
        error.message
    );
}

/// Codex #3989 round 6, finding 2: contradicting reports naming one order are
/// collapsed, but a flood of them mid-command never takes the running cascade's
/// own copy of the entry's fill. The flood names another live linked order, so only the
/// entry's fill can keep its legs.
#[test]
fn a_running_cascade_keeps_its_fill_past_retention_eviction() {
    const OTHER: &str = "7112345678901234613";
    const OTHER_NATIVE: &str = "0x01010104037b0e3a0000000137dc0002";
    let (mut e, socket) = authenticated();
    frame(
        &mut e,
        socket,
        &entry_row(OTHER, "OPEN", "0")
            .replace(ENTRY_NATIVE, OTHER_NATIVE)
            .replacen(r#"{"r":"#, r#"{"s":"v1.order","f":"#, 1),
    );
    assert!(e.store().order(OTHER).is_some());
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    entry_fill(&mut e, socket, ENTRY);
    for n in 0..2_000 {
        frame(
            &mut e,
            socket,
            &contradicting_fill(&format!("x{n}"), OTHER_NATIVE).replace("7878", &format!("6{n}")),
        );
    }
    assert_legs_kept(&mut e, &read, "eviction during the cancel");
}

/// Eleven perpetuals, so a busy account holds at most 94 entries on each.
const BUSY: [&str; 11] = [
    "BTC", "ETH", "SOL", "XRP", "DOGE", "ADA", "AVAX", "LINK", "DOT", "LTC", "BNB",
];
fn busy_catalog() -> String {
    let rows: Vec<String> = BUSY
        .iter()
        .enumerate()
        .map(|(n, base)| {
            format!(
                r#"{{"i":"{base}_USDT_Perp","ih":"0x03{:02x}01","b":"{base}","q":"USDT","k":"PERPETUAL","ts":"0.01","ms":"0.001","mp":"1000","bd":9,"qd":6}}"#,
                0x05 + n
            )
        })
        .collect();
    format!(r#"{{"r":[{}]}}"#, rows.join(","))
}
/// `count` other linked entries, each with its own client and native ID and
/// spread over the busy instruments.
fn linked_entries(count: usize) -> Vec<(String, String, String)> {
    (0..count)
        .map(|n| {
            (
                format!("71{:015}13", 200_000_000_000_000 + n),
                format!("0x0101010403{:022x}", 0x1000 + n),
                format!("{}_USDT_Perp", BUSY[n % BUSY.len()]),
            )
        })
        .collect()
}
/// A signed lite order row, as the account census lists it.
fn linked_row(co: &str, oi: &str, instrument: &str, status: &str, traded: &str) -> String {
    let book = if traded == "0" { "1" } else { "0.8" };
    format!(
        r#"{{"oi":"{oi}","sa":"{ACCOUNT}","im":false,"ti":"GOOD_TILL_TIME","po":false,"ro":false,"l":[{{"i":"{instrument}","s":"1","lp":"100","ib":true}}],"s":{SIGNATURE},"m":{{"co":"{co}","ct":"1699999999000000000","b":"UNSPECIFIED"}},"s1":{{"s":"{status}","rr":"UNSPECIFIED","bs":["{book}"],"ts":["{traded}"],"ut":"1700000000002000000","af":["100"]}}}}"#
    )
}
/// A signed lite `v1.fill` for one linked entry.
fn linked_fill(co: &str, oi: &str, instrument: &str, trade: usize) -> String {
    format!(
        r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"{instrument}","ib":true,"it":true,"s":"0.2","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"5{trade}","oi":"{oi}","v":"ORDERBOOK","co":"{co}","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
    )
}
/// The entry's stale open, unfilled row and both its open legs.
fn entry_and_legs() -> [String; 3] {
    [
        linked_row(ENTRY, ENTRY_NATIVE, "BTC_USDT_Perp", "OPEN", "0"),
        leg(&sl_leg()),
        leg(&tp_leg()),
    ]
}
/// A routine cancel succeeds, and the account census after it lists `rows`.
fn census(e: &mut Engine<Grvt>, rows: &[String]) {
    seed_plain(e, "42");
    let actions = cancel(e, &["42"]);
    let actions = reply(e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
    let listed = format!(r#"{{"r":[{}]}}"#, rows.join(","));
    let mut actions = reply(e, &http(&actions, "open_orders"), 200, &listed);
    while let Some(again) = try_http(&actions, "open_orders") {
        actions = reply(e, &again, 200, &listed);
    }
}
/// Cancels the entry, whose read-back stale reports it cancelled unfilled
/// while both legs are open: no leg cancel is sent, and the command names
/// why the entry's fill can't be ruled out.
fn assert_contradicted_legs_kept(e: &mut Engine<Grvt>, case: &str) {
    let actions = cancel(e, &[ENTRY]);
    let actions = reply(e, &http(&actions, "cancel_order"), 200, ACK);
    let read = http(&actions, "v1/order");
    let actions = reply(e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0"));
    let actions = match (finished(&actions), try_http(&actions, "open_orders")) {
        (None, Some(legs)) => answer_legs(e, &[Action::Http(legs)]),
        _ => actions,
    };
    assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled (GRVT reported a fill that couldn’t be matched to it for certain), so any stop-loss or take-profit placed with it may still be open"
        )),
        "{case}: {}",
        error.message
    );
    assert_nx_keeps(&error.message);
}

/// Codex #3989 round 7, finding 1: signed fills for 1,024 other known linked
/// entries, then a census listing their fills beside the entry's stale open,
/// unfilled row. Retained executions are never dropped by count, so the
/// entry's received fill keeps both legs, as with 1,023 others.
#[test]
fn an_entry_fill_outlives_other_entries_fills_and_a_zero_fill_census() {
    for count in [1_024, 1_023] {
        let (mut e, socket) = authenticated_on(&busy_catalog());
        let others = linked_entries(count);
        let mut rows: Vec<String> = others
            .iter()
            .map(|(co, oi, instrument)| linked_row(co, oi, instrument, "OPEN", "0"))
            .collect();
        rows.extend(entry_and_legs());
        census(&mut e, &rows);
        entry_fill(&mut e, socket, ENTRY);
        for (n, (co, oi, instrument)) in others.iter().enumerate() {
            frame(&mut e, socket, &linked_fill(co, oi, instrument, n));
        }
        let mut rows: Vec<String> = others
            .iter()
            .map(|(co, oi, instrument)| linked_row(co, oi, instrument, "OPEN", "0.2"))
            .collect();
        rows.extend(entry_and_legs());
        census(&mut e, &rows);
        assert_eq!(e.store().order(ENTRY).map(|o| o.filled), Some(0.));
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        assert_legs_kept(
            &mut e,
            &http(&actions, "v1/order"),
            &format!("{count} others"),
        );
    }
}

/// Codex #3989 round 7, finding 1's second reproduction: reports naming one
/// other live linked order under 1,100 client IDs contradict each other, then a
/// census lists the entry's stale unfilled row. Only that order's reports are
/// collapsed, so the entry's fill keeps both legs.
#[test]
fn another_orders_contradicting_reports_never_drop_the_entrys_fill() {
    const OTHER: &str = "7112345678901234613";
    const OTHER_NATIVE: &str = "0x01010104037b0e3a0000000137dc0002";
    let (mut e, socket) = authenticated();
    let mut rows = vec![linked_row(
        OTHER,
        OTHER_NATIVE,
        "BTC_USDT_Perp",
        "OPEN",
        "0",
    )];
    rows.extend(entry_and_legs());
    census(&mut e, &rows);
    entry_fill(&mut e, socket, ENTRY);
    for n in 0..1_100 {
        frame(
            &mut e,
            socket,
            &contradicting_fill(&format!("x{n}"), OTHER_NATIVE).replace("7878", &format!("6{n}")),
        );
    }
    census(&mut e, &rows);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert_legs_kept(&mut e, &http(&actions, "v1/order"), "other order's reports");
}

/// The entry's own fill, then reports naming its link under two other native
/// IDs: they contradict it, so the oldest goes, and a census lists the entry's
/// stale unfilled row. Its fill can't be ruled out, so a stale zero-fill
/// read-back keeps and names both legs, also past 1,100 such reports.
#[test]
fn an_entry_fill_dropped_for_contradicting_reports_keeps_its_legs() {
    for count in [2, 1_100] {
        let (mut e, socket) = authenticated();
        census(&mut e, &entry_and_legs());
        entry_fill(&mut e, socket, ENTRY);
        for n in 0..count {
            frame(
                &mut e,
                socket,
                &linked_fill(ENTRY, &format!("0x0b{n:030}"), "BTC_USDT_Perp", n),
            );
        }
        census(&mut e, &entry_and_legs());
        assert_contradicted_legs_kept(&mut e, &format!("{count} contradicting reports"));
    }
}

/// Codex #3989 round 7, finding 2: a healthy account holding 1,025 partly
/// filled linked entries. After three successful censuses, cancelling another,
/// unfilled entry still cancels both its legs, as with 1,024 and on master.
#[test]
fn a_busy_healthy_account_still_cancels_an_unfilled_entrys_legs() {
    for count in [1_025, 1_024] {
        let (mut e, _) = authenticated_on(&busy_catalog());
        let mut rows: Vec<String> = linked_entries(count)
            .iter()
            .map(|(co, oi, instrument)| linked_row(co, oi, instrument, "OPEN", "0.2"))
            .collect();
        rows.extend(entry_and_legs());
        for _ in 0..3 {
            census(&mut e, &rows);
        }
        let case = format!("{count} partly filled entries");
        let actions = cascade_with(&mut e, |row| row, &case);
        assert!(
            matches!(finished(&actions), Some(Ok(_))),
            "{case}: {actions:?}"
        );
    }
}

/// Claude #3989 (`zz_probe_busy_no_fills_unmapped_overflow`): a healthy account
/// with no fills at all, whose censuses list the entry and both legs beside more
/// other unfilled linked entries than the native-ID map keeps. Each census
/// rotates every identity through that map, yet cancelling the entry still
/// cancels both its legs, as with 1,023 others (control) and on master, and
/// whether the census lists the entry first or last.
#[test]
fn a_busy_account_without_fills_still_cancels_an_unfilled_entrys_legs() {
    for (count, censuses, entry_last) in [
        (1_024, 3, false),
        (1_024, 2, false),
        (1_100, 2, false),
        (1_023, 3, false),
        (1_024, 6, true),
        (1_023, 6, true),
    ] {
        let (mut e, _) = authenticated_on(&busy_catalog());
        let others = linked_entries(count)
            .into_iter()
            .map(|(co, oi, instrument)| linked_row(&co, &oi, &instrument, "OPEN", "0"));
        let rows: Vec<String> = if entry_last {
            others.chain(entry_and_legs()).collect()
        } else {
            entry_and_legs().into_iter().chain(others).collect()
        };
        for _ in 0..censuses {
            census(&mut e, &rows);
        }
        let case = format!("{count} others, {censuses} censuses, entry last {entry_last}");
        let actions = cascade_with(&mut e, |row| row, &case);
        assert!(
            matches!(finished(&actions), Some(Ok(_))),
            "{case}: {actions:?}"
        );
    }
}

/// Claude #3989 (`zz_probe_busy_unfilled_entry_after_mapping_eviction`): 1,100
/// other linked entries fill under client ID `0`, unattributed fills follow and
/// a second census lists them all again. The entry never filled, so cancelling
/// it still cancels both its legs.
#[test]
fn a_busy_account_still_cancels_an_unfilled_entrys_legs_after_mapping_eviction() {
    let (mut e, socket) = authenticated_on(&busy_catalog());
    let others = linked_entries(1_100);
    let rows = |traded: &str| -> Vec<String> {
        entry_and_legs()
            .into_iter()
            .chain(
                others
                    .iter()
                    .map(|(co, oi, instrument)| linked_row(co, oi, instrument, "OPEN", traded)),
            )
            .collect()
    };
    census(&mut e, &rows("0"));
    for (n, (_, oi, instrument)) in others.iter().enumerate() {
        frame(&mut e, socket, &linked_fill("0", oi, instrument, n));
    }
    unrelated_fills(&mut e, socket, "0");
    census(&mut e, &rows("0.2"));
    let case = "1,100 others filled by native ID";
    let actions = cascade_with(&mut e, |row| row, case);
    assert!(
        matches!(finished(&actions), Some(Ok(_))),
        "{case}: {actions:?}"
    );
}

/// Codex #3989 round 8: a census learns the entry, another linked order and
/// both legs; the entry's fill arrives under client ID `0`; a census then omits
/// the entry, leaving its lost copy; reports naming the other order under 1,100
/// client IDs follow. They contradict only each other, so the entry's
/// native-only fill keeps both legs, as without them.
#[test]
fn a_native_only_fill_outlives_its_entrys_move_to_a_lost_copy() {
    const OTHER: &str = "7112345678901234613";
    const OTHER_NATIVE: &str = "0x01010104037b0e3a0000000137dc0002";
    for flood in [true, false] {
        let (mut e, socket) = authenticated();
        let other = linked_row(OTHER, OTHER_NATIVE, "BTC_USDT_Perp", "OPEN", "0");
        let mut rows = vec![other.clone()];
        rows.extend(entry_and_legs());
        census(&mut e, &rows);
        entry_fill(&mut e, socket, "0");
        census(&mut e, &[other, leg(&sl_leg()), leg(&tp_leg())]);
        assert!(e.store().order(ENTRY).is_none());
        assert_eq!(e.store().lost_order(ENTRY).map(|o| o.filled), Some(0.));
        if flood {
            for n in 0..1_100 {
                frame(
                    &mut e,
                    socket,
                    &contradicting_fill(&format!("x{n}"), OTHER_NATIVE)
                        .replace("7878", &format!("6{n}")),
                );
            }
        }
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        assert_legs_kept(
            &mut e,
            &http(&actions, "v1/order"),
            &format!("lost copy, flood {flood}"),
        );
    }
}

/// The same fill once 1,000 newer identities evict the entry's native-ID
/// mapping. The entry, held by its lost copy or, once 64 newer lost copies
/// evict that, by its legs, keeps its native ID held, so unattributed fills
/// never prune that fill and it keeps both legs.
#[test]
fn an_entry_whose_native_mapping_is_evicted_keeps_its_native_only_fill() {
    for lost_copy_evicted in [false, true] {
        let (mut e, socket) = authenticated_on(&busy_catalog());
        let others = linked_entries(1_000);
        let row = |(co, oi, instrument): &(String, String, String)| {
            linked_row(co, oi, instrument, "OPEN", "0")
        };
        let mut rows = entry_and_legs().to_vec();
        rows.extend(others[..64].iter().map(row));
        census(&mut e, &rows);
        entry_fill(&mut e, socket, "0");
        let kept = if lost_copy_evicted { 64 } else { 0 };
        let mut rows = vec![leg(&sl_leg()), leg(&tp_leg())];
        rows.extend(others[kept..].iter().map(row));
        census(&mut e, &rows);
        assert_eq!(e.store().lost_order(ENTRY).is_none(), lost_copy_evicted);
        unrelated_fills(&mut e, socket, "0");
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        assert_legs_kept(
            &mut e,
            &http(&actions, "v1/order"),
            &format!("native mapping evicted, lost copy evicted {lost_copy_evicted}"),
        );
    }
}

/// Codex #3989 round 9 (`review_native_only_fill_received_after_mapping_eviction`)
/// and Claude's (`zz_probe_residual_fill_after_mapping_eviction`): a census
/// learns the entry and both legs; a second lists them again beside 1,000 newer
/// linked orders, evicting the entry's native-ID mapping while all three stay
/// stored. Only then does its fill arrive, under client ID `0`, followed by
/// unattributed fills. A stale zero-fill read-back must not cancel either leg.
/// Controls: the fill before the eviction (Codex), no flood, or the fill under
/// the entry's client ID (Claude) keep the legs too.
#[test]
fn a_native_only_fill_after_its_entrys_mapping_is_evicted_keeps_its_legs() {
    for (case, before, co, flood) in [
        ("fill before eviction", true, "0", true),
        ("no flood", false, "0", false),
        ("fill under client ID", false, ENTRY, true),
        ("fill after eviction", false, "0", true),
    ] {
        let (mut e, socket) = authenticated_on(&busy_catalog());
        census(&mut e, &entry_and_legs());
        if before {
            entry_fill(&mut e, socket, co);
        }
        let mut rows = entry_and_legs().to_vec();
        rows.extend(
            linked_entries(1_000)
                .iter()
                .map(|(co, oi, instrument)| linked_row(co, oi, instrument, "OPEN", "0")),
        );
        census(&mut e, &rows);
        assert_eq!(e.store().order(ENTRY).map(|o| o.filled), Some(0.), "{case}");
        if !before {
            entry_fill(&mut e, socket, co);
        }
        if flood {
            unrelated_fills(&mut e, socket, "0");
        }
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let actions = reply(
            &mut e,
            &http(&actions, "v1/order"),
            200,
            &entry_row(ENTRY, "CANCELLED", "0"),
        );
        let actions = match (finished(&actions), try_http(&actions, "open_orders")) {
            (None, Some(legs)) => answer_legs(&mut e, &[Action::Http(legs)]),
            _ => actions,
        };
        assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
        match finished(&actions) {
            Some(Ok(_)) => {}
            Some(Err(error)) => assert_nx_keeps(&error.message),
            None => panic!("{case}: {actions:?}"),
        }
    }
}

/// Codex #3989 round 11 (first-census probe): the census that first learns the
/// entry and both legs also lists 2,100 other unfilled linked entries, so it
/// forgets the entry's native-ID mapping before committing any row. Its fill
/// then arrives under client ID `0`, followed by unattributed fills. The rows
/// that census listed stay held while it commits, so that fill keeps both legs
/// against a stale zero-fill read-back. Controls: the entry learned by an
/// earlier census, no flood, or the fill under the entry's client ID.
#[test]
fn a_first_census_never_forgets_the_entry_it_learns() {
    for (case, learned_earlier, co, flood) in [
        ("learned earlier", true, "0", true),
        ("no flood", false, "0", false),
        ("fill under client ID", false, ENTRY, true),
        ("first census", false, "0", true),
    ] {
        let (mut e, socket) = authenticated_on(&busy_catalog());
        if learned_earlier {
            census(&mut e, &entry_and_legs());
        }
        let mut rows = entry_and_legs().to_vec();
        rows.extend(
            linked_entries(2_100)
                .iter()
                .map(|(co, oi, instrument)| linked_row(co, oi, instrument, "OPEN", "0")),
        );
        census(&mut e, &rows);
        assert_eq!(e.store().order(ENTRY).map(|o| o.filled), Some(0.), "{case}");
        entry_fill(&mut e, socket, co);
        if flood {
            unrelated_fills(&mut e, socket, "0");
        }
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        assert_legs_kept(&mut e, &http(&actions, "v1/order"), case);
    }
}

/// How the census in the round 12 probes ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Delivery {
    /// Rows arrive in parts; the entry's fill and the order frame between them.
    Chunked,
    /// The rows arrive in parts and then the response fails.
    Failed,
    /// One complete response, after the order frame.
    Complete,
}
/// A `v1.order` frame carrying `row`.
fn order_frame(row: &str) -> String {
    format!(r#"{{"s":"v1.order","f":{row}}}"#)
}
/// A routine cancel succeeds; returns the account census it issues.
fn issue_census(e: &mut Engine<Grvt>) -> HttpRequest {
    seed_plain(e, "42");
    let actions = cancel(e, &["42"]);
    let actions = reply(e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
    http(&actions, "open_orders")
}
/// Cancels the entry, whose read-back reports it cancelled unfilled while both
/// legs are open, and returns how the command ended. No leg cancel is sent.
fn cancel_keeping_legs(e: &mut Engine<Grvt>, case: &str) -> Result<String, String> {
    let actions = cancel(e, &[ENTRY]);
    let actions = reply(e, &http(&actions, "cancel_order"), 200, ACK);
    let mut actions = reply(
        e,
        &http(&actions, "v1/order"),
        200,
        &entry_row(ENTRY, "CANCELLED", "0"),
    );
    while finished(&actions).is_none() {
        assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
        actions = answer_legs(e, &actions);
    }
    assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
    match finished(&actions) {
        Some(Ok(result)) => Ok(result),
        Some(Err(error)) => {
            assert_nx_keeps(&error.message);
            Err(error.message)
        }
        None => unreachable!(),
    }
}

/// Codex #3989 round 12: both legs arrive as `v1.order` frames before the
/// entry's native ID is known. A census listing the entry and its native ID is
/// then made stale by another order's frame, or fails after listing it. The
/// entry's fill arrives under client ID `0`, then unattributed fills. GRVT
/// reported that pair whatever became of the census, and the legs hold the
/// entry, so the fill keeps both legs. Controls: a census nothing made stale,
/// and a stale one without the flood.
#[test]
fn a_stale_or_failed_census_keeps_the_association_it_reported() {
    const OTHER: &str = "7112345678901234613";
    const OTHER_NATIVE: &str = "0x01010104037b0e3a0000000137dc0002";
    let other = order_frame(&linked_row(
        OTHER,
        OTHER_NATIVE,
        "BTC_USDT_Perp",
        "OPEN",
        "0",
    ));
    for (delivery, stale, flood) in [
        (Delivery::Chunked, true, true),
        (Delivery::Complete, true, true),
        (Delivery::Failed, false, true),
        (Delivery::Chunked, false, true),
        (Delivery::Complete, false, true),
        (Delivery::Chunked, true, false),
    ] {
        let case = format!("{delivery:?}, stale {stale}, flood {flood}");
        let (mut e, socket) = authenticated();
        frame(&mut e, socket, &order_frame(&leg(&sl_leg())));
        frame(&mut e, socket, &order_frame(&leg(&tp_leg())));
        assert!(e.store().order(SL).is_some() && e.store().order(TP).is_some());
        let read = issue_census(&mut e);
        let [entry, sl, tp] = entry_and_legs();
        if delivery == Delivery::Complete {
            if stale {
                frame(&mut e, socket, &other);
            }
            reply(
                &mut e,
                &read,
                200,
                &format!(r#"{{"r":[{entry},{sl},{tp}]}}"#),
            );
            entry_fill(&mut e, socket, "0");
        } else {
            e.handle(
                NOW + 3.,
                Event::HttpStart {
                    request: read.id,
                    status: 200,
                    headers: "",
                },
            );
            e.handle(
                NOW + 3.,
                Event::HttpChunk {
                    request: read.id,
                    data: format!(r#"{{"r":[{entry},{sl},{tp}"#).as_bytes(),
                },
            );
            drain(&mut e);
            entry_fill(&mut e, socket, "0");
            if stale {
                frame(&mut e, socket, &other);
            }
            if delivery == Delivery::Failed {
                e.handle(
                    NOW + 3.,
                    Event::HttpFailed {
                        request: read.id,
                        error: "connection reset",
                    },
                );
            } else {
                e.handle(
                    NOW + 3.,
                    Event::HttpChunk {
                        request: read.id,
                        data: b"]}",
                    },
                );
                e.handle(NOW + 3., Event::HttpEnd { request: read.id });
            }
            drain(&mut e);
        }
        assert_eq!(
            e.store().order(ENTRY).is_some(),
            !stale && delivery != Delivery::Failed,
            "{case}"
        );
        if flood {
            unrelated_fills(&mut e, socket, "0");
        }
        let _ = cancel_keeping_legs(&mut e, &case);
    }
}

/// The same fill when no association exists yet: it arrives under client ID
/// `0` and unattributed fills prune it before the first census lists the entry
/// and both legs. The entry existed when that evidence was lost, so its
/// cancel can't rule the fill out and keeps both legs. Controls: no flood (the
/// fill is kept), and an unfilled entry created after the loss, whose legs are
/// still cancelled.
#[test]
fn a_fill_lost_before_its_entry_is_known_keeps_the_legs() {
    for (case, fill, created) in [
        ("fill lost before the census", true, "1699999999000000000"),
        ("no flood", true, ""),
        ("created after the loss", false, "1700000000003000000"),
    ] {
        let (mut e, socket) = authenticated();
        if fill {
            entry_fill(&mut e, socket, "0");
        }
        if !created.is_empty() {
            unrelated_fills(&mut e, socket, "0");
        }
        let [entry, sl, tp] = entry_and_legs();
        let entry = if created.is_empty() {
            entry
        } else {
            entry.replace("1699999999000000000", created)
        };
        census(&mut e, &[entry, sl, tp]);
        if fill {
            let ended = cancel_keeping_legs(&mut e, case);
            assert_eq!(ended.is_err(), !created.is_empty(), "{case}: {ended:?}");
        } else {
            let actions = cascade_with(&mut e, |row| row, case);
            assert!(
                matches!(finished(&actions), Some(Ok(_))),
                "{case}: {actions:?}"
            );
        }
    }
}

/// Where the entry's first association comes from in the round 13 probes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FirstNamed {
    /// Its read-back.
    ReadBack,
    /// Its own CANCELLED `v1.order` frame, before its cancel is acknowledged.
    Frame,
    /// A census issued before the command, answered while it runs.
    Census,
}

/// Claude #3989 round 13: the stored entry's native ID is unknown when its
/// fill arrives under client ID `0`, and unattributed fills prune that fill.
/// The entry is first associated only while its own cancel runs: by its
/// CANCELLED frame, or a census row answered mid-command. The doubt that
/// association raises reaches the running cascade, so the stale zero-fill
/// read-back cancels neither leg. Controls: the read-back names the pair
/// first, and no flood (the fill is kept).
#[test]
fn an_entry_first_associated_during_its_cancel_keeps_the_legs() {
    for (named, flood) in [
        (FirstNamed::ReadBack, true),
        (FirstNamed::Frame, false),
        (FirstNamed::Census, false),
        (FirstNamed::Frame, true),
        (FirstNamed::Census, true),
    ] {
        let case = format!("{named:?}, flood {flood}");
        let (mut e, socket) = authenticated();
        let census = (named == FirstNamed::Census).then(|| issue_census(&mut e));
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        entry_fill(&mut e, socket, "0");
        if flood {
            unrelated_fills(&mut e, socket, "0");
        }
        let actions = cancel(&mut e, &[ENTRY]);
        let entry_cancel = http(&actions, "cancel_order");
        assert_eq!(
            body(&entry_cancel),
            serde_json::json!({"sa": ACCOUNT, "co": ENTRY}),
            "{case}"
        );
        match named {
            FirstNamed::ReadBack => {}
            FirstNamed::Frame => frame(
                &mut e,
                socket,
                &entry_frame("CANCELLED", "0", "1700000000003000000"),
            ),
            FirstNamed::Census => {
                let [entry, sl, tp] = entry_and_legs();
                reply(
                    &mut e,
                    &census.expect("issued"),
                    200,
                    &format!(r#"{{"r":[{entry},{sl},{tp}]}}"#),
                );
            }
        }
        let actions = reply(&mut e, &entry_cancel, 200, ACK);
        let mut actions = reply(
            &mut e,
            &http(&actions, "v1/order"),
            200,
            &entry_row(ENTRY, "CANCELLED", "0"),
        );
        while finished(&actions).is_none() {
            assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
            actions = answer_legs(&mut e, &actions);
        }
        assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
        match finished(&actions) {
            Some(Ok(_)) => assert!(!flood, "{case}: {actions:?}"),
            Some(Err(error)) => {
                assert!(flood, "{case}: {}", error.message);
                assert_nx_keeps(&error.message);
            }
            None => unreachable!(),
        }
    }
}

/// A lost report that carries no time may be as late as any, so an entry
/// created after every dated loss still can't rule out an undated lost fill.
/// Control: the same fill dated before the entry's creation can't be its, so
/// both legs are cancelled.
#[test]
fn an_undated_lost_fill_dates_the_loss_as_late_as_any() {
    for dated in [true, false] {
        let (mut e, socket) = authenticated();
        let fill = format!(
            r#"{{"s":"v1.fill","f":{{"et":"1700000000002000000","sa":"{ACCOUNT}","i":"BTC_USDT_Perp","ib":true,"it":true,"s":"0.2","p":"100","mp":"100","ip":"100","ir":0.0003,"fp":"100","rp":"0","f":"0.006","fr":0.0003,"ti":"77","oi":"{ENTRY_NATIVE}","v":"ORDERBOOK","co":"0","s1":"{SIGNER}","b":"UNSPECIFIED","ir1":false}}}}"#
        );
        let fill = if dated {
            fill
        } else {
            fill.replace(r#""et":"1700000000002000000","#, "")
        };
        frame(&mut e, socket, &fill);
        unrelated_fills(&mut e, socket, "0");
        let [entry, sl, tp] = entry_and_legs();
        let entry = entry.replace("1699999999000000000", "1700000000003000000");
        census(&mut e, &[entry, sl, tp]);
        let case = format!("dated {dated}");
        if dated {
            let actions = cascade_with(&mut e, |row| row, &case);
            assert!(
                matches!(finished(&actions), Some(Ok(_))),
                "{case}: {actions:?}"
            );
        } else {
            assert!(cancel_keeping_legs(&mut e, &case).is_err(), "{case}");
        }
    }
}

/// CodeRabbit #3989: a leg cancel GRVT refuses for an expired session is resent
/// only after a new login, by which time the private stream has been down. It
/// is checked again as it is resent, so it is never sent once its entry's fill
/// can't be ruled out; both legs are named.
#[test]
fn a_leg_cancel_resent_after_a_login_is_checked_again() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = answer_legs(&mut e, &actions);
    let sl = http(&actions, "cancel_order");
    assert_eq!(body(&sl)["oi"], SL_NATIVE);
    let actions = reply(&mut e, &sl, 200, r#"{"c":1000,"m":"Session expired"}"#);
    let login = http(&actions, "auth/api_key/login");
    entry_fill(&mut e, socket, ENTRY);
    e.handle(
        NOW + 3.,
        Event::HttpResponse {
            request: login.id,
            response: Response {
                status: 200,
                headers: "Set-Cookie: gravity=test-session; Path=/\nX-Grvt-Account-Id: test-account",
                body: r#"{"sub_account_id":"9007199254740993"}"#,
            },
        },
    );
    let actions = drain(&mut e);
    assert!(try_http(&actions, "cancel_order").is_none(), "{actions:?}");
    let error = failure(&actions);
    assert!(error.message.contains(SL), "{}", error.message);
    assert!(error.message.contains(TP), "{}", error.message);
}

/// CodeRabbit #3989: the stop-loss cancel's outcome is lost, then the entry
/// fills while the take-profit cancel runs. Both may be gone, so the command
/// says the position may be unprotected for each, not only the acknowledged one.
#[test]
fn a_leg_cancel_with_an_unknown_outcome_is_named_when_the_entry_fills() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = answer_legs(&mut e, &actions);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 503, "unavailable");
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE);
    entry_fill(&mut e, socket, ENTRY);
    let error = failure(&reply(&mut e, &tp, 200, ACK));
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(error.presents);
    for text in [
        format!(
            "Entry {ENTRY} filled during the cancel, but its take-profit was already cancelled, so that position may be unprotected"
        ),
        format!(
            "Entry {ENTRY} filled during the cancel, and GRVT didn’t confirm whether its stop-loss was cancelled, so that position may be unprotected. Check whether it still exists"
        ),
    ] {
        assert!(error.message.contains(&text), "{}", error.message);
    }
    assert_nx_keeps(&error.message);
}

/// CodeRabbit #3989: a read-back reporting no native ID (`oi:"0x00"`) can't rule
/// out a fill reported only by that ID, so neither leg is read or cancelled.
#[test]
fn a_read_back_without_a_native_id_keeps_the_legs() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let row = entry_row(ENTRY, "CANCELLED", "0").replace(ENTRY_NATIVE, "0x00");
    let actions = reply(&mut e, &http(&actions, "v1/order"), 200, &row);
    assert!(try_http(&actions, "cancel_order").is_none());
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled (GRVT didn’t report its order ID)"
        )),
        "{}",
        error.message
    );
    assert_nx_keeps(&error.message);
}

/// CodeRabbit #3989: the entry fills before its legs are read and one leg is
/// missing. A filled entry keeps its legs, so the command never tells the user
/// to cancel the missing one.
#[test]
fn a_filled_entrys_missing_leg_is_not_called_open() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let legs = http(&actions, "open_orders");
    entry_fill(&mut e, socket, ENTRY);
    let actions = reply(&mut e, &legs, 200, &open_orders(&[leg(&tp_leg())]));
    assert!(try_http(&actions, "cancel_order").is_none());
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
}

/// CodeRabbit #3989: an order report whose traded size is no valid quantity
/// (`ts:["-0.2"]`) is no proof of zero, so the entry's stale zero-fill
/// read-back cancels neither leg.
#[test]
fn a_malformed_traded_size_is_no_proof_of_zero() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    frame(
        &mut e,
        socket,
        &entry_frame("OPEN", "-0.2", "1700000000003000000"),
    );
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let actions = reply(
        &mut e,
        &http(&actions, "v1/order"),
        200,
        &entry_row(ENTRY, "CANCELLED", "0"),
    );
    assert!(try_http(&actions, "cancel_order").is_none());
    assert_nx_keeps(&failure(&actions).message);
}

/// CodeRabbit #3989: a read-back naming another subaccount is no proof that
/// this account's entry was cancelled unfilled, so its legs are never read.
#[test]
fn a_read_back_from_another_subaccount_keeps_the_legs() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel(&mut e, &[ENTRY]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    let row = entry_row(ENTRY, "CANCELLED", "0").replace(ACCOUNT, "9007199254740995");
    let actions = reply(&mut e, &http(&actions, "v1/order"), 200, &row);
    assert!(try_http(&actions, "cancel_order").is_none());
    let error = failure(&actions);
    assert!(
        error.message.contains(&format!(
            "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled (GRVT answered for another subaccount)"
        )),
        "{}",
        error.message
    );
}

/// CodeRabbit #3989: a client ID GRVT accepts but this SDK never places (above
/// `i64::MAX`) can't be a link, so cancelling that order needs no read-back.
#[test]
fn a_large_unlinked_client_id_cancels_alone() {
    const LARGE: &str = "9223372036854775808";
    let (mut e, _) = authenticated();
    census(
        &mut e,
        &[linked_row(
            LARGE,
            "0x01010104037b0e3a0000000137dc0003",
            "BTC_USDT_Perp",
            "OPEN",
            "0",
        )],
    );
    assert!(e.store().order(LARGE).is_some());
    let actions = cancel(&mut e, &[LARGE]);
    let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
    assert!(try_http(&actions, "v1/order").is_none());
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
}

/// CodeRabbit #3989: the private stream closes before the legs are read, so
/// the entry may have filled. Each leg is kept, and the command says to check
/// the entry before changing it, never to cancel it.
#[test]
fn a_leg_kept_for_a_possible_fill_is_never_called_safe_to_cancel() {
    let (mut e, socket) = authenticated();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let legs = http(&actions, "open_orders");
    e.handle(NOW + 3., Event::WsClosed { socket, code: 1006 });
    drain(&mut e);
    let actions = reply(
        &mut e,
        &legs,
        200,
        &open_orders(&[leg(&sl_leg()), leg(&tp_leg())]),
    );
    assert!(try_http(&actions, "cancel_order").is_none());
    let error = failure(&actions);
    for id in [SL, TP] {
        assert!(error.message.contains(id), "{}", error.message);
    }
    assert!(
        error.message.contains(
            "wasn’t cancelled, so it may still be open: the entry may have filled (GRVT’s private stream dropped updates). Check the entry’s fills and your position before changing it"
        ),
        "{}",
        error.message
    );
    assert!(!error.message.contains("cancel it if"), "{}", error.message);
}

/// Codex #3989 round 15, finding 1: cancelling [ENTRY, SECOND], each known with
/// its own native ID, while ENTRY's read-back is pending, reports naming ENTRY
/// under contradicting native IDs fill the cascade's record past its cap. The
/// dropped report names only ENTRY, so ENTRY keeps its legs and SECOND's
/// cancelled-unfilled read-back still cancels both of SECOND's, as with 1,000
/// reports (control).
#[test]
fn an_overflowing_record_doubts_only_the_entries_its_dropped_report_names() {
    const SECOND: &str = "7112345678901234613";
    const SECOND_NATIVE: &str = "0x01010104037b0e3a0000000137dc0002";
    const SECOND_SL: &str = "7112345678901234620";
    const SECOND_TP: &str = "7112345678901234630";
    const SECOND_SL_NATIVE: &str = "0x0103010403f51eb200000000000438b1";
    const SECOND_TP_NATIVE: &str = "0x0103010403e4073500000000000438b2";
    let second_legs = || {
        [
            leg(&Leg {
                co: SECOND_SL,
                oi: SECOND_SL_NATIVE,
                ..sl_leg()
            }),
            leg(&Leg {
                co: SECOND_TP,
                oi: SECOND_TP_NATIVE,
                ..tp_leg()
            }),
        ]
    };
    for count in [1_000, 1_001] {
        let (mut e, socket) = authenticated();
        let mut rows = entry_and_legs().to_vec();
        rows.push(linked_row(
            SECOND,
            SECOND_NATIVE,
            "BTC_USDT_Perp",
            "OPEN",
            "0",
        ));
        rows.extend(second_legs());
        census(&mut e, &rows);
        let actions = cancel(&mut e, &[ENTRY, SECOND]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let read = http(&actions, "v1/order");
        for n in 0..count {
            frame(
                &mut e,
                socket,
                &contradicting_fill(ENTRY, &format!("0x0c{n:030}"))
                    .replace("7878", &format!("6{n}")),
            );
        }
        let actions = reply(&mut e, &read, 200, &entry_row(ENTRY, "CANCELLED", "0"));
        let second = http(&actions, "cancel_order");
        let named = body(&second);
        assert!(
            named["oi"] == SECOND_NATIVE || named["co"] == SECOND,
            "{count}: {named}"
        );
        let actions = reply(&mut e, &second, 200, ACK);
        let row = linked_row(SECOND, SECOND_NATIVE, "BTC_USDT_Perp", "CANCELLED", "0");
        let actions = reply(
            &mut e,
            &http(&actions, "v1/order"),
            200,
            &format!(r#"{{"r":{row}}}"#),
        );
        let mut listed = second_legs().to_vec();
        listed.extend([leg(&sl_leg()), leg(&tp_leg())]);
        let actions = reply(
            &mut e,
            &http(&actions, "open_orders"),
            200,
            &open_orders(&listed),
        );
        let sl = http(&actions, "cancel_order");
        assert_eq!(body(&sl)["oi"], SECOND_SL_NATIVE, "{count}");
        let actions = reply(&mut e, &sl, 200, ACK);
        let tp = http(&actions, "cancel_order");
        assert_eq!(body(&tp)["oi"], SECOND_TP_NATIVE, "{count}");
        let error = failure(&reply(&mut e, &tp, 200, ACK));
        assert!(
            error.message.contains(&format!(
                "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled"
            )),
            "{count}: {}",
            error.message
        );
        assert!(
            !error.message.contains(SECOND),
            "{count}: {}",
            error.message
        );
    }
}

/// Codex #3989 round 16: 1,024 other linked entries' order frames, then the
/// target's first frame and its legs' frames, then unattributed fills. The
/// target's own frame records its association just as the prune boundary is
/// crossed; the identity stays held until the frame installs it, so its
/// honest zero-fill read-back still cancels both legs. Controls: 1,023 earlier
/// frames, and the target learned first.
#[test]
fn a_first_order_frame_keeps_the_association_it_records() {
    for (case, count, target_first) in [
        ("1,024 earlier frames", 1_024, false),
        ("1,023 earlier frames", 1_023, false),
        ("target first", 1_024, true),
    ] {
        let (mut e, socket) = authenticated_on(&busy_catalog());
        let others: Vec<String> = linked_entries(count)
            .iter()
            .map(|(co, oi, instrument)| order_frame(&linked_row(co, oi, instrument, "OPEN", "0")))
            .collect();
        let target: Vec<String> = entry_and_legs()
            .iter()
            .map(|row| order_frame(row))
            .collect();
        let frames: Vec<&String> = if target_first {
            target.iter().chain(&others).collect()
        } else {
            others.iter().chain(&target).collect()
        };
        for text in frames {
            frame(&mut e, socket, text);
        }
        assert_eq!(e.store().order(ENTRY).map(|o| o.filled), Some(0.), "{case}");
        unrelated_fills(&mut e, socket, "0");
        let actions = cascade_with(&mut e, |row| row, case);
        assert!(
            matches!(finished(&actions), Some(Ok(_))),
            "{case}: {actions:?}"
        );
    }
}

/// CodeRabbit #3989: GRVT client IDs are unique only among active orders, so
/// a fill under the entry's client ID may be an earlier lifecycle's. While the
/// entry's native ID is unknown, the read-back's native ID decides: a fill under
/// another native ID raises doubt and names the legs; one under this native ID
/// keeps them, as the fill requires (control).
#[test]
fn an_earlier_lifecycles_fill_never_silently_keeps_the_legs() {
    for (case, native, this_lifecycle) in [
        (
            "earlier lifecycle",
            "0x01010104037b0e3a0000000137dc0009",
            false,
        ),
        ("this lifecycle", ENTRY_NATIVE, true),
    ] {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        frame(&mut e, socket, &contradicting_fill(ENTRY, native));
        let actions = cancel(&mut e, &[ENTRY]);
        let actions = reply(&mut e, &http(&actions, "cancel_order"), 200, ACK);
        let mut actions = reply(
            &mut e,
            &http(&actions, "v1/order"),
            200,
            &entry_row(ENTRY, "CANCELLED", "0"),
        );
        while finished(&actions).is_none() {
            assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
            actions = answer_legs(&mut e, &actions);
        }
        assert!(try_http(&actions, "cancel_order").is_none(), "{case}");
        match finished(&actions) {
            Some(Ok(_)) => assert!(this_lifecycle, "{case}: {actions:?}"),
            Some(Err(error)) => {
                assert!(!this_lifecycle, "{case}: {}", error.message);
                assert!(
                    error.message.contains(&format!(
                        "GRVT couldn’t confirm entry {ENTRY} was cancelled unfilled (GRVT reported a fill that couldn’t be matched to it for certain), so any stop-loss or take-profit placed with it may still be open. It may have filled, so check its fills and your position before changing them"
                    )),
                    "{case}: {}",
                    error.message
                );
            }
            None => unreachable!(),
        }
    }
}

/// CodeRabbit #3989: the entry fills while its legs are being read, and that
/// read is unreadable or fails. Its legs may protect a position, so the
/// warning says to check the entry first, never to cancel them.
#[test]
fn an_unread_leg_of_a_filled_entry_is_never_called_safe_to_cancel() {
    for unreadable in [true, false] {
        let (mut e, socket) = authenticated();
        seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
        let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
        let legs = http(&actions, "open_orders");
        entry_fill(&mut e, socket, ENTRY);
        let actions = if unreadable {
            reply(&mut e, &legs, 200, r#"{"x":1}"#)
        } else {
            reply(&mut e, &legs, 503, "unavailable")
        };
        assert!(try_http(&actions, "cancel_order").is_none());
        let error = failure(&actions);
        for id in ["stop-loss", "take-profit"] {
            assert!(
                error.message.contains(&format!(
                    "The {id} of cancelled entry {ENTRY} may still be open"
                )),
                "unreadable {unreadable}: {}",
                error.message
            );
        }
        assert!(
            error.message.contains(
                "The entry may have filled, so check the entry’s fills and your position before changing it"
            ),
            "unreadable {unreadable}: {}",
            error.message
        );
        assert!(!error.message.contains("cancel it if"), "{}", error.message);
    }
}

#[test]
fn independent_cleanup_deadline_retires_hanging_sibling_after_503() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let actions = answer_legs(&mut e, &actions);
    let sl = http(&actions, "cancel_order");
    let actions = reply(&mut e, &sl, 503, "unavailable");
    let tp = http(&actions, "cancel_order");
    assert_eq!(body(&tp)["oi"], TP_NATIVE);
    e.handle(
        NOW + 4.,
        Event::HttpStart {
            request: tp.id,
            status: 200,
            headers: "",
        },
    );
    e.handle(
        NOW + 4.,
        Event::HttpChunk {
            request: tp.id,
            data: b"{\"r\":",
        },
    );
    e.prepare_dispatch(NOW + 120_004.);
    let actions: Vec<_> = e.drain_actions().collect();
    let error = failure(&actions);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    for name in ["stop-loss", "take-profit"] {
        assert!(error.message.contains(name), "{error:?}");
    }
    assert!(error.message.contains("may still be open"), "{error:?}");
    let late = reply(&mut e, &tp, 200, ACK);
    assert!(try_http(&late, "cancel_order").is_none());
    assert!(finished(&late).is_none());
}

#[test]
fn independent_cleanup_deadline_covers_login_wait() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let actions = cancel_entry_cancelled_unfilled(&mut e, &[ENTRY]);
    let legs = http(&actions, "open_orders");
    let actions = reply(&mut e, &legs, 401, r#"{"c":1000,"m":"Expired session"}"#);
    let login = http(&actions, "auth/api_key/login");
    e.prepare_dispatch(NOW + 120_004.);
    let actions: Vec<_> = e.drain_actions().collect();
    let error = failure(&actions);
    for name in [ENTRY, "stop-loss", "take-profit"] {
        assert!(error.message.contains(name), "{error:?}");
    }
    e.handle(NOW + 120_005., Event::HttpResponse { request: login.id, response: Response {
        status: 200, headers: "Set-Cookie: gravity=test-session; Path=/\nX-Grvt-Account-Id: test-account",
        body: r#"{"sub_account_id":"9007199254740993"}"#,
    }});
    let late: Vec<_> = e.drain_actions().collect();
    assert!(try_http(&late, "cancel_order").is_none());
    assert!(try_http(&late, "open_orders").is_none());
}

#[test]
fn independent_cleanup_deadline_names_queued_entries() {
    let mut e = boot();
    seed_entry(&mut e, ENTRY, Some(ENTRY), 0.);
    let _first = cancel(&mut e, &[ENTRY]);
    e.handle(
        NOW + 4.,
        Event::Command(Command::CancelOrders {
            command: 10,
            ids: vec![ENTRY.into()],
        }),
    );
    e.drain_actions().for_each(drop);
    e.prepare_dispatch(NOW + 120_005.);
    let actions: Vec<_> = e.drain_actions().collect();
    let error = actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 10, error }) => Some(error),
            _ => None,
        })
        .unwrap();
    for text in [ENTRY, "stop-loss", "take-profit", "may still be open"] {
        assert!(error.message.contains(text), "{error:?}");
    }
}

#[test]
fn independent_cleanup_budget_does_not_cap_plain_cancels() {
    let mut e = boot();
    let ids: Vec<_> = (100..221).map(|id| id.to_string()).collect();
    for id in &ids {
        seed_entry(&mut e, id, Some(id), 0.);
    }
    let refs: Vec<_> = ids.iter().map(String::as_str).collect();
    let mut actions = cancel(&mut e, &refs);
    for _ in &ids {
        let request = http(&actions, "cancel_order");
        actions = reply(&mut e, &request, 200, ACK);
    }
    assert!(matches!(finished(&actions), Some(Ok(_))), "{actions:?}");
}

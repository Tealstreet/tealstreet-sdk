//! Every order names its margin mode. When the account's modes could not be read at the start,
//! the first order reads them again instead of guessing Cross (TEAL-1489).
mod support;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Notice, Outcome, Response, VenueError};
use support::*;

const MODES: &str = "/v1/client/margin_modes";
const ISOLATED: &str = r#"{"success":true,"data":{"rows":[{"symbol":"PERP_BTC_USDC","default_margin_mode":"ISOLATED"},{"symbol":"PERP_ETH_USDC","default_margin_mode":"ISOLATED"}]}}"#;
const FLAT: &str =
    r#"{"success":true,"data":{"rows":[],"total_collateral_value":10000,"free_collateral":7000}}"#;
const LONG: &str = r#"{"success":true,"data":{"rows":[{"symbol":"PERP_BTC_USDC","position_qty":1,"average_open_price":50000,"mark_price":51000,"margin_mode":"ISOLATED","leverage":5,"margin":6000}],"total_collateral_value":10000,"free_collateral":7000}}"#;
const ACCEPTED: &str = r#"{"success":true,"data":{"order_id":77}}"#;

fn sent(out: &[Action]) -> Vec<HttpRequest> {
    out.iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r.clone()),
            _ => None,
        })
        .collect()
}
fn answer(
    e: &mut Driver,
    clock: &mut Clock,
    r: &HttpRequest,
    status: u16,
    body: &str,
) -> Vec<Action> {
    let response = Response {
        status,
        headers: "",
        body,
    };
    clock.handle(
        e,
        Event::HttpResponse {
            request: r.id,
            response,
        },
    )
}
/// A started account whose first margin-mode read got `status` and `body`.
fn started(status: u16, body: &str, positions: &str) -> (Driver, Clock) {
    let mut e = engine(options());
    let mut clock = Clock::new(1000.0);
    e.start(1000.0);
    let mut private = None;
    let mut out = clock.drain(&mut e);
    while !out.is_empty() {
        let mut next = vec![];
        for action in &out {
            match action {
                Action::Http(r) if r.url.ends_with(MODES) => {
                    next.extend(answer(&mut e, &mut clock, r, status, body));
                }
                Action::Http(r) => {
                    let body = account_body(&r.url, ORDER, "[]", positions);
                    next.extend(answer(&mut e, &mut clock, r, 200, &body));
                }
                Action::WsConnect { socket, url, .. } if url.contains("private") => {
                    private = Some(*socket);
                }
                _ => {}
            }
        }
        out = next;
    }
    let socket = private.expect("the private socket");
    clock.handle(&mut e, Event::WsOpened { socket });
    let text = r#"{"event":"auth","success":true}"#;
    clock.handle(&mut e, Event::WsMessage { socket, text });
    (e, clock)
}
fn order(e: &mut Driver, clock: &mut Clock, json: &str) -> Vec<Action> {
    let orders: Vec<PlaceOrderOpts> = serde_json::from_str(json).unwrap();
    clock.handle(
        e,
        Event::Command(Command::PlaceOrders { command: 1, orders }),
    )
}
/// Runs the timers of the next `ms` and returns what came out.
fn run(e: &mut Driver, clock: &mut Clock, ms: f64) -> Vec<Action> {
    let until = clock.now + ms;
    clock
        .advance(e, until)
        .into_iter()
        .map(|(_, a)| a)
        .collect()
}
fn failed(out: &[Action], id: u32) -> Option<VenueError> {
    out.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command, error }) if *command == id => {
            Some(error.clone())
        }
        _ => None,
    })
}
fn writes(out: &[Action]) -> Vec<serde_json::Value> {
    sent(out)
        .iter()
        .filter(|r| r.method == safe_cex_engine::Method::Post)
        .map(|r| serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
        .collect()
}
fn modes_read(out: &[Action]) -> HttpRequest {
    let mut reads = sent(out).into_iter().filter(|r| r.url.ends_with(MODES));
    let read = reads.next().expect("the margin modes are read");
    assert!(reads.next().is_none(), "once");
    read
}

const BUY: &str = r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}]"#;

#[test]
fn an_order_after_a_failed_start_reads_the_mode_first_and_carries_it() {
    let (mut e, mut clock) = started(503, "{}", FLAT);
    let out = order(&mut e, &mut clock, BUY);
    assert!(writes(&out).is_empty(), "nothing goes out with a guess");
    let read = modes_read(&out);
    let mut out = answer(&mut e, &mut clock, &read, 200, ISOLATED);
    out.extend(run(&mut e, &mut clock, 1.0));
    let bodies = writes(&out);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["margin_mode"], "ISOLATED");
}

#[test]
fn one_read_serves_every_waiting_order_in_turn() {
    let (mut e, mut clock) = started(503, "{}", FLAT);
    let read = modes_read(&order(&mut e, &mut clock, BUY));
    let orders = serde_json::from_str(
        r#"[{"symbol":"ETHUSDC","type":"limit","side":"buy","amount":1,"price":2000}]"#,
    )
    .unwrap();
    let out = clock.handle(
        &mut e,
        Event::Command(Command::PlaceOrders { command: 2, orders }),
    );
    assert!(sent(&out).is_empty(), "the running read serves it too");
    answer(&mut e, &mut clock, &read, 200, ISOLATED);
    let out = run(&mut e, &mut clock, 1.0);
    assert_eq!(writes(&out)[0]["symbol"], "PERP_BTC_USDC");
    let first = sent(&out)
        .into_iter()
        .find(|r| r.url.ends_with("/v1/order"))
        .unwrap();
    let out = answer(&mut e, &mut clock, &first, 200, ACCEPTED);
    let second = writes(&out);
    assert_eq!(second[0]["symbol"], "PERP_ETH_USDC");
    assert_eq!(second[0]["margin_mode"], "ISOLATED");
}

#[test]
fn nothing_is_sent_when_the_modes_cannot_be_read() {
    for (status, body) in [
        (503, "{}"),
        (
            200,
            r#"{"success":true,"data":{"rows":[{"symbol":"PERP_BTC_USDC","default_margin_mode":"UNKNOWN"}]}}"#,
        ),
    ] {
        let (mut e, mut clock) = started(status, body, FLAT);
        let read = modes_read(&order(&mut e, &mut clock, BUY));
        let mut out = answer(&mut e, &mut clock, &read, status, body);
        out.extend(run(&mut e, &mut clock, 1.0));
        assert!(writes(&out).is_empty());
        let error = failed(&out, 1).expect("the order is refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert_eq!(error.message, "The order wasn't sent. Please try again.");
    }
}

#[test]
fn an_order_waits_five_seconds_at_most() {
    let (mut e, mut clock) = started(503, "{}", FLAT);
    modes_read(&order(&mut e, &mut clock, BUY));
    let out = run(&mut e, &mut clock, 4_900.0);
    assert!(failed(&out, 1).is_none());
    let out = run(&mut e, &mut clock, 200.0);
    let error = failed(&out, 1).expect("the order is refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(writes(&out).is_empty());
}

#[test]
fn closing_a_position_takes_its_own_mode_and_does_not_wait() {
    let (mut e, mut clock) = started(503, "{}", LONG);
    let out = order(
        &mut e,
        &mut clock,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"sell","amount":1,"reduceOnly":true}]"#,
    );
    let bodies = writes(&out);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["margin_mode"], "ISOLATED");
}

#[test]
fn a_leverage_change_reads_the_mode_first() {
    let (mut e, mut clock) = started(503, "{}", FLAT);
    let out = clock.handle(
        &mut e,
        Event::Command(Command::SetLeverage {
            command: 1,
            symbol: "BTCUSDC".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    assert!(writes(&out).is_empty());
    let read = modes_read(&out);
    answer(&mut e, &mut clock, &read, 200, ISOLATED);
    let out = run(&mut e, &mut clock, 1.0);
    assert_eq!(writes(&out)[0]["margin_mode"], "ISOLATED");
}

#[test]
fn cancelling_a_coin_also_drops_its_waiting_order() {
    let (mut e, mut clock) = started(503, "{}", FLAT);
    let read = modes_read(&order(&mut e, &mut clock, BUY));
    let out = clock.handle(
        &mut e,
        Event::Command(Command::CancelSymbolOrders {
            command: 2,
            symbol: "BTCUSDC".into(),
        }),
    );
    let error = failed(&out, 1).expect("the waiting order is dropped");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    answer(&mut e, &mut clock, &read, 200, ISOLATED);
    let out = run(&mut e, &mut clock, 1.0);
    assert!(writes(&out).is_empty(), "and never sent");
}

#[test]
fn a_symbol_missing_from_a_complete_list_is_on_cross() {
    let (mut e, mut clock) = started(200, r#"{"success":true,"data":{"rows":[]}}"#, FLAT);
    let bodies = writes(&order(&mut e, &mut clock, BUY));
    assert_eq!(bodies.len(), 1, "no extra read");
    assert_eq!(bodies[0]["margin_mode"], "CROSS");
}

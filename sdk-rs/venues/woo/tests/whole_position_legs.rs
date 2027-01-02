//! WOO keeps a side's whole-position stop and take profit in one algo. Adding or cancelling one
//! leg must never leave the position without the other, or say nothing when it does.
//! Rows and answers have the shapes WOO gave live on 2026-12-27 and 2027-01-02
//! (`fixtures/whole-position-edit.json`).
mod support;
use safe_cex_engine::error::{Protection, carries_guidance, stop_gone_text};
use safe_cex_engine::model::*;
use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
use safe_cex_engine::{Action, Command, Event, HttpRequest, Notice, Outcome, Response};
use safe_cex_engine::{TimerId, VenueError};
use safe_cex_venue_woo::{Options, Woo};
use support::*;

const SL: (&str, &str, f64, &str) = ("101", "STOP_LOSS", 58000.0, "MARK_PRICE");
const TP: (&str, &str, f64, &str) = ("102", "TAKE_PROFIT", 65000.0, "MARKET_PRICE");
type Child = (&'static str, &'static str, f64, &'static str);

/// WOO lists the leg a lone one lacks too: its own ID, inactive, no trigger price.
fn root_row(root: &str, status: &str, children: &[Child], triggered: bool) -> String {
    let row = |id: &str, kind: &str, active: bool, price: String, source: &str| {
        let triggered = triggered && active;
        format!(
            r#"{{"algoOrderId":{id},"clientOrderId":0,"rootAlgoOrderId":{root},"parentAlgoOrderId":{root},"symbol":"PERP_BTC_USDT","algoType":"{kind}","side":"SELL","quantity":0,"isTriggered":{triggered}{price},"triggerStatus":"USELESS","type":"CLOSE_POSITION","rootAlgoStatus":"{status}","algoStatus":"{status}","triggerPriceType":"{source}","totalExecutedQuantity":0,"reduceOnly":true,"isActivated":{active},"positionSide":"BOTH"}}"#
        )
    };
    let mut rows: Vec<_> = (children.iter())
        .map(|(id, kind, price, source)| {
            row(
                id,
                kind,
                true,
                format!(r#","triggerPrice":{price}"#),
                source,
            )
        })
        .collect();
    if let [(_, kind, ..)] = children {
        let (id, kind) = if *kind == "STOP_LOSS" {
            ("102", "TAKE_PROFIT")
        } else {
            ("101", "STOP_LOSS")
        };
        rows.push(row(id, kind, false, String::new(), "MARKET_PRICE"));
    }
    format!(
        r#"{{"algoOrderId":{root},"rootAlgoOrderId":{root},"parentAlgoOrderId":0,"symbol":"PERP_BTC_USDT","algoType":"POSITIONAL_TP_SL","side":"SELL","quantity":0,"isTriggered":false,"rootAlgoStatus":"{status}","algoStatus":"{status}","triggerPriceType":"USELESS","totalExecutedQuantity":0,"reduceOnly":true,"isActivated":true,"childOrders":[{}]}}"#,
        rows.join(",")
    )
}
fn read(root: &str, status: &str, children: &[Child]) -> String {
    format!(
        r#"{{"success":true,"data":{}}}"#,
        root_row(root, status, children, false)
    )
}
fn http(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) | Action::BoundedHttp { request: r, .. } => Some(r.clone()),
            _ => None,
        })
        .collect()
}
fn path(r: &HttpRequest) -> &str {
    let url = r.url.split('?').next().unwrap();
    url.find("/v").map_or(url, |at| &url[at..])
}
/// A live account whose one resting algo (root 100) holds `children`.
fn engine(children: &[Child]) -> TestEngine {
    let mut e = safe_cex_engine::test_support::seeded_engine(Woo::new(Options {
        key: Some("fixture-key".into()),
        secret: Some("fixture-secret".into()),
        application_id: Some("fixture-app".into()),
        ..Default::default()
    }));
    let (seed, _) = started();
    e.store_mut().set_markets(seed.store().markets().to_vec());
    e.store_mut().set_tickers(seed.store().tickers().to_vec());
    e.start(0.0);
    let r = prepared_seed_requests(&mut e, 0.).remove(0);
    response(&mut e, &r, 10.0, MARKETS);
    let mut early = prepared_seed_actions(&mut e, 10.);
    let ticker = http(&early)
        .into_iter()
        .find(|r| r.url.contains("/public/futures"))
        .unwrap();
    response(&mut e, &ticker, 20.0, TICKERS);
    early.extend(e.drain_actions());
    for r in http(&early) {
        if path(&r) == "/v1/orders" {
            response(
                &mut e,
                &r,
                30.0,
                r#"{"success":true,"rows":[],"meta":{"total":0,"records_per_page":100,"current_page":1}}"#,
            );
        } else if path(&r) == "/v3/algo/orders" {
            let body = format!(
                r#"{{"success":true,"data":{{"rows":[{}],"meta":{{"total":1,"records_per_page":100,"current_page":1}}}}}}"#,
                root_row("100", "NEW", children, false)
            );
            response(&mut e, &r, 40.0, &body);
        }
    }
    let _ = e.drain_actions().count();
    e
}
fn whole(kind: OrderType, price: f64) -> PlaceOrderOpts {
    let mut o: PlaceOrderOpts = serde_json::from_str(
        r#"{"symbol":"BTCUSDT","type":"limit","side":"sell","amount":0,"reduceOnly":true}"#,
    )
    .unwrap();
    o.kind = kind;
    o.price = Some(price);
    o
}
fn add_tp() -> Command {
    Command::PlaceOrders {
        command: 1,
        orders: vec![whole(OrderType::TakeProfit, 66000.0)],
    }
}
fn cancel(ids: &[&str]) -> Command {
    Command::CancelOrders {
        command: 1,
        ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    }
}

struct Ran {
    /// The command's own calls, as `METHOD path`, with each body.
    calls: Vec<(String, String)>,
    result: Result<String, VenueError>,
    took_ms: f64,
    /// `order.outcome_unknown` events up to the result.
    unknown_events: usize,
}
impl Ran {
    fn calls(&self) -> Vec<&str> {
        self.calls.iter().map(|(call, _)| call.as_str()).collect()
    }
    fn posts(&self) -> Vec<&str> {
        (self.calls.iter())
            .filter(|(call, _)| call == PLACE)
            .map(|(_, body)| body.as_str())
            .collect()
    }
    fn error(&self) -> &VenueError {
        self.result.as_ref().expect_err("a failed command")
    }
}
const CANCEL: &str = "DELETE /v3/algo/order/100";
const PROOF: &str = "GET /v3/algo/order/100";
const PLACE: &str = "POST /v3/algo/order";
const BACK: &str = "GET /v3/algo/order/300";
const SENT: (u16, &str) = (200, r#"{"success":true,"status":"CANCEL_SENT"}"#);
const PAIR: (u16, &str) = (
    200,
    r#"{"success":true,"data":{"rows":[{"orderId":202,"algoType":"TAKE_PROFIT","quantity":0},{"orderId":201,"algoType":"STOP_LOSS","quantity":0},{"orderId":200,"algoType":"POSITIONAL_TP_SL","quantity":0}]}}"#,
);
const ALONE: (u16, &str) = (
    200,
    r#"{"success":true,"data":{"rows":[{"orderId":301,"algoType":"STOP_LOSS","quantity":0},{"orderId":300,"algoType":"POSITIONAL_TP_SL","quantity":0}]}}"#,
);
const REFUSED: (u16, &str) = (
    400,
    r#"{"success":false,"code":-1005,"message":"trigger price must be less than 60000"}"#,
);
/// WOO's general code proves nothing either way.
const VAGUE: (u16, &str) = (
    400,
    r#"{"success":false,"code":-1012,"message":"RPC failed"}"#,
);
const EDIT: &str = "PUT /v3/algo/order/100";
const EDITED: (u16, &str) = (
    200,
    r#"{"success":true,"data":{"success":true,"status":"EDIT_SENT"}}"#,
);
/// The take profit `add_tp` asks for, once WOO holds it.
const NEW_TP: Child = ("102", "TAKE_PROFIT", 66000.0, "MARK_PRICE");
/// Status 0: the answer is lost.
const LOST: (u16, &str) = (0, "");

/// Runs `command`, answering its algo calls from `script` in turn; the last answer repeats.
fn run(e: &mut TestEngine, command: Command, script: &[(u16, &str)]) -> Ran {
    let mut now = 1000.0;
    let mut calls = Vec::new();
    let mut timers: Vec<(TimerId, f64)> = Vec::new();
    let mut unknown_events = 0;
    e.handle(now, Event::Command(command));
    for _ in 0..200 {
        let actions: Vec<Action> = e.drain_actions().collect();
        unknown_events += actions
            .iter()
            .filter(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown"))
            .count();
        for action in &actions {
            match action {
                Action::SetTimer { timer, at_ms } => timers.push((*timer, *at_ms)),
                Action::Notice(Notice::CommandDone { command: 1, result }) => {
                    let (result, took_ms) = (Ok(result.clone()), now - 1000.0);
                    return Ran {
                        calls,
                        result,
                        took_ms,
                        unknown_events,
                    };
                }
                Action::Notice(Notice::CommandFailed { command: 1, error }) => {
                    let (result, took_ms) = (Err(error.clone()), now - 1000.0);
                    return Ran {
                        calls,
                        result,
                        took_ms,
                        unknown_events,
                    };
                }
                _ => (),
            }
        }
        let own: Vec<_> = http(&actions)
            .into_iter()
            .filter(|r| path(r).starts_with("/v3/algo/order") && path(r) != "/v3/algo/orders")
            .collect();
        assert!(own.len() < 2, "one call at a time: {own:?}");
        if let Some(r) = own.first() {
            let (status, body) = script[calls.len().min(script.len() - 1)];
            calls.push((
                format!("{} {}", r.method.as_str(), path(r)),
                r.body.clone().unwrap_or_default(),
            ));
            now += 20.0;
            let event = if status == 0 {
                Event::HttpFailed {
                    request: r.id,
                    error: "connection lost",
                }
            } else {
                Event::HttpResponse {
                    request: r.id,
                    response: Response {
                        status,
                        headers: "",
                        body,
                    },
                }
            };
            e.handle(now, event);
            continue;
        }
        timers.sort_by(|a, b| a.1.total_cmp(&b.1));
        assert!(!timers.is_empty(), "the command stalled after {calls:?}");
        let (timer, at) = timers.remove(0);
        now = now.max(at);
        e.handle(now, Event::TimerFired { timer });
    }
    panic!("no result after {calls:?}");
}
fn legs(body: &str) -> Vec<(String, String, String)> {
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["algoType"], "POSITIONAL_TP_SL");
    let text = |v: &serde_json::Value| v.as_str().unwrap().to_owned();
    (body["childOrders"].as_array().unwrap().iter())
        .map(|c| {
            assert_eq!(c["type"], "CLOSE_POSITION");
            assert_eq!(c["side"], "SELL");
            (
                text(&c["algoType"]),
                text(&c["triggerPrice"]),
                text(&c["triggerPriceType"]),
            )
        })
        .collect()
}
fn leg(kind: &str, price: &str, source: &str) -> (String, String, String) {
    (kind.into(), price.into(), source.into())
}
fn no_stop(unknown: bool) -> String {
    stop_gone_text("BTCUSDT", OrderSide::Sell, OrderType::StopLoss, unknown)
}

#[test]
fn a_missing_leg_is_added_in_place_and_confirmed_by_a_read() {
    let tp = TP;
    let new_sl: Child = ("101", "STOP_LOSS", 57000.0, "MARK_PRICE");
    let add_sl = || Command::PlaceOrders {
        command: 1,
        orders: vec![whole(OrderType::StopLoss, 57000.0)],
    };
    for (rests, command, added) in [(SL, add_tp(), NEW_TP), (tp, add_sl(), new_sl)] {
        let (alone, both) = (
            read("100", "NEW", &[rests]),
            read("100", "NEW", &[rests, added]),
        );
        let ran = run(
            &mut engine(&[rests]),
            command,
            &[(200, &alone), EDITED, (200, &alone), (200, &both)],
        );
        assert_eq!(ran.calls(), [PROOF, EDIT, PROOF, PROOF]);
        // Without `triggerPriceType` WOO uses the last price.
        assert_eq!(
            ran.calls[1].1,
            format!(
                r#"{{"childOrders":[{{"algoOrderId":"{}","triggerPrice":"{}","triggerPriceType":"MARK_PRICE"}}]}}"#,
                added.0, added.2
            )
        );
        assert_eq!(ran.result.unwrap(), format!(r#"["{}"]"#, added.0));
    }
}

#[test]
fn a_refused_edit_says_the_stop_is_still_there_and_sends_nothing_else() {
    let alone = read("100", "NEW", &[SL]);
    // Past the mark, as WOO refused it live.
    let past = r#"{"success":false,"code":-1103,"errorCode":317078,"message":"wrong side"}"#;
    let ran = run(
        &mut engine(&[SL]),
        add_tp(),
        &[(200, &alone), (400, past), (200, &alone)],
    );
    assert_eq!(ran.calls(), [PROOF, EDIT]);
    let error = ran.error();
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.message,
        "Your BTCUSDT take profit wasn’t placed, and your stop is still in place: WOO request failed: wrong side"
    );
    assert!(error.elements.is_none() && error.partial.is_none());
}

#[test]
fn an_edit_of_unknown_outcome_is_settled_by_reading_and_never_resent_or_cancelled() {
    let alone = read("100", "NEW", &[SL]);
    let both = read("100", "NEW", &[SL, NEW_TP]);
    for unknown in [LOST, VAGUE] {
        let ran = run(
            &mut engine(&[SL]),
            add_tp(),
            &[(200, &alone), unknown, (200, &both)],
        );
        assert_eq!(ran.calls(), [PROOF, EDIT, PROOF]);
        assert_eq!(ran.result.unwrap(), r#"["102"]"#);
    }
    // No read shows the leg, or only on another price source.
    let last: Child = ("102", "TAKE_PROFIT", 66000.0, "MARKET_PRICE");
    let other = read("100", "NEW", &[SL, last]);
    for (answer, shown, text) in [
        (
            EDITED,
            (200, alone.as_str()),
            "Your BTCUSDT long position may have no take profit: its take profit wasn’t confirmed, but its stop is still in place. Check your open orders before adding protection.",
        ),
        (
            EDITED,
            (200, other.as_str()),
            "Your BTCUSDT long position may have no take profit: its take profit wasn’t confirmed, but its stop is still in place. Check your open orders before adding protection.",
        ),
        (
            LOST,
            (200, alone.as_str()),
            "Your BTCUSDT long position may have no take profit: its take profit wasn’t confirmed, but its stop is still in place: connection lost. Check your open orders before adding protection.",
        ),
        (
            EDITED,
            LOST,
            "Your BTCUSDT long position may be unprotected: its take profit wasn’t confirmed, and WOO didn’t show its stop. Check your open orders before adding protection.",
        ),
    ] {
        let ran = run(
            &mut engine(&[SL]),
            add_tp(),
            &[(200, &alone), answer, shown],
        );
        assert_eq!(ran.calls()[..2], [PROOF, EDIT]);
        assert!(ran.calls()[2..].iter().all(|call| *call == PROOF));
        assert!(ran.took_ms < 3_000.0, "{}", ran.took_ms);
        assert_eq!(ran.error().message, text);
        assert_eq!(ran.error().outcome, Some(Outcome::Unknown));
        assert_eq!(ran.unknown_events, 1);
    }
}

#[test]
fn a_missing_leg_waits_for_a_read_that_shows_where_it_goes() {
    let closed = read("100", "CANCELLED", &[SL]);
    let fired = read("100", "FILLED", &[SL]);
    let alone = read("100", "NEW", &[SL]);
    let mut bare: serde_json::Value = serde_json::from_str(&alone).unwrap();
    bare["data"]["childOrders"].as_array_mut().unwrap().pop();
    let bare = bare.to_string();
    let unfound = "Your BTCUSDT take profit wasn’t placed: WOO didn’t show where it goes beside your stop. Nothing was changed, so you can try again.";
    for (shown, outcome, text) in [
        (LOST, Some(Outcome::NotSent), unfound),
        ((200, bare.as_str()), Some(Outcome::NotSent), unfound),
        (
            (200, closed.as_str()),
            Some(Outcome::NotSent),
            "Your BTCUSDT stop is no longer open, so your take profit wasn’t placed. Check your open orders and positions before trying again.",
        ),
        (
            (200, fired.as_str()),
            Some(Outcome::NotSent),
            "Your BTCUSDT stop triggered while it was being changed, so nothing was placed. Check your open orders and positions before trying again.",
        ),
    ] {
        let ran = run(&mut engine(&[SL]), add_tp(), &[shown]);
        assert!(ran.calls().iter().all(|call| *call == PROOF));
        assert_eq!(ran.error().message, text);
        assert_eq!(ran.error().outcome, outcome);
    }
}

#[test]
fn a_leg_that_ends_right_after_its_edit_is_reported_as_it_ended() {
    let alone = read("100", "NEW", &[SL]);
    let end = |status: &str, fired: usize| {
        let row = root_row("100", status, &[SL, NEW_TP], false);
        let mut root: serde_json::Value = serde_json::from_str(&row).unwrap();
        for (index, leg) in (root["childOrders"].as_array_mut().unwrap().iter_mut()).enumerate() {
            leg["isTriggered"] = (index == fired).into();
            if index != fired {
                leg["algoStatus"] = "CANCELLED".into();
            }
        }
        serde_json::json!({"success": true, "data": root}).to_string()
    };
    // The new take profit filled at once: it was placed.
    let ran = run(
        &mut engine(&[SL]),
        add_tp(),
        &[(200, &alone), EDITED, (200, &end("FILLED", 1))],
    );
    assert_eq!(ran.result.unwrap(), r#"["102"]"#);
    for (shown, text) in [
        (
            end("FILLED", 0),
            "Your BTCUSDT stop triggered while it was being changed, so nothing was placed. Check your open orders and positions before trying again.",
        ),
        (
            end("CANCELLED", 9),
            "Your BTCUSDT stop is no longer open, so your take profit wasn’t placed. Check your open orders and positions before trying again.",
        ),
    ] {
        let ran = run(
            &mut engine(&[SL]),
            add_tp(),
            &[(200, &alone), EDITED, (200, &shown)],
        );
        assert_eq!(ran.calls(), [PROOF, EDIT, PROOF]);
        assert_eq!(ran.error().message, text);
    }
}

#[test]
fn a_leg_added_with_other_orders_reports_one_write() {
    let alone = read("100", "NEW", &[SL]);
    let mut sized = whole(OrderType::TakeProfit, 67000.0);
    sized.amount = 0.01;
    let command = Command::PlaceOrders {
        command: 1,
        orders: vec![whole(OrderType::TakeProfit, 66000.0), sized],
    };
    let ran = run(&mut engine(&[SL]), command, &[(200, &alone), REFUSED]);
    assert_eq!(ran.calls(), [PROOF, EDIT]);
    let rows = ran.error().elements.as_ref().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| matches!(row.result, ElementResult::NotSent { .. }))
    );
}

#[test]
fn the_leg_a_lone_stop_lacks_is_no_order_and_no_malformed_row() {
    let e = engine(&[SL]);
    let ids: Vec<_> = e.store().orders().iter().map(|o| o.id.clone()).collect();
    assert_eq!(ids, ["101"]);
}

/// The answers WOO gave live on 2026-12-27, with ids, prices and sizes replaced.
#[test]
fn the_live_answers_read_as_they_were() {
    let live: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/whole-position-edit.json")).unwrap();
    let body = |row: &str| serde_json::json!({"success": true, "data": live[row]}).to_string();
    // The captured cancelled lone stop: its inactive take profit is not put back with it.
    let ran = run(
        &mut engine(&[SL, TP]),
        add_tp(),
        &[SENT, (200, &body("cancelledLoneStop")), PAIR],
    );
    assert_eq!(legs(ran.posts()[0]).len(), 2);
    assert_eq!(
        legs(ran.posts()[0])[0],
        leg("STOP_LOSS", "58000", "MARK_PRICE")
    );
    // The captured pair whose added take profit filled.
    let ran = run(
        &mut engine(&[SL]),
        add_tp(),
        &[
            (200, &read("100", "NEW", &[SL])),
            EDITED,
            (200, &body("addedTakeProfitFilled")),
        ],
    );
    assert_eq!(ran.result.unwrap(), r#"["102"]"#);
    // A second whole-position order is refused, which is proven: nothing rests from it.
    let second = &live["secondWholeOrder"];
    let ran = run(
        &mut engine(&[]),
        add_tp(),
        &[(
            second["status"].as_u64().unwrap() as u16,
            &second["body"].to_string(),
        )],
    );
    assert_eq!(ran.calls(), [PLACE]);
    assert_eq!(ran.error().outcome, Some(Outcome::Rejected));
    // In a replacement it means another one rests, so the stop isn't called gone.
    let ran = run(
        &mut engine(&[SL, TP]),
        add_tp(),
        &[
            SENT,
            (200, &read("100", "CANCELLED", &[SL, TP])),
            (400, &second["body"].to_string()),
        ],
    );
    assert_eq!(ran.calls(), [CANCEL, PROOF, PLACE]);
    assert_eq!(ran.error().outcome, Some(Outcome::Unknown));
}

#[test]
fn another_trigger_source_is_placed_only_once_the_pairs_cancel_is_proven() {
    let (new, gone) = (
        read("100", "NEW", &[SL, TP]),
        read("100", "CANCELLED", &[SL, TP]),
    );
    let ran = run(
        &mut engine(&[SL, TP]),
        add_tp(),
        &[SENT, (200, &new), (200, &gone), PAIR],
    );
    assert_eq!(ran.calls(), [CANCEL, PROOF, PROOF, PLACE]);
    assert_eq!(
        legs(ran.posts()[0]),
        [
            leg("STOP_LOSS", "58000", "MARK_PRICE"),
            leg("TAKE_PROFIT", "66000", "MARK_PRICE")
        ]
    );
    assert_eq!(ran.result.unwrap(), r#"["202","201","200"]"#);
}

#[test]
fn a_refused_replacement_puts_the_pair_back_and_reads_it_back() {
    let (gone, back) = (
        read("100", "CANCELLED", &[SL, TP]),
        read("300", "NEW", &[SL, TP]),
    );
    let ran = run(
        &mut engine(&[SL, TP]),
        add_tp(),
        &[SENT, (200, &gone), REFUSED, ALONE, (200, &back)],
    );
    assert_eq!(ran.calls(), [CANCEL, PROOF, PLACE, PLACE, BACK]);
    assert_eq!(
        legs(ran.posts()[1]),
        [
            leg("STOP_LOSS", "58000", "MARK_PRICE"),
            leg("TAKE_PROFIT", "65000", "MARKET_PRICE")
        ]
    );
    let error = ran.error();
    assert_eq!(error.protection, Some(Protection::Restored));
    assert_eq!(error.outcome, None);
    assert_eq!(
        error.message,
        "Your BTCUSDT take profit wasn’t placed, and your stop and take profit are back in place unchanged: WOO request failed: trigger price must be less than 60000"
    );
    // Its words and `protection` say it all; a journal would read "1 change applied".
    assert!(error.elements.is_none() && error.partial.is_none());
}

#[test]
fn the_put_back_uses_what_the_venue_held_not_a_stale_row() {
    // The stop was moved elsewhere since our last row.
    let moved: Child = ("101", "STOP_LOSS", 59000.0, "MARKET_PRICE");
    let (gone, back) = (
        read("100", "CANCELLED", &[moved, TP]),
        read("300", "NEW", &[moved, TP]),
    );
    let ran = run(
        &mut engine(&[SL, TP]),
        add_tp(),
        &[SENT, (200, &gone), REFUSED, ALONE, (200, &back)],
    );
    let stop = leg("STOP_LOSS", "59000", "MARKET_PRICE");
    assert_eq!(legs(ran.posts()[0])[0], stop);
    assert_eq!(legs(ran.posts()[1])[0], stop);
    assert_eq!(ran.error().protection, Some(Protection::Restored));
}

#[test]
fn a_refused_put_back_says_the_position_has_no_stop() {
    let gone = read("100", "CANCELLED", &[SL, TP]);
    let ran = run(
        &mut engine(&[SL, TP]),
        add_tp(),
        &[SENT, (200, &gone), REFUSED, REFUSED],
    );
    assert_eq!(ran.calls(), [CANCEL, PROOF, PLACE, PLACE]);
    let error = ran.error();
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert_eq!(error.outcome, None);
    assert!(
        error.message.starts_with(&no_stop(false)),
        "{}",
        error.message
    );
    assert!(error.message.contains("trigger price must be less than"));
    assert!(error.elements.is_none());
}

#[test]
fn an_unknown_replacement_or_put_back_is_never_resent_and_names_the_stop() {
    let gone = read("100", "CANCELLED", &[SL, TP]);
    for unknown in [VAGUE, LOST, (200, r#"{"success":true,"data":{}}"#)] {
        let ran = run(
            &mut engine(&[SL, TP]),
            add_tp(),
            &[SENT, (200, &gone), unknown, unknown],
        );
        assert_eq!(ran.calls(), [CANCEL, PROOF, PLACE], "{unknown:?}");
        let error = ran.error();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.protection, None);
        assert!(
            carries_guidance(&error.message, &no_stop(true)),
            "{}",
            error.message
        );
        let rows = error.elements.as_ref().unwrap();
        assert!(matches!(&rows[0].result, ElementResult::Applied {
            effect: AppliedEffect::Cancel, target_order_id: Some(target), ..
        } if target == "100"));
        assert!(matches!(rows[1].result, ElementResult::Unknown { .. }));

        let ran = run(
            &mut engine(&[SL, TP]),
            add_tp(),
            &[SENT, (200, &gone), REFUSED, unknown, unknown],
        );
        assert_eq!(ran.calls(), [CANCEL, PROOF, PLACE, PLACE], "{unknown:?}");
        let error = ran.error();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.protection, None);
        assert!(
            error.message.starts_with(&no_stop(false)),
            "{}",
            error.message
        );
        assert!(
            (error.message).contains("restoring the original wasn’t confirmed"),
            "{}",
            error.message
        );
    }
}

#[test]
fn a_put_back_that_never_shows_as_working_is_unconfirmed() {
    let gone = read("100", "CANCELLED", &[SL, TP]);
    for shown in [
        read("300", "CANCELLED", &[SL, TP]),
        read(
            "300",
            "NEW",
            &[("301", "STOP_LOSS", 57000.0, "MARK_PRICE"), TP],
        ),
        read("999", "NEW", &[SL, TP]),
    ] {
        let ran = run(
            &mut engine(&[SL, TP]),
            add_tp(),
            &[SENT, (200, &gone), REFUSED, ALONE, (200, &shown)],
        );
        assert_eq!(ran.posts().len(), 2);
        assert_eq!(ran.error().outcome, Some(Outcome::Unknown));
        assert_eq!(ran.error().protection, None);
        assert!(ran.error().message.contains("wasn’t confirmed"));
    }
}

#[test]
fn an_unproven_cancel_places_nothing_and_warns_about_the_stop() {
    let still = read("100", "NEW", &[SL, TP]);
    let other = read("999", "CANCELLED", &[SL, TP]);
    for proof in [(200, still.as_str()), (200, other.as_str()), LOST, VAGUE] {
        let ran = run(&mut engine(&[SL, TP]), add_tp(), &[SENT, proof]);
        assert!(ran.posts().is_empty(), "{proof:?}");
        assert_eq!(
            ran.calls().iter().filter(|c| **c == CANCEL).count(),
            1,
            "{proof:?}"
        );
        // Auto SL waits 5 s for a stop to come back; the reads must end well before.
        assert!(ran.took_ms < 3_000.0, "{}", ran.took_ms);
        let error = ran.error();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(
            error.message,
            "Your BTCUSDT long position may be unprotected: its stop’s cancellation wasn’t confirmed, so nothing was placed. Check your open orders before adding protection."
        );
        let rows = error.elements.as_ref().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0].result, ElementResult::Unknown { .. }));
        assert!(matches!(
            rows[1].result,
            ElementResult::NotSent { error: None }
        ));
        assert_eq!(ran.unknown_events, 1);
    }
}

#[test]
fn a_cancel_of_unknown_outcome_is_settled_by_reading_never_by_resending() {
    let gone = read("100", "CANCELLED", &[SL, TP]);
    for unknown in [LOST, VAGUE] {
        let ran = run(
            &mut engine(&[SL, TP]),
            add_tp(),
            &[unknown, (200, &gone), PAIR],
        );
        assert_eq!(ran.calls(), [CANCEL, PROOF, PLACE]);
        assert!(ran.result.is_ok());
    }
}

#[test]
fn a_refused_cancel_changes_nothing() {
    let ran = run(&mut engine(&[SL, TP]), add_tp(), &[REFUSED]);
    assert_eq!(ran.calls(), [CANCEL]);
    assert_eq!(ran.error().outcome, Some(Outcome::Rejected));
}

#[test]
fn a_stop_that_fired_during_the_cancel_is_not_put_back() {
    let fired = format!(
        r#"{{"success":true,"data":{}}}"#,
        root_row("100", "CANCELLED", &[SL, TP], true)
    );
    let filled = read("100", "FILLED", &[SL, TP]);
    for proof in [fired, filled] {
        let ran = run(&mut engine(&[SL, TP]), add_tp(), &[SENT, (200, &proof)]);
        assert_eq!(ran.calls(), [CANCEL, PROOF]);
        assert_eq!(
            ran.error().message,
            "Your BTCUSDT stop or take profit triggered while it was being changed, so nothing was placed. Check your open orders and positions before trying again."
        );
    }
}

#[test]
fn a_leg_that_fired_is_named_and_an_unclear_one_is_not_guessed() {
    let read = |stop: bool, profit: bool| {
        let row = root_row("100", "CANCELLED", &[SL, TP], false);
        let mut root: serde_json::Value = serde_json::from_str(&row).unwrap();
        root["childOrders"][0]["isTriggered"] = stop.into();
        root["childOrders"][1]["isTriggered"] = profit.into();
        if !stop && !profit {
            root["algoStatus"] = "FILLED".into();
        }
        serde_json::json!({"success": true, "data": root}).to_string()
    };
    for (stop, profit, what) in [
        (false, true, "take profit"),
        (true, false, "stop"),
        (true, true, "stop or take profit"),
        (false, false, "stop or take profit"),
    ] {
        let proof = read(stop, profit);
        let ran = run(&mut engine(&[SL, TP]), add_tp(), &[SENT, (200, &proof)]);
        assert_eq!(ran.calls(), [CANCEL, PROOF]);
        assert_eq!(
            ran.error().message,
            format!(
                "Your BTCUSDT {what} triggered while it was being changed, so nothing was placed. Check your open orders and positions before trying again."
            )
        );
    }
}

#[test]
fn replacing_one_leg_of_a_pair_edits_it_in_place() {
    for (kind, price, id, source) in [
        (OrderType::StopLoss, 58500.0, "101", "MARK_PRICE"),
        (OrderType::TakeProfit, 66000.0, "102", "MARKET_PRICE"),
    ] {
        let mut o = whole(kind, price);
        o.trigger_type = Some(if kind == OrderType::StopLoss {
            StopTriggerType::MarkPrice
        } else {
            StopTriggerType::LastPrice
        });
        let place = Command::PlaceOrders {
            command: 1,
            orders: vec![o],
        };
        let ran = run(&mut engine(&[SL, TP]), place, &[EDITED]);
        assert_eq!(ran.calls(), [EDIT]);
        assert_eq!(
            ran.calls[0].1,
            format!(
                r#"{{"childOrders":[{{"algoOrderId":"{id}","triggerPrice":"{price}","triggerPriceType":"{source}"}}]}}"#
            )
        );
        assert_eq!(ran.result.unwrap(), format!(r#"["{id}"]"#));
    }
}

/// A read of the pair with each leg on or off; WOO keeps no price for one that is off.
fn switched(status: &str, stop: bool, profit: bool) -> String {
    let row = root_row("100", status, &[SL, TP], false);
    let mut root: serde_json::Value = serde_json::from_str(&row).unwrap();
    for (child, on) in [(0, stop), (1, profit)] {
        if !on {
            let leg = root["childOrders"][child].as_object_mut().unwrap();
            leg.insert("isActivated".into(), false.into());
            leg.remove("triggerPrice");
        }
    }
    serde_json::json!({"success": true, "data": root}).to_string()
}
fn only_leg_left() -> (u16, String) {
    let live: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/whole-position-edit.json")).unwrap();
    let refusal = &live["lastLegSwitchedOff"];
    (
        refusal["status"].as_u64().unwrap() as u16,
        refusal["body"].to_string(),
    )
}

#[test]
fn cancelling_one_leg_switches_it_off_and_leaves_the_other_alone() {
    for (id, stop, profit) in [("102", true, false), ("101", false, true)] {
        let on = switched("NEW", true, true);
        let off = switched("NEW", stop, profit);
        // The edit's answer may be lost, and the first read may still show the leg.
        for answer in [EDITED, LOST] {
            let ran = run(
                &mut engine(&[SL, TP]),
                cancel(&[id]),
                &[answer, (200, &on), (200, &off)],
            );
            assert_eq!(ran.calls(), [EDIT, PROOF, PROOF]);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&ran.calls[0].1).unwrap(),
                serde_json::json!({"childOrders": [{"algoOrderId": id, "isActivated": false}]})
            );
            assert_eq!(ran.result.unwrap(), "[]");
        }
    }
}

#[test]
fn a_refused_switch_off_changes_nothing_and_cancels_nothing() {
    let ran = run(&mut engine(&[SL, TP]), cancel(&["102"]), &[REFUSED]);
    assert_eq!(ran.calls(), [EDIT]);
    assert_eq!(ran.error().outcome, Some(Outcome::Rejected));
    assert!(
        (ran.error().message)
            .starts_with("Your BTCUSDT take profit wasn’t cancelled, and nothing was changed")
    );
}

#[test]
fn a_leg_that_never_reads_as_off_is_unconfirmed_and_nothing_is_cancelled() {
    let on = switched("NEW", true, true);
    for answer in [EDITED, LOST] {
        let ran = run(
            &mut engine(&[SL, TP]),
            cancel(&["102"]),
            &[answer, (200, &on)],
        );
        assert_eq!(ran.calls()[0], EDIT);
        assert!(ran.calls()[1..].iter().all(|call| *call == PROOF));
        assert_eq!(ran.error().outcome, Some(Outcome::Unknown));
        assert!(carries_guidance(
            &ran.error().message,
            "Your BTCUSDT take profit’s cancellation wasn’t confirmed. Check your open orders before trying again."
        ));
    }
}

#[test]
fn a_pair_with_both_legs_off_is_cancelled() {
    // Both were switched off at the same moment: each edit was accepted.
    let empty = switched("NEW", false, false);
    let gone = switched("CANCELLED", false, false);
    let ran = run(
        &mut engine(&[SL, TP]),
        cancel(&["102"]),
        &[EDITED, (200, &empty), SENT, (200, &gone)],
    );
    assert_eq!(ran.calls(), [EDIT, PROOF, CANCEL, PROOF]);
    assert_eq!(ran.result.unwrap(), "[]");
    // Another device cancelled the empty pair first: the refusal is settled by reading.
    let ran = run(
        &mut engine(&[SL, TP]),
        cancel(&["102"]),
        &[EDITED, (200, &empty), REFUSED, (200, &gone)],
    );
    assert_eq!(ran.calls(), [EDIT, PROOF, CANCEL, PROOF]);
    assert_eq!(ran.result.unwrap(), "[]");
}

#[test]
fn the_last_leg_that_is_on_goes_with_its_pair() {
    // Our list still showed both; WOO had switched the stop off already.
    let (status, refusal) = only_leg_left();
    let alone = switched("NEW", false, true);
    let gone = switched("CANCELLED", false, true);
    let ran = run(
        &mut engine(&[SL, TP]),
        cancel(&["102"]),
        &[(status, &refusal), (200, &alone), SENT, (200, &gone)],
    );
    assert_eq!(ran.calls(), [EDIT, PROOF, CANCEL, PROOF]);
    assert_eq!(ran.result.unwrap(), "[]");
}

#[test]
fn the_refusal_for_a_last_leg_cancels_nothing_while_the_other_reads_as_on() {
    let (status, refusal) = only_leg_left();
    let both = switched("NEW", true, true);
    // Read as on, or never read at all.
    for (script, reads) in [
        (vec![(status, refusal.as_str()), (200, both.as_str())], 1),
        (vec![(status, refusal.as_str()), (500, "")], 8),
    ] {
        let ran = run(&mut engine(&[SL, TP]), cancel(&["102"]), &script);
        assert_eq!(ran.calls()[0], EDIT);
        assert_eq!(ran.calls()[1..], vec![PROOF; reads]);
        assert_eq!(ran.error().outcome, Some(Outcome::Rejected));
        assert!(
            (ran.error().message)
                .starts_with("Your BTCUSDT take profit wasn’t cancelled, and nothing was changed")
        );
    }
}

#[test]
fn an_algo_that_ended_with_the_kept_leg_says_so_and_places_nothing() {
    for (id, stop, profit, text) in [
        (
            "102",
            true,
            false,
            "Your BTCUSDT long position may be unprotected: its stop was cancelled together with its take profit.",
        ),
        (
            "101",
            false,
            true,
            "Your BTCUSDT long position may have no take profit: its take profit was cancelled together with its stop.",
        ),
    ] {
        for answer in [EDITED, LOST] {
            for status in ["CANCELLED", "REJECTED"] {
                let ended = switched(status, stop, profit);
                let ran = run(
                    &mut engine(&[SL, TP]),
                    cancel(&[id]),
                    &[answer, (200, &ended)],
                );
                assert_eq!(ran.calls(), [EDIT, PROOF]);
                assert_eq!(ran.error().protection, Some(Protection::Unprotected));
                assert_eq!(ran.error().outcome, None);
                assert!(carries_guidance(
                    &ran.error().message,
                    &format!("{text} Check your open orders before adding protection.")
                ));
            }
        }
    }
    // The other leg was off already, so nothing was lost with it.
    let empty = switched("CANCELLED", false, false);
    let ran = run(
        &mut engine(&[SL, TP]),
        cancel(&["102"]),
        &[EDITED, (200, &empty)],
    );
    assert_eq!(ran.result.unwrap(), "[]");
}

#[test]
fn a_leg_listed_as_off_with_a_price_is_not_placed_again() {
    let empty = switched("NEW", false, false);
    let mut gone: serde_json::Value =
        serde_json::from_str(&switched("CANCELLED", false, false)).unwrap();
    gone["data"]["childOrders"][0]["triggerPrice"] = 58000.into();
    let gone = gone.to_string();
    let ran = run(
        &mut engine(&[SL, TP]),
        cancel(&["102"]),
        &[EDITED, (200, &empty), SENT, (200, &gone)],
    );
    assert_eq!(ran.calls(), [EDIT, PROOF, CANCEL, PROOF]);
    assert_eq!(ran.result.unwrap(), "[]");
}

#[test]
fn an_empty_pair_that_may_remain_is_named() {
    let empty = switched("NEW", false, false);
    let ran = run(
        &mut engine(&[SL, TP]),
        cancel(&["102"]),
        &[EDITED, (200, &empty), SENT, (200, &empty)],
    );
    assert!(ran.posts().is_empty());
    assert_eq!(ran.error().outcome, Some(Outcome::Unknown));
    assert!(carries_guidance(
        &ran.error().message,
        "Your BTCUSDT take profit’s cancellation wasn’t confirmed, and WOO may still hold the order that kept it. Check your open orders before trying again."
    ));
}

#[test]
fn a_leg_switched_on_again_before_the_pairs_cancel_is_placed_again() {
    let empty = switched("NEW", false, false);
    let gone = switched("CANCELLED", true, false);
    let back = read("300", "NEW", &[SL]);
    let refused_once = [
        EDITED,
        (200, empty.as_str()),
        SENT,
        (200, gone.as_str()),
        REFUSED,
        ALONE,
        (200, back.as_str()),
    ];
    let placed: Vec<_> = (refused_once[..4].iter().copied()).chain([ALONE]).collect();
    for (script, posts) in [(placed, 1), (refused_once.to_vec(), 2)] {
        let ran = run(&mut engine(&[SL, TP]), cancel(&["102"]), &script);
        assert_eq!(ran.posts().len(), posts);
        for post in ran.posts() {
            assert_eq!(legs(post), [leg("STOP_LOSS", "58000", "MARK_PRICE")]);
        }
        assert_eq!(ran.result.unwrap(), "[]");
    }
    // Refused twice, the position has no stop, and the message says so.
    let ran = run(&mut engine(&[SL, TP]), cancel(&["102"]), &refused_once[..5]);
    assert_eq!(ran.error().protection, Some(Protection::Unprotected));
    assert!(ran.error().message.starts_with(&no_stop(false)));
}

#[test]
fn a_leg_that_fires_while_the_other_is_cancelled_is_named() {
    let fired = format!(
        r#"{{"success":true,"data":{}}}"#,
        root_row("100", "FILLED", &[SL, TP], true)
    );
    let ran = run(
        &mut engine(&[SL, TP]),
        cancel(&["102"]),
        &[EDITED, (200, &fired)],
    );
    assert_eq!(ran.calls(), [EDIT, PROOF]);
    assert_eq!(
        ran.error().message,
        "Your BTCUSDT stop or take profit triggered while it was being changed. Check your open orders and positions before trying again."
    );
}

#[test]
fn cancelling_both_legs_or_a_lone_leg_places_nothing() {
    let ran = run(&mut engine(&[SL, TP]), cancel(&["101", "102"]), &[SENT]);
    assert_eq!(ran.calls(), [CANCEL]);
    let ran = run(&mut engine(&[SL]), cancel(&["101"]), &[SENT]);
    assert_eq!(ran.calls(), [CANCEL]);
}

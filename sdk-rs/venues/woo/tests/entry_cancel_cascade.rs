//! TEAL-182: cancelling an entry that never filled also cancels the positional
//! TP/SL placed with it. Reply shapes are WOO's own, captured live on 2026-12-01
//! (PERP_DOGE_USDT, renamed to the fixture market).
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Method, Notice, Response};
use safe_cex_venue_woo::{Options, Woo};
use support::*;

const ENTRY: &str = "95604468171";
const ENTRY_LINK: &str = "8000000000004561";
const ROOT: &str = "13093753";

fn engine() -> TestEngine {
    let (seed, _) = started();
    let mut e = safe_cex_engine::test_support::seeded_engine(Woo::new(Options {
        key: Some("fixture-key".into()),
        secret: Some("fixture-secret".into()),
        application_id: Some("fixture-app".into()),
        ..Default::default()
    }));
    e.store_mut().set_markets(seed.store().markets().to_vec());
    e.store_mut().set_tickers(seed.store().tickers().to_vec());
    e
}
fn bracket() -> PlaceOrderOpts {
    serde_json::from_str(
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":59000,"stopLoss":58000,"takeProfit":62000}"#,
    )
    .unwrap()
}
fn entry(client: Option<&str>) -> Order {
    Order {
        id: ENTRY.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 59000.0,
        amount: 0.01,
        filled: 0.0,
        remaining: 0.01,
        reduce_only: false,
        close: None,
        client_order_id: client.map(Into::into),
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}
fn leg(id: &str, kind: OrderType) -> Order {
    Order {
        id: id.into(),
        parent_id: Some(ROOT.into()),
        kind,
        side: OrderSide::Sell,
        reduce_only: true,
        amount: 0.0,
        remaining: 0.0,
        client_order_id: None,
        ..entry(None)
    }
}
fn read_back(status: &str, executed: f64, client: &str) -> String {
    format!(
        r#"{{"success":true,"symbol":"PERP_BTC_USDT","status":"{status}","side":"BUY","created_time":"1796168780.396","leverage":10,"order_id":{ENTRY},"order_tag":"default","price":59000,"type":"LIMIT","quantity":0.01,"amount":null,"visible":0.01,"executed":{executed},"total_fee":0,"fee_asset":"USDT","total_rebate":null,"rebate_asset":"USDT","client_order_id":{client},"reduce_only":false,"realized_pnl":null,"average_executed_price":null,"position_side":"BOTH","Transactions":[],"margin_mode":"CROSS","bid_ask_level":null}}"#
    )
}
fn positions(rows: &str) -> String {
    format!(r#"{{"success":true,"data":{{"positions":[{rows}]}},"timestamp":1796168782469}}"#)
}
const FLAT: &str = r#"{"success":true,"data":{"positions":[]},"timestamp":1796168782469}"#;
fn child(id: &str, kind: &str, trigger: f64, side: &str, close: &str) -> String {
    format!(
        r#"{{"leverage":10,"algoOrderId":{id},"clientOrderId":0,"rootAlgoOrderId":{ROOT},"parentAlgoOrderId":{ROOT},"symbol":"PERP_BTC_USDT","orderTag":"default","algoType":"{kind}","side":"{side}","quantity":0,"isTriggered":false,"triggerPrice":{trigger},"triggerStatus":"USELESS","type":"{close}","rootAlgoStatus":"NEW","algoStatus":"NEW","triggerPriceType":"MARK_PRICE","triggerTime":"0","totalExecutedQuantity":0,"visibleQuantity":0,"averageExecutedPrice":0,"totalFee":0,"feeAsset":"","totalRebate":0,"rebateAsset":"","reduceOnly":true,"createdTime":"1796168780.534","updatedTime":"1796168780.534","isActivated":true,"positionSide":"BOTH","marginMode":"CROSS"}}"#
    )
}
fn algo_row(client: &str, side: &str, close: &str) -> String {
    format!(
        r#"{{"leverage":10,"algoOrderId":{ROOT},"clientOrderId":{client},"rootAlgoOrderId":{ROOT},"parentAlgoOrderId":0,"symbol":"PERP_BTC_USDT","orderTag":"default","algoType":"POSITIONAL_TP_SL","side":"{side}","quantity":0,"isTriggered":false,"triggerStatus":"USELESS","rootAlgoStatus":"NEW","algoStatus":"NEW","triggerPriceType":"USELESS","triggerTime":"0","totalExecutedQuantity":0,"visibleQuantity":0,"averageExecutedPrice":0,"totalFee":0,"feeAsset":"","totalRebate":0,"rebateAsset":"","reduceOnly":true,"createdTime":"1796168780.539","updatedTime":"1796168780.539","isActivated":true,"childOrders":[{},{}],"positionSide":"BOTH","marginMode":"CROSS"}}"#,
        child("13093754", "TAKE_PROFIT", 62000.0, side, close),
        child("13093755", "STOP_LOSS", 58000.0, side, close),
    )
}
fn algos(rows: &[String]) -> String {
    format!(
        r#"{{"success":true,"data":{{"rows":[{}],"meta":{{"total":{},"records_per_page":25,"current_page":1}}}},"timestamp":1796168782205}}"#,
        rows.join(","),
        rows.len()
    )
}
const CANCEL_SENT: &str = r#"{"success":true,"status":"CANCEL_SENT"}"#;
const ENTRY_PATH: &str = "/v1/order/95604468171";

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
    &url[url.find("/v").unwrap()..]
}
/// Releases due timers until the next HTTP request (or the result) appears.
fn settle(e: &mut TestEngine, mut actions: Vec<Action>) -> Vec<Action> {
    for _ in 0..8 {
        if !http(&actions).is_empty() || done(&actions).is_some() {
            return actions;
        }
        let Some((timer, at)) = actions.iter().find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        }) else {
            return actions;
        };
        e.handle(at, Event::TimerFired { timer });
        actions = e.drain_actions().collect();
    }
    actions
}
fn only(actions: &[Action], method: Method, want: &str) -> HttpRequest {
    let requests = http(actions);
    assert_eq!(requests.len(), 1, "one request, got {requests:?}");
    let r = requests[0].clone();
    assert_eq!((r.method, path(&r)), (method, want), "{r:?}");
    r
}
fn answer(e: &mut TestEngine, r: &HttpRequest, status: u16, body: &str) -> Vec<Action> {
    e.handle(
        2000.0,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    let actions = e.drain_actions().collect();
    settle(e, actions)
}
fn done(actions: &[Action]) -> Option<Result<String, String>> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command: 1, result }) => Some(Ok(result.clone())),
        Action::Notice(Notice::CommandFailed { command: 1, error }) => {
            Some(Err(error.legacy_text()))
        }
        _ => None,
    })
}
fn failure(actions: &[Action]) -> safe_cex_engine::VenueError {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(error.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no failure: {actions:?}"))
}
fn cancel(e: &mut TestEngine, ids: &[&str]) -> Vec<Action> {
    e.handle(
        1000.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        }),
    );
    let actions = e.drain_actions().collect();
    settle(e, actions)
}
/// A linked, unfilled entry in the store, cancelled through to its read-back.
fn cancelled_unfilled(e: &mut TestEngine) -> Vec<Action> {
    let a = cancel(e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    answer(e, &r, 200, &read_back("CANCELLED", 0.0, ENTRY_LINK))
}
fn linked() -> TestEngine {
    let mut e = engine();
    e.store_mut().set_orders(vec![entry(Some(ENTRY_LINK))]);
    e
}
fn legs_read(a: &[Action]) -> HttpRequest {
    let r = only(a, Method::Get, "/v3/algo/orders");
    let q = r.url.split('?').nth(1).unwrap_or_default();
    for wanted in [
        "symbol=PERP_BTC_USDT",
        "algoType=POSITIONAL_TP_SL",
        "status=INCOMPLETE",
    ] {
        assert!(q.contains(wanted), "{q}");
    }
    r
}

#[test]
fn a_single_lot_bracket_links_its_entry_and_positional_tp_sl() {
    let mut e = engine();
    e.handle(
        1000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![bracket()],
        }),
    );
    let a: Vec<_> = e.drain_actions().collect();
    let r = only(&a, Method::Post, "/v1/order");
    let body = r.body.clone().unwrap();
    let id = body
        .split('&')
        .find_map(|p| p.strip_prefix("client_order_id="))
        .expect("linked entry ID");
    assert_eq!(id.len(), 16);
    assert!(id.starts_with('8') && id.ends_with('1'), "{id}");
    let a = answer(
        &mut e,
        &r,
        200,
        &format!(r#"{{"success":true,"order_id":{ENTRY},"client_order_id":{id}}}"#),
    );
    let r = only(&a, Method::Post, "/v3/algo/order");
    let stem = &id[..15];
    assert!(
        r.body
            .as_deref()
            .unwrap()
            .contains(&format!(r#""clientOrderId":{stem}2"#)),
        "{:?}",
        r.body
    );
}

#[test]
fn plain_and_split_entries_stay_unlinked() {
    // A plain order has nothing to cascade; a split entry is out of scope (ruling 2).
    for (amount, legs) in [(0.01, false), (150.0, true)] {
        let mut e = engine();
        let mut o = bracket();
        o.amount = amount;
        if !legs {
            o.stop_loss = None;
            o.take_profit = None;
        }
        e.handle(
            1000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![o],
            }),
        );
        let a: Vec<_> = e.drain_actions().collect();
        for r in http(&a) {
            assert!(!r.body.unwrap_or_default().contains("client_order_id"));
        }
    }
}

#[test]
fn a_caller_id_in_the_link_range_is_refused_before_any_write() {
    let mut e = engine();
    let mut o = bracket();
    o.stop_loss = None;
    o.take_profit = None;
    o.client_order_id = Some("8000000000000001".into());
    e.handle(
        1000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![o],
        }),
    );
    let a: Vec<_> = e.drain_actions().collect();
    assert!(http(&a).is_empty());
    assert!(done(&a).unwrap().unwrap_err().contains("reserved"));
    // IDs either side of the range are still accepted.
    for id in ["7999999999999999", "9000000000000000"] {
        let mut e = engine();
        let mut o = bracket();
        o.stop_loss = None;
        o.take_profit = None;
        o.client_order_id = Some(id.into());
        e.handle(
            1000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![o],
            }),
        );
        let a: Vec<_> = e.drain_actions().collect();
        only(&a, Method::Post, "/v1/order");
    }
}

#[test]
fn a_flat_unfilled_cancel_takes_its_positional_tp_sl_with_it() {
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(&mut e, &r, 200, FLAT);
    let r = legs_read(&a);
    let a = answer(
        &mut e,
        &r,
        200,
        &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
    );
    let r = only(&a, Method::Delete, "/v3/algo/order/13093753");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    assert_eq!(done(&a).unwrap(), Ok("[]".into()));
}

#[test]
fn a_fill_in_the_store_keeps_the_legs_without_reading() {
    let mut e = engine();
    let mut o = entry(Some(ENTRY_LINK));
    o.filled = 0.004;
    o.remaining = 0.006;
    e.store_mut().set_orders(vec![o]);
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    assert!(http(&a).is_empty());
    assert_eq!(done(&a).unwrap(), Ok("[]".into()));
}

#[test]
fn a_fill_in_the_read_back_keeps_the_legs() {
    let mut e = linked();
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    let a = answer(&mut e, &r, 200, &read_back("CANCELLED", 0.004, ENTRY_LINK));
    assert!(http(&a).is_empty());
    assert_eq!(done(&a).unwrap(), Ok("[]".into()));
}

#[test]
fn an_open_position_keeps_the_positional_tp_sl_that_protects_it() {
    // Ruling 6(b): WOO's positional TP/SL closes the whole position, so one placed
    // while a position was open protects it too. Cancelling the entry never removes it.
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(
        &mut e,
        &r,
        200,
        &positions(
            r#"{"symbol":"PERP_BTC_USDT","holding":0.02,"pendingLongQty":0,"pendingShortQty":0,"averageOpenPrice":60000,"markPrice":60001,"leverage":10,"estLiqPrice":0,"marginMode":"CROSS","positionSide":"BOTH"}"#,
        ),
    );
    assert!(http(&a).is_empty(), "no leg read or cancel: {a:?}");
    let error = done(&a).unwrap().unwrap_err();
    assert!(
        error.contains("protects your open BTCUSDT position"),
        "{error}"
    );
}

#[test]
fn a_failed_position_read_keeps_the_legs_and_says_so() {
    for status in [500, 400] {
        let mut e = linked();
        let a = cancelled_unfilled(&mut e);
        let r = only(&a, Method::Get, "/v3/positions");
        let a = answer(
            &mut e,
            &r,
            status,
            r#"{"success":false,"code":-1000,"message":"The server encountered an internal error"}"#,
        );
        assert!(http(&a).is_empty());
        let error = done(&a).unwrap().unwrap_err();
        assert!(error.contains("may still be open"), "{error}");
    }
    // A lost read is the same, and keeps an Unknown outcome.
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    e.handle(
        2000.0,
        Event::HttpFailed {
            request: r.id,
            error: "socket closed",
        },
    );
    let a: Vec<_> = e.drain_actions().collect();
    let a = settle(&mut e, a);
    assert!(http(&a).is_empty());
    let error = failure(&a);
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
}

#[test]
fn hedged_only_a_position_on_the_entrys_side_keeps_the_legs() {
    // A short position isn't closed by a long entry's TP/SL, so it doesn't hold them.
    let mut e = linked();
    e.store_mut().set_hedged(true);
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(
        &mut e,
        &r,
        200,
        &positions(
            r#"{"symbol":"PERP_BTC_USDT","holding":-0.02,"averageOpenPrice":60000,"leverage":10,"marginMode":"CROSS","positionSide":"SHORT"}"#,
        ),
    );
    let r = legs_read(&a);
    let row = algo_row("8000000000004562", "SELL", "CLOSE_POSITION").replace("BOTH", "LONG");
    let a = answer(&mut e, &r, 200, &algos(&[row]));
    let r = only(&a, Method::Delete, "/v3/algo/order/13093753");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    assert_eq!(done(&a).unwrap(), Ok("[]".into()));

    let mut e = linked();
    e.store_mut().set_hedged(true);
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(
        &mut e,
        &r,
        200,
        &positions(
            r#"{"symbol":"PERP_BTC_USDT","holding":0.02,"averageOpenPrice":60000,"leverage":10,"marginMode":"CROSS","positionSide":"LONG"}"#,
        ),
    );
    assert!(http(&a).is_empty());
    assert!(
        done(&a)
            .unwrap()
            .unwrap_err()
            .contains("protects your open")
    );
}

#[test]
fn an_entry_not_proven_cancelled_keeps_the_legs_and_says_so() {
    let mut e = linked();
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let mut a = answer(&mut e, &r, 200, CANCEL_SENT);
    // Re-read a few times, then give up without touching the legs.
    for _ in 0..3 {
        let r = only(&a, Method::Get, ENTRY_PATH);
        a = answer(&mut e, &r, 200, &read_back("NEW", 0.0, ENTRY_LINK));
        if done(&a).is_some() {
            break;
        }
    }
    assert!(http(&a).is_empty());
    let error = done(&a).unwrap().unwrap_err();
    assert!(error.contains(&format!("entry {ENTRY}")), "{error}");
    assert!(error.contains("may still be open"), "{error}");
}

#[test]
fn a_read_back_with_another_link_keeps_the_legs() {
    for client in ["8000000000009991", "null", "123"] {
        let mut e = linked();
        let a = cancel(&mut e, &[ENTRY]);
        let r = only(&a, Method::Delete, "/v1/order");
        let a = answer(&mut e, &r, 200, CANCEL_SENT);
        let r = only(&a, Method::Get, ENTRY_PATH);
        let a = answer(&mut e, &r, 200, &read_back("CANCELLED", 0.0, client));
        assert!(http(&a).is_empty(), "{client}");
        assert!(done(&a).unwrap().unwrap_err().contains("may still be open"));
    }
}

#[test]
fn a_bad_fill_in_the_read_back_keeps_the_legs() {
    let mut e = linked();
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    let a = answer(&mut e, &r, 200, &read_back("CANCELLED", -1.0, ENTRY_LINK));
    assert!(http(&a).is_empty());
    assert!(done(&a).unwrap().unwrap_err().contains("may still be open"));
}

#[test]
fn a_missing_positional_tp_sl_is_named_as_possibly_open() {
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(&mut e, &r, 200, FLAT);
    let r = legs_read(&a);
    let a = answer(&mut e, &r, 200, &algos(&[]));
    assert!(http(&a).is_empty());
    assert!(done(&a).unwrap().unwrap_err().contains("may still be open"));
}

#[test]
fn a_positional_row_that_isnt_the_entrys_own_is_never_cancelled() {
    // Ruling 6(b): another link, the entry's own side, or a leg that isn't
    // CLOSE_POSITION is not this entry's TP/SL.
    for row in [
        algo_row("8000000000009992", "SELL", "CLOSE_POSITION"),
        algo_row("0", "SELL", "CLOSE_POSITION"),
        algo_row("8000000000004562", "BUY", "CLOSE_POSITION"),
        algo_row("8000000000004562", "SELL", "MARKET"),
        algo_row("8000000000004562", "SELL", "CLOSE_POSITION").replace(
            r#""symbol":"PERP_BTC_USDT","orderTag":"default","algoType":"POSITIONAL_TP_SL""#,
            r#""symbol":"PERP_ETH_USDT","orderTag":"default","algoType":"POSITIONAL_TP_SL""#,
        ),
        algo_row("8000000000004562", "SELL", "CLOSE_POSITION").replacen(
            r#""reduceOnly":true"#,
            r#""reduceOnly":false"#,
            3,
        ),
    ] {
        let mut e = linked();
        let a = cancelled_unfilled(&mut e);
        let r = only(&a, Method::Get, "/v3/positions");
        let a = answer(&mut e, &r, 200, FLAT);
        let r = legs_read(&a);
        let a = answer(&mut e, &r, 200, &algos(std::slice::from_ref(&row)));
        assert!(http(&a).is_empty(), "{row}");
        assert!(done(&a).unwrap().unwrap_err().contains("may still be open"));
    }
}

#[test]
fn a_refused_leg_cancel_names_the_leg_and_woo_reply() {
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(&mut e, &r, 200, FLAT);
    let r = legs_read(&a);
    let a = answer(
        &mut e,
        &r,
        200,
        &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
    );
    let r = only(&a, Method::Delete, "/v3/algo/order/13093753");
    let a = answer(
        &mut e,
        &r,
        400,
        r#"{"success":false,"code":-1006,"errorCode":317039,"message":"Your order and symbol are not valid or already cancelled."}"#,
    );
    let error = done(&a).unwrap().unwrap_err();
    assert!(error.contains(ROOT), "{error}");
    assert!(error.contains("already cancelled"), "{error}");
}

#[test]
fn a_lost_entry_read_keeps_the_legs_with_an_unknown_outcome() {
    let mut e = linked();
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    e.handle(
        2000.0,
        Event::HttpFailed {
            request: r.id,
            error: "socket closed",
        },
    );
    let a: Vec<_> = e.drain_actions().collect();
    let a = settle(&mut e, a);
    assert!(http(&a).is_empty());
    let error = failure(&a);
    assert!(error.message.contains("may still be open"));
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
}

#[test]
fn an_unlinked_entry_cancels_as_before() {
    // TEAL-182 review: a row with no client ID at all is now read back for its
    // link (an_entry_never_seen_with_its_client_id_is_read_back_for_its_link).
    // TEAL-182 review: a reserved ID that isn't an entry link is read back now
    // (a_reserved_client_id_that_isnt_an_entry_link_is_read_back).
    let mut e = engine();
    e.store_mut().set_orders(vec![entry(Some("123"))]);
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    assert!(http(&a).is_empty());
    assert_eq!(done(&a).unwrap(), Ok("[]".into()));
}

#[test]
fn a_link_this_client_placed_survives_a_row_without_its_client_id() {
    let mut e = engine();
    e.handle(
        1000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![bracket()],
        }),
    );
    let a: Vec<_> = e.drain_actions().collect();
    let r = only(&a, Method::Post, "/v1/order");
    let id = r
        .body
        .clone()
        .unwrap()
        .split('&')
        .find_map(|p| p.strip_prefix("client_order_id=").map(str::to_owned))
        .unwrap();
    let a = answer(
        &mut e,
        &r,
        200,
        &format!(r#"{{"success":true,"order_id":{ENTRY},"client_order_id":{id}}}"#),
    );
    let r = only(&a, Method::Post, "/v3/algo/order");
    answer(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"rows":[{"orderId":13093754,"clientOrderId":0,"algoType":"TAKE_PROFIT","quantity":0},{"orderId":13093755,"clientOrderId":0,"algoType":"STOP_LOSS","quantity":0},{"orderId":13093753,"clientOrderId":1,"algoType":"POSITIONAL_TP_SL","quantity":0}]}}"#,
    );
    // The stream row arrived without its client ID.
    e.store_mut().set_orders(vec![entry(None)]);
    e.handle(
        5000.0,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec![ENTRY.into()],
        }),
    );
    let a: Vec<_> = e.drain_actions().collect();
    let a = settle(&mut e, a);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    only(&a, Method::Get, ENTRY_PATH);
}

#[test]
fn a_leg_this_command_already_cancels_is_not_cancelled_twice() {
    let mut e = linked();
    let mut orders = vec![entry(Some(ENTRY_LINK))];
    // Its pair's row, read before, says which entry it belongs to.
    orders.push(Order {
        client_order_id: Some("8000000000004562".into()),
        ..leg("13093754", OrderType::TakeProfit)
    });
    e.store_mut().set_orders(orders);
    let a = cancel(&mut e, &[ENTRY, "13093754"]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    let a = answer(&mut e, &r, 200, &read_back("CANCELLED", 0.0, ENTRY_LINK));
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(&mut e, &r, 200, FLAT);
    let r = legs_read(&a);
    let a = answer(
        &mut e,
        &r,
        200,
        &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
    );
    // Only the user's own cancel of the parent remains.
    let r = only(&a, Method::Delete, "/v3/algo/order/13093753");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    assert_eq!(done(&a).unwrap(), Ok("[]".into()));
}

#[test]
fn a_failed_entry_cancel_names_its_tp_sl() {
    let mut e = linked();
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(
        &mut e,
        &r,
        400,
        r#"{"success":false,"code":-1005,"errorCode":317177,"message":"Order has been terminated","data":{"orderId":95604468171,"clientOrderId":8000000000004561,"status":"CANCELLED","executedQuantity":0,"executedAmount":0,"orderQuantity":0.01}}"#,
    );
    let error = done(&a).unwrap().unwrap_err();
    assert!(error.contains("Order has been terminated"), "{error}");
    assert!(error.contains("may still be open"), "{error}");
}

#[test]
fn a_position_row_without_its_symbol_keeps_the_legs() {
    // Codex review of 1123889f3: an unreadable row may be this symbol's open position.
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(
        &mut e,
        &r,
        200,
        &positions(r#"{"holding":0.02,"positionSide":"BOTH"}"#),
    );
    assert!(http(&a).is_empty(), "no leg read or cancel: {a:?}");
    assert!(done(&a).unwrap().unwrap_err().contains("may still be open"));
}

#[test]
fn a_nested_refusal_of_the_algo_cancel_is_not_success() {
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(&mut e, &r, 200, FLAT);
    let r = legs_read(&a);
    let a = answer(
        &mut e,
        &r,
        200,
        &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
    );
    let r = only(&a, Method::Delete, "/v3/algo/order/13093753");
    let a = answer(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"success":false}}"#,
    );
    let error = done(&a).unwrap().unwrap_err();
    assert!(
        error.contains(ROOT) && error.contains("may still be open"),
        "{error}"
    );
}

#[test]
fn an_entry_never_seen_with_its_client_id_is_read_back_for_its_link() {
    // Codex review of 1123889f3: a fresh client whose row omitted the client ID.
    let mut e = engine();
    e.store_mut().set_orders(vec![entry(None)]);
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    let a = answer(&mut e, &r, 200, &read_back("CANCELLED", 0.0, ENTRY_LINK));
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(&mut e, &r, 200, FLAT);
    let r = legs_read(&a);
    let a = answer(
        &mut e,
        &r,
        200,
        &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
    );
    only(&a, Method::Delete, "/v3/algo/order/13093753");

    // Read back plain, it cancels as before; a lost read names what may be open.
    let mut e = engine();
    e.store_mut().set_orders(vec![entry(None)]);
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    let a = answer(&mut e, &r, 200, &read_back("CANCELLED", 0.0, "null"));
    assert!(http(&a).is_empty());
    assert_eq!(done(&a).unwrap(), Ok("[]".into()));

    let mut e = engine();
    e.store_mut().set_orders(vec![entry(None)]);
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    e.handle(
        2000.0,
        Event::HttpFailed {
            request: r.id,
            error: "socket closed",
        },
    );
    let a: Vec<_> = e.drain_actions().collect();
    let a = settle(&mut e, a);
    assert!(failure(&a).message.contains("may still be open"));
}

#[test]
fn hedged_a_position_whose_side_and_sign_disagree_keeps_the_legs() {
    // Claude review of 1123889f3: only a row that is certainly the other side lets the
    // cascade go on; a LONG row with a negative holding proves nothing.
    for row in [
        r#"{"symbol":"PERP_BTC_USDT","holding":-0.02,"averageOpenPrice":60000,"leverage":10,"marginMode":"CROSS","positionSide":"LONG"}"#,
        r#"{"symbol":"PERP_BTC_USDT","holding":0.02,"averageOpenPrice":60000,"leverage":10,"marginMode":"CROSS","positionSide":"SHORT"}"#,
        r#"{"symbol":"PERP_BTC_USDT","holding":-0.02,"averageOpenPrice":60000,"leverage":10,"marginMode":"CROSS"}"#,
    ] {
        let mut e = linked();
        e.store_mut().set_hedged(true);
        let a = cancelled_unfilled(&mut e);
        let r = only(&a, Method::Get, "/v3/positions");
        let a = answer(&mut e, &r, 200, &positions(row));
        assert!(http(&a).is_empty(), "{row}");
        assert!(
            done(&a)
                .unwrap()
                .unwrap_err()
                .contains("protects your open"),
            "{row}"
        );
    }
}

#[test]
fn a_read_back_that_omits_the_client_id_proves_nothing() {
    // Codex review of 2d84c6dc8: only WOO's null, 0 or a plain ID proves the entry plain.
    let mut e = engine();
    e.store_mut().set_orders(vec![entry(None)]);
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    let row = read_back("CANCELLED", 0.0, "null").replace(r#""client_order_id":null,"#, "");
    let a = answer(&mut e, &r, 200, &row);
    assert!(http(&a).is_empty());
    assert!(done(&a).unwrap().unwrap_err().contains("may still be open"));
}

#[test]
fn an_unreadable_nested_reply_to_the_algo_cancel_is_not_success() {
    for body in [
        r#"{"success":true,"data":{"success":false,"success":false}}"#,
        r#"{"success":true,"data":"refused"}"#,
    ] {
        let mut e = linked();
        let a = cancelled_unfilled(&mut e);
        let r = only(&a, Method::Get, "/v3/positions");
        let a = answer(&mut e, &r, 200, FLAT);
        let r = legs_read(&a);
        let a = answer(
            &mut e,
            &r,
            200,
            &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
        );
        let r = only(&a, Method::Delete, "/v3/algo/order/13093753");
        let a = answer(&mut e, &r, 200, body);
        let error = done(&a).unwrap().unwrap_err();
        assert!(error.contains("may still be open"), "{body}: {error}");
    }
}

#[test]
fn a_reserved_client_id_that_isnt_an_entry_link_is_read_back() {
    // Codex review of c36b5fef2: callers can't use the range, so a reserved ID that
    // isn't a valid entry link proves nothing; the read-back decides.
    let mut e = engine();
    e.store_mut()
        .set_orders(vec![entry(Some("8000000000004562"))]);
    let a = cancel(&mut e, &[ENTRY]);
    let r = only(&a, Method::Delete, "/v1/order");
    let a = answer(&mut e, &r, 200, CANCEL_SENT);
    let r = only(&a, Method::Get, ENTRY_PATH);
    let a = answer(
        &mut e,
        &r,
        200,
        &read_back("CANCELLED", 0.0, "8000000000004562"),
    );
    assert!(http(&a).is_empty());
    assert!(done(&a).unwrap().unwrap_err().contains("may still be open"));
}

/// The lone `order.outcome_unknown` event's `request` and `status` fields.
fn unknown_telemetry(
    actions: &[Action],
) -> (safe_cex_engine::Value, Option<safe_cex_engine::Value>) {
    let events: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                Some(event)
            }
            _ => None,
        })
        .collect();
    assert_eq!(events.len(), 1, "{actions:?}");
    let field = |name| {
        events[0]
            .fields
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.clone())
    };
    (field("request").unwrap(), field("status"))
}

#[test]
fn a_lost_cascade_call_names_its_own_request() {
    // TEAL-200: the entry cancel succeeded, so the unknown operation is the cascade
    // call that was lost (or answered without proof), never the entry cancel.
    let lose = |e: &mut TestEngine, r: &HttpRequest, how: Option<u16>| -> Vec<Action> {
        match how {
            Some(status) => answer(
                e,
                r,
                status,
                r#"{"success":false,"code":-1000,"message":"The server encountered an internal error"}"#,
            ),
            None => {
                e.handle(
                    2000.0,
                    Event::HttpFailed {
                        request: r.id,
                        error: "socket closed",
                    },
                );
                let a = e.drain_actions().collect();
                settle(e, a)
            }
        }
    };
    let check = |a: &[Action], r: &HttpRequest, status: Option<u16>| {
        assert!(http(a).is_empty());
        assert_eq!(failure(a).outcome, Some(safe_cex_engine::Outcome::Unknown));
        let (request, reported) = unknown_telemetry(a);
        assert_eq!(request, r.id.0.to_string().into(), "{}", path(r));
        assert_eq!(reported, status.map(|s| u32::from(s).into()), "{}", path(r));
    };
    for step in 0..4 {
        let mut e = linked();
        let a = cancel(&mut e, &[ENTRY]);
        let entry_cancel = only(&a, Method::Delete, "/v1/order");
        let mut a = answer(&mut e, &entry_cancel, 200, CANCEL_SENT);
        let mut r = only(&a, Method::Get, ENTRY_PATH);
        if step > 0 {
            a = answer(&mut e, &r, 200, &read_back("CANCELLED", 0.0, ENTRY_LINK));
            r = only(&a, Method::Get, "/v3/positions");
        }
        if step > 1 {
            a = answer(&mut e, &r, 200, FLAT);
            r = legs_read(&a);
        }
        if step > 2 {
            a = answer(
                &mut e,
                &r,
                200,
                &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
            );
            r = only(&a, Method::Delete, "/v3/algo/order/13093753");
        }
        assert_ne!(r.id, entry_cancel.id);
        let a = lose(&mut e, &r, None);
        check(&a, &r, None);
    }
    // An algo cancel answered without proof is Unknown too, and names its status.
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    let a = answer(&mut e, &r, 200, FLAT);
    let r = legs_read(&a);
    let a = answer(
        &mut e,
        &r,
        200,
        &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
    );
    let r = only(&a, Method::Delete, "/v3/algo/order/13093753");
    let a = lose(&mut e, &r, Some(500));
    check(&a, &r, Some(500));
}

#[test]
fn independent_cleanup_deadline_retires_hanging_read_and_late_reply() {
    let mut e = linked();
    let a = cancelled_unfilled(&mut e);
    let r = only(&a, Method::Get, "/v3/positions");
    e.prepare_dispatch(122_001.);
    let actions: Vec<_> = e.drain_actions().collect();
    let error = failure(&actions);
    assert!(
        error.message.contains("stop-loss and take-profit"),
        "{error:?}"
    );
    assert!(error.message.contains("may still be open"), "{error:?}");
    e.handle(
        122_002.,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status: 200,
                headers: "",
                body: FLAT,
            },
        },
    );
    let late: Vec<_> = e.drain_actions().collect();
    assert!(http(&late).is_empty());
    assert!(done(&late).is_none());
}

#[test]
fn independent_cleanup_deadline_covers_pacing_wait() {
    let mut e = linked();
    let reply_at = |e: &mut TestEngine, r: HttpRequest, now, body: &str| {
        e.handle(
            now,
            Event::HttpResponse {
                request: r.id,
                response: Response {
                    status: 200,
                    headers: "",
                    body,
                },
            },
        );
        e.drain_actions().collect::<Vec<_>>()
    };
    let a = cancel(&mut e, &[ENTRY]);
    let a = reply_at(
        &mut e,
        only(&a, Method::Delete, "/v1/order"),
        1001.,
        CANCEL_SENT,
    );
    let a = reply_at(
        &mut e,
        only(&a, Method::Get, ENTRY_PATH),
        1002.,
        &read_back("CANCELLED", 0., ENTRY_LINK),
    );
    let a = reply_at(&mut e, only(&a, Method::Get, "/v3/positions"), 1003., FLAT);
    let waiting = reply_at(
        &mut e,
        legs_read(&a),
        1004.,
        &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
    );
    assert!(http(&waiting).is_empty());
    let timer = waiting
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, .. } => Some(*timer),
            _ => None,
        })
        .unwrap();
    e.prepare_dispatch(122_001.);
    let a: Vec<_> = e.drain_actions().collect();
    let error = failure(&a);
    for text in [ENTRY, "stop-loss", "take-profit", "may still be open"] {
        assert!(error.message.contains(text), "{error:?}");
    }
    e.handle(122_002., Event::TimerFired { timer });
    let late: Vec<_> = e.drain_actions().collect();
    assert!(http(&late).is_empty());
}

#[test]
fn an_unknown_503_cancel_does_not_block_the_next_linked_entry() {
    let mut e = linked();
    const SECOND: &str = "95604468172";
    const SECOND_ROOT: &str = "13093853";
    let mut second = entry(Some("8000000000004571"));
    second.id = SECOND.into();
    e.store_mut().upsert_order(second);
    let a = cancel(&mut e, &[ENTRY, SECOND]);
    let a = answer(
        &mut e,
        &only(&a, Method::Delete, "/v1/order"),
        200,
        CANCEL_SENT,
    );
    let a = answer(
        &mut e,
        &only(&a, Method::Get, ENTRY_PATH),
        200,
        &read_back("CANCELLED", 0., ENTRY_LINK),
    );
    let a = answer(&mut e, &only(&a, Method::Get, "/v3/positions"), 200, FLAT);
    let a = answer(
        &mut e,
        &legs_read(&a),
        200,
        &algos(&[algo_row("8000000000004562", "SELL", "CLOSE_POSITION")]),
    );
    let lost = only(&a, Method::Delete, "/v3/algo/order/13093753");
    let a = answer(
        &mut e,
        &lost,
        503,
        r#"{"success":false,"code":-1000,"message":"The server encountered an internal error"}"#,
    );
    if done(&a).is_some() {
        let error = failure(&a);
        panic!(
            "{:?} {:?} {} {:?}",
            error.kind, error.outcome, error.message, error.elements
        );
    }
    let next = only(&a, Method::Delete, "/v1/order");
    assert!(next.body.as_deref().unwrap().contains(SECOND));
    let a = answer(&mut e, &next, 200, CANCEL_SENT);
    let a = answer(
        &mut e,
        &only(&a, Method::Get, "/v1/order/95604468172"),
        200,
        &read_back("CANCELLED", 0., "8000000000004571").replace(ENTRY, SECOND),
    );
    let a = answer(&mut e, &only(&a, Method::Get, "/v3/positions"), 200, FLAT);
    let a = answer(
        &mut e,
        &legs_read(&a),
        200,
        &algos(
            &[algo_row("8000000000004572", "SELL", "CLOSE_POSITION").replace(ROOT, SECOND_ROOT)],
        ),
    );
    let a = answer(
        &mut e,
        &only(&a, Method::Delete, "/v3/algo/order/13093853"),
        200,
        CANCEL_SENT,
    );
    let error = failure(&a);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(error.message.contains(ENTRY));
    assert!(!error.message.contains(SECOND), "{error:?}");
    assert!(http(&a).iter().all(|request| request.id != lost.id));
}

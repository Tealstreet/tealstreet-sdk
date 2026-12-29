#![allow(dead_code)]
mod support;

use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, model::PlaceOrderOpts};
use safe_cex_venue_okx::Okx;
use serde_json::{Value, json};
use support::*;

const MARKET: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","baseCcy":"BTC","quoteCcy":"USDT","state":"live","lotSz":"0.00001","tickSz":"0.1","minSz":"0.0001","maxLmtSz":"100","maxMktSz":"1000000"}"#;
const TICKER: &str = r#"{"instId":"BTC-USDT","last":"40000","open24h":"38000","bidPx":"39999.9","askPx":"40000.1","vol24h":"1.25","volCcy24h":"50000"}"#;
const BALANCE: &str = r#"{"totalEq":"9999","details":[{"ccy":"USDT","cashBal":"100","availBal":"90","eq":"100","eqUsd":"100"},{"ccy":"BTC","cashBal":"0.002","availBal":"0.002","eq":"0.002","eqUsd":"80"}]}"#;

/// A second cash market; no fixture prices it unless a test does.
fn eth_market() -> String {
    MARKET.replace("BTC", "ETH")
}

fn request(action: &Action) -> &HttpRequest {
    let Action::Http(request) = action else {
        panic!("expected HTTP action");
    };
    request
}

fn signed_headers(action: &Action, demo: bool) {
    let headers = &request(action).headers;
    assert!(
        request(action)
            .signer_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("ok-access-sign"))
            || headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("ok-access-sign"))
    );
    assert_eq!(
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-simulated-trading"))
            .map(|(_, v)| v.as_str()),
        demo.then_some("1")
    );
}

fn account(demo: bool) -> Engine<Okx> {
    account_with_orders(demo, "")
}

fn account_with_orders(demo: bool, orders: &str) -> Engine<Okx> {
    account_with_pairs(demo, orders, "")
}

fn account_with_pairs(demo: bool, orders: &str, pairs: &str) -> Engine<Okx> {
    let mut engine = engine_with_constructor(
        FixtureOptions {
            testnet: demo,
            eea: true,
            key: Some("test-key".into()),
            secret: Some("test-secret".into()),
            passphrase: Some("test-passphrase".into()),
            broker_id: Some("testbroker".into()),
            ..FixtureOptions::default()
        },
        Okx::new_spot,
    )
    .unwrap();
    engine.start(0.0);
    let catalogue = take_http(&mut prepared(&mut engine, 0.0));
    assert!(
        request(&catalogue)
            .url
            .ends_with("instruments?instType=SPOT")
    );
    assert!(request(&catalogue).url.starts_with(if demo {
        "https://openapi.okx.com/"
    } else {
        "https://www.okx.com/"
    }));
    let preopen = r#"{"instId":"XTEST-USDT","instType":"SPOT","state":"preopen"}"#;
    reply(
        &mut engine,
        &catalogue,
        &envelope(&format!("{MARKET},{},{preopen}", eth_market())),
        1.0,
    );
    assert!(engine.store().market_by_id("XTEST-USDT").is_none());

    let mut pending = prepared(&mut engine, 1.0);
    let mut responses = Vec::new();
    while let Some(action) = pending.pop() {
        let Action::Http(http) = &action else {
            continue;
        };
        let path = http.url.split_once("/api/v5/").unwrap().1;
        let row = match path {
            "market/tickers?instType=SPOT" => TICKER,
            "account/config" => {
                signed_headers(&action, demo);
                r#"{"posMode":"long_short_mode","acctLv":"2"}"#
            }
            "account/balance" => {
                signed_headers(&action, demo);
                BALANCE
            }
            "trade/orders-pending?instType=SPOT" => orders,
            path if path.starts_with("trade/orders-algo-pending?instType=SPOT&ordType=oco") => {
                pairs
            }
            path if path.starts_with("trade/orders-algo-pending?instType=SPOT&ordType=") => "",
            _ => panic!("unexpected spot startup request {path}"),
        };
        responses.push(path.to_owned());
        reply(&mut engine, &action, &envelope(row), 2.0);
        pending.extend(prepared(&mut engine, 2.0));
    }
    assert!(responses.iter().any(|path| path == "account/balance"));
    assert!(engine.store().loaded().orders);
    assert!(engine.store().loaded().balance);
    assert!(engine.store().loaded().positions);
    assert!(engine.store().positions().is_empty());
    assert!(!engine.store().hedged());
    assert_eq!(
        engine.store().market("BTCUSDT").unwrap().is_spot,
        Some(true)
    );
    let ticker = engine.store().ticker("BTCUSDT").unwrap();
    assert_eq!((ticker.volume, ticker.quote_volume), (1.25, 50_000.0));
    assert_eq!(engine.store().balance().total, 180.0);
    assert_eq!(engine.store().balance().free, 170.0);
    engine
}

fn place(engine: &mut Engine<Okx>, command: u32, order: Value) -> Action {
    let order: PlaceOrderOpts = serde_json::from_value(order).unwrap();
    engine.handle(
        3.0,
        Event::Command(Command::PlaceOrders {
            command,
            orders: vec![order],
        }),
    );
    take_http(&mut prepared(engine, 3.0))
}

fn body(action: &Action) -> Value {
    serde_json::from_str(request(action).body.as_deref().unwrap()).unwrap()
}

#[test]
fn both_modes_place_cash_orders_with_base_sizing_and_the_broker_tag() {
    for demo in [false, true] {
        let limit = place(
            &mut account(demo),
            1,
            json!({
                "type":"limit","side":"buy","symbol":"BTCUSDT","amount":0.001,
                "price":39000,"timeInForce":"PostOnly","clientOrderId":"spotLimit"
            }),
        );
        signed_headers(&limit, demo);
        assert_eq!(
            body(&limit),
            json!([{
                "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"buy",
                "ordType":"post_only","clOrdId":"spotLimit","sz":"0.001","px":"39000"
            }])
        );
        let market = place(
            &mut account(demo),
            1,
            json!({
                "type":"market","side":"buy","symbol":"BTCUSDT","amount":0.001,"clientOrderId":"spotMarket"
            }),
        );
        signed_headers(&market, demo);
        assert_eq!(
            body(&market),
            json!([{
                "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"buy",
                "ordType":"market","clOrdId":"spotMarket","sz":"0.001","tgtCcy":"base_ccy","banAmend":true
            }])
        );
    }
}

#[test]
fn standalone_conditional_and_oco_use_the_same_cash_configuration() {
    let conditional = place(
        &mut account(false),
        1,
        json!({
            "type":"stop_market","side":"buy","symbol":"BTCUSDT","amount":0.001,
            "price":41000,"clientOrderId":"spotStop"
        }),
    );
    assert!(request(&conditional).url.ends_with("/trade/order-algo"));
    assert_eq!(
        body(&conditional),
        json!({
            "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"buy","ordType":"conditional",
            "algoClOrdId":"spotStop","sz":"0.001","tgtCcy":"base_ccy","slTriggerPx":"41000",
            "slOrdPx":"-1","slTriggerPxType":"last"
        })
    );
    let oco = place(
        &mut account(true),
        1,
        json!({
            "type":"conditional","side":"sell","symbol":"BTCUSDT","amount":0.001,
            "stopLoss":35000,"takeProfit":45000,"clientOrderId":"spotOco"
        }),
    );
    signed_headers(&oco, true);
    assert_eq!(
        body(&oco),
        json!({
            "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell","ordType":"oco","algoClOrdId":"spotOco","sz":"0.001",
            "slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last",
            "tpTriggerPx":"45000","tpOrdPx":"-1","tpTriggerPxType":"last"
        })
    );
}

fn pair(side: &str, stop: f64, target: f64) -> Value {
    json!({
        "type":"conditional","side":side,"symbol":"BTCUSDT","amount":0.001,
        "stopLoss":stop,"takeProfit":target,"clientOrderId":"spotOco"
    })
}

/// The pair never goes out as two orders, and never as a buy (TEAL-1285).
#[test]
fn a_linked_pair_is_one_cash_sell_or_nothing() {
    assert!(account(false).capabilities().linked_sell_exits);
    let plain = body(&place(
        &mut account(false),
        1,
        pair("sell", 35000.0, 45000.0),
    ));
    assert_eq!(
        (&plain["ordType"], &plain["tdMode"], &plain["side"]),
        (&json!("oco"), &json!("cash"), &json!("sell"))
    );
    for flag in ["reduceOnly", "close"] {
        let mut flagged = pair("sell", 35000.0, 45000.0);
        flagged[flag] = true.into();
        let sent = send(&mut account(false), std::slice::from_ref(&flagged));
        let writes: Vec<_> = sent
            .iter()
            .filter(|action| matches!(action, Action::Http(_)))
            .collect();
        assert_eq!(writes.len(), 1, "{flag}");
        assert_eq!(body(writes[0]), plain, "{flag}");
    }
    for (order, reason) in [
        (
            pair("buy", 45000.0, 35000.0),
            "OKX can't place a linked take profit and stop loss for a buy. Place just one of them.",
        ),
        (
            pair("sell", 45000.0, 35000.0),
            "On a sell, the take profit must be above the stop loss.",
        ),
    ] {
        let sent = send(&mut account(false), std::slice::from_ref(&order));
        assert!(
            !sent.iter().any(|action| matches!(action, Action::Http(_))),
            "{order}"
        );
        let error = failed(sent);
        assert_eq!(error.message, reason);
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    }
}

const PAIR: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","algoId":"777","algoClOrdId":"spotOco","ordType":"oco","state":"live","side":"sell","sz":"0.001","slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last","tpTriggerPx":"45000","tpOrdPx":"-1","tpTriggerPxType":"last"}"#;

#[test]
fn both_sides_of_a_resting_pair_are_listed_and_move_without_losing_the_other() {
    for (id, price, wanted) in [
        (
            "777_sl",
            36000.0,
            json!({"instId":"BTC-USDT","algoId":"777","cxlOnFail":false,"newSlTriggerPx":"36000","newSlOrdPx":"-1","newSlTriggerPxType":"last"}),
        ),
        (
            "777_tp",
            46000.0,
            json!({"instId":"BTC-USDT","algoId":"777","cxlOnFail":false,"newTpTriggerPx":"46000","newTpOrdPx":"-1","newTpTriggerPxType":"last"}),
        ),
    ] {
        let mut engine = account_with_pairs(false, "", PAIR);
        let rows: Vec<_> = ["777_sl", "777_tp"]
            .map(|id| {
                let row = engine.store().order(id).expect("listed");
                (row.price, row.amount)
            })
            .to_vec();
        assert_eq!(rows, [(35000.0, 0.001), (45000.0, 0.001)]);
        engine.handle(
            3.0,
            Event::Command(Command::AmendOrder {
                command: 1,
                id: id.into(),
                price: Some(price),
                amount: None,
            }),
        );
        let amend = take_http(&mut prepared(&mut engine, 3.0));
        assert!(request(&amend).url.ends_with("/trade/amend-algos"), "{id}");
        assert_eq!(body(&amend), wanted);
    }
}

#[test]
fn one_side_of_a_pair_is_never_cancelled_alone_and_both_go_together() {
    let cancel = |ids: &[&str]| {
        let mut engine = account_with_pairs(false, "", PAIR);
        engine.handle(
            3.0,
            Event::Command(Command::CancelOrders {
                command: 1,
                ids: ids.iter().map(|id| (*id).to_owned()).collect(),
            }),
        );
        prepared(&mut engine, 3.0)
    };
    for id in ["777_sl", "777_tp"] {
        let sent = cancel(&[id]);
        assert!(!sent.iter().any(|action| matches!(action, Action::Http(_))));
        let error = failed(sent);
        assert_eq!(
            error.message,
            "OKX Spot can’t remove just one side of a linked take profit and stop loss. Nothing was cancelled. To remove them, cancel both together."
        );
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    }
    let both = take_http(&mut cancel(&["777_sl", "777_tp"]));
    assert!(request(&both).url.ends_with("/trade/cancel-algos"));
    assert_eq!(body(&both), json!([{"instId":"BTC-USDT","algoId":"777"}]));
}

const STOP: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","algoId":"777","algoClOrdId":"spotStop","ordType":"conditional","state":"live","side":"sell","sz":"0.001","slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last"}"#;
const TARGET: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","algoId":"777","algoClOrdId":"spotTarget","ordType":"conditional","state":"live","side":"sell","sz":"0.001","tpTriggerPx":"45000","tpOrdPx":"-1","tpTriggerPxType":"last"}"#;

/// The pair as the trader sees it, naming the resting side it is built on.
fn joining(id: &str) -> Value {
    json!({
        "type":"conditional","side":"sell","symbol":"BTCUSDT","amount":0.001,"reduceOnly":true,
        "stopLoss":35000,"takeProfit":45000,"replacesOrderId":id
    })
}

fn writes(actions: &[Action]) -> Vec<&Action> {
    actions
        .iter()
        .filter(
            |action| matches!(action, Action::Http(r) if r.method != safe_cex_engine::Method::Get),
        )
        .collect()
}

/// Replies recorded from OKX Spot, with IDs, prices and sizes replaced.
fn live(name: &str) -> String {
    let all: Value = serde_json::from_str(include_str!("fixtures/spot-linked-pair.json")).unwrap();
    assert!(all[name].is_object(), "{name}");
    all[name].to_string()
}

const ACCEPTED: &str = r#"{"code":"0","msg":"","data":[{"algoId":"777","sCode":"0","sMsg":""}]}"#;

fn answer(engine: &mut Engine<Okx>, sent: &Action, status: u16, reply: &str) -> Vec<Action> {
    engine.handle(
        4.0,
        Event::HttpResponse {
            request: request(sent).id,
            response: safe_cex_engine::Response {
                status,
                headers: "",
                body: reply,
            },
        },
    );
    prepared(engine, 4.0)
}

/// The one write among these actions, checked by path and by its body without the generated ID.
fn only_write(actions: &[Action], path: &str, wanted: &Value) -> Action {
    let writes: Vec<_> = writes(actions);
    assert_eq!(writes.len(), 1, "{actions:?}");
    assert!(request(writes[0]).url.ends_with(path), "{path}");
    let mut sent = body(writes[0]);
    if let Some(sent) = sent.as_object_mut() {
        sent.remove("algoClOrdId");
    }
    assert_eq!(&sent, wanted);
    writes[0].clone()
}

fn cancel_body() -> Value {
    json!([{"instId":"BTC-USDT","algoId":"777"}])
}

fn pair_body() -> Value {
    json!({
        "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell","ordType":"oco","sz":"0.001",
        "slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last",
        "tpTriggerPx":"45000","tpOrdPx":"-1","tpTriggerPxType":"last"
    })
}

fn stop_body() -> Value {
    json!({
        "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell","ordType":"conditional","sz":"0.001",
        "slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last"
    })
}

fn target_body() -> Value {
    json!({
        "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell","ordType":"conditional","sz":"0.001",
        "tpTriggerPx":"45000","tpOrdPx":"-1","tpTriggerPxType":"last"
    })
}

/// OKX adds no side to a Spot algo (51543), so the pair takes the resting order's place (TEAL-1285).
#[test]
fn a_pair_takes_the_place_of_the_resting_side() {
    assert!(account(false).capabilities().links_resting_exits);
    for (resting, id) in [(STOP, "777_sl"), (TARGET, "777_tp")] {
        let mut engine = account_with_pairs(false, "", resting);
        let mut order = joining(id);
        order["clientOrderId"] = "mine".into();
        let sent = send(&mut engine, &[order]);
        let cancel = only_write(&sent, "/trade/cancel-algos", &cancel_body());
        let sent = answer(&mut engine, &cancel, 200, ACCEPTED);
        let pair = only_write(&sent, "/trade/order-algo", &pair_body());
        assert_eq!(body(&pair)["algoClOrdId"], "mine");
        let done = answer(&mut engine, &pair, 200, &live("pairAccepted"));
        assert!(writes(&done).is_empty(), "{done:?}");
        assert!(
            done.iter().any(|action| matches!(
                action,
                Action::Notice(safe_cex_engine::Notice::CommandDone { command: 1, .. })
            )),
            "{done:?}"
        );
    }
}

#[test]
fn a_refused_pair_puts_the_old_order_back_once() {
    for (resting, id, original, own) in [
        (STOP, "777_sl", stop_body(), "spotStop"),
        (TARGET, "777_tp", target_body(), "spotTarget"),
    ] {
        let mut engine = account_with_pairs(false, "", resting);
        let sent = send(&mut engine, &[joining(id)]);
        let cancel = only_write(&sent, "/trade/cancel-algos", &cancel_body());
        let sent = answer(&mut engine, &cancel, 200, ACCEPTED);
        let pair = only_write(&sent, "/trade/order-algo", &pair_body());
        let sent = answer(&mut engine, &pair, 200, &live("pairBesideStopRefused"));
        let back = only_write(&sent, "/trade/order-algo", &original);
        // OKX takes the ID again once its order is cancelled (checked live on Spot).
        assert_eq!(body(&back)["algoClOrdId"], own);
        let done = answer(&mut engine, &back, 200, ACCEPTED);
        assert!(writes(&done).is_empty(), "{done:?}");
        let error = failed(done);
        assert_eq!(
            error.message,
            "Order failed. Your available BTC balance is insufficient, and your available margin (in USD) is too low for borrowing.  (code 51008); your original order was put back"
        );
        assert_eq!(
            error.protection,
            Some(safe_cex_engine::error::Protection::Restored)
        );
    }
}

#[test]
fn an_order_that_cannot_be_put_back_is_said_plainly() {
    let mut engine = account_with_pairs(false, "", STOP);
    let sent = send(&mut engine, &[joining("777_sl")]);
    let cancel = only_write(&sent, "/trade/cancel-algos", &cancel_body());
    let sent = answer(&mut engine, &cancel, 200, ACCEPTED);
    let pair = only_write(&sent, "/trade/order-algo", &pair_body());
    let sent = answer(&mut engine, &pair, 200, &live("pairBesideStopRefused"));
    let back = only_write(&sent, "/trade/order-algo", &stop_body());
    let done = answer(&mut engine, &back, 200, &live("pairBesideStopRefused"));
    assert!(writes(&done).is_empty(), "{done:?}");
    let error = failed(done);
    assert_eq!(
        error.message,
        "Order failed. Your available BTC balance is insufficient, and your available margin (in USD) is too low for borrowing.  (code 51008); Your open order was cancelled, but its replacement and the put-back were both refused, so these coins have no take profit or stop loss"
    );
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Unprotected)
    );
}

/// Every timer an answer armed, read-backs included, fired twice over.
fn fire_timers(engine: &mut Engine<Okx>, mut seen: Vec<Action>) -> Vec<Action> {
    for _ in 0..2 {
        let due: Vec<_> = seen
            .iter()
            .filter_map(|action| match action {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .collect();
        for (timer, at) in due {
            engine.handle(at, Event::TimerFired { timer });
            seen.extend(prepared(engine, at));
        }
    }
    seen
}

/// The swap up to the step under test: 0 the cancel, 1 the pair, 2 the put-back.
fn swap_until(step: usize) -> (Engine<Okx>, Action) {
    swap_of(STOP, "777_sl", stop_body(), step)
}
fn swap_of(resting: &str, id: &str, original: Value, step: usize) -> (Engine<Okx>, Action) {
    let mut engine = account_with_pairs(false, "", resting);
    let sent = send(&mut engine, &[joining(id)]);
    let mut current = only_write(&sent, "/trade/cancel-algos", &cancel_body());
    let steps = [
        (ACCEPTED.to_owned(), pair_body()),
        (live("pairBesideStopRefused"), original),
    ];
    for (reply, next) in steps.iter().take(step) {
        let sent = answer(&mut engine, &current, 200, reply);
        current = only_write(&sent, "/trade/order-algo", next);
    }
    (engine, current)
}

#[test]
fn an_unconfirmed_step_sends_nothing_more() {
    for step in 0..3 {
        for lost in [false, true] {
            let (mut engine, current) = swap_until(step);
            let after = if lost {
                engine.handle(
                    4.0,
                    Event::HttpFailed {
                        request: request(&current).id,
                        error: "connection closed",
                    },
                );
                prepared(&mut engine, 4.0)
            } else {
                answer(&mut engine, &current, 502, "bad gateway")
            };
            let after = fire_timers(&mut engine, after);
            assert!(writes(&after).is_empty(), "{step} {lost}: {after:?}");
            let error = failed(after);
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
            if step == 0 {
                // Until the cancel lands, nothing says the stop is gone.
                assert!(
                    error
                        .message
                        .contains("Check your open orders before trying again.")
                );
                assert!(!error.message.contains("gone"), "{}", error.message);
            } else if step == 1 {
                assert_eq!(
                    error.message,
                    "Your open order was cancelled, but its replacement wasn’t confirmed, so both your take profit and stop loss may be gone. Check your open orders before adding another."
                );
            } else {
                // The pair was refused: only the put-back is in doubt.
                assert_eq!(
                    error.message,
                    "Your BTCUSDT stop was cancelled and OKX declined the linked pair. Putting the stop back wasn’t confirmed. Check your open orders before adding protection."
                );
            }
        }
    }
}

/// The next order write fails before it leaves; everything else is dropped.
fn next_write_unsent(engine: &mut Engine<Okx>) {
    use safe_cex_engine::request_context::{Error, HttpAction};
    engine.prepare_dispatch(4.0);
    let write = engine
        .drain_actions()
        .find_map(|action| match action {
            Action::ManagedHttp(action) => match *action {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.ends_with("/trade/order-algo") => Some(preparation),
                _ => None,
            },
            _ => None,
        })
        .expect("the next order write");
    engine.http_preparation_failed(
        4.0,
        write,
        Error::Revoked,
        safe_cex_engine::VenueError::new("route expired"),
    );
}

fn deliver(engine: &mut Engine<Okx>, sent: &Action, status: u16, reply: &str) {
    engine.handle(
        4.0,
        Event::HttpResponse {
            request: request(sent).id,
            response: safe_cex_engine::Response {
                status,
                headers: "",
                body: reply,
            },
        },
    );
}

/// The put-back sent after the pair itself never left.
fn put_back_after_an_unsent_pair() -> (Engine<Okx>, Action) {
    let (mut engine, cancel) = swap_until(0);
    deliver(&mut engine, &cancel, 200, ACCEPTED);
    next_write_unsent(&mut engine);
    let sent = prepared(&mut engine, 4.0);
    let back = only_write(&sent, "/trade/order-algo", &stop_body());
    assert_eq!(body(&back)["algoClOrdId"], "spotStop");
    (engine, back)
}

const GONE: &str = "; Your BTCUSDT stop was cancelled, but the linked pair was not sent and the stop could not be put back. These coins have no protection; please re-place it.";

#[test]
fn a_pair_that_never_left_puts_the_old_order_back() {
    let (mut engine, back) = put_back_after_an_unsent_pair();
    let done = answer(&mut engine, &back, 200, ACCEPTED);
    assert!(writes(&done).is_empty(), "{done:?}");
    let error = failed(done);
    assert_eq!(
        error.message,
        "route expired; your original order was put back"
    );
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
}

/// Only a write OKX answered is called refused.
#[test]
fn a_step_that_never_left_is_not_called_refused() {
    // Neither the pair nor the put-back left.
    let (mut engine, cancel) = swap_until(0);
    deliver(&mut engine, &cancel, 200, ACCEPTED);
    next_write_unsent(&mut engine);
    next_write_unsent(&mut engine);
    let neither = prepared(&mut engine, 4.0);
    let neither = fire_timers(&mut engine, neither);
    // The pair never left, and OKX refused the put-back.
    let (mut engine, back) = put_back_after_an_unsent_pair();
    let refused = answer(&mut engine, &back, 200, &live("pairBesideStopRefused"));
    let refused = fire_timers(&mut engine, refused);
    // OKX refused the pair, and the put-back never left.
    let (mut engine, pair) = swap_until(1);
    deliver(&mut engine, &pair, 200, &live("pairBesideStopRefused"));
    next_write_unsent(&mut engine);
    let unsent = prepared(&mut engine, 4.0);
    let unsent = fire_timers(&mut engine, unsent);
    const DECLINED: &str = "Order failed. Your available BTC balance is insufficient, and your available margin (in USD) is too low for borrowing.  (code 51008)";
    const LOST: &str = "; Your BTCUSDT stop was cancelled, OKX declined the linked pair, and the stop could not be put back. These coins have no protection; please re-place it.";
    // The pair's own reason comes first, then the put-back's when it is another one.
    for (after, message) in [
        (neither, format!("route expired{GONE}")),
        (refused, format!("route expired; {DECLINED}{GONE}")),
        (unsent, format!("{DECLINED}; route expired{LOST}")),
    ] {
        assert!(writes(&after).is_empty(), "{after:?}");
        let error = failed(after);
        assert_eq!(error.message, message);
        assert_eq!(
            error.protection,
            Some(safe_cex_engine::error::Protection::Unprotected)
        );
    }
    // The pair never left, and the put-back's answer is unknown.
    let (mut engine, back) = put_back_after_an_unsent_pair();
    let after = answer(&mut engine, &back, 502, "bad gateway");
    let after = fire_timers(&mut engine, after);
    assert!(writes(&after).is_empty(), "{after:?}");
    let error = failed(after);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(
        error.message,
        "Your BTCUSDT stop was cancelled, but the linked pair was not sent. Putting the stop back wasn’t confirmed. Check your open orders before adding protection."
    );
}

/// Each text has its own words for a take profit.
#[test]
fn a_take_profit_that_is_not_back_is_named() {
    let declined = || swap_of(TARGET, "777_tp", target_body(), 1);
    let refuse = |engine: &mut Engine<Okx>, sent: &Action| {
        deliver(engine, sent, 200, &live("pairBesideStopRefused"));
    };
    let never_sent = || {
        let (mut engine, cancel) = swap_of(TARGET, "777_tp", target_body(), 0);
        deliver(&mut engine, &cancel, 200, ACCEPTED);
        next_write_unsent(&mut engine);
        engine
    };
    let unknown = |mut engine: Engine<Okx>| {
        let sent = prepared(&mut engine, 4.0);
        let back = only_write(&sent, "/trade/order-algo", &target_body());
        let after = answer(&mut engine, &back, 502, "bad gateway");
        failed(fire_timers(&mut engine, after)).message
    };
    let lost = |mut engine: Engine<Okx>| {
        next_write_unsent(&mut engine);
        failed(prepared(&mut engine, 4.0)).message
    };
    let refused = || {
        let (mut engine, pair) = declined();
        refuse(&mut engine, &pair);
        engine
    };
    assert_eq!(
        unknown(refused()),
        "Your BTCUSDT take profit was cancelled and OKX declined the linked pair. Putting the take profit back wasn’t confirmed. Check your open orders before adding protection."
    );
    assert_eq!(
        unknown(never_sent()),
        "Your BTCUSDT take profit was cancelled, but the linked pair was not sent. Putting the take profit back wasn’t confirmed. Check your open orders before adding protection."
    );
    let text = lost(refused());
    assert!(
        text.ends_with("; Your BTCUSDT take profit was cancelled, OKX declined the linked pair, and the take profit could not be put back. These coins have no protection; please re-place it."),
        "{text}"
    );
    let text = lost(never_sent());
    assert!(
        text.ends_with("; Your BTCUSDT take profit was cancelled, but the linked pair was not sent and the take profit could not be put back. These coins have no protection; please re-place it."),
        "{text}"
    );
}

/// Better a stop under a new ID than no stop: one retry, then the orders are read.
#[test]
fn an_id_okx_still_holds_is_replaced_once() {
    let taken = r#"{"code":"1","msg":"","data":[{"algoId":"","sCode":"51068","sMsg":"spotStop already exists within algoClOrdId and attachAlgoClOrdId"}]}"#;
    for accepted in [true, false] {
        let (mut engine, back) = swap_until(2);
        assert_eq!(body(&back)["algoClOrdId"], "spotStop");
        let sent = answer(&mut engine, &back, 200, taken);
        let again = only_write(&sent, "/trade/order-algo", &stop_body());
        let fresh = body(&again)["algoClOrdId"].as_str().unwrap().to_owned();
        assert!(!fresh.is_empty() && fresh != "spotStop");
        let after = answer(
            &mut engine,
            &again,
            200,
            if accepted { ACCEPTED } else { taken },
        );
        assert!(writes(&after).is_empty(), "{after:?}");
        assert!(
            after
                .iter()
                .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms <= 300.0)),
            "the orders are read next: {after:?}"
        );
        let error = failed(after);
        let (words, protection) = if accepted {
            (
                "; your original order was put back",
                safe_cex_engine::error::Protection::Restored,
            )
        } else {
            (
                "its replacement and the put-back were both refused, so these coins have no take profit or stop loss",
                safe_cex_engine::error::Protection::Unprotected,
            )
        };
        assert!(error.message.ends_with(words), "{}", error.message);
        assert_eq!(error.protection, Some(protection));
    }
}

/// The put-back shares its client ID with the cancelled order, whose row must not hide it.
#[test]
fn a_stop_put_back_is_found_by_its_own_id() {
    let (mut engine, back) = swap_until(2);
    let mut row = engine.store().order("777_sl").unwrap().clone();
    failed(answer(
        &mut engine,
        &back,
        200,
        &ACCEPTED.replace("777", "888"),
    ));
    assert!(engine.store().order("777_sl").is_none());
    row.id = "888_sl".into();
    row.status = safe_cex_engine::model::OrderStatus::Open;
    engine.store_mut().upsert_order(row);
    let found = engine.store().order_by_client_id("spotStop").unwrap();
    assert_eq!(found.id, "888_sl");
}

/// A bracket's stop put back under a fresh ID is still its entry's: an entry OKX keeps keeps it.
#[test]
fn a_renamed_stop_still_belongs_to_its_entry() {
    const LINK: &str = "4415b2ef965e42BCcDeFgHiJkLmLK02";
    let entry = format!(
        r#"{{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","ordId":"1","clOrdId":"{LINK}B","ordType":"limit","state":"live","side":"buy","px":"38000","sz":"0.001","accFillSz":"0"}}"#
    );
    let stop = STOP.replace("spotStop", &format!("{LINK}s"));
    for listed in [false, true] {
        let mut engine = account_with_pairs(false, &entry, &stop);
        let sent = send(&mut engine, &[joining("777_sl")]);
        let cancel = only_write(&sent, "/trade/cancel-algos", &cancel_body());
        let sent = answer(&mut engine, &cancel, 200, ACCEPTED);
        let pair = only_write(&sent, "/trade/order-algo", &pair_body());
        let sent = answer(&mut engine, &pair, 200, &live("pairBesideStopRefused"));
        let back = only_write(&sent, "/trade/order-algo", &stop_body());
        let taken = r#"{"code":"1","msg":"","data":[{"sCode":"51068","sMsg":"already exists"}]}"#;
        let sent = answer(&mut engine, &back, 200, taken);
        let again = only_write(&sent, "/trade/order-algo", &stop_body());
        let fresh = body(&again)["algoClOrdId"].as_str().unwrap().to_owned();
        let mut row = engine.store().order("777_sl").unwrap().clone();
        answer(&mut engine, &again, 200, &ACCEPTED.replace("777", "888"));
        if listed {
            row.id = "888_sl".into();
            row.client_order_id = Some(fresh);
            row.status = safe_cex_engine::model::OrderStatus::Open;
            engine.store_mut().upsert_order(row);
        }
        engine.handle(
            5.0,
            Event::Command(Command::CancelOrders {
                command: 2,
                ids: vec!["1".into(), "888_sl".into()],
            }),
        );
        let sent = prepared(&mut engine, 5.0);
        let first = only_write(
            &sent,
            "/trade/cancel-batch-orders",
            &json!([{"instId":"BTC-USDT","ordId":"1"}]),
        );
        let refused = r#"{"code":"1","msg":"","data":[{"ordId":"1","sCode":"51000","sMsg":"Parameter error"}]}"#;
        let after = answer(&mut engine, &first, 200, refused);
        assert!(writes(&after).is_empty(), "listed {listed}: {after:?}");
    }
}

/// The tie outlives a second failed pair too, though OKX's row for the cancelled stop comes first.
#[test]
fn a_stop_put_back_twice_still_belongs_to_its_entry() {
    const LINK: &str = "4415b2ef965e42BCcDeFgHiJkLmLK02";
    let taken = r#"{"code":"1","msg":"","data":[{"sCode":"51068","sMsg":"already exists"}]}"#;
    let (mut engine, [private, business]) = streaming_account();
    let entry = format!(
        r#"{{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","ordId":"1","clOrdId":"{LINK}B","ordType":"limit","state":"live","side":"buy","px":"38000","sz":"0.001","accFillSz":"0"}}"#
    );
    let push = |engine: &mut Engine<Okx>, socket, channel: &str, row: &str| {
        let frame =
            format!(r#"{{"arg":{{"channel":"{channel}","instType":"SPOT"}},"data":[{row}]}}"#);
        ws(engine, socket, &frame);
        prepared(engine, 4.0);
    };
    push(&mut engine, private, "orders", &entry);
    let stop = |id: &str, client: &str| STOP.replace("777", id).replace("spotStop", client);
    let tagged = |mut order: Value| {
        order["tag"] = json!(&LINK[..16]);
        order
    };
    let mut client = format!("{LINK}s");
    push(&mut engine, business, "orders-algo", &stop("777", &client));
    for (command, old, new, renamed) in [(1, "777", "888", true), (2, "888", "999", false)] {
        engine.handle(
            4.0,
            Event::Command(Command::PlaceOrders {
                command,
                orders: vec![serde_json::from_value(joining(&format!("{old}_sl"))).unwrap()],
            }),
        );
        let sent = prepared(&mut engine, 4.0);
        let cancel = json!([{"instId":"BTC-USDT","algoId":old}]);
        let cancel = only_write(&sent, "/trade/cancel-algos", &cancel);
        let sent = answer(&mut engine, &cancel, 200, &ACCEPTED.replace("777", old));
        let pair = only_write(&sent, "/trade/order-algo", &tagged(pair_body()));
        let ended = stop(old, &client).replace(r#""live""#, r#""canceled""#);
        push(&mut engine, business, "orders-algo", &ended);
        let sent = answer(&mut engine, &pair, 200, &live("pairBesideStopRefused"));
        let mut back = only_write(&sent, "/trade/order-algo", &tagged(stop_body()));
        assert_eq!(body(&back)["algoClOrdId"], client);
        if renamed {
            let sent = answer(&mut engine, &back, 200, taken);
            back = only_write(&sent, "/trade/order-algo", &tagged(stop_body()));
            client = body(&back)["algoClOrdId"].as_str().unwrap().to_owned();
        }
        failed(answer(
            &mut engine,
            &back,
            200,
            &ACCEPTED.replace("777", new),
        ));
        push(&mut engine, business, "orders-algo", &stop(new, &client));
    }
    engine.handle(
        5.0,
        Event::Command(Command::CancelOrders {
            command: 3,
            ids: vec!["1".into(), "999_sl".into()],
        }),
    );
    let sent = prepared(&mut engine, 5.0);
    let first = only_write(
        &sent,
        "/trade/cancel-batch-orders",
        &json!([{"instId":"BTC-USDT","ordId":"1"}]),
    );
    let refused =
        r#"{"code":"1","msg":"","data":[{"ordId":"1","sCode":"51000","sMsg":"Parameter error"}]}"#;
    let after = answer(&mut engine, &first, 200, refused);
    assert!(writes(&after).is_empty(), "{after:?}");
}

/// 51400 may mean the order just fired and sold the coins.
#[test]
fn an_order_already_gone_gets_no_pair_and_leaves_the_list() {
    for code in ["0", "1"] {
        let mut engine = account_with_pairs(false, "", STOP);
        let sent = send(&mut engine, &[joining("777_sl")]);
        let cancel = only_write(&sent, "/trade/cancel-algos", &cancel_body());
        let gone = format!(
            r#"{{"code":"{code}","msg":"","data":[{{"algoId":"777","sCode":"51400","sMsg":"Cancellation failed as the order has been filled, canceled or does not exist."}}]}}"#
        );
        let mut after = answer(&mut engine, &cancel, 200, &gone);
        assert!(writes(&after).is_empty(), "{after:?}");
        let error = failed(after.clone());
        assert_eq!(
            error.message,
            "The order to link is no longer open. Nothing was placed."
        );
        assert_ne!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        assert_eq!(error.venue_code.as_deref(), Some("51400"));
        assert!(engine.store().order("777_sl").is_some());
        // OKX's own frame may never come, so the orders are read at once.
        let mut read = false;
        while let Some(action) = after.pop() {
            match &action {
                Action::SetTimer { timer, at_ms } if *at_ms <= 300.0 => {
                    engine.handle(*at_ms, Event::TimerFired { timer: *timer });
                    after.extend(prepared(&mut engine, *at_ms));
                }
                Action::Http(http) => {
                    assert_eq!(http.method, safe_cex_engine::Method::Get, "{action:?}");
                    read |= http.url.contains("/trade/orders-algo-pending");
                    reply(&mut engine, &action, &envelope(""), 300.0);
                    after.extend(prepared(&mut engine, 300.0));
                }
                _ => {}
            }
        }
        assert!(read);
        assert!(engine.store().order("777_sl").is_none());
    }
}

/// The pair sells at market, so a stop with its own limit price is never cancelled for it.
#[test]
fn a_resting_order_with_a_limit_price_is_left_alone() {
    let limit = STOP.replace(r#""slOrdPx":"-1""#, r#""slOrdPx":"34900""#);
    assert_ne!(limit, STOP);
    let mut engine = account_with_pairs(false, "", &limit);
    assert!(engine.store().order("777_sl").is_some());
    let sent = send(&mut engine, &[joining("777_sl")]);
    assert!(writes(&sent).is_empty(), "{sent:?}");
    assert_eq!(
        failed(sent).outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
}

#[test]
fn a_link_that_no_longer_matches_the_resting_order_sends_nothing() {
    let changed =
        "The open order's price or size has changed. Nothing was changed. Check it and try again.";
    let single =
        "OKX can only link to a single stop loss or take profit sell. Nothing was changed.";
    let alone = "Linking to an open order must be sent on its own.";
    let crossed =
        "The last price must be between the stop loss and the take profit. Nothing was changed.";
    let with = |key: &str, value: Value| {
        let mut order = joining("777_sl");
        order[key] = value;
        vec![order]
    };
    for (resting, orders, reason) in [
        (STOP, with("stopLoss", 34000.into()), changed),
        (STOP, with("amount", 0.002.into()), changed),
        (
            STOP,
            vec![joining("778_sl")],
            "The order to link is no longer open. Nothing was changed.",
        ),
        (PAIR, vec![joining("777_sl")], single),
        (STOP, with("takeProfit", 39000.into()), crossed),
        (STOP, vec![joining("777_sl"), joining("777_sl")], alone),
    ] {
        let sent = send(&mut account_with_pairs(false, "", resting), &orders);
        assert!(writes(&sent).is_empty(), "{orders:?}");
        let error = failed(sent);
        assert_eq!(error.message, reason, "{orders:?}");
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    }
}

#[test]
fn reduce_only_sells_are_plain_cash_orders() {
    // The web TP/SL ticket always sends reduceOnly with triggerPrice equal to price.
    let stop = place(
        &mut account(false),
        1,
        json!({
            "type":"stop_market","side":"sell","symbol":"BTCUSDT","amount":0.001,"price":35000,
            "triggerPrice":35000,"reduceOnly":true,"clientOrderId":"spotStop"
        }),
    );
    assert_eq!(
        body(&stop),
        json!({
            "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell","ordType":"conditional",
            "algoClOrdId":"spotStop","sz":"0.001","slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last"
        })
    );
    let market = place(
        &mut account(false),
        1,
        json!({
            "type":"market","side":"sell","symbol":"BTCUSDT","amount":0.001,"reduceOnly":true,
            "close":true,"clientOrderId":"spotMarket"
        }),
    );
    assert_eq!(
        body(&market),
        json!([{
            "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell",
            "ordType":"market","clOrdId":"spotMarket","sz":"0.001","tgtCcy":"base_ccy","banAmend":true
        }])
    );
}

/// One order of each kind Spot takes, on this side.
fn each_kind(side: &str) -> Vec<Value> {
    [
        json!({"type":"limit","price":35000}),
        json!({"type":"market"}),
        json!({"type":"conditional","price":35000,"triggerPrice":35000}),
        json!({"type":"stop_market","price":35000,"triggerPrice":35000}),
        json!({"type":"take_profit_market","price":45000,"triggerPrice":45000}),
    ]
    .into_iter()
    .map(|mut order| {
        order["side"] = side.into();
        order["symbol"] = "BTCUSDT".into();
        order["amount"] = 0.001.into();
        order
    })
    .collect()
}

fn failed(actions: Vec<Action>) -> safe_cex_engine::VenueError {
    actions
        .into_iter()
        .find_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .expect("the command reports a failure")
}

fn send(engine: &mut Engine<Okx>, orders: &[Value]) -> Vec<Action> {
    let orders = orders
        .iter()
        .map(|order| serde_json::from_value(order.clone()).unwrap())
        .collect();
    engine.handle(
        3.0,
        Event::Command(Command::PlaceOrders { command: 1, orders }),
    );
    prepared(engine, 3.0)
}

const REDUCE_ONLY_BUY: &str =
    "Reduce only can't be used on a Spot buy: there is no position to reduce.";

#[test]
fn a_buy_that_may_only_reduce_or_close_is_refused_unsent_whatever_its_kind() {
    for (flag, reason) in [
        ("reduceOnly", REDUCE_ONLY_BUY),
        (
            "close",
            "Close can't be used on a Spot buy: there is no position to close.",
        ),
    ] {
        for mut order in each_kind("buy") {
            order[flag] = true.into();
            let sent = send(&mut account(false), std::slice::from_ref(&order));
            assert!(
                !sent.iter().any(|action| matches!(action, Action::Http(_))),
                "{order}"
            );
            let error = failed(sent);
            assert_eq!(error.message, reason, "{order}");
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
        }
    }
}

#[test]
fn a_sell_that_may_only_reduce_or_close_is_the_plain_sell_whatever_its_kind() {
    for order in each_kind("sell") {
        let mut plain = order.clone();
        plain["clientOrderId"] = "spotSell".into();
        let mut flagged = plain.clone();
        flagged["reduceOnly"] = true.into();
        flagged["close"] = true.into();
        let expected = body(&place(&mut account(false), 1, plain));
        assert_eq!(
            body(&place(&mut account(false), 1, flagged)),
            expected,
            "{order}"
        );
    }
}

#[test]
fn a_batch_holding_a_reduce_only_buy_is_refused_whole() {
    let order = |side: &str, id: &str| {
        json!({
            "type":"limit","side":side,"symbol":"BTCUSDT","amount":0.001,"price":35000,
            "clientOrderId":id
        })
    };
    let mut refused = order("buy", "second");
    refused["reduceOnly"] = true.into();
    let sent = send(
        &mut account(false),
        &[order("buy", "first"), refused, order("sell", "third")],
    );
    assert!(!sent.iter().any(|action| matches!(action, Action::Http(_))));
    let error = failed(sent);
    assert_eq!(
        error.message,
        format!("Order 2 of 3 (BTCUSDT buy): {REDUCE_ONLY_BUY}")
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
}

#[test]
fn spot_amend_and_cancel_use_the_selected_instrument_and_native_order_id() {
    let orders = r#"{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","ordId":"101","side":"buy","ordType":"limit","sz":"0.001","px":"39000","accFillSz":"0","state":"live"},
        {"instId":"BTC-USDT","instType":"SPOT","tdMode":"cross","ordId":"102","side":"buy","ordType":"limit","sz":"0.001","px":"39000","accFillSz":"0","state":"live"}"#;
    let mut engine = account_with_orders(false, orders);
    assert!(engine.store().order("101").is_some());
    assert!(engine.store().order("102").is_none());
    engine.handle(
        3.0,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "101".into(),
            price: Some(38800.04),
            amount: Some(0.002),
        }),
    );
    let amend = take_http(&mut prepared(&mut engine, 3.0));
    assert!(request(&amend).url.ends_with("/trade/amend-order"));
    assert_eq!(
        body(&amend),
        json!({"instId":"BTC-USDT","ordId":"101","newPx":"38800","newSz":"0.002"})
    );
    reply(
        &mut engine,
        &amend,
        &envelope(r#"{"ordId":"101","sCode":"0","sMsg":""}"#),
        4.0,
    );
    prepared(&mut engine, 4.0);
    engine.handle(
        5.0,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["101".into()],
        }),
    );
    let cancel = take_http(&mut prepared(&mut engine, 5.0));
    assert!(request(&cancel).url.ends_with("/trade/cancel-batch-orders"));
    assert_eq!(body(&cancel), json!([{"instId":"BTC-USDT","ordId":"101"}]));
}

#[test]
fn the_history_axes_request_spot() {
    use safe_cex_engine::Query;
    for (query, endpoint) in [
        (
            Query::Fills {
                symbol: Some("BTCUSDT".into()),
                order_id: None,
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            },
            "/trade/fills?instType=SPOT&instId=BTC-USDT",
        ),
        (
            Query::OrderHistory {
                symbol: None,
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            },
            "/trade/orders-history?instType=SPOT",
        ),
    ] {
        let mut engine = account(true);
        engine.handle(3.0, Event::Command(Command::Query { command: 1, query }));
        let read = take_http(&mut prepared(&mut engine, 3.0));
        signed_headers(&read, true);
        assert!(
            request(&read).url.contains(endpoint),
            "{}",
            request(&read).url
        );
    }
}

const FILL: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","tradeId":"7","billId":"8","ordId":"9","side":"buy","fillPx":"40000","fillSz":"0.001","fee":"-0.000001","feeCcy":"BTC","ts":"1700000000000","fillTime":"1700000000000"}"#;

/// The account-wide fills read for these rows: each symbol with its size, and whether
/// the read was marked as missing some fills.
fn account_wide_fills(rows: &[String]) -> (Vec<(String, f64)>, bool) {
    use safe_cex_engine::{Notice, Query, Value as Field};
    let mut engine = account(false);
    let query = Query::Fills {
        symbol: None,
        order_id: None,
        from_ms: None,
        to_ms: None,
        limit: Some(3),
    };
    engine.handle(3.0, Event::Command(Command::Query { command: 1, query }));
    let read = take_http(&mut prepared(&mut engine, 3.0));
    let url = &request(&read).url;
    assert!(url.contains("/trade/fills?instType=SPOT&limit="), "{url}");
    reply(&mut engine, &read, &envelope(&rows.join(",")), 4.0);
    let (mut body, mut gap) = (None, false);
    for action in actions(&mut engine) {
        match action {
            Action::Notice(Notice::CommandDone { result, .. }) => body = Some(result),
            Action::Notice(Notice::Event(event)) => {
                gap |= event
                    .fields
                    .contains(&("reason", Field::Str("coverageGap".into())));
            }
            _ => (),
        }
    }
    let fills: Value = serde_json::from_str(&body.expect("the read completes")).unwrap();
    let mut symbols: Vec<_> = fills
        .as_array()
        .unwrap()
        .iter()
        .map(|fill| {
            (
                fill["symbol"].as_str().unwrap().to_owned(),
                fill["qty"].as_f64().unwrap(),
            )
        })
        .collect();
    symbols.sort_by(|a, b| a.0.cmp(&b.0));
    (symbols, gap)
}

#[test]
fn account_wide_fills_reach_the_venue_and_keep_every_cash_market() {
    // OKX trade IDs are unique per instrument only, so another market may reuse "7".
    let other = FILL
        .replace("BTC-USDT", "ETH-USDT")
        .replace("\"billId\":\"8\"", "\"billId\":\"6\"");
    // OKX keeps the fills of a pair it no longer lists; the read already asked for Spot.
    let delisted = FILL
        .replace("BTC-USDT", "OLD-USDT")
        .replace("\"instType\":\"SPOT\",", "")
        .replace("\"billId\":\"8\"", "\"billId\":\"5\"");
    let (fills, gap) = account_wide_fills(&[FILL.into(), other, delisted, FILL.into()]);
    assert_eq!(
        fills,
        [
            ("BTCUSDT".to_owned(), 0.001),
            ("ETHUSDT".to_owned(), 0.001),
            ("OLDUSDT".to_owned(), 0.001)
        ]
    );
    assert!(!gap);
}

#[test]
fn a_fill_without_an_instrument_marks_the_read_incomplete() {
    let fill = |bill: &str| FILL.replace("\"7\"", bill).replace("\"8\"", bill);
    let unnamed = fill("\"4\"").replace("\"instId\":\"BTC-USDT\",", "");
    let (fills, gap) = account_wide_fills(&[FILL.into(), fill("\"6\""), unnamed, fill("\"3\"")]);
    assert_eq!(fills.len(), 3);
    assert!(fills.iter().all(|(symbol, _)| symbol == "BTCUSDT"));
    assert!(gap);
}

fn is_balance_read(action: &Action) -> bool {
    is_get(action, "/api/v5/account/balance")
}

/// A Spot account whose private stream logged in while its first balance read was out.
/// Returns the private, public and business sockets and that read.
fn stream_ready_during_the_balance_read() -> (Engine<Okx>, [safe_cex_engine::SocketId; 3], Action) {
    let mut engine = engine_with_constructor(
        FixtureOptions {
            key: Some("test-key".into()),
            secret: Some("test-secret".into()),
            passphrase: Some("test-passphrase".into()),
            ..FixtureOptions::default()
        },
        Okx::new_spot,
    )
    .unwrap();
    engine.start(0.0);
    let catalogue = take_http(&mut prepared(&mut engine, 0.0));
    reply(
        &mut engine,
        &catalogue,
        &envelope(&format!("{MARKET},{}", eth_market())),
        1.0,
    );
    let (mut balance, mut sockets) = (None, Vec::new());
    let mut pending = prepared(&mut engine, 1.0);
    // ETH is listed but has not traded yet.
    let unpriced = format!(
        "{TICKER},{}",
        r#"{"instId":"ETH-USDT","last":"","open24h":"","bidPx":"","askPx":"","vol24h":"0","volCcy24h":"0"}"#
    );
    while let Some(action) = pending.pop() {
        match &action {
            Action::WsConnect { socket, url, .. } => {
                sockets.push((url.rsplit('/').next().unwrap().to_owned(), *socket));
            }
            Action::Http(_) if is_balance_read(&action) => {
                assert!(
                    balance.replace(action).is_none(),
                    "one startup balance read"
                );
            }
            Action::Http(http) => {
                let row = if http.url.contains("market/tickers") {
                    unpriced.as_str()
                } else if http.url.contains("account/config") {
                    r#"{"posMode":"net_mode","acctLv":"1"}"#
                } else {
                    ""
                };
                reply(&mut engine, &action, &envelope(row), 2.0);
                pending.extend(prepared(&mut engine, 2.0));
            }
            _ => (),
        }
    }
    let socket = |name: &str| sockets.iter().find(|(path, _)| path == name).unwrap().1;
    engine.handle(
        3.0,
        Event::WsOpened {
            socket: socket("public"),
        },
    );
    prepared(&mut engine, 3.0);
    for name in ["private", "business"] {
        engine.handle(
            3.0,
            Event::WsOpened {
                socket: socket(name),
            },
        );
        prepared(&mut engine, 3.0);
        ws(
            &mut engine,
            socket(name),
            r#"{"event":"login","code":"0","msg":""}"#,
        );
        let sent = prepared(&mut engine, 4.0);
        assert!(!sent.iter().any(is_balance_read), "one read at a time");
        // The account refresh follows the login through a timer due at once.
        for action in sent {
            if let Action::SetTimer { timer, at_ms } = action
                && at_ms == 4.0
            {
                engine.handle(4.0, Event::TimerFired { timer });
                assert!(
                    !prepared(&mut engine, 4.0).iter().any(is_balance_read),
                    "one read at a time"
                );
            }
        }
    }
    let ends = [socket("private"), socket("public"), socket("business")];
    (engine, ends, balance.expect("a startup balance read"))
}

#[test]
fn a_stream_that_opens_during_a_balance_read_is_followed_by_a_new_read() {
    let (mut engine, _, early) = stream_ready_during_the_balance_read();
    reply(&mut engine, &early, &envelope(BALANCE), 4.0);
    let mut next = prepared(&mut engine, 4.0);
    let at = next
        .iter()
        .position(is_balance_read)
        .expect("a read issued after the stream opened");
    let moved = BALANCE.replace(
        "\"cashBal\":\"100\",\"availBal\":\"90\"",
        "\"cashBal\":\"60\",\"availBal\":\"60\"",
    );
    reply(&mut engine, &next.remove(at), &envelope(&moved), 5.0);
    assert_eq!(engine.store().balance().total, 140.0);
    assert!(
        !prepared(&mut engine, 5.0).iter().any(is_balance_read),
        "the owed read settles"
    );
}

/// A Spot account whose sockets confirmed their order topics and whose census then ran.
/// Returns its private and business sockets.
fn streaming_account() -> (Engine<Okx>, [safe_cex_engine::SocketId; 2]) {
    let (mut engine, [private, _, business], early) = stream_ready_during_the_balance_read();
    reply(&mut engine, &early, &envelope(BALANCE), 4.0);
    let mut pending = prepared(&mut engine, 4.0);
    assert!(engine.store().loaded().orders_stale, "no topic confirmed");
    for (socket, topic) in [
        (private, "orders"),
        (business, "orders-algo"),
        (business, "algo-advance"),
    ] {
        pending.extend(acknowledge_order_topic(
            &mut engine,
            socket,
            4.0,
            topic,
            "SPOT",
        ));
    }
    settle(&mut engine, pending, "");
    assert!(engine.store().loaded().positions);
    assert!(engine.store().loaded().orders && !engine.store().loaded().orders_stale);
    (engine, [private, business])
}

/// Answers every read due now: balances from `BALANCE`, regular orders with `orders`.
fn settle(engine: &mut Engine<Okx>, mut pending: Vec<Action>, orders: &str) {
    while let Some(action) = pending.pop() {
        match &action {
            Action::Http(http) => {
                let row = if is_balance_read(&action) {
                    BALANCE
                } else if http.url.contains("/trade/orders-pending?") {
                    orders
                } else {
                    ""
                };
                reply(engine, &action, &envelope(row), 4.0);
            }
            Action::SetTimer { timer, at_ms } if *at_ms == 4.0 => {
                engine.handle(4.0, Event::TimerFired { timer: *timer });
            }
            _ => continue,
        }
        pending.extend(prepared(engine, 4.0));
    }
}

/// OKX streams margin orders on the same markets. One the SDK cannot read is still not this
/// account's, so it leaves the list current; a cash one does not.
#[test]
fn an_unreadable_margin_order_leaves_the_spot_list_current() {
    let push = |engine: &mut Engine<Okx>, socket, mode: &str| {
        ws(
            engine,
            socket,
            &format!(
                r#"{{"arg":{{"channel":"orders","instType":"SPOT"}},"data":[{{"instId":"BTC-USDT","instType":"SPOT","tdMode":"{mode}","ordId":"9","ordType":"limit","state":"live","side":7}}]}}"#
            ),
        );
        prepared(engine, 4.0);
    };
    let (mut engine, [private, _]) = streaming_account();
    push(&mut engine, private, "cross");
    assert!(!engine.store().loaded().orders_stale);
    push(&mut engine, private, "cash");
    assert!(engine.store().loaded().orders_stale);
}

/// Cancel All on a stale list cancels what OKX lists for the market, which names margin orders too.
#[test]
fn cancel_all_on_a_stale_list_leaves_margin_orders_alone() {
    let row = |mode: &str, id: &str| {
        format!(
            r#"{{"instId":"BTC-USDT","instType":"SPOT","tdMode":"{mode}","{id}","state":"live"}}"#
        )
    };
    let mut engine = account(false);
    assert!(engine.store().loaded().orders_stale);
    engine.handle(
        5.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 7,
            symbol: "BTCUSDT".into(),
        }),
    );
    let mut pending = prepared(&mut engine, 5.0);
    let (mut reads, mut cancels) = (0, Vec::new());
    while let Some(action) = pending.pop() {
        let Action::Http(http) = &action else {
            continue;
        };
        let rows = if http.url.contains("/trade/orders-pending?instId=BTC-USDT") {
            reads += 1;
            format!(
                "{},{}",
                row("cash", r#"ordType":"limit","ordId":"101"#),
                row("cross", r#"ordType":"limit","ordId":"102"#)
            )
        } else if http.url.contains("ordType=conditional") && http.url.contains("instId=") {
            reads += 1;
            format!(
                "{},{}",
                row("cash", r#"ordType":"conditional","algoId":"201"#),
                row("isolated", r#"ordType":"conditional","algoId":"202"#)
            )
        } else if http.url.contains("/trade/cancel-") {
            let sent = body(&action);
            let ids: Vec<Value> = sent.as_array().unwrap().clone();
            let acks = ids.iter().map(|id| {
                let mut ack = id.clone();
                ack["sCode"] = json!("0");
                ack.to_string()
            });
            let acks = acks.collect::<Vec<_>>().join(",");
            cancels.extend(ids);
            acks
        } else {
            String::new()
        };
        reply(&mut engine, &action, &envelope(&rows), 5.0);
        pending.extend(prepared(&mut engine, 5.0));
    }
    assert_eq!(reads, 2);
    let mut ids: Vec<_> = cancels
        .iter()
        .map(|row| {
            row["ordId"]
                .as_str()
                .or(row["algoId"].as_str())
                .unwrap()
                .to_owned()
        })
        .collect();
    ids.sort();
    assert_eq!(ids, ["101", "201"], "{cancels:?}");
}

/// TEAL-1099: Spot lists its empty positions once, so a gap must not leave them marked stale.
#[test]
fn a_stream_gap_leaves_the_empty_positions_current() {
    let (mut engine, [private, _]) = streaming_account();
    assert!(engine.store().positions_complete());
    engine.handle(
        6.0,
        Event::WsClosed {
            socket: private,
            code: 1006,
        },
    );
    prepared(&mut engine, 6.0);
    assert!(engine.store().loaded().orders_stale, "the gap was noticed");
    assert!(engine.store().loaded().positions && !engine.store().loaded().positions_stale);
    // Nor unproven: Spot never reads positions again, so nothing would prove them (TEAL-1252).
    assert!(engine.store().positions_complete());
}

fn push_account(engine: &mut Engine<Okx>, socket: safe_cex_engine::SocketId, details: &str) {
    ws(
        engine,
        socket,
        &format!(r#"{{"arg":{{"channel":"account"}},"data":[{{"details":[{details}]}}]}}"#),
    );
}

#[test]
fn a_coin_without_a_price_yet_joins_the_total_when_its_price_arrives() {
    let (mut engine, [private, public, _], early) = stream_ready_during_the_balance_read();
    reply(&mut engine, &early, &envelope(BALANCE), 4.0);
    assert_eq!(engine.store().balance().total, 180.0);
    push_account(
        &mut engine,
        private,
        r#"{"ccy":"ETH","cashBal":"2","availBal":"2","eq":"","eqUsd":""}"#,
    );
    let coins = engine.store().currency_balances().unwrap();
    assert!(coins.iter().any(|coin| coin.currency == "ETH"));
    ws(
        &mut engine,
        public,
        r#"{"arg":{"channel":"tickers","instId":"ETH-USDT"},"data":[{"instId":"ETH-USDT","last":"3000","open24h":"3000","bidPx":"2999","askPx":"3001"}]}"#,
    );
    assert_eq!(engine.store().balance().total, 6180.0);
}

#[test]
fn a_listed_coin_okx_values_at_zero_is_revalued_by_its_first_price() {
    let (mut engine, [private, public, _], early) = stream_ready_during_the_balance_read();
    reply(&mut engine, &early, &envelope(BALANCE), 4.0);
    push_account(
        &mut engine,
        private,
        r#"{"ccy":"ETH","cashBal":"2","availBal":"2","eq":"2","eqUsd":"0"}"#,
    );
    assert_eq!(engine.store().balance().total, 180.0);
    ws(
        &mut engine,
        public,
        r#"{"arg":{"channel":"tickers","instId":"ETH-USDT"},"data":[{"instId":"ETH-USDT","last":"3000","open24h":"3000","bidPx":"2999","askPx":"3001"}]}"#,
    );
    assert_eq!(engine.store().balance().total, 6180.0);
}

#[test]
fn a_push_before_the_first_balance_read_does_not_start_a_partial_total() {
    let (mut engine, [private, ..], early) = stream_ready_during_the_balance_read();
    push_account(
        &mut engine,
        private,
        r#"{"ccy":"USDT","cashBal":"60","availBal":"60","eq":"60","eqUsd":"60"}"#,
    );
    assert!(!engine.store().loaded().balance);
    reply(&mut engine, &early, &envelope(BALANCE), 5.0);
    assert!(engine.store().loaded().balance);
    // The newer pushed USDT is kept beside the BTC only the read named.
    assert_eq!(engine.store().balance().total, 140.0);
}

#[test]
fn a_balance_read_with_an_unreadable_item_replaces_nothing() {
    let (mut engine, _, early) = stream_ready_during_the_balance_read();
    let unreadable = r#"{"details":[{"ccy":"BTC","cashBal":"","availBal":""}]}"#;
    reply(
        &mut engine,
        &early,
        &envelope(&format!("{unreadable},{BALANCE}")),
        4.0,
    );
    assert!(!engine.store().loaded().balance);
}

#[test]
fn a_coin_okx_values_at_zero_does_not_hold_back_the_total() {
    let (mut engine, _, early) = stream_ready_during_the_balance_read();
    let row = BALANCE.replace(
        "\"details\":[",
        r#""details":[{"ccy":"DELISTED","cashBal":"5","availBal":"5","eq":"5","eqUsd":"0"},"#,
    );
    reply(&mut engine, &early, &envelope(&row), 4.0);
    assert!(engine.store().loaded().balance);
    assert_eq!(engine.store().balance().total, 180.0);
}

#[test]
fn book_sizes_are_base_units_whatever_the_lot_size() {
    let (mut engine, [_, public, _], _) = stream_ready_during_the_balance_read();
    engine.handle(
        5.0,
        Event::Command(Command::SubscribeOrderBook {
            symbol: "BTCUSDT".into(),
        }),
    );
    prepared(&mut engine, 5.0);
    ws(
        &mut engine,
        public,
        r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"snapshot","data":[{"bids":[["39999.9","0.41745361","0","3"]],"asks":[["40000.1","0.24074236","0","4"]],"seqId":1,"prevSeqId":-1}]}"#,
    );
    let book = engine.book("BTCUSDT").unwrap();
    assert_eq!(book.bids(), [(39999.9, 0.41745361)]);
    assert_eq!(book.asks(), [(40000.1, 0.24074236)]);
}

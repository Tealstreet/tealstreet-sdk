//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};

use safe_cex_engine::{Action, Command, Event, HttpRequest, Method, Notice};
use serde_json::{Value, json};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 4.,
        price: 60000.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 4.,
        price: 60000.,
        resting: "502",
    },
];
fn resting(id: &str, inst: &str) -> String {
    format!(
        r#"{{"orderId":"{id}","instId":"{inst}","marginMode":"cross","positionSide":"net","side":"buy","orderType":"limit","price":"60000","size":"4","filledSize":"0","state":"live","reduceOnly":"false","orderCategory":"normal","leverage":"10"}}"#
    )
}
fn ready() -> support::Harness {
    let mut h = support::Harness::new();
    h.open_private();
    h.reply(
        "margin-mode",
        r#"{"code":"0","data":{"marginMode":"cross"}}"#,
    );
    h.reply(
        "position-mode",
        r#"{"code":"0","data":{"positionMode":"net_mode"}}"#,
    );
    h.reply(
        "account/positions",
        &format!(r#"{{"code":"0","data":[{}]}}"#, support::POSITION),
    );
    h.reply("balances", r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#);
    h.reply(
        "orders-pending",
        &format!(
            r#"{{"code":"0","data":[{},{}]}}"#,
            resting("501", "BTC-USDT"),
            resting("502", "ETH-USDT")
        ),
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    h
}
#[test]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || {
            let h = ready();
            (h.e, h.now)
        },
        |r| {
            // A cancel first reads its coin's entries for a filled part.
            let entry = (r.url.split_once("orders-pending?instId="))
                .filter(|_| !r.url.contains("after="))
                .map(|(_, rest)| match rest.starts_with("BTC") {
                    true => resting("501", "BTC-USDT"),
                    false => resting("502", "ETH-USDT"),
                });
            (r.method == Method::Get)
                .then(|| format!(r#"{{"code":"0","data":[{}]}}"#, entry.unwrap_or_default()))
        },
    );
    assert_gets_out(&seen);
}

fn send(h: &mut support::Harness, command: u32, order: &Value) {
    let orders = vec![serde_json::from_value(order.clone()).unwrap()];
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command, orders }),
    );
    h.collect();
}
fn accept(h: &mut support::Harness, request: HttpRequest, id: &str) {
    let row = json!({"code":"0","data":[{"orderId":id,"code":"0","msg":"success"}]});
    h.respond_batch(request, &row.to_string());
}
fn done(h: &support::Harness) -> Vec<(u32, String)> {
    (h.actions.iter())
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandDone { command, result }) => {
                Some((*command, result.to_string()))
            }
            _ => None,
        })
        .collect()
}
fn writes_out(h: &support::Harness) -> usize {
    (h.pending.iter())
        .filter(|request| request.method == Method::Post)
        .count()
}
fn positions(h: &mut support::Harness, rows: &str) {
    h.ws(&format!(
        r#"{{"arg":{{"channel":"positions"}},"data":[{rows}]}}"#
    ));
}
fn close() -> Value {
    json!({"symbol":"BTCUSDT","type":"market","side":"sell","amount":4,"reduceOnly":true})
}

#[test]
fn a_late_answer_goes_to_the_opening_that_a_close_has_passed() {
    let mut h = ready();
    let open = json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":60000});
    send(&mut h, 1, &open);
    let opening = h.take("batch-orders");
    send(&mut h, 2, &close());
    let closing = h.take("batch-orders");
    accept(&mut h, closing, "close");
    assert_eq!(done(&h), [(2, r#"["close"]"#.into())]);
    positions(&mut h, "");

    accept(&mut h, opening, "late");
    assert_eq!(done(&h)[1..], [(1, r#"["late"]"#.into())]);
    positions(
        &mut h,
        &support::POSITION.replace(r#""positions":"4""#, r#""positions":"2""#),
    );
    let held: Vec<_> = (h.e.store().positions().iter())
        .map(|position| (position.symbol.as_str(), position.contracts))
        .collect();
    assert_eq!(held, [("BTCUSDT", 0.002)]);
}

#[test]
fn a_second_close_of_the_same_size_waits_for_the_first() {
    let mut h = ready();
    send(&mut h, 1, &close());
    let first = h.take("batch-orders");
    send(&mut h, 2, &close());
    assert_eq!(writes_out(&h), 0);
    accept(&mut h, first, "close");
    let second = h.take("batch-orders");
    assert!(second.body.unwrap().contains(r#""side":"sell""#));
}

/// BloFin keeps both legs of a whole position in one order, so the second has to know of the first.
#[test]
fn the_second_whole_position_leg_waits_for_the_first() {
    let mut h = ready();
    let leg = |kind: &str, price: u32| json!({"symbol":"BTCUSDT","type":kind,"side":"sell","amount":0,"price":price});
    send(&mut h, 1, &leg("stop_market", 55000));
    let first = h.take("order-tpsl");
    send(&mut h, 2, &leg("take_profit_market", 65000));
    assert_eq!(writes_out(&h), 0);
    h.respond(first, r#"{"code":"102015","msg":"refused","data":null}"#);
    let second = h.take("order-tpsl");
    assert!(second.body.unwrap().contains(r#""tpTriggerPrice":"65000""#));
}

/// Proven live in hedge mode only, so one-way mode keeps refusing beside an unconfirmed order.
#[test]
fn closing_orders_only_close_in_hedge_mode() {
    for (mode, expected) in [("net_mode", false), ("long_short_mode", true)] {
        let mut h = support::Harness::new();
        h.open_private();
        assert!(!h.e.capabilities().closing_orders_only_close);
        h.reply(
            "margin-mode",
            r#"{"code":"0","data":{"marginMode":"cross"}}"#,
        );
        let body = json!({"code":"0","data":{"positionMode":mode}});
        h.reply("position-mode", &body.to_string());
        assert_eq!(h.e.capabilities().closing_orders_only_close, expected);
    }
}

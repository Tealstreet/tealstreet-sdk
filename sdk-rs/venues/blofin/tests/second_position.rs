//! TEAL-1603: BloFin holds a cross and an isolated position of one coin and side at once (live
//! 2027-01-02). The store lists one; closes and stops must reach that one, never the other.
#![allow(dead_code)]
mod support;
use safe_cex_engine::model::{MarginType, PlaceOrderOpts};
use safe_cex_engine::{Command, Event, VenueAction};
use serde_json::{Value, json};
use support::*;

const ID: &str = "BTCUSDT:long";

fn held(mode: &str, side: &str, size: &str) -> Value {
    json!({"instId":"BTC-USDT","instType":"SWAP","positionSide":side,"marginMode":mode,
        "positions":size,"averagePrice":"60000","markPrice":"60000","leverage":"3"})
}
fn opened(mut row: Value, at: u32) -> Value {
    row["createTime"] = at.to_string().into();
    row
}
fn cross() -> Value {
    held("cross", "long", "4")
}
fn isolated() -> Value {
    held("isolated", "long", "7")
}
/// A stop on the position in `mode`: on all of it, or with a size of its own.
fn stop(id: &str, mode: &str, size: &str) -> Value {
    json!({"instId":"BTC-USDT","tpslId":id,"side":"sell","marginMode":mode,"positionSide":"long",
        "size":size,"state":"live","slTriggerPrice":"55000","slOrderPrice":"-1","reduceOnly":"true"})
}
fn list(rows: &[Value]) -> String {
    json!({"code":"0","data":rows}).to_string()
}
fn push(h: &mut Harness, rows: &[Value]) {
    h.ws(&json!({"arg":{"channel":"positions"},"data":rows}).to_string());
}
fn answer_positions(h: &mut Harness, rows: &[Value]) {
    h.reply("account/positions", &list(rows));
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"currency":"USDT","balance":"1000"}]}"#,
    );
}
/// A page with rows is followed by a request for the next one.
fn answer_orders(h: &mut Harness, stops: &[Value]) {
    h.reply("orders-pending", &list(&[]));
    h.reply("orders-tpsl-pending", &list(stops));
    if !stops.is_empty() {
        h.reply("orders-tpsl-pending", &list(&[]));
    }
    h.reply("orders-algo-pending", &list(&[]));
}
/// The account's default margin mode is cross.
fn modes(h: &mut Harness) {
    h.reply(
        "margin-mode",
        r#"{"code":"0","data":{"marginMode":"cross"}}"#,
    );
    h.reply(
        "position-mode",
        r#"{"code":"0","data":{"positionMode":"long_short_mode","multiPosition":"false"}}"#,
    );
}
fn started(positions: &[Value], stops: &[Value]) -> Harness {
    let mut h = Harness::new();
    h.open_private();
    modes(&mut h);
    answer_positions(&mut h, positions);
    assert!(!h.e.store().loaded().orders, "the orders come second");
    answer_orders(&mut h, stops);
    assert!(h.e.store().loaded().orders);
    h.pending.clear();
    h
}
/// The listed position's margin mode, and the modes of those behind it. Both have one ID.
fn shown(h: &Harness) -> (MarginType, Vec<MarginType>) {
    let store = h.e.store();
    let longs: Vec<_> = store.positions().iter().filter(|p| p.id == ID).collect();
    assert_eq!(longs.len(), 1, "one row per ID: {longs:?}");
    let second = store.second_positions().iter();
    let second = second
        .inspect(|p| assert_eq!(p.id, ID))
        .map(|p| p.margin_type);
    (longs[0].margin_type.unwrap(), second.collect())
}
fn sent(h: &mut Harness, order: Value) -> Value {
    let orders: Vec<PlaceOrderOpts> = serde_json::from_value(json!([order])).unwrap();
    h.pending.clear();
    h.handle(
        h.now,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.collect();
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    let request = (h.pending.iter().find(|r| r.body.is_some())).expect("an order was sent");
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    body.get(0).unwrap_or(&body).clone()
}
fn close(side: &str) -> Value {
    json!({"symbol":"BTCUSDT","type":"market","side":side,"amount":1,"reduceOnly":true})
}
const ISOLATED: (MarginType, [MarginType; 1]) = (MarginType::Isolated, [MarginType::Cross]);
const CROSS: (MarginType, [MarginType; 1]) = (MarginType::Cross, [MarginType::Isolated]);
fn expect(h: &Harness, (listed, second): (MarginType, [MarginType; 1])) {
    assert_eq!(shown(h), (listed, second.to_vec()));
}

#[test]
fn cross_opened_first_stays_listed_and_is_what_a_close_and_both_kinds_of_stop_reach() {
    let mut h = started(&[cross()], &[]);
    push(&mut h, &[cross(), isolated()]);
    expect(&h, CROSS);
    assert!(h.e.store().positions_complete(), "the list stays proven");
    // BloFin's order of the rows changes nothing.
    push(&mut h, &[isolated(), cross()]);
    expect(&h, CROSS);
    assert_eq!(sent(&mut h, close("sell"))["marginMode"], "cross");
    for amount in [0., 1.] {
        let mut h = started(&[cross(), isolated()], &[]);
        let order = json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":amount,
            "price":55000});
        let sent = sent(&mut h, order);
        assert_eq!(sent["marginMode"], "cross");
        assert_eq!(sent["size"], if amount == 0. { "-1" } else { "1" });
    }
}

#[test]
fn isolated_opened_first_stays_listed_and_is_what_a_close_and_both_kinds_of_stop_reach() {
    for amount in [None, Some(0.), Some(1.)] {
        let mut h = started(&[isolated()], &[]);
        push(&mut h, &[cross(), isolated()]);
        expect(&h, ISOLATED);
        // A whole read shows the same.
        let order = match amount {
            None => close("sell"),
            Some(amount) => json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell",
                "amount":amount,"price":55000}),
        };
        assert_eq!(sent(&mut h, order)["marginMode"], "isolated");
    }
}

#[test]
fn the_one_opened_first_is_listed_also_after_a_restart_and_whatever_rests() {
    for (cross_at, isolated_at, expected) in [(1, 2, CROSS), (2, 1, ISOLATED)] {
        let rows = [opened(cross(), cross_at), opened(isolated(), isolated_at)];
        let stops = [stop("91", "isolated", "-1"), stop("92", "cross", "4")];
        for stops in [&stops[..1], &stops[1..], &[]] {
            let mut h = started(&rows, stops);
            expect(&h, expected);
            push(&mut h, &[rows[1].clone(), rows[0].clone()]);
            expect(&h, expected);
        }
    }
    // Without the times the listed one stays, and cross is listed when nothing was.
    expect(&started(&[isolated(), cross()], &[]), CROSS);
}

#[test]
fn a_close_names_the_listed_ones_mode_even_when_the_coins_setting_differs() {
    let rows = [
        opened(isolated(), 1),
        opened(cross(), 2),
        held("cross", "short", "-4"),
    ];
    let mut h = started(&rows, &[]);
    let setting = h.e.store().setting("BTCUSDT").unwrap().margin_type;
    assert_eq!(
        setting,
        Some(MarginType::Cross),
        "the short's row came last"
    );
    assert_eq!(sent(&mut h, close("sell"))["marginMode"], "isolated");
}

#[test]
fn when_the_listed_one_closes_the_other_takes_its_place_with_its_stop() {
    let stops = [stop("91", "isolated", "-1"), stop("92", "cross", "4")];
    let mut h = started(&[isolated()], &stops);
    push(&mut h, &[isolated(), cross()]);
    expect(&h, ISOLATED);
    h.pending.clear();
    push(&mut h, &[cross()]);
    assert_eq!(shown(&h), (MarginType::Cross, vec![]));
    let contracts = h.e.store().positions()[0].contracts;
    assert_eq!(contracts, 0.004, "its own size");
    let kept = |id: &str| h.e.store().orders().iter().any(|o| o.id.starts_with(id));
    assert!(kept("91") && kept("92"), "the engine cancels neither");
    assert!(
        h.pending.iter().all(|r| !r.url.contains("cancel")),
        "nothing is cancelled"
    );
}

#[test]
fn a_long_and_a_short_in_different_modes_are_each_closed_in_their_own() {
    let rows = [isolated(), held("cross", "short", "-4")];
    for (side, mode) in [("sell", "isolated"), ("buy", "cross")] {
        let mut h = started(&rows, &[]);
        assert!(h.e.store().second_positions().is_empty());
        assert_eq!(sent(&mut h, close(side))["marginMode"], mode);
    }
}

#[test]
fn a_row_sent_as_closed_never_hides_the_open_one() {
    for rows in [
        [held("cross", "long", "0"), isolated()],
        [isolated(), held("cross", "long", "0")],
    ] {
        let mut h = started(&[isolated()], &[]);
        push(&mut h, &rows);
        assert_eq!(shown(&h), (MarginType::Isolated, vec![]));
    }
}

#[test]
fn an_unreadable_row_keeps_the_known_second_position() {
    let mut h = started(&[cross(), isolated()], &[]);
    let mut broken = isolated();
    broken["positions"] = "x".into();
    push(&mut h, &[cross(), broken]);
    expect(&h, CROSS);
    assert!(!h.e.store().positions_complete());
}

/// A REST read in which one of the two rows can't be read, and the store before it.
fn read_with_broken(broken: usize, field: &str, before: [Value; 2]) -> Harness {
    let mut h = started(&before, &[]);
    let mut rows = before;
    rows[broken][field] = "x".into();
    h.handle(
        h.now,
        Event::Command(Command::Venue {
            command: 8,
            action: VenueAction::ReadPositions,
        }),
    );
    h.collect();
    h.reply("account/positions", &list(&rows));
    assert_eq!(h.failures.len(), 1, "the read itself says it is incomplete");
    h.failures.clear();
    h
}

#[test]
fn a_read_that_cannot_read_one_of_the_two_rows_keeps_both_positions() {
    for (expected, times) in [(CROSS, [1, 2]), (ISOLATED, [2, 1])] {
        for broken in [0, 1] {
            // Its size, or a margin mode we don't know: never taken for the other one's.
            for field in ["positions", "marginMode"] {
                let before = [opened(cross(), times[0]), opened(isolated(), times[1])];
                let mut h = read_with_broken(broken, field, before);
                expect(&h, expected);
                let store = h.e.store();
                let sizes = [
                    store.positions()[0].contracts,
                    store.second_positions()[0].contracts,
                ];
                let (cross, isolated) = (0.004, 0.007);
                let first_is_cross = expected.0 == MarginType::Cross;
                let held = [[isolated, cross], [cross, isolated]][usize::from(first_is_cross)];
                assert_eq!(sizes, held);
                let mode = if first_is_cross { "cross" } else { "isolated" };
                assert_eq!(sent(&mut h, close("sell"))["marginMode"], mode);
            }
        }
    }
}

#[test]
fn a_read_that_cannot_read_the_only_position_keeps_it_and_invents_no_second_one() {
    let mut h = started(&[isolated()], &[]);
    let mut row = isolated();
    row["positions"] = "x".into();
    push(&mut h, &[row]);
    assert_eq!(shown(&h), (MarginType::Isolated, vec![]));
}

#[test]
fn a_whole_take_profit_joins_only_the_stop_of_its_own_position() {
    for (stop_on, joins) in [("cross", true), ("isolated", false)] {
        let rows = [opened(cross(), 1), opened(isolated(), 2)];
        let mut h = started(&rows, &[stop("91", stop_on, "-1")]);
        h.requests.clear();
        let order = json!({"symbol":"BTCUSDT","type":"take_profit_market","side":"sell",
            "amount":0,"price":65000});
        let first = sent(&mut h, order);
        if joins {
            // The stop goes first, and comes back in one order with the take profit.
            assert_eq!(first["tpslId"], "91");
            continue;
        }
        assert_eq!(first["marginMode"], "cross");
        assert_eq!(first["tpTriggerPrice"], "65000");
        assert!(first.get("slTriggerPrice").is_none());
        let urls: Vec<_> = h.requests.iter().map(|(_, url)| url).collect();
        assert!(urls.iter().all(|url| !url.contains("cancel")), "{urls:?}");
    }
}

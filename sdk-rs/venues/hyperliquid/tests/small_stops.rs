//! TEAL-1298: a stop or take profit worth under $10 that closes part of a position is refused by
//! Hyperliquid only when it fires, so the SDK refuses it first.
mod support;

use safe_cex_engine::error::ErrorKind;
use safe_cex_engine::log::code::{CHILD_LEG_FAILED, STOP_TOO_SMALL};
use safe_cex_engine::model::PositionSide;
use safe_cex_engine::{Action, Command, Engine, Event, LogEvent, Notice, Outcome, VenueError};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::{advance_packet_timers, kind, message, prepared_now, ready, reply};

const AUTO_STOP_ID: &str = "0x74736173aaaaaaaaaaaaaaaaaaaaaaaa";

struct Sent {
    write: bool,
    refusal: Option<VenueError>,
}

fn outcome(actions: &[Action]) -> Sent {
    Sent {
        write: actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        refusal: actions.iter().find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 77, error }) => Some(error.clone()),
            _ => None,
        }),
    }
}

/// A long BTC position of `contracts` is open and the position list is complete.
fn holding(contracts: f64) -> Engine<Hyperliquid> {
    let (mut engine, _) = ready("disabled");
    engine
        .store_mut()
        .update_positions(|position| position.contracts = contracts);
    assert!(engine.store().positions_complete());
    engine
}

fn place(engine: &mut Engine<Hyperliquid>, orders: Value) -> Sent {
    let command = Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_value(orders).expect("fixture orders"),
    };
    engine.handle(2000., Event::Command(command));
    outcome(&prepared_now(engine))
}

fn stop(amount: f64) -> Value {
    json!({"symbol":"BTC-PERP","type":"stop_market","side":"sell","amount":amount,"price":80,"reduceOnly":true})
}

fn entry(symbol: &str, amount: f64, price: f64, stop_loss: f64) -> Value {
    json!({"symbol":symbol,"type":"limit","side":"buy","amount":amount,"price":price,"stopLoss":stop_loss})
}

fn market(amount: f64) -> Value {
    json!({"symbol":"BTC-PERP","type":"market","side":"buy","amount":amount})
}

fn closing_limit(amount: f64) -> Value {
    json!({"symbol":"BTC-PERP","type":"limit","side":"sell","amount":amount,"price":110,"reduceOnly":true})
}

/// An add worth $10.45 whose stop, worth $8.80, Auto SL set: the entry's client ID says so.
fn auto_entry(take_profit: Value) -> Value {
    let mut order = entry("BTC-PERP", 0.11, 95., 80.);
    order["clientOrderId"] = json!(AUTO_STOP_ID);
    order["takeProfit"] = take_profit;
    order
}

#[test]
fn a_partial_stop_under_ten_dollars_is_refused_before_sending() {
    let target = json!({"symbol":"BTC-PERP","type":"take_profit_market","side":"sell","amount":0.04,"price":120,"reduceOnly":true});
    for (name, held, orders, leg, worth, needed, works) in [
        (
            "stop",
            2.,
            json!([stop(0.04)]),
            "stop loss",
            "$3.20",
            "$11.12",
            "0.139 BTC ($11.12)",
        ),
        (
            "target",
            2.,
            json!([target]),
            "take profit",
            "$4.80",
            "$10.10",
            "0.08417 BTC ($10.10)",
        ),
        (
            "entry's own stop",
            2.,
            json!([entry("BTC-PERP", 0.11, 95., 80.)]),
            "stop loss",
            "$8.80",
            "$11.12",
            "0.139 BTC ($11.12)",
        ),
        (
            "stop that covers half of what a market entry makes",
            0.1,
            json!([market(0.1), stop(0.1)]),
            "stop loss",
            "$8.00",
            "$11.12",
            "0.139 BTC ($11.12)",
        ),
        (
            "all but a limit that closes the rest and may rest",
            2.,
            json!([closing_limit(1.96), stop(0.04)]),
            "stop loss",
            "$3.20",
            "$11.12",
            "0.139 BTC ($11.12)",
        ),
        (
            "one of two entries, each with its own stop",
            2.,
            json!([
                entry("ETH-PERP", 0.06, 190., 150.),
                entry("ETH-PERP", 0.06, 189., 150.)
            ]),
            "stop loss",
            "$9.00",
            "$11.12",
            "0.0742 ETH ($11.13)",
        ),
        (
            "trader's target on an entry with Auto SL's stop",
            2.,
            // Below the entry, since only its worth matters here.
            json!([auto_entry(json!(85))]),
            "take profit",
            "$9.35",
            "$10.10",
            "0.11883 BTC ($10.10)",
        ),
    ] {
        let sent = place(&mut holding(held), orders);
        assert!(!sent.write, "{name}");
        let refusal = sent.refusal.expect(name);
        assert_eq!(refusal.outcome, Some(Outcome::NotSent), "{name}");
        assert_eq!(refusal.kind, Some(ErrorKind::InvalidInput), "{name}");
        // no size below the position would do where `works` is empty
        let advice = if works.is_empty() {
            "Have it close the whole position.".to_owned()
        } else {
            format!(
                "The smallest size that works here is {works}. Make it larger, or have it close the whole position."
            )
        };
        assert_eq!(
            refusal.message,
            format!(
                "Hyperliquid needs a {leg} that closes part of a position to be worth at least {needed} at its trigger price. This one is worth {worth}, so nothing was sent. {advice}"
            ),
            "{name}"
        );
    }
}

#[test]
fn a_stop_hyperliquid_would_carry_out_is_sent() {
    let mut auto_stop = stop(0.04);
    auto_stop["clientOrderId"] = json!(AUTO_STOP_ID);
    for (name, held, orders) in [
        ("worth enough", 2., json!([stop(0.139)])),
        ("closes the whole position", 0.04, json!([stop(0.04)])),
        ("whole-position stop", 2., json!([stop(0.)])),
        ("Auto SL's own", 2., json!([auto_stop])),
        ("Auto SL's own on an add", 2., json!([auto_entry(json!(0))])),
        (
            "entry from flat, closed whole by its own stop",
            2.,
            json!([entry("ETH-PERP", 0.06, 190., 150.)]),
        ),
    ] {
        let sent = place(&mut holding(held), orders);
        assert!(sent.refusal.is_none(), "{name}: {:?}", sent.refusal);
        assert!(sent.write, "{name}");
    }
}

fn scoped(amount: f64) -> Value {
    let mut order = stop(amount);
    order["attachedStopScope"] = json!("order");
    order
}

/// Hyperliquid is sent a scoped stop's size even when that is the whole position.
#[test]
fn a_stop_scoped_to_its_order_keeps_its_size_and_so_its_minimum() {
    for (held, amount) in [(2., 2.), (0.139, 0.139), (0.5, 1.)] {
        let mut engine = holding(held);
        let command = Command::PlaceOrders {
            command: 77,
            orders: serde_json::from_value(json!([scoped(amount)])).unwrap(),
        };
        engine.handle(2000., Event::Command(command));
        let actions = prepared_now(&mut engine);
        let write = actions.iter().find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => r.body.as_deref(),
            _ => None,
        });
        let body: Value = serde_json::from_str(write.expect("a write")).unwrap();
        assert_eq!(body["action"]["grouping"], "na", "{amount} of {held}");
        assert_eq!(body["action"]["orders"][0]["s"], json!(amount.to_string()));
    }
    for (name, held, orders, worth) in [
        ("part", 2., json!([scoped(0.04)]), "$3.20"),
        ("all of it", 0.04, json!([scoped(0.04)]), "$3.20"),
        (
            "all of it once the market entry fills",
            0.02,
            json!([market(0.1), scoped(0.12)]),
            "$9.60",
        ),
    ] {
        let sent = place(&mut holding(held), orders);
        assert!(!sent.write, "{name}");
        let refusal = sent.refusal.expect(name);
        assert_eq!(refusal.outcome, Some(Outcome::NotSent), "{name}");
        assert!(
            refusal.message.contains(worth),
            "{name}: {}",
            refusal.message
        );
    }
    // An entry's own legs always keep their size, so its scope changes nothing.
    let mut order = entry("ETH-PERP", 0.06, 190., 150.);
    order["attachedStopScope"] = json!("order");
    assert!(place(&mut holding(2.), json!([order])).write);
}

/// The stop's wire after the orders before it are answered, their fill streamed first or not.
fn stop_wire(held: f64, first: Value, stop_size: f64, is_fill_seen: bool) -> (Value, Value) {
    let mut engine = holding(held);
    let command = Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_value(json!([first, stop(stop_size)])).unwrap(),
    };
    engine.handle(2000., Event::Command(command));
    let write = |engine: &mut Engine<Hyperliquid>| {
        let actions = prepared_now(engine);
        // Writes are 334 ms apart.
        let until = safe_cex_engine::test_support::dispatch_now(engine) + 400.;
        advance_packet_timers(engine, actions, until)
            .into_iter()
            .find_map(|a| match a {
                Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
                _ => None,
            })
            .expect("a write")
    };
    let entry = write(&mut engine);
    let amount = first["amount"].as_f64().unwrap();
    let is_market = first["type"] == "market";
    if is_market && is_fill_seen {
        engine
            .store_mut()
            .update_positions(|position| position.contracts = held + amount);
    }
    let status = if is_market {
        json!({"filled":{"totalSz":amount.to_string(),"avgPx":"100","oid":12}})
    } else {
        json!({"resting":{"oid":12}})
    };
    let text = json!({"status":"ok","response":{"type":"order","data":{"statuses":[status]}}});
    reply(&mut engine, &entry, 200, &text.to_string());
    let body: Value = serde_json::from_str(write(&mut engine).body.as_deref().unwrap()).unwrap();
    let action = &body["action"];
    (action["orders"][0]["s"].clone(), action["grouping"].clone())
}

#[test]
fn whether_a_stop_closes_the_whole_position_is_decided_once() {
    let resting = json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":90});
    for is_fill_seen in [false, true] {
        for (name, held, first, size, wire) in [
            ("half after the entry", 0.5, market(0.5), 0.5, ("0.5", "na")),
            (
                "all after the entry",
                0.5,
                market(0.5),
                1.,
                ("0", "positionTpsl"),
            ),
            // Worth $3.20, and allowed because it closes whatever is open when it fires.
            (
                "all but the resting entry",
                0.04,
                resting.clone(),
                0.04,
                ("0", "positionTpsl"),
            ),
            (
                "all, beside a limit that closes most",
                2.,
                closing_limit(1.96),
                2.,
                ("0", "positionTpsl"),
            ),
            (
                "worth over $10, beside a limit that closes the rest",
                2.,
                closing_limit(1.8),
                0.2,
                ("0.2", "na"),
            ),
        ] {
            assert_eq!(
                stop_wire(held, first, size, is_fill_seen),
                (json!(wire.0), json!(wire.1)),
                "{name}, fill seen first: {is_fill_seen}"
            );
        }
    }
}

#[test]
fn an_out_of_date_position_list_refuses_nothing() {
    let mut engine = holding(2.);
    engine.store_mut().invalidate_positions();
    assert!(place(&mut engine, json!([stop(0.04)])).write);
}

fn resting(client: &str) -> Value {
    json!({"coin":"BTC","oid":9,"side":"A","limitPx":"70","triggerPx":"80","origSz":"0.04","sz":"0.04",
        "reduceOnly":true,"orderType":"Stop Market","children":[],"isTrigger":true,
        "isPositionTpsl":false,"cloid":client})
}

fn stream(engine: &mut Engine<Hyperliquid>, socket: safe_cex_engine::SocketId, rows: Value) {
    let frame = json!({"channel":"orderUpdates","data":rows}).to_string();
    message(engine, socket, 1500., &frame);
}

#[test]
fn a_move_that_would_land_under_ten_dollars_keeps_the_old_stop() {
    const TRADER_ID: &str = "0x11111111111111111111111111111111";
    const PART: &str = "at least $11.12 at its trigger price. This one is worth";
    const UNSURE: &str = "Your position list is out of date, and this stop loss is worth";
    // The old stop is 0.04 @ 80.
    for (client, held, is_known, price, amount, refused) in [
        (TRADER_ID, 2., true, 75., 0.04, Some(PART)),
        (TRADER_ID, 0.04, true, 75., 0.04, None),
        (AUTO_STOP_ID, 2., true, 75., 0.03, None),
        (TRADER_ID, 2., false, 85., 0.05, Some(UNSURE)),
        (TRADER_ID, 0.04, false, 75., 0.04, Some(UNSURE)),
        // Out of date, Auto SL's own may tighten or grow, never loosen or shrink.
        (AUTO_STOP_ID, 2., false, 85., 0.04, None),
        (AUTO_STOP_ID, 2., false, 80., 0.05, None),
        (AUTO_STOP_ID, 2., false, 75., 0.05, Some(UNSURE)),
        (AUTO_STOP_ID, 2., false, 85., 0.03, Some(UNSURE)),
    ] {
        let (mut engine, socket) = ready("disabled");
        let row = resting(client);
        stream(&mut engine, socket, json!([{"order":row,"status":"open"}]));
        engine
            .store_mut()
            .update_positions(|position| position.contracts = held);
        if !is_known {
            engine.store_mut().invalidate_positions();
        }
        prepared_now(&mut engine);
        let command = Command::AmendOrder {
            command: 77,
            id: "9".into(),
            price: Some(price),
            amount: Some(amount),
        };
        engine.handle(2000., Event::Command(command));
        let read = prepared_now(&mut engine)
            .into_iter()
            .find_map(|a| match a {
                Action::Http(r) if kind(&r) == "orderStatus" => Some(r),
                _ => None,
            })
            .expect("sizing read");
        let text = json!({"status":"order","order":{"order":row,"status":"open"}}).to_string();
        reply(&mut engine, &read, 200, &text);
        let sent = outcome(&prepared_now(&mut engine));
        assert_eq!(
            sent.write,
            refused.is_none(),
            "{client} {held} {is_known} {price} {amount}"
        );
        if let Some(words) = refused {
            let refusal = sent.refusal.expect("visible refusal");
            assert_eq!(refusal.outcome, Some(Outcome::NotSent));
            assert!(refusal.message.contains(words), "{refusal:?}");
            assert_eq!(engine.store().order("9").unwrap().price, 80.);
        }
    }
}

/// The rows as Hyperliquid sent them live, 2026-12-27: no trigger fields, both in one frame.
fn fired(order_type: &str, reduce_only: bool, status: &str) -> Vec<LogEvent> {
    let (mut engine, socket) = ready("disabled");
    let mut row = resting("");
    row["cloid"] = json!(null);
    row["orderType"] = json!(order_type);
    row["reduceOnly"] = json!(reduce_only);
    stream(&mut engine, socket, json!([{"order":row,"status":"open"}]));
    engine.drain_actions().for_each(drop);
    let row = json!({"coin":"BTC","side":"A","limitPx":"70","sz":"1","oid":9,"origSz":"1","reduceOnly":reduce_only});
    stream(
        &mut engine,
        socket,
        json!([{"order":row,"status":"triggered"},{"order":row,"status":status}]),
    );
    assert!(engine.store().order("9").is_none());
    engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == CHILD_LEG_FAILED => Some(event),
            _ => None,
        })
        .collect()
}

#[test]
fn a_resting_stop_refused_as_it_fires_is_told_once() {
    let open = " Your position may still be open.";
    for (order_type, reduce_only, status, name, reason, risk) in [
        (
            "Stop Market",
            true,
            "minTradeNtlRejected",
            "stop loss",
            "it was worth under $10",
            open,
        ),
        (
            "Take Profit Market",
            true,
            "minTradeNtlRejected",
            "take profit",
            "it was worth under $10",
            open,
        ),
        (
            "Stop Market",
            true,
            "perpMarginRejected",
            "stop loss",
            "there was not enough margin",
            open,
        ),
        (
            "Stop Market",
            true,
            "rejected",
            "stop loss",
            "it gave no reason",
            open,
        ),
        // Not reduce-only: a stop entry, so no position was waiting for it.
        (
            "Stop Market",
            false,
            "perpMarginRejected",
            "stop entry",
            "there was not enough margin",
            "",
        ),
    ] {
        let events = fired(order_type, reduce_only, status);
        assert_eq!(events.len(), 1, "{order_type} {status}");
        assert_eq!(
            events[0].message,
            format!(
                "Your BTC-PERP {name} was triggered, but Hyperliquid refused it ({reason}).{risk} Check your position."
            )
        );
        let kind = if name == "take profit" {
            "take_profit_market"
        } else {
            "stop_market"
        };
        let fields = &events[0].fields;
        for field in [
            ("orderId", "9".into()),
            ("orderType", kind.into()),
            ("reduceOnly", reduce_only.into()),
            ("fired", true.into()),
        ] {
            assert!(fields.contains(&field), "{field:?} in {fields:?}");
        }
        assert_eq!(
            fields.contains(&("minimumValue", 10.0.into())),
            status == "minTradeNtlRejected"
        );
        // TEAL-1318: what a server reads to alert a trader whose app is closed.
        let marked = safe_cex_engine::refused_trigger::RefusedTrigger::read(&events[0]);
        assert_eq!(marked.is_some(), reduce_only, "{order_type} {status}");
        if let Some(marked) = marked {
            use safe_cex_engine::refused_trigger::{TriggerRefusal, Triggered};
            let why = match status {
                "minTradeNtlRejected" => TriggerRefusal::BelowMinimum(Some(10.0)),
                "perpMarginRejected" => TriggerRefusal::InsufficientMargin,
                _ => TriggerRefusal::Other,
            };
            assert_eq!((marked.refusal, &*marked.order_id), (why, "9"));
            assert_eq!(
                (&*marked.symbol, marked.side),
                ("BTC-PERP", safe_cex_engine::model::OrderSide::Sell)
            );
            let triggered = if name == "take profit" {
                Triggered::TakeProfit
            } else {
                Triggered::StopLoss
            };
            assert_eq!(marked.triggered, triggered);
        }
    }
}

#[test]
fn an_ordinary_end_of_a_resting_stop_is_not_reported() {
    for status in [
        "filled",
        "canceled",
        "siblingFilledCanceled",
        "reduceOnlyCanceled",
        "reduceOnlyRejected",
    ] {
        assert!(fired("Stop Market", true, status).is_empty(), "{status}");
    }
}

/// Each case at the least that works, and one size step below it: which way price moves to the trigger
/// decides the minimum, not the side.
#[test]
fn each_kind_of_partial_stop_has_its_own_minimum() {
    for (kind, side, short, enough) in [
        ("stop_market", "sell", 0.11119, 0.1112),
        ("take_profit_market", "sell", 0.10099, 0.101),
        ("stop_market", "buy", 0.10099, 0.101),
        ("take_profit_market", "buy", 0.11119, 0.1112),
    ] {
        for (amount, is_sent) in [(short, false), (enough, true)] {
            let mut engine = holding(2.);
            if side == "buy" {
                engine
                    .store_mut()
                    .update_positions(|position| position.side = PositionSide::Short);
            }
            let order = json!({"symbol":"BTC-PERP","type":kind,"side":side,"amount":amount,"price":100,"reduceOnly":true});
            let sent = place(&mut engine, json!([order]));
            assert_eq!(
                sent.write, is_sent,
                "{kind} {side} {amount}: {:?}",
                sent.refusal
            );
        }
    }
}

/// An entry goes out rounded down (TEAL-1400), and its stop is worth what that size is worth.
#[test]
fn the_stop_of_an_entry_is_judged_at_the_size_that_is_sent() {
    // At 80 a partial stop needs 0.139: 0.138999 is sent as 0.13899, not as the nearest 0.139.
    let sent = place(
        &mut holding(2.),
        json!([entry("BTC-PERP", 0.138999, 95., 80.)]),
    );
    assert!(!sent.write);
    let refusal = sent.refusal.expect("a stop too small to be carried out");
    assert!(refusal.message.contains("worth $11.11"), "{refusal:?}");
    let sent = place(
        &mut holding(2.),
        json!([entry("BTC-PERP", 0.139009, 95., 80.)]),
    );
    assert!(sent.write, "{:?}", sent.refusal);
}

/// A batch without its too small entry (TEAL-1400) is held to the minimum of a partial stop as any other.
#[test]
fn a_batch_sent_in_part_keeps_the_minimum_of_a_partial_stop() {
    let close =
        json!({"symbol":"BTC-PERP","type":"market","side":"sell","amount":1,"reduceOnly":true});
    let nothing =
        json!({"symbol":"ETH-PERP","type":"limit","side":"buy","amount":0.00001,"price":150});
    for (size, is_sent) in [(0.04, false), (0.5, true)] {
        let sent = place(&mut holding(2.), json!([close, nothing, stop(size)]));
        assert_eq!(sent.write, is_sent, "{size}: {:?}", sent.refusal);
        if let Some(refusal) = sent.refusal {
            assert_eq!(refusal.outcome, Some(Outcome::NotSent));
            assert!(
                refusal.message.contains("so it wasn't sent."),
                "{refusal:?}"
            );
            assert!(refusal.message.contains("worth $3.20"), "{refusal:?}");
        }
    }
}

#[test]
fn auto_stop_losss_own_partial_stop_under_the_minimum_closes_the_whole_position() {
    let mut order = stop(0.04);
    order["clientOrderId"] = json!(AUTO_STOP_ID);
    let mut engine = holding(2.);
    let command = Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_value(json!([order])).unwrap(),
    };
    engine.handle(2000., Event::Command(command));
    let write = prepared_now(&mut engine).into_iter().find_map(|a| match a {
        Action::Http(r) if r.url.ends_with("/exchange") => r.body,
        _ => None,
    });
    let body: Value = serde_json::from_str(&write.expect("a write")).unwrap();
    assert_eq!(body["action"]["orders"][0]["s"], json!("0"));
    assert_eq!(body["action"]["grouping"], json!("positionTpsl"));
}

fn hold(
    engine: &mut Engine<Hyperliquid>,
    socket: safe_cex_engine::SocketId,
    size: &str,
    time: u64,
) {
    let state = json!({"assetPositions":[{"position":{"coin":"BTC","szi":size,"entryPx":"100","positionValue":"4","unrealizedPnl":"0","liquidationPx":"50","marginUsed":"1","leverage":{"type":"cross","value":10}}}],"marginSummary":{"accountValue":"1000","totalMarginUsed":"1"},"time":time});
    let frame = json!({"channel":"clearinghouseState","data":{"dex":"","user":"x","clearinghouseState":state}});
    message(engine, socket, time as f64, &frame.to_string());
}

fn told(engine: &mut Engine<Hyperliquid>) -> Vec<LogEvent> {
    engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == STOP_TOO_SMALL => Some(event),
            _ => None,
        })
        .collect()
}

fn told_once_grown_to(size: &str) -> LogEvent {
    let (mut engine, socket) = ready("disabled");
    hold(&mut engine, socket, "0.04", 2000);
    let row = resting("0x11111111111111111111111111111111");
    stream(&mut engine, socket, json!([{"order":row,"status":"open"}]));
    assert!(told(&mut engine).is_empty(), "it covers everything");
    hold(&mut engine, socket, size, 3000);
    let events = told(&mut engine);
    assert_eq!(events.len(), 1);
    hold(&mut engine, socket, "3", 4000);
    assert!(told(&mut engine).is_empty(), "once");
    // it stands, with today's advice, while the stop is too small, and not once it covers all
    let standing = engine.standing_notices();
    assert_eq!(standing.len(), 1);
    assert!(standing[0].message.contains("The smallest size"));
    hold(&mut engine, socket, "0.04", 5000);
    assert!(engine.standing_notices().is_empty());
    hold(&mut engine, socket, "3", 6000);
    assert!(told(&mut engine).is_empty(), "still once");
    assert_eq!(engine.standing_notices().len(), 1);
    assert_eq!(engine.store().order("9").unwrap().remaining, 0.04);
    events.into_iter().next().unwrap()
}

#[test]
fn a_stop_the_position_outgrew_is_told_once_and_left_alone() {
    const TEXT: &str = "Your BTC-PERP stop loss at 80 closes only part of your position and is worth $3.20. Hyperliquid can refuse it when it fires.";
    let event = told_once_grown_to("2");
    assert_eq!(
        event.message,
        format!(
            "{TEXT} The smallest size that works here is 0.139 BTC ($11.12). Make it larger, or have it close the whole position."
        )
    );
    assert!(event.fields.contains(&("smallestSize", 0.139.into())));
    assert!(event.fields.contains(&("base", "BTC".into())));
    // no size below 0.08 would do
    let event = told_once_grown_to("0.08");
    assert_eq!(
        event.message,
        format!("{TEXT} Have it close the whole position.")
    );
    assert!(!event.fields.iter().any(|(name, _)| *name == "smallestSize"));
}

/// Sent unchecked while the list was out of date: judged when it is current again.
#[test]
fn a_stop_sent_on_an_out_of_date_list_is_told_once_the_list_is_current() {
    let (mut engine, socket) = ready("disabled");
    engine.store_mut().invalidate_positions();
    let row = resting("0x11111111111111111111111111111111");
    stream(&mut engine, socket, json!([{"order":row,"status":"open"}]));
    assert!(told(&mut engine).is_empty(), "nothing is known yet");
    hold(&mut engine, socket, "2", 3000);
    assert_eq!(told(&mut engine).len(), 1);
}

/// Auto SL puts a whole-position stop in place of its own; one it leaves behind is told.
#[test]
fn auto_stop_losss_own_small_stop_is_told_only_when_it_stays() {
    let (mut engine, socket) = ready("disabled");
    hold(&mut engine, socket, "2", 2000);
    let row = resting(AUTO_STOP_ID);
    stream(&mut engine, socket, json!([{"order":row,"status":"open"}]));
    let actions: Vec<Action> = engine.drain_actions().collect();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::Event(e)) if e.code == STOP_TOO_SMALL))
    );
    let timer = actions.iter().find_map(|a| match a {
        Action::SetTimer { timer, at_ms } if *at_ms == 31_500. => Some(*timer),
        _ => None,
    });
    engine.handle(
        31_500.,
        Event::TimerFired {
            timer: timer.expect("a later look"),
        },
    );
    assert_eq!(told(&mut engine).len(), 1);
}

//! TEAL-1298: a stop or take profit worth under $10 that closes part of a position is refused by
//! Hyperliquid only when it fires, so the SDK refuses it first.
mod support;

use safe_cex_engine::error::ErrorKind;
use safe_cex_engine::log::code::CHILD_LEG_FAILED;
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
    for (name, held, orders, leg, worth) in [
        ("stop", 2., json!([stop(0.04)]), "stop loss", "$3.20"),
        ("target", 2., json!([target]), "take profit", "$4.80"),
        (
            "entry's own stop",
            2.,
            json!([entry("BTC-PERP", 0.11, 95., 80.)]),
            "stop loss",
            "$8.80",
        ),
        (
            "stop that covers half of what a market entry makes",
            0.04,
            json!([market(0.04), stop(0.04)]),
            "stop loss",
            "$3.20",
        ),
        (
            "all but a limit that closes the rest and may rest",
            2.,
            json!([closing_limit(1.96), stop(0.04)]),
            "stop loss",
            "$3.20",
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
        ),
        (
            "trader's target on an entry with Auto SL's stop",
            2.,
            // Below the entry, since only its worth matters here.
            json!([auto_entry(json!(85))]),
            "take profit",
            "$9.35",
        ),
    ] {
        let sent = place(&mut holding(held), orders);
        assert!(!sent.write, "{name}");
        let refusal = sent.refusal.expect(name);
        assert_eq!(refusal.outcome, Some(Outcome::NotSent), "{name}");
        assert_eq!(refusal.kind, Some(ErrorKind::InvalidInput), "{name}");
        assert_eq!(
            refusal.message,
            format!(
                "Hyperliquid needs a {leg} that closes part of a position to be worth at least $10 at its trigger price. This one is worth {worth}, so nothing was sent. Make it larger, or have it close the whole position."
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
        ("worth ten dollars", 2., json!([stop(0.125)])),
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
    for (held, amount) in [(2., 2.), (0.125, 0.125), (0.5, 1.)] {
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
            0.04,
            json!([market(0.04), scoped(0.08)]),
            "$6.40",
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
    const PART: &str = "at least $10 at its trigger price. This one is worth";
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

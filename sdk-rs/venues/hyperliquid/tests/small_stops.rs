//! TEAL-1298: a stop or take profit worth under $10 that closes part of a position is refused by
//! Hyperliquid only when it fires, so the SDK refuses it first.
mod support;

use safe_cex_engine::error::ErrorKind;
use safe_cex_engine::log::code::CHILD_LEG_FAILED;
use safe_cex_engine::{Action, Command, Engine, Event, LogEvent, Notice, Outcome, VenueError};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::{kind, message, prepared_now, ready, reply};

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

#[test]
fn a_partial_stop_under_ten_dollars_is_refused_before_sending() {
    let target = json!({"symbol":"BTC-PERP","type":"take_profit_market","side":"sell","amount":0.04,"price":120,"reduceOnly":true});
    let plain = json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":90});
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
            "stop that covers the position but not the entry sent with it",
            0.04,
            json!([plain, stop(0.04)]),
            "stop loss",
            "$3.20",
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

#[test]
fn an_out_of_date_position_list_refuses_nothing() {
    let mut engine = holding(2.);
    engine.store_mut().invalidate_positions();
    assert!(place(&mut engine, json!([stop(0.04)])).write);
}

fn resting(client: &str) -> Value {
    json!({"coin":"BTC","oid":9,"side":"A","limitPx":"70","triggerPx":"80","origSz":"1","sz":"1",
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
    for (client, held, refused) in [
        (TRADER_ID, 2., true),
        (TRADER_ID, 0.04, false),
        (AUTO_STOP_ID, 2., false),
    ] {
        let (mut engine, socket) = ready("disabled");
        let row = resting(client);
        stream(&mut engine, socket, json!([{"order":row,"status":"open"}]));
        engine
            .store_mut()
            .update_positions(|position| position.contracts = held);
        prepared_now(&mut engine);
        let command = Command::AmendOrder {
            command: 77,
            id: "9".into(),
            price: Some(75.),
            amount: Some(0.04),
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
        assert_eq!(sent.write, !refused, "{client} {held}");
        if refused {
            let refusal = sent.refusal.expect("visible refusal");
            assert_eq!(refusal.outcome, Some(Outcome::NotSent));
            assert!(
                refusal.message.contains(
                    "at least $10 at its trigger price. This one is worth $3.00, so the old one was kept."
                ),
                "{refusal:?}"
            );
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
            "perpMarginRejected",
            open,
        ),
        // Not reduce-only: a stop entry, so no position was waiting for it.
        (
            "Stop Market",
            false,
            "perpMarginRejected",
            "stop loss",
            "perpMarginRejected",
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
        let kind = if name == "stop loss" {
            "stop_market"
        } else {
            "take_profit_market"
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

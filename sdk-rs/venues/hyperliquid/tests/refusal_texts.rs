//! TEAL-1325: which of Hyperliquid's answers prove a refusal, per order shape. Anything
//! unlisted stays Unknown, and nothing is ever sent again.
mod support;

use safe_cex_engine::{Action, Command, Event, Notice};
use serde_json::{Value, json};
use support::{advance_packet_timers, prepared_now, ready, reply};

const TOO_FAR: &str = "Order price cannot be more than 95% away from the reference price";
const NO_MARGIN: &str = "Insufficient margin to place order.";
const NO_MARGIN_TO_LOWER: &str = "Cross position does not have sufficient margin available to decrease leverage. To decrease leverage, deposit more collateral.";

/// Hyperliquid's documented or live-seen order refusals, with words the trader reads.
const ORDER_REFUSALS: [(&str, &str); 14] = [
    // Live 2026-12-28 for a sized and a whole-position stop alike.
    (TOO_FAR, "95% away from the reference price"),
    (
        "Order price cannot be more than 95% away from the reference price asset=0",
        "95% away from the reference price",
    ),
    // The percentage is a live value: 80% was seen earlier.
    (
        "Order price cannot be more than 80% away from the reference price",
        "80% away from the reference price",
    ),
    (NO_MARGIN, "Insufficient margin"),
    (
        "Post only order would have immediately matched, bbo was 1@2.",
        "Post only order",
    ),
    ("Reduce only order would increase position.", "educe"),
    ("Order must have minimum value of $10.", "minimum value"),
    (
        "Order could not immediately match against any resting orders.",
        "not filled",
    ),
    ("Order has invalid price.", "invalid price"),
    ("Order has invalid size.", "invalid size"),
    ("Order has zero size.", "zero size"),
    ("Builder fee has not been approved.", "uilder fee"),
    (
        "Reduce-only is invalid for spot trading.",
        "invalid for spot",
    ),
    (
        "Placing trigger orders is not enabled on spot trading yet.",
        "not enabled on spot",
    ),
];

/// Name, order, wire grouping and wire size of each shape.
fn shapes() -> [(&'static str, Value, &'static str, &'static str); 3] {
    let stop = |amount: f64| {
        json!({"symbol":"BTC-PERP","type":"stop_market","side":"sell",
            "amount":amount,"price":80,"reduceOnly":true})
    };
    [
        (
            "order",
            json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":3,"price":90}),
            "na",
            "3",
        ),
        ("sized stop", stop(0.5), "na", "0.5"),
        ("whole-position stop", stop(0.), "positionTpsl", "0"),
    ]
}

/// Sends `command`, answers its one write with `answer`, and returns the action and the failure.
fn refused(command: Command, answer: &Value) -> (Value, Value) {
    let (mut engine, _) = ready("disabled");
    engine.handle(2000., Event::Command(command));
    let mut sent = None;
    let mut failure = None;
    let mut actions = prepared_now(&mut engine);
    for _ in 0..8 {
        for action in &actions {
            match action {
                Action::Http(request) if request.url.ends_with("/exchange") => {
                    assert!(sent.is_none(), "nothing is sent again");
                    let body: Value =
                        serde_json::from_str(request.body.as_deref().expect("body")).expect("JSON");
                    sent = Some(body["action"].clone());
                    reply(&mut engine, request, 200, &answer.to_string());
                }
                Action::Http(request) if support::reads_setting(request) => {
                    let body = support::unchanged_setting(&engine, request);
                    reply(&mut engine, request, 200, &body);
                }
                Action::Notice(Notice::CommandFailed { command: 77, error }) => {
                    assert!(failure.is_none(), "one terminal notice");
                    failure = Some(serde_json::to_value(error).expect("error JSON"));
                }
                Action::Notice(Notice::CommandDone { command: 77, .. }) => {
                    panic!("a refused command reported success")
                }
                _ => {}
            }
        }
        let next = prepared_now(&mut engine);
        actions = advance_packet_timers(&mut engine, next, 20_000.);
    }
    (sent.expect("one write"), failure.expect("one failure"))
}

fn place(orders: Vec<Value>) -> Command {
    Command::PlaceOrders {
        command: 77,
        orders: orders
            .into_iter()
            .map(|order| serde_json::from_value(order).expect("fixture order"))
            .collect(),
    }
}

fn rows(statuses: &Value) -> Value {
    json!({"status":"ok","response":{"type":"order","data":{"statuses":statuses}}})
}

fn statuses_of(error: &Value) -> Vec<&str> {
    error["elements"]
        .as_array()
        .expect("order journal")
        .iter()
        .map(|row| row["status"].as_str().expect("row status"))
        .collect()
}

#[test]
fn every_listed_refusal_settles_every_order_shape() {
    for (text, reads) in ORDER_REFUSALS {
        for (name, order, grouping, size) in shapes() {
            let (action, error) = refused(place(vec![order]), &rows(&json!([{ "error": text }])));
            assert_eq!(action["grouping"], grouping, "{name}");
            assert_eq!(action["orders"][0]["s"], size, "{name}");
            assert_eq!(error["outcome"], "rejected", "{name}: {text}: {error}");
            assert_eq!(statuses_of(&error), ["notSent"], "{name}: {text}");
            assert_eq!(error["elements"][0]["error"]["outcome"], "rejected");
            // Only the 95% answer may say 95%, anywhere in the error.
            assert!(
                text.contains("95%") || !error.to_string().contains("95%"),
                "{name}: {error}"
            );
            let message = error["message"].as_str().expect("message");
            assert!(message.contains(reads), "{name}: {message}");
        }
    }
}

#[test]
fn an_unlisted_text_stays_unknown_for_every_order_shape() {
    for text in [
        "Order was refused for a reason we have not seen",
        // A listed text inside other words, or without its number, proves nothing.
        "Maybe: Order price cannot be more than 95% away from the reference price",
        "Order price cannot be more than some% away from the reference price",
        "Order price cannot be more than % away from the reference price",
        NO_MARGIN_TO_LOWER,
    ] {
        for (name, order, ..) in shapes() {
            let (_, error) = refused(place(vec![order]), &rows(&json!([{ "error": text }])));
            assert_eq!(error["outcome"], "unknown", "{name}: {text}: {error}");
            assert_eq!(statuses_of(&error), ["unknown"], "{name}: {text}");
        }
    }
}

#[test]
fn each_order_in_one_answer_is_judged_on_its_own() {
    let plain = |price: f64| json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":3,"price":price});
    let (action, error) = refused(
        place(vec![plain(90.), plain(4.), plain(89.)]),
        &rows(&json!([{"resting":{"oid":91}}, {"error":NO_MARGIN}, {"error":"new words"}])),
    );
    assert_eq!(action["orders"].as_array().expect("orders").len(), 3);
    assert_eq!(statuses_of(&error), ["placed", "notSent", "unknown"]);
    assert_eq!(error["outcome"], "unknown", "{error}");
    assert_eq!(error["partial"]["orderIds"], json!(["91"]));
}

#[test]
fn each_leg_of_a_bracket_answer_is_judged_on_its_own() {
    let bracket = json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":3,
        "price":90,"stopLoss":4,"takeProfit":120});
    for (take_profit, status, outcome) in [
        (json!("waitingForFill"), "applied", Value::Null),
        (json!({"error":"new words"}), "unknown", json!("unknown")),
    ] {
        let (action, error) = refused(
            place(vec![bracket.clone()]),
            &rows(&json!([{"resting":{"oid":91}}, {"error":NO_MARGIN}, take_profit])),
        );
        assert_eq!(action["grouping"], "normalTpsl");
        assert_eq!(statuses_of(&error), ["placed", "notSent", status]);
        assert_eq!(error["outcome"], outcome, "{error}");
        assert_eq!(error["partial"]["orderIds"], json!(["91"]));
    }
}

/// Hyperliquid documents some refusals as one error for the whole request.
#[test]
fn one_error_for_the_whole_request_settles_a_bracket_but_not_separate_orders() {
    let bracket = json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":3,
        "price":90,"stopLoss":4,"takeProfit":120});
    let plain = json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":3,"price":90});
    let lone = rows(&json!([{ "error": TOO_FAR }]));

    let (action, error) = refused(place(vec![bracket]), &lone);
    assert_eq!(action["orders"].as_array().expect("legs").len(), 3);
    assert_eq!(error["outcome"], "rejected", "{error}");
    assert_eq!(statuses_of(&error), ["notSent"; 3]);

    // One row does not say which of several separate orders it means.
    let (action, error) = refused(
        place(vec![plain.clone(), plain.clone(), plain.clone()]),
        &lone,
    );
    assert_eq!(action["orders"].as_array().expect("orders").len(), 3);
    assert_eq!(error["outcome"], "unknown", "{error}");
    assert_eq!(statuses_of(&error), ["unknown"; 3]);

    // This text has only been seen as an order's row, so a top-level one is unproven.
    let (_, error) = refused(
        place(vec![plain]),
        &json!({"status":"err","response":TOO_FAR}),
    );
    assert_eq!(error["outcome"], "unknown", "{error}");
}

#[test]
fn a_leverage_change_is_refused_only_on_a_listed_answer() {
    for (text, outcome, status) in [
        (
            "Cannot switch leverage type with open position.",
            "rejected",
            "notSent",
        ),
        // Live 2026-12-28, 10x to 1x: the leverage read back unchanged.
        (NO_MARGIN_TO_LOWER, "rejected", "notSent"),
        (
            "Leverage was refused for a new reason.",
            "unknown",
            "unknown",
        ),
    ] {
        let command = Command::SetLeverage {
            command: 77,
            symbol: "BTC-PERP".into(),
            leverage: 5.,
            side: None,
        };
        let (action, error) = refused(command, &json!({"status":"err","response":text}));
        assert_eq!(action["type"], "updateLeverage");
        assert_eq!(error["outcome"], outcome, "{text}: {error}");
        assert_eq!(statuses_of(&error), [status], "{text}");
        if outcome == "rejected" {
            assert!(error["message"].as_str().expect("message").contains(text));
        }
    }
}

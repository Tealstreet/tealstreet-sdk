//! The JSON boundary as the wasm host drives it: `call`'s envelope, the host ops, and whole
//! maintainer rounds and tightens through [`Maintainer`] on the real core.

use serde_json::{Value, json};

use super::call;
use super::maintainer::Maintainer;

const T0: f64 = 1_765_800_000_000.0;

fn ok(op: &str, input: Value) -> Value {
    let answer: Value = serde_json::from_str(&call(op, &input.to_string())).unwrap();
    assert!(answer.get("error").is_none(), "{op}: {answer}");
    answer["ok"].clone()
}

#[test]
fn call_answers_ok_or_error_and_carries_non_finite_numbers() {
    let unknown: Value = serde_json::from_str(&call("nope", "{}")).unwrap();
    assert_eq!(unknown["error"], "unknown op nope");
    let broken: Value = serde_json::from_str(&call("restingSendId", "{")).unwrap();
    assert!(
        broken["error"]
            .as_str()
            .unwrap()
            .starts_with("invalid JSON")
    );
    let unreadable: Value = serde_json::from_str(&call("restingSendId", "{}")).unwrap();
    assert!(unreadable["error"].is_string());
    // NaN goes in and comes out as the oracle's `$f`
    let answer = call(
        "numbers",
        r#"{"x":{"$f":"NaN"},"m":1,"digits":2,"precision":3}"#,
    );
    assert!(answer.contains(r#""round":{"$f":"NaN"}"#), "{answer}");
    assert!(answer.contains(r#""fixed":"NaN""#), "{answer}");
}

#[test]
fn host_ops_answer_in_the_ts_shapes() {
    let defaults = ok("withEnforcedRiskDefaults", Value::Null);
    assert_eq!(defaults["enabled"], false, "{defaults}");
    assert!(defaults.get("autoStopLoss").is_none(), "{defaults}");
    let on = ok(
        "withEnforcedRiskDefaults",
        json!({ "enabled": true, "autoStopLoss": true }),
    );
    assert_eq!(
        (on["enabled"].clone(), on["autoStopLoss"].clone()),
        (json!(true), json!(true))
    );

    let legs = ok(
        "legPositions",
        json!({ "positions": [position(1.0)], "symbol": "BTCUSDT", "market": market() }),
    );
    assert_eq!(
        legs,
        json!({ "legs": { "long": 1.0, "short": 0.0, "net": 1.0 } })
    );

    let tagged = ok(
        "tagAutoStopClientOrderId",
        json!({ "minted": format!("ts{}", "a".repeat(20)) }),
    );
    assert!(tagged.as_str().unwrap().starts_with("tsasl"));
    assert_eq!(
        ok("tagAutoStopClientOrderId", json!({ "minted": "123" })),
        Value::Null
    );

    let send = json!({
        "sendId": "s1", "clientIds": [], "account": "main", "symbol": "BTCUSDT", "side": "buy",
        "leg": "net", "price": 60_000.0, "nativeSize": 0.1, "marketFilled": true,
    });
    let reserved = ok(
        "reservationOp",
        json!({ "state": null, "op": { "op": "reserveSend", "send": send } }),
    );
    assert_eq!(reserved["state"]["sends"][0]["sendId"], "s1");
    let twice = ok(
        "reservationOp",
        json!({ "state": reserved["state"], "op": { "op": "reserveSend", "send": send } }),
    );
    assert_eq!(twice["error"]["code"], "alreadyReserved");
    let released = ok(
        "reservationOp",
        json!({ "state": reserved["state"], "op": { "op": "releaseNotSent", "id": "s1" } }),
    );
    assert_eq!(released["state"]["sends"], json!([]));

    let entry = order("e1", "limit", "buy", 59_000.0, 0.1, false);
    let working = ok(
        "isWorkingOpeningRow",
        json!({ "order": entry, "side": "buy", "orders": [entry] }),
    );
    assert_eq!(working, true);
}

fn market() -> Value {
    json!({
        "symbol": "BTCUSDT", "base": "BTC", "quote": "USDT",
        "precision": { "amount": 0.001, "price": 0.1 }, "contractSize": 1, "takerFee": 0.0005,
    })
}

fn position(contracts: f64) -> Value {
    json!({
        "symbol": "BTCUSDT", "side": "long", "entryPrice": 60_000.0, "notional": contracts * 60_000.0,
        "contracts": contracts, "positionMode": "oneway", "liquidationPrice": 30_000.0,
    })
}

fn order(id: &str, kind: &str, side: &str, price: f64, amount: f64, reduce_only: bool) -> Value {
    json!({
        "id": id, "status": "open", "symbol": "BTCUSDT", "type": kind, "side": side, "price": price,
        "amount": amount, "filled": 0, "remaining": amount, "reduceOnly": reduce_only, "lastUpdate": 0,
    })
}

/// An auto stop loss stop, tagged as its own.
fn own_stop(id: &str, price: f64, amount: f64) -> Value {
    let mut stop = order(id, "stop_market", "sell", price, amount, true);
    stop["clientOrderId"] = json!(format!("tsasl{id:a<16}"));
    stop
}

fn trade(positions_loaded: bool) -> Value {
    json!({
        "market": market(), "minimumAmount": 0.001, "reduceOnlyMarket": true, "balanceInQuote": false,
        "adjustedBalance": 10_000.0, "positionsLoaded": positions_loaded, "referencePrice": 60_000.0,
        "lotStep": 0.001, "bid": 59_999.0, "ask": 60_001.0,
    })
}

fn view(exchange: &str, orders: Vec<Value>, positions: Vec<Value>) -> Value {
    json!({
        "exchangeName": exchange, "orders": orders, "positions": positions, "positionsLoaded": true,
        "positionsComplete": true, "ordersLoaded": true, "trades": { "BTCUSDT": trade(true) },
    })
}

fn maintainer() -> Maintainer {
    let settings = json!({
        "mode": { "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 } },
    });
    Maintainer::new(&settings.to_string()).unwrap()
}

fn step(raw: String) -> Value {
    serde_json::from_str(&raw).unwrap()
}

fn begin(maintainer: &mut Maintainer, view: Value, now: f64) -> Value {
    let input = json!({ "account": "main", "view": view, "now": now, "settingsCurrent": true });
    step(maintainer.begin_round(&input.to_string()).unwrap())
}

fn resolve(maintainer: &mut Maintainer, result: Value, view: Value, now: f64) -> Value {
    let input = json!({ "result": result, "view": view, "now": now, "settingsCurrent": true });
    step(maintainer.resolve(&input.to_string()).unwrap())
}

fn events(maintainer: &mut Maintainer) -> Vec<Value> {
    serde_json::from_str(&maintainer.take_events()).unwrap()
}

/// The price the core puts the long's auto stop at, read from a round that places it.
fn auto_price() -> f64 {
    let mut m = maintainer();
    let first = begin(&mut m, view("okx", vec![], vec![position(1.0)]), T0);
    first["send"]["price"].as_f64().unwrap()
}

#[test]
fn a_round_places_the_missing_stop_and_records_it_as_its_own() {
    let mut m = maintainer();
    let positions = vec![position(1.0)];
    let first = begin(&mut m, view("bybit", vec![], positions.clone()), T0);
    let send = &first["send"];
    assert_eq!(send["kind"], "placeStop", "{first}");
    assert_eq!(
        (send["side"].clone(), send["amount"].clone()),
        (json!("sell"), json!(0.0))
    );
    assert_eq!(send["reduceOnly"], true);
    assert_eq!(
        (first["symbol"].clone(), first["side"].clone()),
        (json!("BTCUSDT"), json!("long"))
    );
    let price = send["price"].as_f64().unwrap();
    assert!(price > 59_000.0 && price < 60_000.0, "{price}");
    // the venue's Full stop lands untagged under the id the placement answered
    let mut placed = order("s1", "stop_market", "sell", price, 0.0, true);
    placed["close"] = json!(true);
    placed["extra"] = json!({ "stopScope": "position" });
    let after = view("bybit", vec![placed.clone()], positions.clone());
    let done = resolve(
        &mut m,
        json!({ "kind": "done", "ids": ["s1"] }),
        after.clone(),
        T0 + 50.0,
    );
    assert_eq!(done, json!({ "finished": true }));
    // the next round sees its own stop at the price: nothing to send
    let next = begin(&mut m, after, T0 + 20_000.0);
    assert_eq!(next, json!({ "finished": true }), "{:?}", events(&mut m));
}

#[test]
fn a_round_amends_its_own_looser_stop_to_the_auto_price() {
    let price = auto_price();
    let mut m = maintainer();
    let positions = vec![position(1.0)];
    let stop = own_stop("own", 50_000.0, 0.0);
    let first = begin(
        &mut m,
        view("okx", vec![stop.clone()], positions.clone()),
        T0,
    );
    assert_eq!(first["send"]["kind"], "amend", "{first}");
    assert_eq!(first["send"]["order"]["id"], "own");
    assert_eq!(first["send"]["price"].as_f64(), Some(price));
    let mut moved = stop;
    moved["price"] = json!(price);
    let done = resolve(
        &mut m,
        json!({ "kind": "done" }),
        view("okx", vec![moved], positions),
        T0 + 50.0,
    );
    assert_eq!(done, json!({ "finished": true }));
}

#[test]
fn a_round_cancels_its_partials_beside_the_full_stop_once_the_picture_settles() {
    let mut m = maintainer();
    let positions = vec![position(1.0)];
    let first = begin(&mut m, view("bybit", vec![], positions.clone()), T0);
    let price = first["send"]["price"].as_f64().unwrap();
    resolve(
        &mut m,
        json!({ "kind": "failed", "message": "x", "mayHaveTakenEffect": false }),
        view("bybit", vec![], positions.clone()),
        T0,
    );
    events(&mut m);
    let partial = |id: &str, amount: f64| {
        let mut stop = own_stop(id, price, amount);
        stop["extra"] = json!({ "stopScope": "position" });
        stop
    };
    let mut full = own_stop("f", price, 0.0);
    full["close"] = json!(true);
    full["extra"] = json!({ "stopScope": "position" });
    let orders = vec![partial("p1", 0.6), partial("p2", 0.4), full];
    let scene = view("bybit", orders, positions);
    let t1 = T0 + 400_000.0;
    assert_eq!(
        begin(&mut m, scene.clone(), t1),
        json!({ "finished": true })
    );
    let settle = events(&mut m)
        .into_iter()
        .find(|event| event["kind"] == "recheckAfter")
        .expect("a recheck while the picture settles");
    assert_eq!(
        (settle["account"].clone(), settle["symbol"].clone()),
        (json!("main"), json!("BTCUSDT"))
    );
    // each recheck the round asks for runs it again, until the side's picture has settled
    let mut at = t1;
    let mut delay = settle["delayMs"].as_f64().unwrap();
    let cancel = loop {
        at += delay + 100.0;
        assert!(at < t1 + 60_000.0, "never cancelled");
        let next = begin(&mut m, scene.clone(), at);
        if next.get("send").is_some() {
            break next;
        }
        delay = events(&mut m)
            .iter()
            .rev()
            .find(|event| event["kind"] == "recheckAfter")
            .and_then(|event| event["delayMs"].as_f64())
            .expect("a further recheck");
    };
    assert_eq!(cancel["send"]["kind"], "cancel", "{cancel}");
    let ids: Vec<&str> = cancel["send"]["orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["p1", "p2"]);
    assert_eq!(
        resolve(&mut m, json!({ "kind": "done" }), scene, at + 100.0),
        json!({ "finished": true })
    );
}

#[test]
fn an_account_change_ends_the_round_quietly() {
    let mut m = maintainer();
    let scene = view("bybit", vec![], vec![position(1.0)]);
    let first = begin(&mut m, scene.clone(), T0);
    assert!(first.get("send").is_some());
    events(&mut m);
    let ended = resolve(
        &mut m,
        json!({ "kind": "accountChanged" }),
        scene.clone(),
        T0 + 10.0,
    );
    assert_eq!(ended, json!({ "finished": true }));
    assert!(events(&mut m).iter().all(|event| event["kind"] != "warn"));
    // the round is over: a new one may start
    assert!(begin(&mut m, scene, T0 + 20.0).get("send").is_some());
}

#[test]
fn a_refused_placement_warns_once_and_backs_off() {
    let mut m = maintainer();
    let scene = view("bybit", vec![], vec![position(1.0)]);
    begin(&mut m, scene.clone(), T0);
    let refused =
        json!({ "kind": "failed", "message": "venue says no", "mayHaveTakenEffect": false });
    assert_eq!(
        resolve(&mut m, refused, scene.clone(), T0),
        json!({ "finished": true })
    );
    let warned: Vec<Value> = events(&mut m)
        .into_iter()
        .filter(|event| event["kind"] == "warn")
        .collect();
    assert_eq!(warned.len(), 1);
    assert!(
        warned[0]["message"]["text"]
            .as_str()
            .unwrap()
            .contains("venue says no")
    );
    assert_eq!(warned[0]["side"], "long");
    // backed off: the next round inside the backoff sends nothing
    assert_eq!(
        begin(&mut m, scene, T0 + 1_000.0),
        json!({ "finished": true })
    );
}

#[test]
fn a_tighten_amends_the_own_stop_for_the_add_and_waits_for_the_store() {
    let mut m = maintainer();
    let positions = vec![position(1.0)];
    let stop = own_stop("own", 59_600.0, 0.0);
    let scene = view("okx", vec![stop.clone()], positions.clone());
    let input = json!({
        "account": "main", "symbol": "BTCUSDT", "side": "long", "now": T0, "settingsCurrent": true,
        "legs": [{ "price": 60_001.0, "nativeSize": 0.5, "marketFilled": true }], "view": scene,
    });
    let first = step(m.begin_tighten(&input.to_string()).unwrap());
    assert_eq!(first["send"]["kind"], "amend", "{first}");
    let price = first["send"]["price"].as_f64().unwrap();
    assert!(price > 59_600.0, "the add tightens the stop: {price}");
    // the amend landed but the store still shows the old price: the tighten waits for it
    let waiting = resolve(
        &mut m,
        json!({ "kind": "done" }),
        view("okx", vec![stop.clone()], positions.clone()),
        T0 + 10.0,
    );
    assert_eq!(waiting, json!({ "wait": 100.0 }));
    let mut moved = stop;
    moved["price"] = json!(price);
    let settled = resolve(
        &mut m,
        json!({ "kind": "poll" }),
        view("okx", vec![moved], positions),
        T0 + 120.0,
    );
    assert_eq!(settled, json!({ "finished": true }));
}

#[test]
fn a_tighten_that_never_shows_refuses_the_order() {
    let mut m = maintainer();
    let positions = vec![position(1.0)];
    let stop = own_stop("own", 59_600.0, 0.0);
    let scene = view("okx", vec![stop], positions);
    let input = json!({
        "account": "main", "symbol": "BTCUSDT", "side": "long", "now": T0, "settingsCurrent": true,
        "legs": [{ "price": 60_001.0, "nativeSize": 0.5, "marketFilled": true }], "view": scene.clone(),
    });
    step(m.begin_tighten(&input.to_string()).unwrap());
    let waiting = resolve(&mut m, json!({ "kind": "done" }), scene.clone(), T0 + 10.0);
    assert_eq!(waiting, json!({ "wait": 100.0 }));
    let refused = resolve(&mut m, json!({ "kind": "poll" }), scene, T0 + 5_100.0);
    assert_eq!(
        refused["refused"]["key"], "trade.enforced-risk-runtime-auto-awaiting-confirmation",
        "{refused}"
    );
}

#[test]
fn a_tighten_finishes_at_once_where_auto_stop_loss_is_off_and_refuses_stale_settings() {
    let mut off = Maintainer::new(&json!({ "mode": { "enabled": true } }).to_string()).unwrap();
    let input = json!({
        "account": "main", "symbol": "BTCUSDT", "side": "long", "now": T0, "settingsCurrent": true,
        "legs": [], "view": view("okx", vec![], vec![]),
    });
    assert_eq!(
        step(off.begin_tighten(&input.to_string()).unwrap()),
        json!({ "finished": true })
    );
    let mut on = maintainer();
    let mut stale = input;
    stale["settingsCurrent"] = json!(false);
    stale["settingsBehindPush"] = json!(true);
    let refused = step(on.begin_tighten(&stale.to_string()).unwrap());
    assert_eq!(
        refused["refused"]["key"],
        "trade.enforced-risk-runtime-auto-settings-syncing"
    );
}

fn admit_input(order: Value, stops: Vec<Value>) -> Value {
    let mut spec = trade(true);
    spec["exchangeName"] = json!("okx");
    spec["positions"] = json!([position(1.0)]);
    spec["orders"] = json!(stops);
    json!({
        "settings": {
            "status": "known",
            "settings": ok("withEnforcedRiskDefaults", json!({
                "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 },
            })),
            "plannedStops": {},
        },
        "account": "main", "freshPositionsRead": true, "trade": spec, "ledger": null,
        "sentBrackets": {}, "order": order, "sendId": "send-1", "at": T0,
    })
}

/// A one-shot command's admission: nothing tightened, and nothing here moves the side's stops.
fn admit_staying(positions: Vec<Value>, stops: Vec<Value>, amount: f64) -> Value {
    let order = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": amount });
    let mut input = admit_input(order, stops);
    input["trade"]["positions"] = json!(positions);
    input["stopsStay"] = json!(true);
    serde_json::from_str(&maintainer().admit_order(&input.to_string()).unwrap()).unwrap()
}

#[test]
fn an_order_no_maintainer_follows_must_fit_with_the_stops_where_they_are() {
    // flat: the order's own stop is the whole risk
    let flat = admit_staying(vec![], vec![], 0.2);
    assert_eq!(flat["kind"], "admitted", "{flat}");
    assert_eq!(flat["amount"].as_f64(), Some(0.2), "{flat}");
    let stop = flat["stopLoss"].as_f64().expect("an auto stop");
    assert!((57_000.0..58_000.0).contains(&stop), "{flat}");
    assert!(flat["autoStopLeg"].is_object(), "{flat}");
    // the position's stop leaves room for the add: it goes, with Auto SL's stop on it
    let fits = admit_staying(
        vec![position(1.0)],
        vec![own_stop("own", 59_800.0, 0.0)],
        0.2,
    );
    assert_eq!(fits["kind"], "admitted", "{fits}");
    assert!(fits["autoStopLeg"].is_object(), "{fits}");
    // the position alone nearly uses the max loss up: web would tighten first, and nothing does here
    let over = admit_staying(
        vec![position(1.0)],
        vec![own_stop("own", 59_570.0, 0.0)],
        0.2,
    );
    assert_eq!(over["kind"], "refused", "{over}");
    let message = over["message"].as_str().unwrap();
    assert!(
        message.starts_with("Not sent. With the stops in place now"),
        "{message}"
    );
    assert!(message.contains("the max loss of 500 USDT"), "{message}");
    assert!(
        message.contains("only while the interactive CLI is running"),
        "{message}"
    );
    assert_eq!(over["ledger"]["sends"], json!([]), "nothing is reserved");
    // an open position without a stop has no bounded loss to add to
    let bare = admit_staying(vec![position(1.0)], vec![], 0.2);
    assert_eq!(bare["kind"], "refused", "{bare}");
    assert!(
        bare["message"]
            .as_str()
            .unwrap()
            .contains("interactive CLI"),
        "{bare}"
    );
    // the same add is admitted where the maintainer has tightened or will
    let order = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.2 });
    let moved: Value = serde_json::from_str(
        &maintainer()
            .admit_order(&admit_input(order, vec![own_stop("own", 59_570.0, 0.0)]).to_string())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(moved["kind"], "admitted", "{moved}");
}

#[test]
fn an_order_is_admitted_through_the_op_and_under_auto_stop_loss_through_the_maintainer() {
    let order = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.2 });
    let close = json!({ "symbol": "BTCUSDT", "side": "sell", "type": "market", "amount": 1, "reduceOnly": true });
    assert_eq!(
        ok("cliAdmitOrder", admit_input(close, vec![])),
        json!({ "kind": "ungoverned" })
    );
    // without the maintainer the add on an unstopped position has no stop to be checked against
    let plain = ok("cliAdmitOrder", admit_input(order.clone(), vec![]));
    assert_eq!(plain["kind"], "refused", "{plain}");
    assert!(plain["ledger"].is_object());
    // the maintainer sizes it against the auto stop, and the order carries that stop, as on web: the reservation's
    // bracket is what the order holds, so a fill is stopped even if no maintainer runs after it
    let mut m = maintainer();
    let stops = vec![own_stop("own", 59_800.0, 0.0)];
    let auto: Value = serde_json::from_str(
        &m.admit_order(&admit_input(order, stops).to_string())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(auto["kind"], "admitted", "{auto}");
    let stop = auto["stopLoss"]
        .as_f64()
        .expect("the order carries the auto stop");
    assert_eq!(
        auto["ledger"]["sends"][0]["bracketStop"].as_f64(),
        Some(stop),
        "{auto}"
    );
    assert!(auto["autoStopPrice"].as_f64().unwrap() > 50_000.0);
    assert_eq!(auto["reserved"], true);
    assert_eq!(auto["ledger"]["sends"][0]["sendId"], "send-1");
}

/// Flat at a 60,000 market, an order of 5 with a typed stop, admitted with Auto SL on or off.
fn admit_typed(auto: bool, side: &str, limit: Option<f64>, stop: f64) -> Value {
    let mut order = json!({
        "symbol": "BTCUSDT", "side": side, "type": "market", "amount": 5, "stopLoss": stop,
    });
    if let Some(price) = limit {
        order["type"] = json!("limit");
        order["price"] = json!(price);
    }
    let mut input = admit_input(order, vec![]);
    input["trade"]["positions"] = json!([]);
    if auto {
        return serde_json::from_str(&maintainer().admit_order(&input.to_string()).unwrap())
            .unwrap();
    }
    input["settings"]["settings"]["autoStopLoss"] = json!(false);
    ok("cliAdmitOrder", input)
}

const WRONG_SIDE_STOP: &str = "Not sent. Your stop loss is on the wrong side of the entry price, so it doesn't protect this trade.";

/// Auto SL reads a typed stop as the order's own; with it off the stop is a plan the trade does not have yet.
fn wrong_side_text(auto: bool) -> &'static str {
    if auto {
        WRONG_SIDE_STOP
    } else {
        "Not sent. The trade has no stop loss."
    }
}

#[test]
fn a_typed_stop_beside_a_position_auto_stop_loss_has_not_stopped_yet_keeps_its_own_words() {
    let admit = |stops: Vec<Value>, stop: f64| -> Value {
        let mut input = admit_input(
            json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.01, "stopLoss": stop }),
            stops,
        );
        input["trade"]["positions"] = json!([position(0.01)]);
        serde_json::from_str(&maintainer().admit_order(&input.to_string()).unwrap()).unwrap()
    };
    let waiting = admit(vec![], 59_000.0);
    assert_eq!(waiting["kind"], "refused", "{waiting}");
    assert_eq!(
        waiting["message"],
        "Not sent. Auto stop loss hasn’t placed this trade’s stop yet. Try again once it’s placed."
    );
    let wrong = admit(vec![own_stop("own", 59_800.0, 0.0)], 61_000.0);
    assert_eq!(wrong["kind"], "refused", "{wrong}");
    assert_eq!(wrong["message"], WRONG_SIDE_STOP);
}

#[test]
fn a_typed_stop_on_the_wrong_side_of_the_market_is_refused_alike_with_auto_stop_loss_on_and_off() {
    for auto in [true, false] {
        for (side, stops) in [
            ("buy", [60_000.0, 61_000.0, 65_000.0]),
            ("sell", [60_000.0, 59_000.0, 55_000.0]),
        ] {
            for stop in stops {
                let refused = admit_typed(auto, side, None, stop);
                assert_eq!(
                    refused["kind"], "refused",
                    "{auto} {side} {stop}: {refused}"
                );
                assert_eq!(
                    refused["message"],
                    wrong_side_text(auto),
                    "{auto} {side} {stop}"
                );
                assert_ne!(refused["reserved"], true, "{refused}");
            }
        }
        // the crossing limits fill at the market, so the market decides there too
        for (side, limit, stop) in [("buy", 62_000.0, 61_000.0), ("sell", 58_000.0, 59_000.0)] {
            let refused = admit_typed(auto, side, Some(limit), stop);
            assert_eq!(refused["kind"], "refused", "{auto} {side}: {refused}");
            assert_eq!(refused["message"], wrong_side_text(auto), "{auto} {side}");
        }
        for (side, stop) in [("buy", 59_000.0), ("sell", 61_000.0)] {
            let sized = admit_typed(auto, side, None, stop);
            assert_eq!(sized["kind"], "admitted", "{auto} {side}: {sized}");
            assert_eq!(sized["stopLoss"].as_f64(), Some(stop), "{sized}");
        }
        assert_eq!(
            admit_typed(auto, "buy", None, 59_000.0)["amount"].as_f64(),
            Some(0.446)
        );
    }
}

#[test]
fn a_stop_entrys_planned_stop_is_judged_where_it_fills() {
    let decide = |auto: bool, side: &str, trigger: f64, limit: Option<f64>, stop: f64| {
        let mut input = json!({
            "book": {
                "ctx": { "market": market(), "balanceInQuote": true },
                "policy": { "kind": "enforced", "maxLoss": { "kind": "amount", "value": 100 }, "bufferBps": 5 },
                "adjustedBalance": 10_000, "positions": [], "positionsLoaded": true, "orders": [], "hooks": {},
                "referencePrice": 60_000.0, "lotStep": 0.001, "farthestBrackets": {}, "reduceOnlyMarket": true,
                "attachedStopOnResting": true,
            },
            "mode": "cap",
            "candidate": { "side": side, "legs": [{
                "price": limit.unwrap_or(trigger), "nativeSize": 0.01,
                "marketFilled": limit.is_none(), "trigger": trigger,
            }] },
        });
        if auto {
            input["candidate"]["attachedStop"] = json!(stop);
        } else {
            let held = if side == "buy" { "long" } else { "short" };
            input["book"]["plannedStops"] = json!({ held: stop });
        }
        ok("enforceOpeningRisk", input)
    };
    for (trigger, limit, stop, sent) in [
        (65_000.0, None, 61_000.0, true),
        (65_000.0, None, 65_000.0, false),
        (65_000.0, Some(65_500.0), 65_200.0, false),
        (65_000.0, Some(64_000.0), 63_000.0, true),
        (59_500.0, None, 60_000.0, false),
    ] {
        for side in ["buy", "sell"] {
            let at = |price: f64| {
                if side == "buy" {
                    price
                } else {
                    120_000.0 - price
                }
            };
            let on = decide(true, side, at(trigger), limit.map(at), at(stop));
            assert_eq!(on["send"], sent, "{side} {trigger} {stop}: {on}");
            let off = decide(false, side, at(trigger), limit.map(at), at(stop));
            if sent {
                assert_eq!(off, on, "{side} {trigger} {stop}");
            } else {
                assert_eq!(off["send"], false, "{side} {trigger} {stop}: {off}");
                assert_eq!(on["decision"]["reason"], "ownStopWrongSide", "{on}");
            }
        }
    }
}

#[test]
fn an_order_that_fills_past_its_own_stop_is_refused_beside_an_open_position_too() {
    let admit = |auto: bool, open: bool, price: f64, stop: Option<f64>| {
        let mut order = json!({
            "symbol": "BTCUSDT", "side": "buy", "type": "limit", "amount": 0.01, "price": price,
        });
        if let Some(stop) = stop {
            order["stopLoss"] = json!(stop);
        }
        let stops = if open {
            vec![own_stop("own", 59_800.0, 0.0)]
        } else {
            vec![]
        };
        let mut input = admit_input(order, stops);
        input["trade"]["positions"] = if open {
            json!([position(0.01)])
        } else {
            json!([])
        };
        if auto {
            return serde_json::from_str::<Value>(
                &maintainer().admit_order(&input.to_string()).unwrap(),
            )
            .unwrap();
        }
        input["settings"]["settings"]["autoStopLoss"] = json!(false);
        ok("cliAdmitOrder", input)
    };
    for open in [true, false] {
        for auto in [true, false] {
            for stop in [58_000.0, 59_000.0, 61_000.0] {
                let refused = admit(auto, open, 58_000.0, Some(stop));
                assert_eq!(
                    refused["kind"], "refused",
                    "{open} {auto} {stop}: {refused}"
                );
                if auto {
                    assert_eq!(refused["message"], WRONG_SIDE_STOP, "{open} {stop}");
                }
            }
        }
        let sent = admit(true, open, 58_000.0, Some(57_000.0));
        assert_eq!(sent["kind"], "admitted", "{open}: {sent}");
        assert_eq!(sent["stopLoss"].as_f64(), Some(57_000.0), "{sent}");
    }
    let plain = admit(true, true, 59_900.0, None);
    assert_eq!(plain["kind"], "admitted", "{plain}");
}

/// TEAL-1038: under auto stop loss too, an entry whose stop the venue's engine refuses is refused here, unreserved.
#[test]
fn an_entry_whose_stop_the_venue_refuses_is_refused_unreserved() {
    let admit = |venue: &str, order: Value, maximum: f64| -> Value {
        let mut input = admit_input(order, vec![]);
        input["exchangeName"] = json!(venue);
        input["trade"]["exchangeName"] = json!(venue);
        input["trade"]["positions"] = json!([]);
        input["trade"]["maximumAmount"] = json!(maximum);
        let answer: Value =
            serde_json::from_str(&maintainer().admit_order(&input.to_string()).unwrap()).unwrap();
        if answer["kind"] == "refused" {
            assert_eq!(answer["ledger"]["sends"], json!([]), "{venue} {answer}");
        }
        answer
    };
    let market = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.2 });
    let limit = json!({
        "symbol": "BTCUSDT", "side": "buy", "type": "limit", "amount": 0.2, "price": 59_900.0, "stopLoss": 59_000.0,
    });
    let mut bare_limit = limit.clone();
    bare_limit.as_object_mut().unwrap().remove("stopLoss");
    for venue in [
        "cryptocom",
        "derive",
        "txflow",
        "polymarket",
        "coinbase",
        "kraken",
    ] {
        let refused = admit(venue, market.clone(), 0.0);
        assert_eq!(
            refused["message"].as_str(),
            Some(crate::cli_gate::messages::market_stop_unsupported().as_str()),
            "{venue} {refused}"
        );
        // Kraken takes the stop on a limit entry; the others refuse it even as the trader's own
        let resting = admit(venue, limit.clone(), 0.0);
        let expected = if venue == "kraken" {
            "admitted"
        } else {
            "refused"
        };
        assert_eq!(resting["kind"], expected, "{venue} {resting}");
        if venue == "kraken" {
            continue;
        }
        // the venue's reason, not Auto SL's: a market order or turning Auto SL off would be refused too
        for refused in [resting, admit(venue, bare_limit.clone(), 0.0)] {
            assert_eq!(
                refused["message"],
                "Not sent. This venue can't attach a stop loss to a resting order of this type.",
                "{venue} {refused}"
            );
        }
    }
    assert_eq!(admit("okx", market.clone(), 0.1)["kind"], "admitted");
    assert_eq!(admit("apexomni", market.clone(), 0.2)["kind"], "admitted");
    let large = admit("apexomni", market, 0.1);
    assert!(
        large["message"]
            .as_str()
            .unwrap()
            .contains("market order larger than 0.1,"),
        "{large}"
    );
}

/// A percentage max loss, and no balance read for the coin the market is margined in (TEAL-1136).
fn unread_balance_input(order: Value) -> Value {
    let mut input = admit_input(order, vec![own_stop("own", 59_800.0, 0.0)]);
    input["settings"]["settings"]["maxLoss"] =
        json!({ "kind": "percentOfAdjustedBalance", "value": 5 });
    input["trade"]["adjustedBalance"] = json!({ "$f": "NaN" });
    input
}

const NOT_LOADED: &str = "Not sent. The account’s data is not loaded yet.";

#[test]
fn an_opening_priced_from_an_unread_balance_is_refused_as_not_loaded() {
    let order = |side: &str, amount: f64| json!({ "symbol": "BTCUSDT", "side": side, "type": "market", "amount": amount });
    let plain = ok("cliAdmitOrder", unread_balance_input(order("buy", 0.2)));
    assert_eq!(plain["message"], NOT_LOADED, "{plain}");
    assert_eq!(plain["ledger"]["sends"], json!([]), "nothing is reserved");
    // an order that only closes needs no max loss
    let closes = ok("cliAdmitOrder", unread_balance_input(order("sell", 0.5)));
    assert_eq!(closes["kind"], "admitted", "{closes}");
    assert_eq!(closes["reduceOnly"], true, "{closes}");
    let mut fixed = unread_balance_input(order("buy", 0.2));
    fixed["settings"]["settings"]["maxLoss"] = json!({ "kind": "amount", "value": 500 });
    let fixed = ok("cliAdmitOrder", fixed);
    assert_eq!(fixed["kind"], "admitted", "{fixed}");
}

#[test]
fn auto_stop_loss_waits_for_an_unread_balance_unless_the_trades_max_loss_is_frozen() {
    let percent = json!({ "kind": "percentOfAdjustedBalance", "value": 5 });
    let mode = json!({ "enabled": true, "autoStopLoss": true, "maxLoss": percent });
    let order = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.2 });
    let admit = |settings: Value| -> Value {
        let mut m = Maintainer::new(&settings.to_string()).unwrap();
        let input = unread_balance_input(order.clone()).to_string();
        serde_json::from_str(&m.admit_order(&input).unwrap()).unwrap()
    };
    let unread = admit(json!({ "mode": mode }));
    assert_eq!(unread["message"], NOT_LOADED, "{unread}");
    let frozen = admit(json!({
        "mode": mode,
        "frozen": { "main": { "BTCUSDT": { "long": { "value": 500, "from": percent } } } },
    }));
    assert_eq!(frozen["kind"], "admitted", "{frozen}");
}

#[test]
fn an_algo_start_reserves_a_twap_under_the_hosts_send_id() {
    let mut input = admit_input(Value::Null, vec![own_stop("keep", 59_800.0, 0.0)]);
    input["settings"]["settings"]["autoStopLoss"] = json!(false);
    input["input"] = json!({ "symbol": "BTCUSDT", "side": "buy", "nativeSize": 0.1, "reduceOnly": false, "kind": "TWAP" });
    input["sendId"] = json!("cli-algo:1");
    let started = ok("cliAlgoStart", input);
    assert_eq!(started["kind"], "start", "{started}");
    assert_eq!(started["reserved"], true);
    assert_eq!(started["ledger"]["sends"][0]["sendId"], "cli-algo:1");
}

fn tighten_input(order: Value, stops: Vec<Value>) -> Value {
    let mut spec = trade(true);
    spec["exchangeName"] = json!("okx");
    // the view carries no trades: the tighten plans the order's trade from `trade`
    let mut scene = view("okx", stops, vec![position(1.0)]);
    scene["trades"] = json!({});
    json!({
        "account": "main", "now": T0, "settingsCurrent": true, "order": order, "trade": spec,
        "view": scene,
    })
}

#[test]
fn a_tighten_prices_the_orders_legs_as_admission_does() {
    let add = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.5 });
    let stop = own_stop("own", 59_600.0, 0.0);
    // the same add given as its legs, at the far touch where admission prices a market buy
    let mut by_legs = maintainer();
    let legs = json!({
        "account": "main", "symbol": "BTCUSDT", "side": "long", "now": T0, "settingsCurrent": true,
        "legs": [{ "price": 60_001.0, "nativeSize": 0.5, "marketFilled": true }],
        "view": view("okx", vec![stop.clone()], vec![position(1.0)]),
    });
    let expected = step(by_legs.begin_tighten(&legs.to_string()).unwrap());
    let mut by_order = maintainer();
    let first = step(
        by_order
            .begin_tighten(&tighten_input(add, vec![stop.clone()]).to_string())
            .unwrap(),
    );
    assert_eq!(first["send"]["kind"], "amend", "{first}");
    assert_eq!(first, expected);

    // nothing to tighten for an order that cannot open, or with Auto SL off
    let close = json!({ "symbol": "BTCUSDT", "side": "sell", "type": "market", "amount": 1, "reduceOnly": true });
    let mut m = maintainer();
    assert_eq!(
        step(
            m.begin_tighten(&tighten_input(close, vec![stop.clone()]).to_string())
                .unwrap()
        ),
        json!({ "finished": true })
    );
    let buy = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.5 });
    let mut off = Maintainer::new(&json!({ "mode": { "enabled": true } }).to_string()).unwrap();
    assert_eq!(
        step(
            off.begin_tighten(&tighten_input(buy, vec![stop]).to_string())
                .unwrap()
        ),
        json!({ "finished": true })
    );
}

/// Two symbols' stops, one round: the second side's write was planned before the first was sent.
fn two_symbol_view(eth: bool) -> Value {
    let mut scene = view("bybit", vec![], vec![position(1.0)]);
    if eth {
        let mut eth_position = position(1.0);
        eth_position["symbol"] = json!("ETHUSDT");
        eth_position["entryPrice"] = json!(3_000.0);
        eth_position["notional"] = json!(3_000.0);
        eth_position["liquidationPrice"] = json!(1_500.0);
        scene["positions"]
            .as_array_mut()
            .unwrap()
            .push(eth_position);
        let mut eth_trade = trade(true);
        eth_trade["market"]["symbol"] = json!("ETHUSDT");
        eth_trade["market"]["base"] = json!("ETH");
        eth_trade["referencePrice"] = json!(3_000.0);
        eth_trade["bid"] = json!(2_999.9);
        eth_trade["ask"] = json!(3_000.1);
        scene["trades"]["ETHUSDT"] = eth_trade;
    }
    scene
}

fn two_symbol_mode() -> Value {
    json!({ "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 100 } })
}

fn two_symbol_maintainer() -> Maintainer {
    Maintainer::new(&json!({ "mode": two_symbol_mode() }).to_string()).unwrap()
}

#[test]
fn a_later_side_is_planned_again_before_its_write_goes_out() {
    let mut m = two_symbol_maintainer();
    let scene = two_symbol_view(true);
    let first = begin(&mut m, scene.clone(), T0);
    assert_eq!(first["send"]["kind"], "placeStop", "{first}");
    let first_symbol = first["symbol"].as_str().unwrap().to_owned();
    let other = if first_symbol == "BTCUSDT" {
        "ETHUSDT"
    } else {
        "BTCUSDT"
    };
    // while the first write is out, a newer settings read excludes the other side
    let excluded = json!({
        "mode": two_symbol_mode(),
        "excluded": { "main": { other: { "long": true } } },
    });
    m.set_settings(&excluded.to_string()).unwrap();
    let next = resolve(
        &mut m,
        json!({ "kind": "done", "ids": ["s1"] }),
        scene.clone(),
        T0 + 50.0,
    );
    // its stop, planned before the exclusion, is never sent
    assert_eq!(next, json!({ "finished": true }), "{next}");

    // control: without the exclusion the same round sends the other side's stop
    let mut control = two_symbol_maintainer();
    begin(&mut control, scene.clone(), T0);
    let next = resolve(
        &mut control,
        json!({ "kind": "done", "ids": ["s1"] }),
        scene,
        T0 + 50.0,
    );
    assert_eq!(next["send"]["kind"], "placeStop", "{next}");
    assert_eq!(next["symbol"], other);
}

#[test]
fn a_sides_stop_is_bounded_by_its_own_symbols_liquidation_only() {
    // BTC long liquidates at 30,000: ETH's long stop near 2,900 must not read as past it
    let mut m = two_symbol_maintainer();
    let scene = two_symbol_view(true);
    let mut sends = vec![begin(&mut m, scene.clone(), T0)];
    while sends.last().unwrap().get("send").is_some() {
        let next = resolve(
            &mut m,
            json!({ "kind": "done", "ids": ["s"] }),
            scene.clone(),
            T0 + 50.0,
        );
        sends.push(next);
    }
    let eth = sends
        .iter()
        .find(|step| step["symbol"] == "ETHUSDT")
        .unwrap_or_else(|| panic!("no ETH stop: {sends:?} {:?}", events(&mut m)));
    let price = eth["send"]["price"].as_f64().unwrap();
    assert!(price > 1_500.0 && price < 3_000.0, "{price}");
    assert!(
        events(&mut m)
            .iter()
            .all(|event| !event.to_string().contains("past-liquidation")),
    );
}

#[test]
fn an_account_change_ends_every_queued_side_of_the_round() {
    let mut m = two_symbol_maintainer();
    let scene = two_symbol_view(true);
    let first = begin(&mut m, scene.clone(), T0);
    assert!(first.get("send").is_some(), "{first}");
    // one answer ends the round, however many sides were queued
    let ended = resolve(
        &mut m,
        json!({ "kind": "accountChanged" }),
        scene.clone(),
        T0 + 10.0,
    );
    assert_eq!(ended, json!({ "finished": true }));
    assert!(begin(&mut m, scene, T0 + 20.0).get("send").is_some());
}

#[test]
fn a_sides_follow_up_write_goes_before_another_symbols() {
    // Bitrue cannot amend a stop: moving one places the replacement, then cancels the old stop
    let mut scene = two_symbol_view(true);
    scene["exchangeName"] = json!("bitrue");
    scene["orders"] = json!([own_stop("o1", 59_990.0, 1.0)]);
    for trade in scene["trades"].as_object_mut().unwrap().values_mut() {
        trade["exchangeName"] = json!("bitrue");
    }
    let mut m = two_symbol_maintainer();
    let mut steps = vec![begin(&mut m, scene.clone(), T0)];
    while steps.len() < 6 && steps.last().unwrap().get("send").is_some() {
        // the old stop goes only once the store shows its replacement
        let sent = steps.last().unwrap();
        if sent["symbol"] == "BTCUSDT" && sent["send"]["kind"] == "placeStop" {
            let (price, amount) = (&sent["send"]["price"], &sent["send"]["amount"]);
            let shown = own_stop("n", price.as_f64().unwrap(), amount.as_f64().unwrap());
            scene["orders"] = json!([own_stop("o1", 59_990.0, 1.0), shown]);
        }
        let next = resolve(
            &mut m,
            json!({ "kind": "done", "ids": ["n"] }),
            scene.clone(),
            T0 + 50.0,
        );
        steps.push(next);
    }
    // the old BTC stop is cancelled right after its replacement, never behind ETH's write: by then the store could
    // show only the old stop and the cancel would take the side's last protection
    let sends: Vec<(String, String)> = steps
        .iter()
        .filter_map(|step| {
            let send = step.get("send")?;
            Some((
                step["symbol"].as_str()?.to_owned(),
                send["kind"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let at = |symbol: &str, kind: &str| {
        sends
            .iter()
            .position(|s| s == &(symbol.to_owned(), kind.to_owned()))
    };
    let (place, cancel) = (
        at("BTCUSDT", "placeStop").unwrap(),
        at("BTCUSDT", "cancel").unwrap_or_else(|| panic!("no cancel: {steps:?}")),
    );
    assert_eq!(cancel, place + 1, "{sends:?}");
    assert!(at("ETHUSDT", "placeStop").is_some(), "{sends:?}");
}

#[test]
fn a_placed_stop_is_handed_over_as_the_ownership_record_once() {
    let mut m = maintainer();
    let scene = view("bybit", vec![], vec![position(1.0)]);
    let first = begin(&mut m, scene.clone(), T0);
    assert_eq!(first["send"]["kind"], "placeStop", "{first}");
    // TEAL-755: on the venue's mark, as the resident sends it
    assert_eq!(first["send"]["slTriggerType"], "mark_price", "{first}");
    // the first round marks the account adopted (legacy adoption); the stop itself waits for the venue's answer
    let adopted = m.take_owned_record();
    assert!(!adopted.contains("s1"), "{adopted}");
    resolve(
        &mut m,
        json!({ "kind": "done", "ids": ["s1"] }),
        scene,
        T0 + 50.0,
    );
    let record: Value = serde_json::from_str(&m.take_owned_record()).unwrap();
    assert!(record.to_string().contains("s1"), "{record}");
    assert!(
        !record.to_string().contains("adopted"),
        "only what changed since the last call travels: {record}"
    );
    assert_eq!(
        m.take_owned_record(),
        "",
        "the same record is not handed over twice"
    );
}

// --- review of #4355: the Full slot, ownership evidence, algo freezes and tightens ---

fn admit_on(venue: &str, order: Value, orders: Vec<Value>) -> Value {
    let mut input = admit_input(order, orders);
    input["trade"]["exchangeName"] = json!(venue);
    input
}

fn admit_with(m: &mut Maintainer, input: Value) -> Value {
    step(m.admit_order(&input.to_string()).unwrap())
}

/// The trader's stop in the side's one Full slot: HyroTrader's has no scope, Bybit's is position-scoped.
fn trader_slot(venue: &str, price: f64) -> Value {
    let mut slot = order("theirs", "stop_market", "sell", price, 0.0, true);
    if venue != "hyrotrader" {
        slot["extra"] = json!({ "stopScope": "position" });
    }
    slot
}

fn note_trader_full_stop(m: &mut Maintainer, venue: &str, orders: Vec<Value>, now: f64) -> Value {
    let input = json!({
        "account": "main", "exchangeName": venue, "symbol": "BTCUSDT", "side": "long",
        "orders": orders, "now": now,
    });
    step(m.note_trader_full_stop(&input.to_string()).unwrap())
}

/// NX `enforcedRiskGate.autoStopLimit.test.ts`, "a market add over the trader's Full stop": the long is open with
/// the trader's Full stop in its slot, recorded as theirs (`noteTraderFullStop`).
fn over_trader_slot(venue: &str, stop: f64) -> Maintainer {
    let mut m = maintainer();
    note_trader_full_stop(&mut m, venue, vec![trader_slot(venue, stop)], T0);
    m.take_owned_record();
    m
}

fn market_add() -> Value {
    json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.01 })
}

#[test]
fn a_market_add_goes_bare_while_the_traders_full_stop_sits_within_max_loss() {
    for venue in ["bybit", "hyrotrader"] {
        let mut m = over_trader_slot(venue, 59_900.0);
        let admitted = admit_with(
            &mut m,
            admit_on(venue, market_add(), vec![trader_slot(venue, 59_900.0)]),
        );
        assert_eq!(admitted["kind"], "admitted", "{venue}: {admitted}");
        assert_eq!(admitted["amount"].as_f64(), Some(0.01), "{venue}");
        assert!(admitted.get("stopLoss").is_none(), "{venue}: {admitted}");
        // an add sent bare records no leg: the trader's Full stop never reads as Auto SL's
        assert!(admitted.get("autoStopLeg").is_none(), "{venue}: {admitted}");
        assert!(
            admitted.get("autoStopPrice").is_none(),
            "{venue}: {admitted}"
        );
    }
}

/// Review of #4355 at e9903d56: the venue cancels a Full stop with its position, so a stale row covers nothing.
#[test]
fn a_full_stop_covers_an_add_only_while_its_position_is_open() {
    for venue in ["bybit", "hyrotrader"] {
        // flat, the previous position's Full stop still listed: the opening carries its own stop
        let mut m = over_trader_slot(venue, 59_900.0);
        let mut flat = admit_on(venue, market_add(), vec![trader_slot(venue, 59_900.0)]);
        flat["trade"]["positions"] = json!([]);
        let admitted = admit_with(&mut m, flat);
        assert_eq!(admitted["kind"], "admitted", "{venue}: {admitted}");
        assert!(admitted["stopLoss"].is_number(), "{venue}: {admitted}");
        // a script leg whose close already went out may have flattened the side the store still shows open
        let mut m = over_trader_slot(venue, 59_900.0);
        let mut after_close = admit_on(venue, market_add(), vec![trader_slot(venue, 59_900.0)]);
        after_close["order"]["opening"] = json!(true);
        let admitted = admit_with(&mut m, after_close);
        if venue == "hyrotrader" {
            // its attached stop would take the trader's Full slot on fill: bare, as with the position open
            assert!(admitted.get("stopLoss").is_none(), "{venue}: {admitted}");
        } else {
            // a Partial beside the Full stop, which the close may have cancelled
            assert!(admitted["stopLoss"].is_number(), "{venue}: {admitted}");
        }
    }
}

#[test]
fn a_market_add_is_refused_while_the_traders_full_stop_sits_past_it() {
    for venue in ["bybit", "hyrotrader"] {
        // 0.1 at 60,000: their stop at 55,200 holds the position alone within 500, not with the add
        let mut m = over_trader_slot(venue, 55_200.0);
        let mut input = admit_on(venue, market_add(), vec![trader_slot(venue, 55_200.0)]);
        input["trade"]["positions"] = json!([position(0.1)]);
        let refused = admit_with(&mut m, input);
        assert_eq!(refused["kind"], "refused", "{venue}: {refused}");
        assert!(
            refused["message"].as_str().unwrap().contains("Full stop"),
            "{venue}: {refused}"
        );
    }
}

#[test]
fn hyrotrader_refuses_a_resting_or_triggered_add_over_the_traders_full_stop() {
    let resting = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "limit", "amount": 0.01, "price": 59_950.0 });
    let triggered = json!({
        "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.01, "price": 59_950.0,
        "triggerPrice": 60_050.0,
    });
    for add in [resting, triggered] {
        let mut m = over_trader_slot("hyrotrader", 59_900.0);
        let refused = admit_with(
            &mut m,
            admit_on(
                "hyrotrader",
                add.clone(),
                vec![trader_slot("hyrotrader", 59_900.0)],
            ),
        );
        assert_eq!(refused["kind"], "refused", "{add}: {refused}");
        assert!(
            refused["message"]
                .as_str()
                .unwrap()
                .contains("resting order"),
            "{refused}"
        );
        // the trader's stop stays theirs: nothing was recorded for the refused add
        assert_eq!(m.take_owned_record(), "");
    }
}

#[test]
fn bybit_sends_a_resting_add_with_its_own_stop_beside_the_traders_full_stop() {
    let mut m = over_trader_slot("bybit", 59_900.0);
    let resting = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "limit", "amount": 0.01, "price": 59_950.0 });
    let admitted = admit_with(
        &mut m,
        admit_on("bybit", resting, vec![trader_slot("bybit", 59_900.0)]),
    );
    assert_eq!(admitted["kind"], "admitted", "{admitted}");
    let stop = admitted["stopLoss"].as_f64().expect("its own stop");
    assert_eq!(
        admitted["autoStopLeg"],
        json!({ "trigger": stop, "restless": false })
    );
}

/// A flat HyroTrader market buy carries Auto SL's stop; once answered, its entry and the Full row that stop leaves
/// are Auto SL's in the record the host sends, after a reload too. A trader's own bracket stays theirs.
#[test]
fn an_auto_entrys_answer_records_its_entry_and_leg_as_auto_stop_losss() {
    let mut m = maintainer();
    let mut flat = admit_on("hyrotrader", market_add(), vec![]);
    flat["trade"]["positions"] = json!([]);
    let admitted = admit_with(&mut m, flat.clone());
    assert_eq!(admitted["kind"], "admitted", "{admitted}");
    let stop = admitted["stopLoss"].as_f64().expect("the auto bracket");
    assert_eq!(
        admitted["autoStopLeg"],
        json!({ "trigger": stop, "restless": true })
    );
    m.take_owned_record();
    let answered = json!({
        "account": "main", "exchangeName": "hyrotrader", "symbol": "BTCUSDT", "side": "long",
        "entryIds": ["e1"], "trigger": stop, "restless": true, "mayBePlaced": true, "now": T0,
    });
    m.note_own_entry(&answered.to_string()).unwrap();
    let record: Value = serde_json::from_str(&m.take_owned_record()).unwrap();
    assert!(record["entries"]["main"]["e1"].is_number(), "{record}");
    let leg = format!("BTCUSDT|long|{}", safe_cex_num::js_number_string(stop));
    assert!(record["legs"]["main"][&leg].is_number(), "{record}");

    // the trader's own stop on the order: no leg, so nothing is recorded as Auto SL's
    let mut own = flat;
    own["order"]["stopLoss"] = json!(59_000.0);
    let theirs = admit_with(&mut maintainer(), own);
    assert_eq!(theirs["kind"], "admitted", "{theirs}");
    assert!(theirs.get("autoStopLeg").is_none(), "{theirs}");
}

#[test]
fn a_restless_entry_without_an_id_records_its_leg_only_while_it_may_be_placed() {
    let answer = |may_be_placed: bool| {
        json!({
            "account": "main", "exchangeName": "bybit", "symbol": "BTCUSDT", "side": "long",
            "entryIds": [], "trigger": 59_500.0, "restless": true, "mayBePlaced": may_be_placed,
            "now": T0,
        })
    };
    let mut refused = maintainer();
    refused.note_own_entry(&answer(false).to_string()).unwrap();
    assert_eq!(refused.take_owned_record(), "");
    let mut unknown = maintainer();
    unknown.note_own_entry(&answer(true).to_string()).unwrap();
    let record: Value = serde_json::from_str(&unknown.take_owned_record()).unwrap();
    assert!(
        record["legs"]["main"]["BTCUSDT|long|partial|59500"].is_number(),
        "{record}"
    );
}

/// web `createStopLossOrder`: the trader's Full stop takes the slot from Auto SL, and a definitive refusal hands
/// it back. While an own HyroTrader entry's bracket rests on the side the trader's stop is refused.
#[test]
fn a_traders_full_stop_takes_the_slot_and_a_refusal_hands_it_back() {
    let mut m = maintainer();
    let positions = vec![position(1.0)];
    let first = begin(&mut m, view("bybit", vec![], positions.clone()), T0);
    let price = first["send"]["price"].as_f64().unwrap();
    let mut placed = order("s1", "stop_market", "sell", price, 0.0, true);
    placed["close"] = json!(true);
    placed["extra"] = json!({ "stopScope": "position" });
    let scene = view("bybit", vec![placed.clone()], positions);
    resolve(
        &mut m,
        json!({ "kind": "done", "ids": ["s1"] }),
        scene.clone(),
        T0 + 50.0,
    );
    m.take_owned_record();
    let taken = note_trader_full_stop(&mut m, "bybit", vec![placed.clone()], T0 + 100.0);
    assert_eq!(taken, json!({ "taken": ["s1"] }));
    let record: Value = serde_json::from_str(&m.take_owned_record()).unwrap();
    assert!(record["disowned"]["main"]["s1"].is_number(), "{record}");
    // the slot is the trader's: the next round leaves it where it is, whatever its price
    let mut theirs = placed.clone();
    theirs["price"] = json!(price - 2_000.0);
    let round = begin(
        &mut m,
        view("bybit", vec![theirs], vec![position(1.0)]),
        T0 + 20_000.0,
    );
    assert!(
        round.get("send").is_none_or(|send| send["kind"] != "amend"),
        "{round}"
    );
    // refused for sure: the ids are Auto SL's again
    let mut back = maintainer();
    back.restore_own_auto_stops(
        &json!({ "account": "main", "ids": ["s1"], "now": T0 }).to_string(),
    )
    .unwrap();
    let record: Value = serde_json::from_str(&back.take_owned_record()).unwrap();
    assert!(record["ids"]["main"]["s1"].is_number(), "{record}");

    // an own HyroTrader entry's bracket resting on the side would replace the trader's stop on fill
    let mut hyro = maintainer();
    let mut entry = order("e1", "limit", "buy", 59_000.0, 0.01, false);
    entry["stopLoss"] = json!(58_500.0);
    hyro.note_own_entry(
        &json!({
            "account": "main", "exchangeName": "hyrotrader", "symbol": "BTCUSDT", "side": "long",
            "entryIds": ["e1"], "trigger": 58_500.0, "restless": false, "mayBePlaced": true, "now": T0,
        })
        .to_string(),
    )
    .unwrap();
    // asked before the stop it replaces is cancelled: the same refusal, and nothing taken
    let check = json!({
        "account": "main", "exchangeName": "hyrotrader", "symbol": "BTCUSDT", "side": "long",
        "orders": [entry.clone()], "now": T0,
    });
    let asked = step(hyro.trader_full_stop_refusal(&check.to_string()).unwrap());
    assert_eq!(
        asked["refused"]["key"], "trade.enforced-risk-runtime-auto-bracket-rests-under-full-stop",
        "{asked}"
    );
    let refused = note_trader_full_stop(&mut hyro, "hyrotrader", vec![entry], T0);
    assert_eq!(
        refused["refused"]["key"], "trade.enforced-risk-runtime-auto-bracket-rests-under-full-stop",
        "{refused}"
    );
    // with nothing resting under the slot it asks nothing of the record
    let mut clear = maintainer();
    let free = json!({
        "account": "main", "exchangeName": "bybit", "symbol": "BTCUSDT", "side": "long",
        "orders": [], "now": T0,
    });
    assert_eq!(
        step(clear.trader_full_stop_refusal(&free.to_string()).unwrap()),
        json!({})
    );
    assert_eq!(clear.take_owned_record(), maintainer().take_owned_record());
    // a venue with no Full slot takes nothing
    assert_eq!(
        note_trader_full_stop(&mut maintainer(), "okx", vec![], T0),
        json!({ "taken": [] })
    );
}

/// `breakeven` edits the stop that covers the position: on a venue with no Full slot too, it is the trader's then.
#[test]
fn a_stop_the_trader_edits_is_theirs_on_every_venue() {
    for venue in ["okx", "binance", "bybit"] {
        let mut m = maintainer();
        let mut moved = own_stop("s1", 60_000.0, 0.0);
        moved["close"] = json!(true);
        let input = json!({
            "account": "main", "exchangeName": venue, "symbol": "BTCUSDT", "side": "long",
            "orders": [moved.clone()], "edited": ["s1"], "now": T0,
        });
        let taken = step(m.note_trader_full_stop(&input.to_string()).unwrap());
        assert_eq!(taken, json!({ "taken": ["s1"] }), "{venue}");
        // the tag no longer makes it Auto SL's: no round moves it back
        let round = begin(
            &mut m,
            view(venue, vec![moved], vec![position(1.0)]),
            T0 + 10.0,
        );
        assert!(
            round.get("send").is_none_or(|send| send["kind"] != "amend"),
            "{venue} {round}"
        );
    }
}

/// An opening algo on a side Auto SL runs is priced at the side's frozen max loss, as a direct order is.
#[test]
fn an_algo_start_under_auto_stop_loss_uses_the_sides_frozen_max_loss() {
    let mut input = admit_input(Value::Null, vec![own_stop("keep", 59_800.0, 0.0)]);
    input["input"] = json!({ "symbol": "BTCUSDT", "side": "buy", "nativeSize": 1.0, "reduceOnly": false, "kind": "TWAP" });
    let live = ok("cliAlgoStart", input.clone());
    assert_eq!(live["kind"], "start", "{live}");
    let settings = json!({
        "mode": { "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 } },
        "frozen": { "main": { "BTCUSDT": { "long": { "value": 400, "from": { "kind": "amount", "value": 500 } } } } },
    });
    let m = Maintainer::new(&settings.to_string()).unwrap();
    let frozen = step(m.algo_start(&input.to_string()).unwrap());
    assert_eq!(frozen["kind"], "start", "{frozen}");
    assert!(
        frozen["nativeSize"].as_f64().unwrap() < live["nativeSize"].as_f64().unwrap(),
        "frozen {frozen} live {live}"
    );
}

/// TEAL-1162: a max loss saved in another currency than the side is priced in now is not used, by an order or an algo.
#[test]
fn an_opening_never_reads_a_saved_max_loss_in_another_currency() {
    let sized = |currency: Option<&str>| {
        let mut record = json!({ "value": 400, "from": { "kind": "amount", "value": 500 } });
        if let Some(currency) = currency {
            record["currency"] = json!(currency);
        }
        let settings = json!({
            "mode": { "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 } },
            "frozen": { "main": { "BTCUSDT": { "long": record } } },
        });
        let mut m = Maintainer::new(&settings.to_string()).unwrap();
        let mut input = admit_input(Value::Null, vec![own_stop("keep", 59_800.0, 0.0)]);
        input["input"] = json!({ "symbol": "BTCUSDT", "side": "buy", "nativeSize": 1.0, "reduceOnly": false, "kind": "TWAP" });
        let algo = step(m.algo_start(&input.to_string()).unwrap());
        input["order"] =
            json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 1.0 });
        let order = step(m.admit_order(&input.to_string()).unwrap());
        (algo["nativeSize"].clone(), order)
    };
    let (none, dollars, coins) = (sized(None), sized(Some("USD")), sized(Some("BTC")));
    assert_eq!(none, dollars, "dollars are one currency");
    assert!(coins.0.as_f64().unwrap() > dollars.0.as_f64().unwrap());
    assert_ne!(coins.1, dollars.1);
}

/// TEAL-1099: a resting entry's max loss goes only once both lists are current and show neither it nor a position.
#[test]
fn an_out_of_date_list_keeps_a_resting_entrys_max_loss() {
    let frozen = json!({ "main": { "BTCUSDT": { "long": {
        "value": 400, "from": { "kind": "amount", "value": 500 }, "resting": true,
    } } } });
    let settings = json!({
        "mode": { "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 } },
        "frozen": frozen,
    });
    let mut m = Maintainer::new(&settings.to_string()).unwrap();
    let held = |m: &Maintainer| {
        let record: Value = serde_json::from_str(&m.frozen()).unwrap();
        record["main"]["BTCUSDT"]["long"]["value"].as_f64()
    };
    let mut round = |orders_stale: bool, positions_stale: bool, at: f64| {
        let mut shown = view("okx", vec![], vec![]);
        shown["ordersStale"] = json!(orders_stale);
        shown["positionsStale"] = json!(positions_stale);
        begin(&mut m, shown, T0 + at);
        held(&m)
    };
    assert_eq!(round(false, true, 0.0), Some(400.0), "positions");
    assert_eq!(round(true, false, 60_000.0), Some(400.0), "orders");
    assert_eq!(
        round(true, false, 120_000.0),
        Some(400.0),
        "no wait ends it"
    );
    assert_eq!(round(false, false, 180_000.0), None, "both current");
}

fn two_stop_tighten(stops: Vec<Value>) -> Value {
    json!({
        "account": "main", "symbol": "BTCUSDT", "side": "long", "now": T0, "settingsCurrent": true,
        "legs": [{ "price": 60_001.0, "nativeSize": 0.5, "marketFilled": true }],
        "view": view("okx", stops, vec![position(1.0)]),
    })
}

/// TEAL-1099: an out-of-date positions list proves no trade closed, whether or not its row was seen here first.
#[test]
fn an_out_of_date_positions_list_closes_no_trade() {
    let settings = json!({
        "mode": { "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 } },
        "frozen": { "main": { "BTCUSDT": { "long": { "value": 400, "from": { "kind": "amount", "value": 500 } } } } },
    });
    let held = |m: &Maintainer| {
        let record: Value = serde_json::from_str(&m.frozen()).unwrap();
        record["main"]["BTCUSDT"]["long"]["value"].as_f64()
    };
    let look = |m: &mut Maintainer, rows: Vec<Value>, positions_stale: bool, at: f64| {
        let mut shown = view("okx", vec![], rows);
        shown["positionsStale"] = json!(positions_stale);
        shown["positionsRequestedAt"] = json!(T0 + at - 1.0);
        let input = json!({
            "account": "main", "view": shown, "listedMarkets": ["BTCUSDT"], "canAsk": true, "now": T0 + at,
        });
        step(m.note_store(&input.to_string()).unwrap())
    };
    for seen in [false, true] {
        let mut m = Maintainer::new(&settings.to_string()).unwrap();
        if seen {
            look(&mut m, vec![position(1.0)], false, 0.0);
        }
        let mut at = 10_000.0;
        for _ in 0..4 {
            let said = look(&mut m, vec![], true, at);
            assert_eq!(held(&m), Some(400.0), "out of date, seen {seen}, {at}");
            assert_eq!(said["round"], json!(false), "seen {seen}, {at}");
            at += 10_000.0;
        }
        // the row back on the next current list is the same trade
        let mut back = Maintainer::new(&settings.to_string()).unwrap();
        look(&mut back, vec![position(1.0)], false, 0.0);
        look(&mut back, vec![], true, 10_000.0);
        look(&mut back, vec![position(1.0)], false, 20_000.0);
        assert_eq!(held(&back), Some(400.0));

        // current, complete and flat: closed
        look(&mut m, vec![], false, at);
        look(&mut m, vec![], false, at + 5_000.0);
        assert_eq!(held(&m), None, "current, seen {seen}");
    }
}

/// S6: between two amends, the second stop moved nearer by the trader, or disowned by a fresh read, is left as is.
#[test]
fn a_tighten_amends_only_stops_still_auto_stop_losss_and_still_looser() {
    let a = own_stop("a", 59_500.0, 0.5);
    let b = own_stop("b", 59_400.0, 0.5);
    let mut probe = maintainer();
    let first = step(
        probe
            .begin_tighten(&two_stop_tighten(vec![a.clone(), b.clone()]).to_string())
            .unwrap(),
    );
    assert_eq!(first["send"]["kind"], "amend", "{first}");
    assert_eq!(first["send"]["order"]["id"], "a");
    let price = first["send"]["price"].as_f64().unwrap();
    let mut a_moved = a.clone();
    a_moved["price"] = json!(price);
    // control: nothing changed, so the second amend goes to b at the price
    let next = resolve(
        &mut probe,
        json!({ "kind": "done" }),
        view("okx", vec![a_moved.clone(), b.clone()], vec![position(1.0)]),
        T0 + 10.0,
    );
    assert_eq!(next["send"]["order"]["id"], "b", "{next}");

    // the trader moved b nearer the market than the price: never loosened back to it
    let mut m = maintainer();
    step(
        m.begin_tighten(&two_stop_tighten(vec![a.clone(), b.clone()]).to_string())
            .unwrap(),
    );
    let mut b_nearer = b.clone();
    b_nearer["price"] = json!(price + 50.0);
    let after = resolve(
        &mut m,
        json!({ "kind": "done" }),
        view(
            "okx",
            vec![a_moved.clone(), b_nearer.clone()],
            vec![position(1.0)],
        ),
        T0 + 10.0,
    );
    assert!(after.get("send").is_none(), "{after}");

    // a fresh settings read disowned b: it is the trader's and is not amended
    let mut m = maintainer();
    step(
        m.begin_tighten(&two_stop_tighten(vec![a.clone(), b.clone()]).to_string())
            .unwrap(),
    );
    m.set_settings(
        &json!({
            "mode": { "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 } },
            "owned": { "disowned": { "main": { "b": T0 + 5.0 } } },
        })
        .to_string(),
    )
    .unwrap();
    let after = resolve(
        &mut m,
        json!({ "kind": "done" }),
        view("okx", vec![a_moved, b], vec![position(1.0)]),
        T0 + 10.0,
    );
    assert!(
        after
            .get("send")
            .is_none_or(|send| send["order"]["id"] != "b"),
        "{after}"
    );
}

/// TEAL-1150: a fill the position is not yet seen to hold may be left out of the count.
#[test]
fn a_stop_moves_nearer_but_never_farther_while_a_fill_is_unproven() {
    let planned = auto_price();
    let round = |at: f64, unproven: &[&str]| {
        let mut scene = view("okx", vec![own_stop("o1", at, 1.0)], vec![position(1.0)]);
        scene["unprovenFills"] = json!(unproven);
        begin(&mut maintainer(), scene, T0)
    };
    let (near, far) = (planned + 200.0, planned - 200.0);
    assert!(round(near, &["BTCUSDT"]).get("send").is_none());
    assert_eq!(round(near, &["ETHUSDT"])["send"]["kind"], "amend");
    assert_eq!(round(near, &[])["send"]["kind"], "amend");
    assert_eq!(round(far, &["BTCUSDT"])["send"]["kind"], "amend");
}

/// TEAL-1150: the position's frame beat its fill, so the live book must not count the lot twice.
#[test]
fn a_filled_entry_the_position_holds_counts_once_in_the_live_book() {
    let send = json!({
        "sendId": "cli-send:1", "clientIds": [], "account": "main", "symbol": "BTCUSDT", "side": "buy",
        "leg": "net", "price": 60_000.0, "nativeSize": 1.0, "marketFilled": true, "bracketStop": null,
    });
    let step = |state: Value, op: Value| {
        ok("reservationOp", json!({ "state": state, "op": op }))["state"].clone()
    };
    let state = step(Value::Null, json!({ "op": "reserveSend", "send": send }));
    let state = step(
        state,
        json!({ "op": "openFillJournal", "baseline": {
            "account": "main", "symbol": "BTCUSDT", "leg": "net", "position": 0.0, "at": T0,
        } }),
    );
    let state = step(
        state,
        json!({ "op": "acknowledgeSend", "id": "cli-send:1", "ack": { "venueOrderIds": ["v1"], "readAfter": T0 } }),
    );
    let ledger = step(
        state,
        json!({ "op": "recordFill", "positionBefore": 1.0, "event": {
            "account": "main", "symbol": "BTCUSDT", "leg": "net", "side": "buy", "nativeSize": 1.0,
            "price": 60_000.0, "orderId": "v1", "heardAt": T0 + 1.0,
        } }),
    );
    let mut scene = view("okx", vec![], vec![position(1.0)]);
    scene["ledger"] = ledger;
    let first = begin(&mut maintainer(), scene.clone(), T0 + 2.0);
    assert_eq!(
        first["send"]["price"].as_f64(),
        Some(auto_price()),
        "{first}"
    );
    // an out-of-date list does not prove it holds the lot: both count, and the stop comes nearer (TEAL-1180)
    scene["trades"]["BTCUSDT"]["positionsStale"] = json!(true);
    let stale = begin(&mut maintainer(), scene, T0 + 2.0);
    assert!(
        stale["send"]["price"].as_f64().unwrap() > auto_price(),
        "{stale}"
    );
}

/// TEAL-1266 (web `isHedgedTrade`, TEAL-1252): a listed hedge row, else the leg the ledger holds on the symbol, else a
/// listed one-way row, else the mode the account reports.
#[test]
fn the_leg_of_a_trade_is_read_in_one_order() {
    let row = |mode: &str, symbol: &str| {
        let mut row = position(1.0);
        row["positionMode"] = json!(mode);
        row["symbol"] = json!(symbol);
        row
    };
    let ledger = |leg: &str, symbol: &str| {
        let send = json!({
            "sendId": "s1", "clientIds": [], "account": "main", "symbol": symbol, "side": "buy", "leg": leg,
            "price": 60_000.0, "nativeSize": 0.1, "marketFilled": true,
        });
        ok(
            "reservationOp",
            json!({ "state": null, "op": { "op": "reserveSend", "send": send } }),
        )["state"]
            .clone()
    };
    let hedged = |rows: Vec<Value>, ledger: Value, reported: bool| {
        ok(
            "isHedgedTrade",
            json!({
                "positions": rows, "symbol": "BTCUSDT", "ledger": ledger, "accountHedged": reported,
            }),
        )
    };
    let none = Value::Null;
    assert_eq!(hedged(vec![], none.clone(), true), true);
    assert_eq!(hedged(vec![], none.clone(), false), false);
    assert_eq!(
        hedged(vec![row("oneway", "BTCUSDT")], none.clone(), true),
        false
    );
    assert_eq!(
        hedged(vec![row("hedged", "BTCUSDT")], none.clone(), false),
        true
    );
    // what is held outranks a one-way row and the report, never a hedge row
    let (net, long) = (ledger("net", "BTCUSDT"), ledger("long", "BTCUSDT"));
    assert_eq!(
        hedged(vec![row("oneway", "BTCUSDT")], long.clone(), false),
        true
    );
    assert_eq!(hedged(vec![], long, false), true);
    assert_eq!(hedged(vec![], net.clone(), true), false);
    assert_eq!(hedged(vec![row("hedged", "BTCUSDT")], net, false), true);
    // another symbol's row or send says nothing
    assert_eq!(hedged(vec![row("hedged", "ETHUSDT")], none, false), false);
    assert_eq!(hedged(vec![], ledger("net", "ETHUSDT"), true), true);
}

/// The order's leg is that same rule's.
#[test]
fn a_flat_hedge_accounts_order_is_held_on_its_hedge_leg() {
    let leg = |side: &str, reported: bool| {
        let mut input = admit_input(
            json!({ "symbol": "BTCUSDT", "side": side, "type": "market", "amount": 0.1 }),
            vec![],
        );
        input["trade"]["positions"] = json!([]);
        input["trade"]["accountHedged"] = json!(reported);
        let admitted: Value =
            serde_json::from_str(&maintainer().admit_order(&input.to_string()).unwrap()).unwrap();
        assert_eq!(admitted["kind"], "admitted", "{admitted}");
        admitted["ledger"]["sends"][0]["leg"].clone()
    };
    assert_eq!(leg("buy", true), "long");
    assert_eq!(leg("sell", true), "short");
    assert_eq!(leg("buy", false), "net");
}

/// The maintainer's live book reads a resting entry with the leg the gate would give it.
#[test]
fn a_flat_hedge_accounts_entry_counts_once_in_the_live_book() {
    let mut send = json!({
        "sendId": "cli-send:1", "clientIds": [], "account": "main", "symbol": "BTCUSDT", "side": "buy",
        "leg": "long", "price": 60_000.0, "nativeSize": 1.0, "marketFilled": true, "bracketStop": null,
    });
    let price = |send: &Value| {
        let step = |state: Value, op: Value| {
            ok("reservationOp", json!({ "state": state, "op": op }))["state"].clone()
        };
        let leg = send["leg"].clone();
        let state = step(Value::Null, json!({ "op": "reserveSend", "send": send }));
        let state = step(
            state,
            json!({ "op": "openFillJournal", "baseline": {
                "account": "main", "symbol": "BTCUSDT", "leg": leg, "position": 0.0, "at": T0,
            } }),
        );
        let state = step(
            state,
            json!({ "op": "acknowledgeSend", "id": "cli-send:1", "ack": { "venueOrderIds": ["v1"], "readAfter": T0 } }),
        );
        let ledger = step(
            state,
            json!({ "op": "recordFill", "positionBefore": 1.0, "event": {
                "account": "main", "symbol": "BTCUSDT", "leg": "long", "side": "buy", "nativeSize": 1.0,
                "price": 60_000.0, "orderId": "v1", "heardAt": T0 + 1.0,
            } }),
        );
        let mut held = position(1.0);
        held["positionMode"] = json!("hedged");
        let mut scene = view("okx", vec![], vec![held]);
        scene["ledger"] = ledger;
        begin(&mut maintainer(), scene, T0 + 2.0)["send"]["price"].as_f64()
    };
    assert_eq!(price(&send), Some(auto_price()));
    // on two legs neither explains the other, so the stop comes nearer: the bug this pins
    send["leg"] = json!("net");
    assert!(price(&send).unwrap() > auto_price());
}

/// The ledger the next order's gate leaves on a trade listing `held` contracts, whether it admits the order or refuses
/// it for what is still counted.
fn ledger_after_gate(ledger: &Value, send_id: &str, held: f64, stale: bool) -> Value {
    let order = json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": 0.05 });
    let (rows, stops) = if held > 0.0 {
        (vec![position(held)], vec![own_stop("own", 59_800.0, 0.0)])
    } else {
        (vec![], vec![])
    };
    let mut input = admit_input(order, stops);
    input["trade"]["positions"] = json!(rows);
    input["trade"]["positionsComplete"] = json!(true);
    input["trade"]["positionsStale"] = json!(stale);
    input["ledger"] = ledger.clone();
    input["sendId"] = json!(send_id);
    let answer: Value =
        serde_json::from_str(&maintainer().admit_order(&input.to_string()).unwrap()).unwrap();
    answer["ledger"].clone()
}

/// `send-1` answered and its whole fill heard, with no position known at the fill.
fn first_send_filled(ledger: Value) -> Value {
    assert!(counts_first_send(&ledger), "never admitted: {ledger}");
    let size = ledger["sends"][0]["nativeSize"].clone();
    let step = |state: Value, op: Value| {
        ok("reservationOp", json!({ "state": state, "op": op }))["state"].clone()
    };
    let state = step(
        ledger,
        json!({ "op": "acknowledgeSend", "id": "send-1", "ack": { "venueOrderIds": ["v1"], "readAfter": T0 } }),
    );
    step(
        state,
        json!({ "op": "recordFill", "positionBefore": null, "event": {
            "account": "main", "symbol": "BTCUSDT", "leg": "net", "side": "buy", "nativeSize": size,
            "price": 60_000.0, "orderId": "v1", "heardAt": T0 + 1.0,
        } }),
    )
}

fn counts_first_send(ledger: &Value) -> bool {
    let sends = ledger["sends"].as_array().unwrap();
    sends.iter().any(|send| send["sendId"] == "send-1")
}

/// TEAL-1180: the engine keeps `positionsComplete` through a stream gap, so only `positionsStale` says the rows are old.
#[test]
fn an_out_of_date_list_is_never_the_position_before_a_send() {
    for held in [0.02, 0.0] {
        let sent = first_send_filled(ledger_after_gate(&Value::Null, "send-1", held, true));
        // listed again, as it was before our fill: the size grew in the gap, not from our order
        let next = ledger_after_gate(&sent, "send-2", held + 0.05, false);
        assert!(counts_first_send(&next), "held {held}: {next}");
    }
}

#[test]
fn an_out_of_date_list_never_releases_a_send_and_a_current_one_does() {
    for held in [0.02, 0.0] {
        let sent = first_send_filled(ledger_after_gate(&Value::Null, "send-1", held, false));
        let next = ledger_after_gate(&sent, "send-2", held + 0.05, true);
        assert!(counts_first_send(&next), "held {held}: {next}");
        let next = ledger_after_gate(&sent, "send-2", held + 0.05, false);
        assert!(!counts_first_send(&next), "held {held}: {next}");
    }
}

fn ledger_step(state: &Value, op: Value) -> Value {
    ok("reservationOp", json!({ "state": state, "op": op }))["state"].clone()
}

fn journaled(ledger: &Value, leg: &str, side: &str, size: f64, before: f64, at: f64) -> Value {
    ledger_step(
        ledger,
        json!({ "op": "recordFill", "positionBefore": before, "event": {
            "account": "main", "symbol": "BTCUSDT", "leg": leg, "side": side, "nativeSize": size,
            "price": 60_000.0, "orderId": "other", "heardAt": at,
        } }),
    )
}

fn current_list(ledger: &Value, as_of: f64, positions: Value, held: Vec<&str>) -> Value {
    ledger_step(
        ledger,
        json!({
            "op": "currentList", "account": "main", "symbol": "BTCUSDT", "asOf": as_of,
            "positions": positions, "held": held,
        }),
    )
}

/// The opening rows of `before` that `now` no longer lists, reserved.
fn hold_unlisted(ledger: &Value, before: Vec<Value>, now: Vec<Value>, hedged: bool) -> Value {
    let held: Vec<Value> = ledger["sends"]
        .as_array()
        .map(|sends| sends.iter().map(|send| send["sendId"].clone()).collect())
        .unwrap_or_default();
    let spec = |orders: Vec<Value>| {
        let mut spec = trade(true);
        spec["exchangeName"] = json!("binance");
        spec["nativeRemaining"] = orders
            .iter()
            .map(|o| {
                (
                    o["id"].as_str().unwrap().to_string(),
                    o["remaining"].clone(),
                )
            })
            .collect::<serde_json::Map<_, _>>()
            .into();
        spec["orders"] = json!(orders);
        spec["positions"] = json!([]);
        spec["accountHedged"] = json!(hedged);
        spec
    };
    ledger_step(
        ledger,
        json!({
            "op": "holdUnlisted", "account": "main", "trade": spec(now), "before": spec(before),
            "held": held, "at": T0,
        }),
    )
}

fn sizes(ledger: &Value) -> Vec<(String, f64)> {
    let sends = ledger["sends"].as_array().unwrap().iter();
    sends
        .map(|r| {
            (
                r["leg"].as_str().unwrap().into(),
                r["nativeSize"].as_f64().unwrap(),
            )
        })
        .collect()
}

/// TEAL-1099: the size grew by our fill in the gap, but another order may have grown it.
#[test]
fn a_move_across_a_gap_settles_no_fill_heard_in_it() {
    let sent = first_send_filled(ledger_after_gate(&Value::Null, "send-1", 0.02, false));
    let gap = ledger_step(&sent, json!({ "op": "positionsGap", "account": "main" }));
    let legs = json!({ "long": 0.07, "short": 0.0, "net": 0.07 });
    // heard at T0 + 1, after the last current list
    let later = current_list(&gap, T0, legs.clone(), vec![]);
    assert!(counts_first_send(&later), "{later}");
    // heard before it: a list asked for afterwards holds it
    let earlier = current_list(&gap, T0 + 1.0, legs, vec![]);
    assert!(!counts_first_send(&earlier), "{earlier}");
    // a leg the list says nothing about settles nothing
    let unread = json!({ "long": null, "short": null, "net": null });
    assert!(counts_first_send(&current_list(
        &gap,
        T0 + 1.0,
        unread,
        vec![]
    )));
}

/// Positions asked for after a fill hold it, though they moved by another size or the other way.
#[test]
fn a_dated_read_settles_every_fill_heard_before_it() {
    let empty = json!({ "sends": [], "journals": [] });
    for (leg, side) in [
        ("net", "buy"),
        ("net", "sell"),
        ("long", "sell"),
        ("short", "sell"),
    ] {
        let bought = journaled(&empty, leg, "buy", 2.0, 1.0, T0);
        let ledger = journaled(&bought, leg, side, 1.0, 1.0, T0 + 10.0);
        let read = |as_of: f64, dated: bool| {
            let positions = json!({ "long": 0.5, "short": 0.5, "net": 0.5 });
            let op = json!({
                "op": "currentList", "account": "main", "symbol": "BTCUSDT", "asOf": as_of,
                "positions": positions, "held": [], "read": dated,
            });
            let fills = &ledger_step(&ledger, op)["journals"][0]["fills"];
            fills.as_array().map_or(0, Vec::len)
        };
        assert_eq!(read(T0 + 10.0, false), 2, "{leg} {side}: no gap to settle");
        assert_eq!(read(T0 + 5.0, true), 1, "{leg} {side}");
        assert_eq!(read(T0 + 10.0, true), 0, "{leg} {side}");
    }
}

#[test]
fn a_gap_forgets_only_its_own_accounts_baselines() {
    let ledger = journaled(
        &json!({ "sends": [], "journals": [] }),
        "net",
        "buy",
        1.0,
        0.0,
        T0,
    );
    assert_eq!(ledger["journals"][0]["baseline"], 0.0);
    let other = ledger_step(&ledger, json!({ "op": "positionsGap", "account": "other" }));
    assert_eq!(other["journals"][0]["baseline"], 0.0);
    let own = ledger_step(&ledger, json!({ "op": "positionsGap", "account": "main" }));
    assert_eq!(own["journals"][0]["baseline"], Value::Null);
}

#[test]
fn a_row_that_leaves_in_a_gap_counts_its_unfilled_part_until_its_own_leg_is_listed() {
    let empty = json!({ "sends": [], "journals": [] });
    let mut long = order("e1", "limit", "buy", 59_000.0, 0.1, false);
    long["filled"] = json!(0.04);
    long["remaining"] = json!(0.06);
    let short = order("e2", "limit", "sell", 61_000.0, 0.2, false);
    let stop = own_stop("own", 58_000.0, 0.1);
    let before = vec![long, short, stop];

    let held = hold_unlisted(&empty, before.clone(), vec![], true);
    assert_eq!(sizes(&held), [("long".into(), 0.06), ("short".into(), 0.2)]);
    let ids: Vec<&str> = held["sends"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["sendId"].as_str().unwrap())
        .collect();
    // a second look at the same rows counts nothing twice
    assert_eq!(
        sizes(&hold_unlisted(&held, before.clone(), vec![], true)).len(),
        2
    );
    let only_long = json!({ "long": 0.1, "short": null, "net": null });
    let next = current_list(&held, T0, only_long, ids.clone());
    assert_eq!(sizes(&next), [("short".into(), 0.2)]);
    let both = json!({ "long": 0.1, "short": 0.0, "net": null });
    assert!(sizes(&current_list(&held, T0, both, ids)).is_empty());

    let one_way = hold_unlisted(&empty, before, vec![], false);
    assert_eq!(sizes(&one_way), [("net".into(), 0.06), ("net".into(), 0.2)]);
}

#[test]
fn a_row_that_is_back_or_amended_speaks_for_itself() {
    let empty = json!({ "sends": [], "journals": [] });
    let mut row = order("e1", "limit", "buy", 59_000.0, 0.1, false);
    row["clientOrderId"] = json!("mine");
    let held = hold_unlisted(&empty, vec![row.clone()], vec![], false);
    assert_eq!(sizes(&held).len(), 1);
    let mut amended = row.clone();
    amended["id"] = json!("e2");
    for back in [row.clone(), amended.clone()] {
        assert!(sizes(&hold_unlisted(&held, vec![], vec![back], false)).is_empty());
    }
    // amended in the same look: never left
    assert!(sizes(&hold_unlisted(&empty, vec![row], vec![amended], false)).is_empty());
}

/// TEAL-1099: an order held through a lost connection is named only where it is the reason.
#[test]
fn an_answer_a_held_order_caused_names_it() {
    let empty = json!({ "sends": [], "journals": [] });
    let held_of = |stop: Option<f64>| {
        let mut row = order("e1", "limit", "buy", 60_000.0, 0.05, false);
        if let Some(stop) = stop {
            row["stopLoss"] = json!(stop);
        }
        hold_unlisted(&empty, vec![row], vec![], false)
    };
    let (stopped, bare) = (held_of(Some(58_000.0)), held_of(None));
    let held = json!([bare["sends"][0]["sendId"]]);
    let answer = |ledger: &Value, amount: f64, held: &Value| {
        let order =
            json!({ "symbol": "BTCUSDT", "side": "buy", "type": "market", "amount": amount });
        let mut input = admit_input(order, vec![]);
        input["trade"]["positions"] = json!([]);
        input["ledger"] = ledger.clone();
        input["held"] = held.clone();
        let answer: Value =
            serde_json::from_str(&maintainer().admit_order(&input.to_string()).unwrap()).unwrap();
        answer
    };
    let named = |answer: &Value| {
        answer
            .to_string()
            .contains("disappeared while the connection")
    };
    // no stop is known for it, so nothing can be sized: refused, naming it
    let refused = answer(&bare, 0.001, &held);
    assert_eq!(refused["kind"], "refused", "{refused}");
    assert!(named(&refused), "{refused}");
    // the same refusal where the host names no held send
    assert!(!named(&answer(&bare, 0.001, &json!([]))));
    // a cut it caused
    let cut = answer(&stopped, 10.0, &held);
    assert_eq!(cut["kind"], "admitted", "{cut}");
    assert!(cut["amount"].as_f64().unwrap() < 10.0, "{cut}");
    assert!(named(&cut), "{cut}");
    // it goes whole: nothing to explain
    let whole = answer(&stopped, 0.001, &held);
    assert_eq!(whole["amount"].as_f64(), Some(0.001), "{whole}");
    assert!(!named(&whole), "{whole}");
}

/// TEAL-1304: while it shows, an opening order of unreadable size refuses every new opening. Gone during a lost
/// connection it goes on doing so, until the list shows the position it may have filled.
#[test]
fn a_row_of_unreadable_size_that_leaves_in_a_gap_refuses_openings_until_its_leg_is_listed() {
    let empty = json!({ "sends": [], "journals": [] });
    for (remaining, holds) in [
        (json!({ "$f": "NaN" }), true),
        (json!(-1.0), true),
        (json!(0.0), false),
    ] {
        let mut row = order("e1", "limit", "buy", 60_000.0, 0.05, false);
        row["stopLoss"] = json!(58_000.0);
        row["remaining"] = remaining.clone();
        let held = hold_unlisted(&empty, vec![row.clone()], vec![], false);
        let sends = held["sends"].as_array().unwrap();
        assert_eq!(sends.len(), usize::from(holds), "{remaining}");
        let ids: Vec<&str> = sends
            .iter()
            .map(|r| r["sendId"].as_str().unwrap())
            .collect();
        let answer = |ledger: &Value, rows: Vec<Value>, reduce_only: bool| {
            let side = if reduce_only { "sell" } else { "buy" };
            let order = json!({
                "symbol": "BTCUSDT", "side": side, "type": "market", "amount": 0.001, "reduceOnly": reduce_only,
            });
            let mut input = admit_input(order, rows);
            if !reduce_only {
                input["trade"]["positions"] = json!([]);
            }
            input["ledger"] = ledger.clone();
            input["held"] = json!(ids);
            let answer: Value =
                serde_json::from_str(&maintainer().admit_order(&input.to_string()).unwrap())
                    .unwrap();
            answer
        };
        let gone = answer(&held, vec![], false);
        assert_eq!(gone["kind"] == "refused", holds, "{remaining}: {gone}");
        if !holds {
            continue;
        }
        assert!(
            gone.to_string()
                .contains("disappeared while the connection"),
            "{gone}"
        );
        let listed = answer(&empty, vec![row.clone()], false);
        assert_eq!(listed["kind"], "refused", "{listed}");
        assert_ne!(answer(&held, vec![], true)["kind"], "refused", "a close");
        // a second look, and a fill of it, leave it held; its row back speaks for itself
        assert_eq!(hold_unlisted(&held, vec![row.clone()], vec![], false), held);
        let filled = journaled(&held, "net", "buy", 0.01, 0.0, T0);
        assert_eq!(answer(&filled, vec![], false)["kind"], "refused");
        assert!(
            hold_unlisted(&held, vec![], vec![row], false)["sends"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        // a list that does not show the leg settles nothing
        let unknown = json!({ "long": null, "short": null, "net": null });
        let still = current_list(&held, T0, unknown, ids.clone());
        assert_eq!(answer(&still, vec![], false)["kind"], "refused");
        let shown = json!({ "long": 0.0, "short": 0.0, "net": 0.0 });
        let settled = current_list(&held, T0, shown, ids.clone());
        assert_eq!(answer(&settled, vec![], false)["kind"], "admitted");
    }
}

/// What Auto SL says it is waiting for, asked beside its rounds.
fn waits(m: &Maintainer, view: Value) -> Value {
    let input = json!({ "account": "main", "view": view, "now": T0 + 100.0 });
    step(m.waits(&input.to_string()).unwrap())
}

fn percent_maintainer(frozen: Value) -> Maintainer {
    let mode = json!({
        "enabled": true, "autoStopLoss": true,
        "maxLoss": { "kind": "percentOfAdjustedBalance", "value": 5 },
    });
    Maintainer::new(&json!({ "mode": mode, "frozen": frozen }).to_string()).unwrap()
}

fn unread_view(orders: Vec<Value>, positions: Vec<Value>) -> Value {
    let mut unread = view("okx", orders, positions);
    unread["trades"]["BTCUSDT"]["adjustedBalance"] = json!({ "$f": "NaN" });
    unread
}

fn long_waits(reason: &str, stop: &str) -> Value {
    json!([{ "symbol": "BTCUSDT", "side": "long", "reason": reason, "stop": stop }])
}

#[test]
fn a_position_waiting_for_an_unread_balance_is_named_until_it_is_read() {
    let mut m = percent_maintainer(json!({}));
    let unread = unread_view(vec![], vec![position(1.0)]);
    assert_eq!(
        begin(&mut m, unread.clone(), T0),
        json!({ "finished": true })
    );
    assert_eq!(waits(&m, unread), long_waits("balanceUnread", "none"));
    // a stop that rests already protects it, and Auto SL still cannot move it
    let stopped = unread_view(vec![own_stop("own", 59_800.0, 0.0)], vec![position(1.0)]);
    assert_eq!(waits(&m, stopped), long_waits("balanceUnread", "resting"));
    // the balance is read before the next round: only the stop is missing
    let read = view("okx", vec![], vec![position(1.0)]);
    assert_eq!(waits(&m, read.clone()), long_waits("placing", "none"));
    let placed = begin(&mut m, read, T0 + 200.0);
    assert_eq!(placed["send"]["kind"], "placeStop", "{placed}");
    let stopped = view(
        "okx",
        vec![own_stop("own", 59_800.0, 0.0)],
        vec![position(1.0)],
    );
    assert_eq!(waits(&m, stopped), json!([]));
}

#[test]
fn nothing_waits_where_no_balance_or_no_stop_is_needed() {
    let unread = |positions| unread_view(vec![], positions);
    assert_eq!(
        waits(&percent_maintainer(json!({})), unread(vec![])),
        json!([])
    );
    let frozen = json!({ "main": { "BTCUSDT": { "long": {
        "value": 500, "from": { "kind": "percentOfAdjustedBalance", "value": 5 },
    } } } });
    assert_eq!(
        waits(&percent_maintainer(frozen), unread(vec![position(1.0)])),
        json!([])
    );
    assert_eq!(waits(&maintainer(), unread(vec![position(1.0)])), json!([]));
    // the trader's own side, and a mode without Auto SL
    let mode = json!({
        "enabled": true, "autoStopLoss": true,
        "maxLoss": { "kind": "percentOfAdjustedBalance", "value": 5 },
    });
    let excluded = json!({ "main": { "BTCUSDT": { "long": true } } });
    let settings = json!({ "mode": mode, "excluded": excluded });
    let theirs = Maintainer::new(&settings.to_string()).unwrap();
    assert_eq!(waits(&theirs, unread(vec![position(1.0)])), json!([]));
    let off = Maintainer::new(&json!({ "mode": { "enabled": true } }).to_string()).unwrap();
    assert_eq!(waits(&off, unread(vec![position(1.0)])), json!([]));
}

#[test]
fn a_missing_price_an_out_of_date_list_and_an_unseen_stop_are_waits_too() {
    let mut m = maintainer();
    let mut unpriced = view("okx", vec![], vec![position(1.0)]);
    let trade = unpriced["trades"]["BTCUSDT"].as_object_mut().unwrap();
    for price in ["referencePrice", "bid", "ask"] {
        trade.remove(price);
    }
    unpriced["positions"][0]["entryPrice"] = json!(0);
    begin(&mut m, unpriced.clone(), T0);
    assert_eq!(waits(&m, unpriced), long_waits("dataUnread", "none"));

    let mut stale = view("okx", vec![], vec![position(1.0)]);
    stale["positionsStale"] = json!(true);
    assert_eq!(
        waits(&maintainer(), stale),
        long_waits("listOutOfDate", "none")
    );

    let mut m = maintainer();
    let bare = view("okx", vec![], vec![position(1.0)]);
    begin(&mut m, bare.clone(), T0);
    let done = json!({ "kind": "done", "ids": ["s1"] });
    let after = resolve(&mut m, done, bare.clone(), T0 + 50.0);
    assert_eq!(after, json!({ "finished": true }));
    assert_eq!(waits(&m, bare), long_waits("stopNotShown", "notSeen"));
}

#[test]
fn asking_what_waits_changes_no_round() {
    let mut asked = maintainer();
    let mut control = maintainer();
    let bare = view("okx", vec![], vec![position(1.0)]);
    waits(&asked, bare.clone());
    assert_eq!(
        begin(&mut asked, bare.clone(), T0),
        begin(&mut control, bare.clone(), T0)
    );
    // mid-run too
    waits(&asked, bare.clone());
    let done = || json!({ "kind": "done", "ids": ["s1"] });
    assert_eq!(
        resolve(&mut asked, done(), bare.clone(), T0 + 50.0),
        resolve(&mut control, done(), bare, T0 + 50.0)
    );
    assert_eq!(events(&mut asked), events(&mut control));
}

#[test]
fn an_out_of_date_order_list_proves_no_stop_there_and_none_missing() {
    let stale = |mut view: Value| {
        view["ordersStale"] = json!(true);
        view
    };
    let own = || vec![own_stop("own", 59_800.0, 0.0)];
    let long = || vec![position(1.0)];
    let percent = || percent_maintainer(json!({}));
    assert_eq!(
        waits(&percent(), stale(unread_view(own(), long()))),
        long_waits("balanceUnread", "unproven")
    );
    assert_eq!(
        waits(&percent(), stale(unread_view(vec![], long()))),
        long_waits("balanceUnread", "notSeen")
    );
    // nothing else waits: the list alone leaves the stop unproven
    assert_eq!(
        waits(&maintainer(), stale(view("okx", own(), long()))),
        long_waits("listOutOfDate", "unproven")
    );
    assert_eq!(
        waits(&maintainer(), stale(view("okx", vec![], long()))),
        long_waits("listOutOfDate", "notSeen")
    );
}

#[test]
fn a_side_not_judged_since_the_turn_on_waits_until_a_stop_rests_there() {
    let mode = json!({
        "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 },
    });
    let excluded = json!({ "main": { "BTCUSDT": { "long": "pending" } } });
    let mut m =
        Maintainer::new(&json!({ "mode": mode, "excluded": excluded }).to_string()).unwrap();
    let bare = view("okx", vec![], vec![position(1.0)]);
    assert_eq!(begin(&mut m, bare.clone(), T0), json!({ "finished": true }));
    assert_eq!(waits(&m, bare), long_waits("turnOnPending", "none"));
    let stopped = view(
        "okx",
        vec![own_stop("own", 59_800.0, 0.0)],
        vec![position(1.0)],
    );
    assert_eq!(waits(&m, stopped), json!([]));
}

#[test]
fn both_hedge_sides_wait_at_once_each_by_its_own_stop() {
    let mut long = position(1.0);
    long["positionMode"] = json!("hedged");
    let mut short = long.clone();
    short["side"] = json!("short");
    short["liquidationPrice"] = json!(90_000.0);
    let unread = unread_view(vec![own_stop("own", 59_800.0, 0.0)], vec![long, short]);
    assert_eq!(
        waits(&percent_maintainer(json!({})), unread),
        json!([
            { "symbol": "BTCUSDT", "side": "long", "reason": "balanceUnread", "stop": "resting" },
            { "symbol": "BTCUSDT", "side": "short", "reason": "balanceUnread", "stop": "none" },
        ])
    );
}

fn stale(mut view: Value, list: &str) -> Value {
    view[list] = json!(true);
    view
}

#[test]
fn an_out_of_date_list_is_what_a_side_with_an_open_window_waits_for() {
    let bare = || view("okx", vec![], vec![position(1.0)]);
    let mut unpriced = bare();
    let trade = unpriced["trades"]["BTCUSDT"].as_object_mut().unwrap();
    for price in ["referencePrice", "bid", "ask"] {
        trade.remove(price);
    }
    unpriced["positions"][0]["entryPrice"] = json!(0);
    // the windows a pass leaves for want of a balance and of a price
    let mut balance = percent_maintainer(json!({}));
    begin(&mut balance, unread_view(vec![], vec![position(1.0)]), T0);
    assert_eq!(waits(&balance, bare()), long_waits("placing", "none"));
    let mut price = maintainer();
    begin(&mut price, unpriced.clone(), T0);
    assert_eq!(waits(&price, unpriced), long_waits("dataUnread", "none"));
    for m in [&balance, &price] {
        assert_eq!(
            waits(m, stale(bare(), "ordersStale")),
            long_waits("listOutOfDate", "notSeen")
        );
        assert_eq!(
            waits(m, stale(bare(), "positionsStale")),
            long_waits("listOutOfDate", "none")
        );
    }
}

#[test]
fn a_sent_stop_is_said_to_be_sent_while_its_outcome_is_open() {
    let bare = || view("okx", vec![], vec![position(1.0)]);
    let at = |m: &Maintainer, view: Value, now: f64| {
        let input = json!({ "account": "main", "view": view, "now": now });
        step(m.waits(&input.to_string()).unwrap())
    };
    let sent = long_waits("stopNotShown", "notSeen");
    let answers = [
        json!({ "kind": "done", "ids": ["s1"] }),
        json!({ "kind": "failed", "message": "timeout", "mayHaveTakenEffect": true }),
    ];
    for answer in answers {
        let mut m = maintainer();
        assert_eq!(
            begin(&mut m, bare(), T0)["send"]["kind"],
            "placeStop",
            "the stop goes out"
        );
        // with the venue, then answered: whichever list is out of date
        for answered in [false, true] {
            if answered {
                resolve(&mut m, answer.clone(), bare(), T0 + 50.0);
            }
            for scene in [
                bare(),
                stale(bare(), "positionsStale"),
                stale(bare(), "ordersStale"),
                stale(unread_view(vec![], vec![position(1.0)]), "positionsStale"),
            ] {
                assert_eq!(at(&m, scene, T0 + 100.0), sent);
            }
        }
        // past the bound the trader is asked for a stop again: this one may never have landed
        for (list, stop) in [("positionsStale", "none"), ("ordersStale", "notSeen")] {
            assert_eq!(at(&m, stale(bare(), list), T0 + 29_000.0), sent);
            assert_eq!(
                at(&m, stale(bare(), list), T0 + 40_000.0),
                long_waits("listOutOfDate", stop)
            );
        }
        let shown = view(
            "okx",
            vec![own_stop("s1", 59_500.0, 0.0)],
            vec![position(1.0)],
        );
        assert_eq!(at(&m, shown, T0 + 100.0), json!([]));
    }
}

#[test]
fn a_kept_wait_keeps_its_stop_only_where_a_current_list_shows_it() {
    let kept = |m: &Maintainer, view: Value, reason: &str, stop: &str| {
        let kept = long_waits(reason, stop);
        let input = json!({ "account": "main", "view": view, "now": T0 + 100.0, "kept": kept });
        step(m.waits(&input.to_string()).unwrap())
    };
    let m = maintainer();
    let unlisted = |orders| view("okx", orders, vec![]);
    let own = || vec![own_stop("own", 59_800.0, 0.0)];
    for (scene, before, after) in [
        (unlisted(own()), "resting", "resting"),
        (unlisted(own()), "unproven", "resting"),
        (stale(unlisted(own()), "ordersStale"), "resting", "unproven"),
        (
            stale(unlisted(vec![]), "ordersStale"),
            "resting",
            "unproven",
        ),
        (unlisted(vec![]), "resting", "unproven"),
        (unlisted(vec![]), "none", "none"),
        (stale(unlisted(vec![]), "ordersStale"), "none", "notSeen"),
    ] {
        assert_eq!(
            kept(&m, scene, "balanceUnread", before),
            long_waits("balanceUnread", after)
        );
    }
    // a sent stop's outcome is no longer open here
    assert_eq!(
        kept(&m, unlisted(vec![]), "stopNotShown", "notSeen"),
        long_waits("listOutOfDate", "notSeen")
    );
    let mut m = maintainer();
    begin(&mut m, view("okx", vec![], vec![position(1.0)]), T0);
    assert_eq!(
        kept(&m, unlisted(vec![]), "placing", "none"),
        long_waits("stopNotShown", "notSeen")
    );
    // a shown position is judged as it is, and a side given to the trader waits no more
    let shown = view("okx", own(), vec![position(1.0)]);
    assert_eq!(
        kept(&maintainer(), shown, "balanceUnread", "none"),
        json!([])
    );
    let settings = json!({
        "mode": { "enabled": true, "autoStopLoss": true, "maxLoss": { "kind": "amount", "value": 500 } },
        "excluded": { "main": { "BTCUSDT": { "long": true } } },
    });
    let theirs = Maintainer::new(&settings.to_string()).unwrap();
    assert_eq!(
        kept(&theirs, unlisted(vec![]), "placing", "none"),
        json!([])
    );
}

#[test]
fn a_wait_ends_on_a_resting_stop_only_once_the_positions_are_current() {
    let mut m = maintainer();
    begin(&mut m, view("okx", vec![], vec![position(1.0)]), T0);
    let shown = view(
        "okx",
        vec![own_stop("own", 59_800.0, 0.0)],
        vec![position(1.0)],
    );
    assert_eq!(
        waits(&m, stale(shown.clone(), "positionsStale")),
        long_waits("listOutOfDate", "resting")
    );
    assert_eq!(waits(&m, shown), json!([]));
}

/// A whole firing through the spike engine's one entry, as a page drives it (TEAL-750).
#[test]
fn a_spike_rule_fires_over_json_and_names_what_a_closing_page_leaves() {
    let setup = json!({"host": "web-1", "account": "Main", "accountKey": "key"}).to_string();
    let mut host = super::spike::SpikeHost::new(&setup).unwrap();
    let view = json!({
        "venue": "binance",
        "markets": [serde_json::to_value(crate::spike::plan::fixtures::market("BTCUSDT", 0.001, 0.1, None)).unwrap()],
        "autoStopLabels": ["Main"],
    });
    let mut call = |now: f64, call: Value| -> Value {
        let input = json!({"now": now, "view": view, "call": call}).to_string();
        serde_json::from_str(&host.call(&input).unwrap()).unwrap()
    };
    let rule = json!({
        "id": "r1", "account": "Main", "accountKey": "key", "symbol": "BTCUSDT",
        "armed": true, "armedAt": T0, "updatedAt": T0,
        "trigger": {"windowMs": 60_000, "threshold": {"kind": "absolute", "value": 300}, "direction": "either"},
        "repeat": {"mode": "once"},
        "actions": [{"kind": "open", "side": "buy", "size": 0.5, "execution": {"style": "limit"}}],
    });
    call(
        0.0,
        json!({"op": "setSettingsCurrent", "current": true, "revision": 7}),
    );
    call(
        0.0,
        json!({"op": "setStanding", "standing": "holder", "takeover": false}),
    );
    let idle = call(
        0.0,
        json!({"op": "configure", "rules": [rule], "firings": {}}),
    );
    assert_eq!(idle["watchedSymbols"], json!(["BTCUSDT"]));
    assert_eq!(
        (&idle["steps"], &idle["unfinished"]),
        (&json!([]), &json!([]))
    );
    call(
        0.0,
        json!({"op": "observe", "symbol": "BTCUSDT", "last": 42_400.0}),
    );
    let fired = call(
        1_000.0,
        json!({"op": "observe", "symbol": "BTCUSDT", "last": 42_000.0}),
    );
    assert_eq!(fired["steps"][0]["step"], "record");
    assert_eq!(fired["steps"][0]["criticalRevision"], 7);
    assert_eq!(fired["unfinished"][0]["claimed"], false);
    let firing = fired["steps"][0]["id"].clone();
    let sent = call(
        1_000.0,
        json!({"op": "recordResult", "firing": firing, "result": "landed"}),
    );
    let send = sent["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["step"] == "send")
        .unwrap()
        .clone();
    assert_eq!(send["action"]["execution"]["style"], "limit");
    assert_eq!(
        sent["unfinished"][0]["message"]["key"],
        "trade.spike-trigger-page-closed"
    );
    let resting = call(
        1_000.0,
        json!({"op": "resolve", "id": send["id"], "result":
        {"kind": "placed", "orderIds": ["o1"], "sent": 0.5}}),
    );
    assert_eq!(resting["nextWake"], 61_000.0);
    assert_eq!(resting["unfinished"][0]["message"], Value::Null);
    assert_eq!(
        resting["unfinished"][0]["resting"][0]["orderIds"],
        json!(["o1"])
    );
    let due = call(61_000.0, json!({"op": "tick"}));
    assert_eq!(due["steps"][0]["target"]["orderIds"], json!(["o1"]));
    let kept = call(
        61_000.0,
        json!({"op": "resolve", "id": send["id"], "result":
        {"kind": "kept", "filled": 0.2}}),
    );
    assert_eq!(kept["steps"][0]["kind"], "kept");
    assert_eq!(
        kept["unfinished"][0]["resting"][0]["orderIds"],
        json!(["o1"])
    );
}

#[test]
fn the_spike_host_refuses_what_it_does_not_know() {
    let setup = json!({"host": "h", "account": "Main"});
    let mut host = super::spike::SpikeHost::new(&setup.to_string()).unwrap();
    let mut misspelt = setup;
    misspelt["accountkey"] = json!("key");
    assert!(super::spike::SpikeHost::new(&misspelt.to_string()).is_err());

    let input = |call: Value| json!({"now": 0, "view": {"venue": "x"}, "call": call});
    let kept = json!({"op": "resolve", "id": 1, "result": {"kind": "kept", "filled": 0.1}});
    let firings =
        json!({"op": "configure", "rules": [], "firings": {"r": [{"id": "f", "armedAt": 1}]}});
    let observe = json!({"op": "observe", "symbol": "A", "last": null});
    for (call, path) in [
        (json!({"op": "tick"}), ""),
        (json!({"op": "tick"}), "/view"),
        (json!({"op": "tick"}), "/call"),
        (json!({"op": "onAccount"}), "/call"),
        (observe.clone(), "/call"),
        (kept, "/call/result"),
        (firings, "/call/firings/r/0"),
    ] {
        let mut input = input(call);
        host.call(&input.to_string()).unwrap();
        input.pointer_mut(path).unwrap()["lockedLegs"] = json!([]);
        let error = host.call(&input.to_string()).unwrap_err();
        assert!(
            error.contains("unknown field `lockedLegs`"),
            "{path}: {error}"
        );
    }
    let mut leg = input(json!({"op": "tick"}));
    leg["view"]["locked"] = json!([{"symbol": "A", "side": "long"}]);
    host.call(&leg.to_string()).unwrap();
    leg["view"]["locked"][0]["leg"] = json!("long");
    assert!(host.call(&leg.to_string()).is_err());

    let mut missing = observe;
    missing.as_object_mut().unwrap().remove("last");
    let error = host.call(&input(missing).to_string()).unwrap_err();
    assert!(error.contains("missing field `last`"), "{error}");
    assert!(
        host.call(&input(json!({"op": "nope"})).to_string())
            .is_err()
    );
}

#[test]
fn a_replacement_tells_the_host_which_stop_it_replaces() {
    let sent = |replaces: Option<&str>| {
        let action = crate::host::maintainer::Action::PlaceStop {
            symbol: "BTC-CDE".into(),
            side: crate::types::OrderSide::Sell,
            price: 59_000.0,
            amount: 1.0,
            replaces: replaces.map(str::to_owned),
        };
        super::maintainer::action_wire(&action, "coinbase").to_json()
    };
    assert_eq!(sent(Some("old"))["replacesOrderId"], "old");
    assert!(sent(None).get("replacesOrderId").is_none());
}

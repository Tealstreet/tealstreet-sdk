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
        json!({ "hedged": false, "legs": { "long": 1.0, "short": 0.0, "net": 1.0 } })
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
    let m = maintainer();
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
        at("BTCUSDT", "cancel").unwrap(),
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

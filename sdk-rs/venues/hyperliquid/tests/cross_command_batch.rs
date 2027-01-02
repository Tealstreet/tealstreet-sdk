//! Separate placement commands queued behind a write share the next signed
//! `order` action; each command still settles only its own rows (AGT-145).
mod support;

use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, CommandId, Engine, Event, HttpRequest, Notice, Response};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use support::{prepared_now, ready, ready_custom};

/// One signed round trip in the simulation, above the 334 ms pacing gap.
const ROUND_TRIP_MS: f64 = 400.;
const FIRST: CommandId = 100;

fn limit(symbol: &str, side: &str, price: f64) -> PlaceOrderOpts {
    serde_json::from_value(json!({
        "symbol": symbol, "type": "limit", "side": side, "amount": 1, "price": price
    }))
    .expect("fixture order")
}

/// The AGT-125 burst shape: far-from-market limits, alternating markets.
fn tap(index: usize) -> PlaceOrderOpts {
    if index.is_multiple_of(2) {
        limit("BTC-PERP", "buy", 50. + index as f64)
    } else {
        limit("ETH-PERP", "sell", 400. + index as f64)
    }
}

#[derive(Debug)]
enum Terminal {
    Done(Vec<String>),
    Failed(Value),
}

#[derive(Default)]
struct Trace {
    /// Each `/exchange` action and the time it was released.
    writes: Vec<(f64, Value)>,
    terminals: BTreeMap<CommandId, (f64, Terminal)>,
    receipts: BTreeMap<CommandId, Vec<String>>,
    events: Vec<safe_cex_engine::log::LogEvent>,
}

impl Trace {
    fn done(&self, command: CommandId) -> &[String] {
        match &self.terminals[&command].1 {
            Terminal::Done(ids) => ids,
            other => panic!("{command}: {other:?}"),
        }
    }

    fn failed(&self, command: CommandId) -> &Value {
        match &self.terminals[&command].1 {
            Terminal::Failed(error) => error,
            other => panic!("{command}: {other:?}"),
        }
    }

    fn sizes(&self) -> Vec<usize> {
        self.writes
            .iter()
            .map(|(_, action)| action["orders"].as_array().map_or(0, Vec::len))
            .collect()
    }

    fn unknown_events(&self, command: CommandId) -> usize {
        self.events
            .iter()
            .filter(|event| {
                event.code == "order.outcome_unknown"
                    && event.fields.iter().any(|(key, value)| {
                        *key == "command" && value.as_str() == Some(&format!("command.{command}"))
                    })
            })
            .count()
    }
}

/// Sends one PlaceOrders command per entry, 1 ms apart, then answers each
/// write `ROUND_TRIP_MS` after its release with `answer(write index, action)`
/// (`None` loses the reply). Time only advances to the next reply.
fn burst(
    commands: Vec<Vec<PlaceOrderOpts>>,
    mut answer: impl FnMut(usize, &Value) -> Option<String>,
) -> Trace {
    let (engine, _) = ready("disabled");
    let answer = |index, action: &Value| answer(index, action).map(|body| (200, body));
    burst_on(engine, commands, |_| None, answer)
}

/// `burst` on this engine, where a command may have its own wait and an answer its own status.
fn burst_on(
    mut engine: Engine<Hyperliquid>,
    commands: Vec<Vec<PlaceOrderOpts>>,
    wait: impl Fn(usize) -> Option<u32>,
    mut answer: impl FnMut(usize, &Value) -> Option<(u16, String)>,
) -> Trace {
    let count = commands.len();
    let start = 2000.;
    let mut trace = Trace::default();
    let mut inflight: Vec<(f64, HttpRequest, Value)> = Vec::new();
    for (index, orders) in commands.into_iter().enumerate() {
        let command = Command::PlaceOrders {
            command: FIRST + index as CommandId,
            orders,
        };
        engine
            .handle_command(start + index as f64, command, wait(index))
            .unwrap();
        collect(&mut engine, &mut trace, &mut inflight);
    }
    while trace.terminals.len() < count {
        inflight.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert!(
            !inflight.is_empty(),
            "stalled: {:?}",
            trace.terminals.keys()
        );
        let (due, request, action) = inflight.remove(0);
        let index = trace
            .writes
            .iter()
            .position(|(_, written)| *written == action)
            .expect("written");
        match answer(index, &action) {
            Some((status, body)) => engine.handle(
                due,
                Event::HttpResponse {
                    request: request.id,
                    response: Response {
                        status,
                        headers: "",
                        body: &body,
                    },
                },
            ),
            None => engine.handle(
                due,
                Event::HttpFailed {
                    request: request.id,
                    error: "transport reply lost",
                },
            ),
        }
        collect(&mut engine, &mut trace, &mut inflight);
    }
    trace
}

fn collect(
    engine: &mut Engine<Hyperliquid>,
    trace: &mut Trace,
    inflight: &mut Vec<(f64, HttpRequest, Value)>,
) {
    let now = safe_cex_engine::test_support::dispatch_now(engine);
    for action in prepared_now(engine) {
        match action {
            Action::Http(request) if request.url.ends_with("/exchange") => {
                let body: Value =
                    serde_json::from_str(request.body.as_deref().expect("body")).expect("payload");
                trace.writes.push((now, body["action"].clone()));
                inflight.push((now + ROUND_TRIP_MS, request, body["action"].clone()));
            }
            Action::Notice(Notice::CommandDone { command, result }) => {
                let ids = serde_json::from_str(&result).expect("ids");
                assert!(
                    trace
                        .terminals
                        .insert(command, (now, Terminal::Done(ids)))
                        .is_none()
                );
            }
            Action::Notice(Notice::CommandFailed { command, error }) => {
                let error = serde_json::to_value(error).expect("error JSON");
                assert!(
                    trace
                        .terminals
                        .insert(command, (now, Terminal::Failed(error)))
                        .is_none()
                );
            }
            Action::Notice(Notice::CommandProgress { command, receipts }) => trace
                .receipts
                .entry(command)
                .or_default()
                .extend(receipts.into_iter().map(|receipt| receipt.identity)),
            Action::Notice(Notice::Event(event)) => trace.events.push(event),
            _ => {}
        }
    }
}

fn statuses(rows: Vec<Value>) -> Option<String> {
    Some(json!({"status":"ok","response":{"type":"order","data":{"statuses":rows}}}).to_string())
}

/// Every row rests, numbered `100 * (write + 1) + row`.
fn rest_all(index: usize, action: &Value) -> Option<String> {
    let count = action["orders"].as_array().expect("orders").len();
    statuses(
        (0..count)
            .map(|row| json!({"resting":{"oid": 100 * (index + 1) + row}}))
            .collect(),
    )
}

fn taps(count: usize) -> Vec<Vec<PlaceOrderOpts>> {
    (0..count).map(|index| vec![tap(index)]).collect()
}

#[test]
fn a_lone_order_is_sent_at_once_and_alone() {
    let trace = burst(taps(1), rest_all);
    assert_eq!(trace.sizes(), [1]);
    assert_eq!(
        trace.writes[0].0, 2000.,
        "released in the command's own turn"
    );
    assert_eq!(trace.writes[0].1["grouping"], "na");
    assert_eq!(trace.done(FIRST), ["100"]);
    assert_eq!(trace.terminals[&FIRST].0, 2000. + ROUND_TRIP_MS);
}

#[test]
fn separate_commands_queued_behind_a_write_share_the_next_order_action() {
    let commands = taps(25);
    let trace = burst(commands.clone(), rest_all);
    // The first goes at once; the 24 that queued behind it share one action.
    assert_eq!(trace.sizes(), [1, 24]);
    let wires = trace.writes[1].1["orders"].as_array().expect("orders");
    for (wire, orders) in wires.iter().zip(&commands[1..]) {
        let order = &orders[0];
        assert_eq!(wire["a"], if order.symbol == "BTC-PERP" { 0 } else { 1 });
        let price: f64 = wire["p"].as_str().expect("price").parse().unwrap();
        assert_eq!(price, order.price.unwrap(), "rows keep command order");
    }
    assert_eq!(trace.done(FIRST), ["100"]);
    for row in 0..24 {
        let command = FIRST + 1 + row as CommandId;
        assert_eq!(trace.done(command), [(200 + row).to_string()], "{command}");
    }
    // Each command learns only its own order's identity.
    for (index, (_, action)) in trace.writes.iter().enumerate() {
        for (row, wire) in action["orders"].as_array().unwrap().iter().enumerate() {
            let command = if index == 0 {
                FIRST
            } else {
                FIRST + 1 + row as CommandId
            };
            assert_eq!(trace.receipts[&command], [wire["c"].as_str().unwrap()]);
        }
    }
}

#[test]
fn burst_throughput_two_round_trips_instead_of_twenty_five() {
    let trace = burst(taps(25), rest_all);
    let last = trace
        .terminals
        .values()
        .map(|(at, _)| *at)
        .fold(0., f64::max);
    let first = trace.terminals[&FIRST].0;
    println!(
        "AGT-145 burst: 25 commands, {} signed writes, first result +{} ms, last result +{} ms \
         (round trip {ROUND_TRIP_MS} ms)",
        trace.writes.len(),
        first - 2000.,
        last - 2000.
    );
    assert_eq!(trace.writes.len(), 2);
    assert!(last - 2000. <= 2. * ROUND_TRIP_MS + 25., "{last}");
}

#[test]
fn one_refused_row_fails_only_its_own_command() {
    let trace = burst(taps(4), |index, action| {
        if index == 0 {
            return rest_all(index, action);
        }
        statuses(vec![
            json!({"resting":{"oid":201}}),
            json!({"error":"Insufficient margin to place order. asset=1"}),
            json!({"filled":{"totalSz":"1","avgPx":"52","oid":203}}),
        ])
    });
    assert_eq!(trace.sizes(), [1, 3], "no resend of any row");
    assert_eq!(trace.done(FIRST + 1), ["201"]);
    assert_eq!(trace.done(FIRST + 3), ["203"]);
    let error = trace.failed(FIRST + 2);
    assert_eq!(error["outcome"], "rejected");
    assert!(error.get("partial").is_none(), "{error}");
    let elements = error["elements"].as_array().expect("own rows");
    assert_eq!(elements.len(), 1);
    assert_eq!(elements[0]["index"], 0);
    assert_eq!(elements[0]["status"], "notSent");
    assert_eq!(elements[0]["error"]["outcome"], "rejected");
    assert_eq!(trace.unknown_events(FIRST + 2), 0);
}

// TEAL-209: a post-only refusal keeps its words and its POST_ONLY_REFUSED ending
// on its own command, and its siblings are placed.
#[test]
fn a_post_only_refusal_in_a_shared_action_ends_with_the_post_only_reason() {
    const ROW: &str = "Post only order would have immediately matched, bbo was 51.0@52.0. asset=0";
    let expected = format!("{ROW}: {}", safe_cex_engine::error::POST_ONLY_REFUSED);
    let trace = burst(taps(3), |index, action| {
        if index == 0 {
            return rest_all(index, action);
        }
        statuses(vec![json!({"error": ROW}), json!({"resting":{"oid":202}})])
    });
    assert_eq!(trace.sizes(), [1, 2]);
    let error = trace.failed(FIRST + 1);
    assert_eq!(error["message"], expected, "{error}");
    assert_eq!(error["outcome"], "rejected", "{error}");
    assert_eq!(error["elements"][0]["error"]["message"], expected);
    assert_eq!(trace.done(FIRST + 2), ["202"]);
}

#[test]
fn an_unproven_row_is_unknown_only_for_its_own_command() {
    for text in [
        json!("waitingForFill"),
        json!({"error":"New undocumented failure"}),
    ] {
        let trace = burst(taps(4), |index, action| {
            if index == 0 {
                return rest_all(index, action);
            }
            statuses(vec![
                json!({"resting":{"oid":201}}),
                text.clone(),
                json!({"resting":{"oid":203}}),
            ])
        });
        assert_eq!(trace.sizes(), [1, 3], "{text}: never resent");
        assert_eq!(trace.done(FIRST + 1), ["201"], "{text}");
        assert_eq!(trace.done(FIRST + 3), ["203"], "{text}");
        let error = trace.failed(FIRST + 2);
        assert_eq!(error["outcome"], "unknown", "{text}");
        assert_eq!(error["elements"][0]["status"], "unknown", "{text}");
        assert_eq!(trace.unknown_events(FIRST + 2), 1, "{text}");
        assert_eq!(trace.unknown_events(FIRST + 1), 0, "{text}");
    }
}

#[test]
fn a_lost_batch_reply_is_unknown_for_every_batched_command_and_never_resent() {
    let trace = burst(taps(5), |index, action| {
        (index == 0).then(|| rest_all(index, action)).flatten()
    });
    assert_eq!(trace.sizes(), [1, 4]);
    assert_eq!(trace.done(FIRST), ["100"]);
    for command in FIRST + 1..FIRST + 5 {
        let error = trace.failed(command);
        assert_eq!(error["outcome"], "unknown", "{command}");
        assert_ne!(error["outcome"], "notSent", "{command}");
        assert_eq!(trace.unknown_events(command), 1, "{command}");
    }
}

#[test]
fn a_short_batch_reply_proves_nothing_for_any_command() {
    let trace = burst(taps(3), |index, action| {
        if index == 0 {
            return rest_all(index, action);
        }
        statuses(vec![json!({"error":"Insufficient margin to place order."})])
    });
    assert_eq!(trace.sizes(), [1, 2]);
    for command in [FIRST + 1, FIRST + 2] {
        assert_eq!(trace.failed(command)["outcome"], "unknown", "{command}");
    }
}

#[test]
fn only_plain_placements_on_the_same_dex_join_and_queue_order_holds() {
    let mut stop: PlaceOrderOpts = serde_json::from_value(json!({
        "symbol":"BTC-PERP","type":"stop_market","side":"sell","amount":1,"price":40,
        "reduceOnly":true
    }))
    .unwrap();
    stop.client_order_id = None;
    let mut bracketed = limit("BTC-PERP", "buy", 60.);
    bracketed.amount = 1.;
    bracketed.stop_loss = Some(40.);
    let commands = vec![
        vec![tap(0)],
        vec![tap(1)],
        vec![tap(2)],
        vec![stop],
        vec![tap(3)],
        vec![bracketed],
        vec![tap(4)],
    ];
    let trace = burst(commands, |index, action| {
        let count = action["orders"].as_array().unwrap().len();
        statuses(
            (0..count)
                .map(|row| {
                    if action["grouping"] == "normalTpsl" && row > 0 {
                        json!("waitingForFill")
                    } else {
                        json!({"resting":{"oid": 100 * (index + 1) + row}})
                    }
                })
                .collect(),
        )
    });
    let shapes: Vec<_> = trace
        .writes
        .iter()
        .map(|(_, action)| {
            (
                action["grouping"].as_str().unwrap().to_owned(),
                action["orders"].as_array().unwrap().len(),
            )
        })
        .collect();
    assert_eq!(
        shapes,
        [
            ("na".into(), 1),
            ("na".into(), 2),
            ("na".into(), 1),
            ("na".into(), 1),
            ("normalTpsl".into(), 2),
            ("na".into(), 1),
        ]
    );
    assert!(trace.writes[2].1["orders"][0]["t"]["trigger"].is_object());
    assert!(
        trace
            .terminals
            .values()
            .all(|(_, t)| matches!(t, Terminal::Done(_)))
    );
}

#[test]
fn a_shared_action_holds_at_most_forty_orders() {
    let trace = burst(taps(45), rest_all);
    assert_eq!(trace.sizes(), [1, 40, 4]);
    assert_eq!(trace.done(FIRST + 41), ["300"]);
    assert_eq!(trace.done(FIRST + 44), ["303"]);
}

#[test]
fn a_multi_order_command_keeps_all_its_rows_together() {
    let commands = vec![vec![tap(0)], vec![tap(1), tap(2), tap(3)], vec![tap(4)]];
    let trace = burst(commands, |index, action| {
        if index == 0 {
            return rest_all(index, action);
        }
        statuses(vec![
            json!({"resting":{"oid":201}}),
            json!({"error":"Order has invalid price."}),
            json!({"resting":{"oid":203}}),
            json!({"resting":{"oid":204}}),
        ])
    });
    assert_eq!(trace.sizes(), [1, 4]);
    // Its own placed and refused rows: partial, never unsent.
    let error = trace.failed(FIRST + 1);
    assert_eq!(error["outcome"], "unknown");
    assert_eq!(error["partial"]["orderIds"], json!(["201", "203"]));
    assert_eq!(error["elements"].as_array().unwrap().len(), 3);
    assert_eq!(trace.done(FIRST + 2), ["204"]);
}

fn order(value: Value) -> Vec<PlaceOrderOpts> {
    vec![serde_json::from_value(value).expect("fixture order")]
}

/// A reduce-only stop of its own size, each at another price.
fn stop(symbol: &str, index: usize) -> Vec<PlaceOrderOpts> {
    order(json!({
        "symbol": symbol, "type": "stop_market", "side": "sell", "amount": 1,
        "price": 40. + index as f64 / 10., "reduceOnly": true,
        "clientOrderId": format!("0x{:032x}", index + 1)
    }))
}

fn stops(count: usize) -> Vec<Vec<PlaceOrderOpts>> {
    (0..count).map(|index| stop("BTC-PERP", index)).collect()
}

/// Fifty stops of one coin took a write each, 334 ms or more apart: 16 s to the last one.
/// The first still leaves at once, and none waits for another to fill up an action.
#[test]
fn waiting_stops_of_one_coin_share_an_action() {
    let trace = burst(stops(50), rest_all);
    assert_eq!(trace.sizes(), [1, 40, 9]);
    assert_eq!(trace.writes[0].0, 2000.);
    assert!(trace.writes[2].0 - 2000. <= 2. * ROUND_TRIP_MS + 50.);
    let mut sent = 0;
    for (index, (_, action)) in trace.writes.iter().enumerate() {
        assert_eq!(action["grouping"], "na");
        for (row, wire) in action["orders"].as_array().unwrap().iter().enumerate() {
            let command = FIRST + sent as CommandId;
            sent += 1;
            assert_eq!(wire["c"], format!("0x{sent:032x}"), "in the order asked");
            assert_eq!(wire["r"], true);
            assert_eq!(wire["t"]["trigger"]["tpsl"], "sl");
            assert_eq!(trace.done(command), [(100 * (index + 1) + row).to_string()]);
        }
    }
    assert_eq!(sent, 50);
}

/// The expiry is per action, so the stops beside a grid's would expire with it. It goes alone, and
/// the others still share, also past it. Nor does it take any along when it is the first to go.
#[test]
fn a_stop_that_expires_goes_alone_and_the_others_still_share() {
    use safe_cex_engine::client_order_id::{grid_id, set_expiry};
    let trace = |at: usize| {
        let id = grid_id(7, 1_000 + at as u32);
        set_expiry(&id, 12_000);
        let mut expiring = stop("ETH-PERP", 9);
        expiring[0].client_order_id = Some(id.clone());
        let mut commands = stops(5);
        commands.insert(at, expiring);
        let trace = burst(commands, rest_all);
        for (_, action) in &trace.writes {
            let rows = action["orders"].as_array().unwrap();
            let own = rows.iter().any(|row| row["c"] == id.as_str());
            assert!(!own || rows.len() == 1, "{action}");
        }
        for command in FIRST..FIRST + 6 {
            assert_eq!(trace.done(command).len(), 1, "every stop rests");
        }
        trace.sizes()
    };
    let mut behind = trace(2);
    behind.sort_unstable();
    assert_eq!(behind, [1, 1, 4]);
    assert_eq!(trace(0), [1, 5]);
}

#[test]
fn one_refused_stop_fails_only_its_own_command() {
    let trace = burst(stops(4), |index, action| {
        if index == 0 {
            return rest_all(index, action);
        }
        statuses(vec![
            json!({"resting":{"oid":201}}),
            json!({"error":"Order has invalid price. asset=0"}),
            json!({"resting":{"oid":203}}),
        ])
    });
    assert_eq!(trace.sizes(), [1, 3], "no stop is sent again");
    assert_eq!(trace.done(FIRST + 1), ["201"]);
    assert_eq!(trace.done(FIRST + 3), ["203"]);
    let error = trace.failed(FIRST + 2);
    assert_eq!(error["outcome"], "rejected");
    assert_eq!(error["elements"].as_array().expect("own row").len(), 1);
}

/// No answer, one answer for all, or an answer without an order ID: each stop it says nothing
/// about is unknown under its own client ID, and none is sent again.
#[test]
fn stops_without_an_answer_of_their_own_are_unknown_and_never_resent() {
    for rows in [
        None,
        Some(vec![json!({"error":"Order has invalid price. asset=0"})]),
        Some(vec![json!("waitingForTrigger"); 3]),
    ] {
        let trace = burst(stops(4), |index, action| match index {
            0 => rest_all(index, action),
            _ => rows.clone().and_then(statuses),
        });
        assert_eq!(trace.sizes(), [1, 3], "{rows:?}");
        for index in 1..4 {
            let command = FIRST + index;
            assert_eq!(trace.failed(command)["outcome"], "unknown", "{rows:?}");
            assert_eq!(trace.receipts[&command], [format!("0x{:032x}", index + 1)]);
        }
    }
}

/// Stops of several coins share one action. Everything else stays out of it, as before.
#[test]
fn only_reduce_only_stops_of_their_own_size_share_with_a_stop() {
    let other = |kind: &str, amount: f64, reduces: bool| {
        order(json!({
            "symbol": "BTC-PERP", "type": kind, "side": "sell", "amount": amount,
            "price": if kind == "take_profit_market" { 130. } else { 45. }, "reduceOnly": reduces
        }))
    };
    let shapes = |between: Vec<PlaceOrderOpts>| {
        let commands = vec![
            stop("BTC-PERP", 0),
            stop("BTC-PERP", 1),
            stop("ETH-PERP", 2),
            between,
            stop("BTC-PERP", 3),
            stop("BTC-PERP", 4),
        ];
        let trace = burst(commands, rest_all);
        assert!(trace.writes.iter().all(|(_, action)| {
            let rows = action["orders"].as_array().unwrap();
            let stop = |row: &Value| row["t"]["trigger"]["tpsl"] == "sl" && row["r"] == true;
            rows.len() == 1 || rows.iter().all(stop)
        }));
        trace.sizes()
    };
    assert_eq!(shapes(stop("ETH-PERP", 9)), [1, 5]);
    for alone in [
        other("stop_market", 0., true),
        other("stop_market", 1., false),
        other("take_profit_market", 1., true),
        vec![tap(0)],
    ] {
        assert_eq!(shapes(alone.clone()), [1, 2, 1, 2], "{alone:?}");
    }
    // Stops already leave before another coin's order, so they share past it too.
    let mut commands = stops(5);
    commands.insert(1, vec![tap(1)]);
    let trace = burst(commands, rest_all);
    assert_eq!(trace.sizes(), [1, 4, 1]);
    assert_eq!(trace.done(FIRST + 1), ["300"]);
    assert_eq!(trace.done(FIRST + 5), ["203"]);
}

#[test]
fn the_stops_of_one_command_share_an_action() {
    let trace = burst(vec![stops(3).concat()], rest_all);
    assert_eq!(trace.sizes(), [3]);
    assert_eq!(trace.done(FIRST), ["100", "101", "102"]);
}

/// Hyperliquid takes a size of 0 as the whole position, so a size that rounds to it never leaves,
/// marked as closing or not, alone or among others.
#[test]
fn a_stop_whose_size_rounds_to_nothing_is_refused() {
    for kind in ["stop_market", "take_profit_market"] {
        for close in [false, true] {
            let mut tiny = stop("BTC-PERP", 1);
            tiny[0] = order(json!({
                "symbol": "BTC-PERP", "type": kind, "side": "sell", "amount": 0.000004,
                "price": if kind == "stop_market" { 45 } else { 130 },
                "reduceOnly": true, "close": close
            }))
            .remove(0);
            let alone = burst(vec![tiny.clone()], rest_all);
            let queued = burst(
                vec![stop("BTC-PERP", 0), tiny.clone(), stop("BTC-PERP", 2)],
                rest_all,
            );
            let mixed = [tiny, stop("BTC-PERP", 3)].concat();
            let together = burst(vec![mixed], rest_all);
            assert!(alone.writes.is_empty() && together.writes.is_empty());
            assert_eq!(queued.sizes(), [1, 1]);
            for error in [
                alone.failed(FIRST),
                queued.failed(FIRST + 1),
                together.failed(FIRST),
            ] {
                assert_eq!(error["outcome"], "notSent", "{kind} {close}");
                assert!(
                    error["message"].as_str().unwrap().contains("smallest"),
                    "{error}"
                );
            }
        }
    }
}

/// A refused request refuses every stop in it: none is left unconfirmed.
#[test]
fn a_refused_request_refuses_each_stop_in_it() {
    let err = json!({"status":"err","response":"User or API Wallet does not exist."});
    for refusal in [
        (422, "Failed to deserialize the JSON body".to_owned()),
        (200, err.to_string()),
    ] {
        let (engine, _) = ready("disabled");
        let trace = burst_on(
            engine,
            stops(4),
            |_| None,
            |index, action| match index {
                0 => rest_all(index, action).map(|body| (200, body)),
                _ => Some(refusal.clone()),
            },
        );
        assert_eq!(trace.sizes(), [1, 3]);
        for command in FIRST + 1..FIRST + 4 {
            assert_eq!(trace.failed(command)["outcome"], "rejected", "{refusal:?}");
        }
    }
}

#[test]
fn a_wrong_number_of_answers_leaves_every_stop_unknown() {
    for rows in [2, 4] {
        let trace = burst(stops(4), |index, action| match index {
            0 => rest_all(index, action),
            _ => statuses(
                (0..rows)
                    .map(|n| json!({"resting":{"oid":200 + n}}))
                    .collect(),
            ),
        });
        assert_eq!(trace.sizes(), [1, 3], "nothing is sent again");
        for command in FIRST + 1..FIRST + 4 {
            assert_eq!(
                trace.failed(command)["outcome"],
                "unknown",
                "{rows} answers"
            );
        }
    }
}

/// Each answer names its order. One in another's place proves nothing about any of them.
#[test]
fn an_answer_that_names_another_stop_leaves_every_stop_unknown() {
    for swapped in [false, true] {
        let trace = burst(stops(4), |index, action| {
            let mut rows: Vec<Value> = (action["orders"].as_array().unwrap().iter())
                .enumerate()
                .map(|(row, wire)| {
                    json!({"resting":{"oid":100 * (index + 1) + row,"cloid":wire["c"]}})
                })
                .collect();
            if swapped && index == 1 {
                rows.swap(0, 1);
            }
            statuses(rows)
        });
        assert_eq!(trace.sizes(), [1, 3]);
        for command in FIRST + 1..FIRST + 4 {
            if swapped {
                assert_eq!(trace.failed(command)["outcome"], "unknown");
            } else {
                assert_eq!(trace.done(command).len(), 1);
            }
        }
    }
}

/// The third stop's caller stops waiting before its turn: it is never sent, and the answers of
/// the others stay their own.
#[test]
fn a_stop_dropped_before_sending_takes_no_ones_answer() {
    let (engine, _) = ready("disabled");
    let wait = |index| (index == 2).then_some(300);
    let trace = burst_on(engine, stops(5), wait, |index, action| {
        rest_all(index, action).map(|body| (200, body))
    });
    assert_eq!(trace.failed(FIRST + 2)["outcome"], "notSent");
    let mut sent = 0;
    for (write, (_, action)) in trace.writes.iter().enumerate() {
        for (row, wire) in action["orders"].as_array().unwrap().iter().enumerate() {
            let id = wire["c"].as_str().unwrap();
            let index = u32::from_str_radix(&id[2..], 16).unwrap() - 1;
            assert_eq!(
                trace.done(FIRST + index),
                [(100 * (write + 1) + row).to_string()]
            );
            sent += 1;
        }
    }
    assert_eq!(sent, 4);
}

#[test]
fn stops_without_a_client_id_of_the_callers_share_too() {
    let bare = |index| {
        let mut own = stop("BTC-PERP", index);
        own[0].client_order_id = None;
        own
    };
    let trace = burst((0..4).map(bare).collect(), rest_all);
    assert_eq!(trace.sizes(), [1, 3]);
    let ids: std::collections::BTreeSet<&str> = (trace.writes[1].1["orders"].as_array().unwrap())
        .iter()
        .map(|wire| wire["c"].as_str().expect("one is made for it"))
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(trace.done(FIRST + 3), ["202"]);
}

/// Without a confirmed approval an opening order carries the builder and a stop must not.
#[test]
fn stops_share_without_the_builder_while_its_approval_is_open() {
    let (engine, _) = ready_custom("disabled", false, None, "0");
    let commands = vec![
        vec![tap(0)],
        stop("BTC-PERP", 1),
        stop("BTC-PERP", 2),
        vec![tap(2)],
    ];
    let trace = burst_on(
        engine,
        commands,
        |_| None,
        |index, action| rest_all(index, action).map(|body| (200, body)),
    );
    assert_eq!(trace.sizes(), [1, 2, 1]);
    let builder = |write: usize| trace.writes[write].1.get("builder").is_some();
    assert_eq!([builder(0), builder(1), builder(2)], [true, false, true]);
}

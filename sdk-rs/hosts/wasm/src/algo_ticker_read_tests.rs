//! Algos pricing from a symbol nothing streams (TEAL-943): each reads the price again first.
use super::*;

thread_local! {
    /// Set while nothing streams BTCUSDT, and how the venue answers a read of its price.
    static UNSTREAMED: std::cell::Cell<Option<PriceRead>> = const { std::cell::Cell::new(None) };
    /// The stored price is old from this host time on.
    static OLD_FROM: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
    /// Nothing streams ATUSDT either, and no read of it is ever answered.
    static ATUSDT_STALLS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Copy)]
enum PriceRead {
    /// The market is at this price, not the stored one.
    At(f64),
    Fails,
    /// Unanswered until a `price <last>` socket message.
    Held(Option<CommandId>),
}

fn answer_price(cx: &mut Cx<'_, ()>, command: CommandId, last: f64) {
    UNSTREAMED.set(None);
    cx.store.read_ticker(Ticker {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        bid: last,
        ask: last + 0.5,
        last,
        mark: last,
        ..Ticker::default()
    });
    cx.done(command, "null".into());
}

/// `price <last>` answers the held read, `unpriced <command>` fails that one and
/// `long <symbol>` opens a position.
pub(super) fn message(cx: &mut Cx<'_, ()>, text: &str) -> bool {
    if let Some(last) = text.strip_prefix("price ") {
        let Some(PriceRead::Held(Some(command))) = UNSTREAMED.get() else {
            panic!("no price read is waiting");
        };
        answer_price(cx, command, last.parse().unwrap());
    } else if let Some(command) = text.strip_prefix("unpriced ") {
        fail_read(cx, command.parse().unwrap());
    } else if let Some(symbol) = text.strip_prefix("long ") {
        let mut position = cx.store.positions()[0].clone();
        position.id = symbol.into();
        position.symbol = symbol.into();
        cx.store.set_positions(vec![position]);
    } else {
        return false;
    }
    true
}

fn fail_read(cx: &mut Cx<'_, ()>, command: CommandId) {
    cx.fail(
        command,
        VenueError::new("Couldn't read the price").outcome(safe_cex_engine::Outcome::NotSent),
    );
}

pub(super) fn stale(now: f64) -> Vec<String> {
    let old = UNSTREAMED.get().is_some() && now >= OLD_FROM.get();
    let stalled = ATUSDT_STALLS.get().then(|| "ATUSDT".to_owned());
    let old = old.then(|| "BTCUSDT".to_owned());
    stalled.into_iter().chain(old).collect()
}

pub(super) fn reads(symbol: &str) -> bool {
    symbol == "BTCUSDT" || symbol == "ATUSDT" && ATUSDT_STALLS.get()
}

pub(super) fn read(cx: &mut Cx<'_, ()>, command: CommandId) {
    match UNSTREAMED.get() {
        Some(PriceRead::At(last)) => answer_price(cx, command, last),
        Some(PriceRead::Fails) => fail_read(cx, command),
        Some(PriceRead::Held(_)) => UNSTREAMED.set(Some(PriceRead::Held(Some(command)))),
        None => panic!("a live price is never read"),
    }
}

/// Runs one op while nothing streams BTCUSDT (stored 100.25, long 10 from 90) and the venue
/// answers its price read with `read`. Returns the engine, what it was sent and what was said.
fn unstreamed(
    read: PriceRead,
    op: &str,
    data: &str,
) -> (WasmEngine, Rc<RefCell<Vec<Command>>>, Vec<Value>) {
    use safe_cex_engine::model::{Position, PositionSide};
    let commands = Rc::new(RefCell::new(Vec::new()));
    let venue = TestVenue {
        commands: commands.clone(),
        next_order: 0,
        rest_fills: Rc::default(),
    };
    let Ok(mut engine) = Engine::new(venue, Some(crate::production_entropy().unwrap())) else {
        panic!("test engine must construct");
    };
    // Listed beside a market the word `at` could name.
    let at = Market {
        id: "ATUSDT".into(),
        symbol: "ATUSDT".into(),
        base: "AT".into(),
        ..market()
    };
    engine.store_mut().set_markets(vec![market(), at]);
    engine.store_mut().set_tickers(vec![Ticker {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        bid: 100.0,
        ask: 100.5,
        last: 100.25,
        mark: 100.25,
        ..Ticker::default()
    }]);
    engine.store_mut().set_positions(vec![Position {
        id: "p1".into(),
        symbol: "BTCUSDT".into(),
        side: PositionSide::Long,
        entry_price: 90.0,
        contracts: 10.0,
        notional: 1002.5,
        leverage: 1.0,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 102.5,
        realized_pnl: None,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }]);
    let mut engine = WasmEngine::for_algo_tests("binance", Box::new(engine));
    UNSTREAMED.set(Some(read));
    engine.algo_start("acct", 0.0, WALL).unwrap();
    engine.algo_op(op, data, 0.0, WALL).unwrap();
    let said = emits(&mut engine);
    (engine, commands, said)
}

#[cfg(feature = "algos-exec")]
fn exec(command: &str) -> String {
    serde_json::json!({"symbol": "BTCUSDT", "command": command, "reqId": "r"}).to_string()
}

fn read_count(commands: &RefCell<Vec<Command>>) -> usize {
    let commands = commands.borrow();
    commands
        .iter()
        .filter(|command| matches!(command, Command::Venue { .. }))
        .count()
}

/// Every order sent, as (type, price, trigger, amount).
fn placed(commands: &RefCell<Vec<Command>>) -> Vec<(OrderType, Option<f64>, Option<f64>, f64)> {
    let commands = commands.borrow();
    commands
        .iter()
        .filter_map(|command| match command {
            Command::PlaceOrders { orders, .. } => Some(orders),
            _ => None,
        })
        .flatten()
        .map(|order| (order.kind, order.price, order.trigger_price, order.amount))
        .collect()
}

/// TEAL-943: the stored 100.25 is up to 30 s old and the market is at 200.
#[test]
#[cfg(feature = "algos-exec")]
fn every_exec_command_prices_an_unstreamed_symbol_from_a_fresh_read() {
    use OrderType::{Limit, Market, StopLoss, TrailingStopLoss};
    let mut wrong = Vec::new();
    for (command, expected) in [
        ("buy $500 BTCUSDT at 1%", (Limit, Some(202.0), None, 2.5)),
        ("@buy $500 at 1%", (Limit, Some(202.0), None, 2.5)),
        ("buy $500", (Market, None, None, 2.5)),
        ("sell $500 best", (Limit, Some(200.5), None, 2.5)),
        ("close $500", (Market, None, None, 2.5)),
        (
            "stop at 1%",
            (OrderType::TakeProfit, Some(202.0), Some(202.0), 0.0),
        ),
        ("be", (StopLoss, Some(90.0), Some(90.0), 0.0)),
        ("trail 10%", (TrailingStopLoss, Some(180.0), None, 0.0)),
        (
            "scale buy $400 into 2 from 1% to 2%",
            (Limit, Some(202.0), None, 1.0),
        ),
        ("swarm buy $400 into 2", (Market, None, None, 1.0)),
        ("chase buy $400", (Limit, Some(200.0), None, 2.0)),
        ("twap buy $400 into 2 over 1", (Market, None, None, 1.0)),
    ] {
        let (_, commands, said) = unstreamed(PriceRead::At(200.0), "exec", &exec(command));
        assert_eq!(read_count(&commands), 1, "{command}: {said:?}");
        let orders = placed(&commands);
        let first = orders
            .first()
            .unwrap_or_else(|| panic!("{command}: nothing placed, {said:?}"));
        wrong.extend((first != &expected).then(|| format!("{command}: {orders:?}")));
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[test]
#[cfg(feature = "algos-exec")]
fn every_exec_command_refuses_visibly_when_the_price_cannot_be_read() {
    for command in [
        "buy $500 at 1%",
        "@buy $500 at 1%",
        "buy $500",
        "sell $500 best",
        "close $500",
        "stop at 1%",
        "be",
        "trail 10%",
        "scale buy $400 into 2 from 1% to 2%",
        "swarm buy $400 into 2",
        "chase buy $400",
        "twap buy $400 into 2 over 1",
    ] {
        let (_, commands, said) = unstreamed(PriceRead::Fails, "exec", &exec(command));
        assert_eq!(read_count(&commands), 1, "{command}: {said:?}");
        assert_eq!(placed(&commands), [], "{command}");
        let told = said.iter().any(|emit| {
            emit["op"] == "exec-log"
                && emit["data"]["message"]
                    .as_str()
                    .is_some_and(|text| ["rice", "bid/ask"].iter().any(|word| text.contains(word)))
                || emit["op"] == "exec-result" && emit["data"]["error"].is_string()
        });
        assert!(told, "{command}: {said:?}");
    }
}

/// Reducing risk never waits on a price it does not use.
#[test]
#[cfg(feature = "algos-exec")]
fn a_command_that_uses_no_price_reads_none() {
    for (command, amount) in [("close", 10.0), ("close 50%", 5.0)] {
        let (_, commands, said) = unstreamed(PriceRead::Fails, "exec", &exec(command));
        assert_eq!(read_count(&commands), 0, "{command}: {said:?}");
        assert_eq!(placed(&commands), [(OrderType::Market, None, None, amount)]);
    }
}

#[test]
#[cfg(feature = "algos-exec")]
fn an_exec_chain_waits_for_the_read_and_then_runs_in_order() {
    let (mut engine, commands, _) = unstreamed(
        PriceRead::Held(None),
        "exec",
        &exec("buy $500 at 1%; lev 3"),
    );
    assert_eq!((read_count(&commands), commands.borrow().len()), (1, 1));
    engine.ws_message(1.0, "price 200", 100.0).unwrap();
    engine.algo_advance(100.0, WALL + 100.0);
    let commands = commands.borrow();
    assert!(
        matches!(&commands[1], Command::PlaceOrders { orders, .. } if orders[0].price == Some(202.0)),
        "{commands:?}"
    );
    assert!(
        matches!(&commands[2], Command::SetLeverage { .. }),
        "{commands:?}"
    );
}

#[test]
#[cfg(feature = "algos-exec")]
fn an_exec_wait_on_an_unstreamed_price_reads_it_before_deciding() {
    let wait = exec("wait price > 150 timeout=2s; buy $500");
    let (_, commands, _) = unstreamed(PriceRead::At(200.0), "exec", &wait);
    assert_eq!(placed(&commands), [(OrderType::Market, None, None, 2.5)]);

    // The stored 100.25 would have met this one.
    let wait = exec("wait price < 150 timeout=2s; buy $500");
    let (mut engine, commands, _) = unstreamed(PriceRead::Fails, "exec", &wait);
    for now in (100..=2_500).step_by(100) {
        engine.algo_advance(f64::from(now), WALL + f64::from(now));
    }
    assert!(read_count(&commands) <= 4, "a failing read is not hammered");
    assert_eq!(placed(&commands), []);
    let said = emits(&mut engine);
    assert!(
        said.iter().any(|emit| emit["data"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("timed out"))),
        "{said:?}"
    );
}

#[test]
fn a_chase_on_an_unstreamed_symbol_quotes_a_fresh_read_or_stops() {
    let (_, commands, _) = unstreamed(PriceRead::At(200.0), "chaser:start", BUY_ONE);
    assert_eq!(placed(&commands)[0].1, Some(200.0));

    let (_, commands, said) = unstreamed(PriceRead::Fails, "chaser:start", BUY_ONE);
    assert_eq!(placed(&commands), []);
    assert!(
        said.iter().any(|emit| emit["op"] == "error"
            && emit["data"] == "Chaser for BTCUSDT stopped: Couldn't read the price"),
        "{said:?}"
    );
}

/// The resting order is never moved on a price nothing streams.
#[test]
fn a_resting_chase_is_not_requoted_from_an_old_price() {
    let (mut engine, commands, _) = unstreamed(PriceRead::At(200.0), "chaser:start", BUY_ONE);
    engine.algo_advance(1_100.0, WALL + 1_100.0);
    engine.ws_message(1.0, "ticker 250", 1_200.0).unwrap();
    UNSTREAMED.set(Some(PriceRead::Fails));
    engine.take_frame_with(1_200.0, false, <[u8]>::to_vec);
    engine.algo_advance(1_200.0, WALL + 1_200.0);
    assert_eq!(placed(&commands).len(), 1);
    assert_eq!(cancels_of(&commands, "o1"), 0);
    UNSTREAMED.set(Some(PriceRead::At(260.0)));
    engine.ws_message(1.0, "ticker 251", 2_000.0).unwrap();
    engine.take_frame_with(2_000.0, false, <[u8]>::to_vec);
    for now in [2_000.0, 3_000.0, 4_000.0] {
        engine.algo_advance(now, WALL + now);
    }
    assert_eq!(placed(&commands).last().unwrap().1, Some(260.0));
}

fn limit_twap() -> String {
    serde_json::json!({
        "accountName": "acct", "activeMarket": { "symbol": "BTCUSDT" }, "size": 1, "duration": 1,
        "ordersCount": 2, "side": "buy", "chaserDelay": 1000, "reduceOnly": false,
        "randomnessPercentage": 0, "useLimitOrders": true, "useChaserOrders": false,
    })
    .to_string()
}

#[test]
fn a_twap_limit_slice_on_an_unstreamed_symbol_quotes_a_fresh_read_or_is_not_sent() {
    let (_, commands, _) = unstreamed(PriceRead::At(200.0), "twap:start", &limit_twap());
    assert_eq!(
        placed(&commands),
        [(OrderType::Limit, Some(200.0), None, 0.5)]
    );

    let (_, commands, said) = unstreamed(PriceRead::Fails, "twap:start", &limit_twap());
    assert_eq!(placed(&commands), []);
    let said = Value::from(said).to_string();
    assert!(
        said.contains("TWAP BTCUSDT slice failed: Couldn't read the price"),
        "{said}"
    );
}

#[test]
fn a_twap_stopped_while_its_price_is_read_sends_no_slice() {
    let (mut engine, commands, _) = unstreamed(PriceRead::Held(None), "twap:start", &limit_twap());
    engine.algo_stop_all(50.0, WALL + 50.0, None).unwrap();
    engine.ws_message(1.0, "price 200", 100.0).unwrap();
    engine.algo_advance(100.0, WALL + 100.0);
    assert_eq!(placed(&commands), []);
}

/// The host runs nothing while its feed is quiet: an op itself notices the price grew old.
#[test]
fn a_twap_started_after_a_quiet_spell_reads_the_price_first() {
    OLD_FROM.set(5_000.0);
    let idle = r#""nothing""#;
    let (mut engine, commands, _) = unstreamed(PriceRead::At(200.0), "twap:stop", idle);
    engine
        .algo_op("twap:start", &limit_twap(), 6_000.0, WALL + 6_000.0)
        .unwrap();
    OLD_FROM.set(0.0);
    assert_eq!(read_count(&commands), 1);
    assert_eq!(
        placed(&commands),
        [(OrderType::Limit, Some(200.0), None, 0.5)]
    );
}

/// The read asked for before the pause fails after the resume has asked for its own.
#[test]
fn a_twap_ignores_the_answer_to_a_read_it_no_longer_waits_on() {
    let (mut engine, commands, said) =
        unstreamed(PriceRead::Held(None), "twap:start", &limit_twap());
    let Some(PriceRead::Held(Some(first))) = UNSTREAMED.get() else {
        panic!("no read is out");
    };
    let id = twap_id(&said);
    for (op, now) in [("twap:pause", 50.0), ("twap:resume", 60.0)] {
        engine.algo_op(op, &id, now, WALL + now).unwrap();
    }
    engine.algo_advance(100.0, WALL + 100.0);
    assert_eq!(read_count(&commands), 2);
    engine
        .ws_message(1.0, &format!("unpriced {first}"), 150.0)
        .unwrap();
    engine.algo_advance(150.0, WALL + 150.0);
    engine.ws_message(1.0, "price 200", 200.0).unwrap();
    engine.algo_advance(200.0, WALL + 200.0);
    assert_eq!(
        placed(&commands),
        [(OrderType::Limit, Some(200.0), None, 0.5)]
    );
    let sent = saved_twap(&emits(&mut engine)).to_string();
    assert!(sent.contains(r#""ordersSizes":[0.5]"#), "{sent}");
}

/// The only TWAP's id, as an op takes it.
fn twap_id(emits: &[Value]) -> String {
    let id = emits
        .iter()
        .filter(|emit| emit["op"] == "twap:stateUpdate")
        .find_map(|emit| emit["data"].as_object()?.keys().next().cloned())
        .unwrap_or_else(|| panic!("no TWAP: {emits:?}"));
    Value::from(id).to_string()
}

/// The last saved row of the only TWAP.
fn saved_twap(emits: &[Value]) -> Value {
    emits
        .iter()
        .filter(|emit| emit["op"] == "twap:stateUpdate")
        .filter_map(|emit| emit["data"].as_object()?.values().next().cloned())
        .next_back()
        .unwrap_or_else(|| panic!("no TWAP: {emits:?}"))
}

/// A restore counts an in-flight slice as possibly sent, so one that only waits for its
/// price is saved as still scheduled.
#[test]
fn a_twap_waiting_for_a_price_saves_its_slice_as_unsent() {
    let (mut engine, commands, said) =
        unstreamed(PriceRead::Held(None), "twap:start", &limit_twap());
    let waiting = saved_twap(&said).to_string();
    assert!(waiting.contains(r#""status":"running""#), "{waiting}");
    assert!(!waiting.contains(r#""inFlight":{"#), "{waiting}");
    assert!(waiting.contains(r#""ordersSizes":[0.5,0.5]"#), "{waiting}");
    engine.ws_message(1.0, "price 200", 100.0).unwrap();
    engine.algo_advance(100.0, WALL + 100.0);
    assert_eq!(placed(&commands).len(), 1);
    let sent = Value::from(emits(&mut engine)).to_string();
    assert!(sent.contains(r#""inFlight":{"#), "{sent}");
}

/// A condition that needs no price is met at once, whatever its other branch is reading.
#[cfg(feature = "algos-exec")]
#[test]
fn an_exec_wait_already_met_ends_without_a_price() {
    let wait = exec("wait either (position) or (price > 150) timeout=1s; buy 1");
    let (_, _, said) = unstreamed(PriceRead::Held(None), "exec", &wait);
    // The buy then sizes itself, so the one unanswered read is its own.
    let steps = |emit: &Value| emit["data"]["completedSteps"].as_f64();
    assert_eq!(said.iter().rev().find_map(steps), Some(1.0), "{said:?}");
}

/// Another branch met while the price is still being read ends the wait in time.
#[cfg(feature = "algos-exec")]
#[test]
fn an_exec_wait_sees_a_position_open_while_its_price_read_stalls() {
    let wait = exec("wait either (position ATUSDT) or (price > 150) timeout=1s; cancel all");
    let (mut engine, commands, _) = unstreamed(PriceRead::Held(None), "exec", &wait);
    assert_eq!(read_count(&commands), 1);
    engine.ws_message(1.0, "long ATUSDT", 200.0).unwrap();
    for now in (300..=1_500).step_by(100) {
        engine.algo_advance(f64::from(now), WALL + f64::from(now));
    }
    let said = Value::from(emits(&mut engine)).to_string();
    assert!(!said.contains("timed out"), "{said}");
}

/// An expired wait never sends, even when the price it was reading then meets it.
#[test]
#[cfg(feature = "algos-exec")]
fn a_price_that_arrives_after_an_exec_wait_timed_out_sends_nothing() {
    let wait = exec("wait price > 150 timeout=1s; buy $500");
    for (answered, sent) in [(900.0, 1), (1_500.0, 0)] {
        let (mut engine, commands, _) = unstreamed(PriceRead::Held(None), "exec", &wait);
        engine.ws_message(1.0, "price 200", answered).unwrap();
        engine.algo_advance(answered, WALL + answered);
        engine.algo_advance(2_000.0, WALL + 2_000.0);
        assert_eq!(placed(&commands).len(), sent, "answered at {answered}");
        let said = Value::from(emits(&mut engine)).to_string();
        assert_eq!(said.contains("timed out"), sent == 0, "{said}");
    }
}

/// A read nobody answers does not hold the wait open past its timeout.
#[test]
#[cfg(feature = "algos-exec")]
fn an_exec_wait_times_out_on_time_while_its_price_read_stalls() {
    let wait = exec("wait price > 150 timeout=1s; buy $500");
    let (mut engine, commands, _) = unstreamed(PriceRead::Held(None), "exec", &wait);
    engine.algo_advance(1_000.0, WALL + 1_000.0);
    let said = Value::from(emits(&mut engine)).to_string();
    assert!(said.contains("timed out"), "{said}");
    engine.ws_message(1.0, "price 200", 1_100.0).unwrap();
    engine.algo_advance(1_200.0, WALL + 1_200.0);
    assert_eq!(placed(&commands), []);
}

/// A streamed price seen on a late wake (a computer that slept) is too late as well.
#[test]
#[cfg(feature = "algos-exec")]
fn an_exec_wait_that_wakes_after_its_timeout_sends_nothing() {
    for (woke, sent) in [(900.0, 1), (60_000.0, 0)] {
        let wait = exec("wait price > 150 timeout=1s; buy $500");
        let (mut engine, commands, _) = unstreamed(PriceRead::At(100.0), "exec", &wait);
        engine.ws_message(1.0, "ticker 200", woke).unwrap();
        engine.algo_advance(woke, WALL + woke);
        engine.algo_advance(woke + 200.0, WALL + woke + 200.0);
        assert_eq!(placed(&commands).len(), sent, "woke at {woke}");
        let said = Value::from(emits(&mut engine)).to_string();
        assert_eq!(said.contains("timed out"), sent == 0, "{said}");
    }
}

/// The last known price still ends a chase whose fresh read failed: its order is cancelled.
#[test]
fn a_chase_past_its_limit_still_ends_when_its_price_cannot_be_read() {
    let chase = r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0,
        "terminate":{"type":"price","value":240,"anchorPrice":200}}"#;
    let (mut engine, commands, _) = unstreamed(PriceRead::At(200.0), "chaser:start", chase);
    engine.algo_advance(1_100.0, WALL + 1_100.0);
    assert_eq!(
        (placed(&commands).len(), cancels_of(&commands, "o1")),
        (1, 0)
    );
    engine.ws_message(1.0, "ticker 250", 1_200.0).unwrap();
    UNSTREAMED.set(Some(PriceRead::Fails));
    engine.take_frame_with(1_200.0, false, <[u8]>::to_vec);
    engine.algo_advance(1_200.0, WALL + 1_200.0);
    assert_eq!(
        (placed(&commands).len(), cancels_of(&commands, "o1")),
        (1, 1)
    );
}

/// Age runs on the algos' clock: no engine event is needed for a price to grow old.
#[test]
#[cfg(feature = "algos-exec")]
fn a_price_that_grew_old_during_a_quiet_wait_is_read_before_the_order() {
    OLD_FROM.set(5_000.0);
    let (mut engine, commands, _) =
        unstreamed(PriceRead::At(200.0), "exec", &exec("wait 10s; buy $500"));
    assert_eq!(read_count(&commands), 0);
    engine.algo_advance(10_000.0, WALL + 10_000.0);
    OLD_FROM.set(0.0);
    assert_eq!(read_count(&commands), 1);
    assert_eq!(placed(&commands), [(OrderType::Market, None, None, 2.5)]);
}

/// The store does not change at all between the two orders, and the second read finds the
/// price where it was: it is still read, and the order still goes out.
#[test]
#[cfg(feature = "algos-exec")]
fn an_unchanged_price_that_grew_old_again_is_read_again() {
    OLD_FROM.set(5_000.0);
    let (mut engine, commands, _) = unstreamed(
        PriceRead::At(200.0),
        "exec",
        &exec("wait 10s; buy $500; wait 10s; buy $500"),
    );
    engine.algo_advance(10_000.0, WALL + 10_000.0);
    assert_eq!((read_count(&commands), placed(&commands).len()), (1, 1));
    UNSTREAMED.set(Some(PriceRead::At(200.0)));
    OLD_FROM.set(15_000.0);
    engine.algo_advance(12_000.0, WALL + 12_000.0);
    assert_eq!((read_count(&commands), placed(&commands).len()), (1, 1));
    engine.algo_advance(30_000.0, WALL + 30_000.0);
    OLD_FROM.set(0.0);
    assert_eq!(read_count(&commands), 2);
    assert_eq!(placed(&commands), [(OrderType::Market, None, None, 2.5); 2]);
}

#[test]
fn a_twap_paused_while_its_price_is_read_sends_after_the_resume_at_a_new_price() {
    let (mut engine, commands, said) =
        unstreamed(PriceRead::Held(None), "twap:start", &limit_twap());
    let id = twap_id(&said);
    engine
        .algo_op("twap:pause", &id, 50.0, WALL + 50.0)
        .unwrap();
    engine.ws_message(1.0, "price 200", 100.0).unwrap();
    engine.algo_advance(100.0, WALL + 100.0);
    engine.algo_advance(3_000.0, WALL + 3_000.0);
    assert_eq!(placed(&commands), [], "paused");

    UNSTREAMED.set(Some(PriceRead::At(210.0)));
    engine
        .algo_op("twap:resume", &id, 3_100.0, WALL + 3_100.0)
        .unwrap();
    emits(&mut engine);
    for now in [3_300.0, 3_600.0] {
        engine.algo_advance(now, WALL + now);
    }
    assert_eq!(
        placed(&commands),
        [(OrderType::Limit, Some(210.0), None, 0.5)]
    );
    let said = Value::from(emits(&mut engine)).to_string();
    assert!(
        said.contains(r#""price":210"#),
        "the sent price is published: {said}"
    );
}

/// `for=` counts only an unbroken hold: a false seen while a price is read starts it again,
/// and the read alone does not.
#[test]
#[cfg(feature = "algos-exec")]
fn an_exec_wait_held_through_a_price_read_restarts_only_when_seen_false() {
    for (closes, done_by) in [(false, 1_200), (true, 2_000)] {
        OLD_FROM.set(500.0);
        let wait = exec("wait both (position) and (price > 50) for=1s timeout=5s; lev 3");
        let (mut engine, commands, _) = unstreamed(PriceRead::Held(None), "exec", &wait);
        let mut done = None;
        for now in (100..=3_000).step_by(100) {
            let at = f64::from(now);
            match now {
                600 if closes => engine.ws_message(1.0, "long ATUSDT", at).map(drop),
                800 if closes => engine.ws_message(1.0, "long BTCUSDT", at).map(drop),
                900 => engine.ws_message(1.0, "price 200", at).map(drop),
                _ => Ok(()),
            }
            .unwrap();
            engine.algo_advance(at, WALL + at);
            let set = |command: &Command| matches!(command, Command::SetLeverage { .. });
            if done.is_none() && commands.borrow().iter().any(set) {
                done = Some(now);
            }
        }
        OLD_FROM.set(0.0);
        assert_eq!(read_count(&commands), 1);
        let done = done.expect("the wait ends");
        assert!(
            (done_by - 200..=done_by).contains(&done),
            "{closes}: {done}"
        );
    }
}

#[test]
#[cfg(feature = "algos-exec")]
fn a_stalled_price_read_holds_up_no_other_branch_of_an_exec_wait() {
    ATUSDT_STALLS.set(true);
    let wait = exec("wait either (price > 150 ATUSDT) or (price > 150) timeout=2s; buy $500");
    let (mut engine, commands, _) = unstreamed(PriceRead::At(200.0), "exec", &wait);
    engine.algo_advance(200.0, WALL + 200.0);
    ATUSDT_STALLS.set(false);
    assert_eq!(placed(&commands), [(OrderType::Market, None, None, 2.5)]);
}

/// A nuke or a disposal runs what is due first: a slice due then must see its price grew old.
#[test]
fn a_twap_slice_due_when_everything_stops_is_never_sent_at_an_old_price() {
    for dispose in [false, true] {
        OLD_FROM.set(5_000.0);
        let (mut engine, commands, _) =
            unstreamed(PriceRead::Held(None), "twap:start", &limit_twap());
        assert_eq!(placed(&commands).len(), 1);
        let now = 60_000.0;
        if dispose {
            engine.algo_dispose(now, WALL + now, None);
        } else {
            engine.algo_stop_all(now, WALL + now, None).unwrap();
        }
        OLD_FROM.set(0.0);
        assert_eq!(placed(&commands).len(), 1, "dispose: {dispose}");
    }
}

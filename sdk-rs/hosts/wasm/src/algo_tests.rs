//! Algos on a real engine over a test venue: placements complete at once,
//! and a `fill <order id>` socket message fills the order.
use super::*;
use safe_cex_engine::book::Book;
use safe_cex_engine::model::{
    Limits, Market, MinMax, Order, OrderStatus, OrderType, Precision, Ticker,
};
use safe_cex_engine::{Cx, Engine, Response, SocketId, TimerId, Venue};
use std::collections::HashMap;

const WALL: f64 = 1_700_000_000_000.0;

thread_local! {
    /// Cancels fail as a lost transport while set: the browser is offline.
    static CANCELS_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Placements get no answer while set.
    static PLACES_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The venue states this minimum, finer than the market's 0.001, while set.
    static VENUE_MINIMUM: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

#[cfg(feature = "ticker-interest")]
#[path = "algo_ticker_read_tests.rs"]
mod ticker_reads;

#[cfg(feature = "paradex")]
#[path = "algo_late_decision_tests.rs"]
mod late_decisions;

struct TestVenue {
    commands: Rc<RefCell<Vec<Command>>>,
    next_order: u32,
    /// What a REST fills query reports per order id.
    rest_fills: RestFills,
}

impl TestVenue {
    /// Rests `orders` and answers their command.
    fn place(
        &mut self,
        cx: &mut Cx<'_, ()>,
        id: CommandId,
        orders: &[safe_cex_engine::model::PlaceOrderOpts],
    ) {
        let mut ids = Vec::new();
        for placed in orders {
            self.next_order += 1;
            let order_id = format!("o{}", self.next_order);
            cx.store.upsert_order(Order {
                id: order_id.clone(),
                parent_id: None,
                status: OrderStatus::Open,
                symbol: placed.symbol.clone(),
                kind: OrderType::Limit,
                side: placed.side,
                price: placed.price.unwrap_or(100.0),
                amount: placed.amount,
                filled: 0.0,
                remaining: placed.amount,
                reduce_only: false,
                close: None,
                client_order_id: None,
                time_in_force: None,
                last_update: 0.0,
                trigger_type: None,
                take_profit: None,
                stop_loss: None,
                extra: None,
            });
            ids.push(order_id);
        }
        cx.done(id, serde_json::to_string(&ids).unwrap());
    }
}

impl Venue for TestVenue {
    type Pending = ();
    fn fence_uncertain_placements(&self) -> bool {
        PLACES_HELD.get()
    }
    fn start(&mut self, _: &mut Cx<'_, ()>) {}
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, cx: &mut Cx<'_, ()>, _: SocketId, text: &str) {
        if let Some(id) = text.strip_prefix("exchange cancel ") {
            use safe_cex_engine::exchange_cancel::CancelReason;
            let mut order = cx.store.orders()[0].clone();
            order.id = id.into();
            let error = VenueError::post_only_refused("cancelled", "post_only");
            cx.exchange_cancelled(&order, CancelReason::PostOnly, &error);
            return;
        }
        if text == "answer the held placement" {
            let held = self.commands.borrow().last().cloned();
            let Some(Command::PlaceOrders { command, orders }) = held else {
                panic!("a placement is held");
            };
            self.place(cx, command, &orders);
            return;
        }
        #[cfg(feature = "paradex")]
        if late_decisions::message(cx, text) {
            return;
        }
        if let Some(bid) = text.strip_prefix("ticker ") {
            let bid: f64 = bid.parse().unwrap();
            cx.store.set_tickers(vec![Ticker {
                id: "BTCUSDT".into(),
                symbol: "BTCUSDT".into(),
                bid,
                ask: bid + 0.5,
                last: bid,
                ..Ticker::default()
            }]);
            return;
        }
        #[cfg(feature = "ticker-interest")]
        if ticker_reads::message(cx, text) {
            return;
        }
        let Some(id) = text.strip_prefix("fill ") else {
            return;
        };
        let Some(mut order) = cx.store.orders().iter().find(|o| o.id == id).cloned() else {
            return;
        };
        cx.fill(Fill {
            id: None,
            order_id: order.id.clone(),
            symbol: order.symbol.clone(),
            side: order.side,
            price: order.price,
            amount: order.remaining,
        });
        order.filled = order.amount;
        order.remaining = 0.0;
        order.status = OrderStatus::Closed;
        cx.store.upsert_order(order);
    }
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    #[cfg(feature = "ticker-interest")]
    fn ticker_stale(&self, _: &safe_cex_engine::Store, symbol: &str, now: f64) -> bool {
        ticker_reads::stale(now).iter().any(|stale| stale == symbol)
    }
    #[cfg(feature = "ticker-interest")]
    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, ()>,
        command: CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        assert!(
            matches!(&action, safe_cex_engine::VenueAction::ReadTicker { symbol } if ticker_reads::reads(symbol))
        );
        let stalls = matches!(&action, safe_cex_engine::VenueAction::ReadTicker { symbol } if symbol == "ATUSDT");
        self.commands
            .borrow_mut()
            .push(Command::Venue { command, action });
        if !stalls {
            ticker_reads::read(cx, command);
        }
    }
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        match &command {
            Command::PlaceOrders { .. } if PLACES_HELD.get() => {}
            Command::PlaceOrders {
                command: id,
                orders,
            } => {
                self.place(cx, *id, orders);
            }
            Command::CancelOrders { command: id, ids } if CANCELS_DOWN.get() => {
                let _ = ids;
                cx.fail(
                    *id,
                    VenueError::new("HTTP transport request failed")
                        .kind(safe_cex_engine::ErrorKind::Network)
                        .outcome(safe_cex_engine::Outcome::Unknown),
                );
            }
            Command::CancelOrders { command: id, ids } => {
                for order_id in ids {
                    cx.store.set_order_status(order_id, OrderStatus::Canceled);
                }
                cx.done(*id, "[]".into());
            }
            Command::Query {
                command: id,
                query:
                    safe_cex_engine::engine::Query::Fills {
                        order_id: Some(order_id),
                        ..
                    },
            } => {
                let rows = self
                    .rest_fills
                    .borrow()
                    .get(order_id)
                    .map_or_else(Vec::new, |qty| {
                        vec![serde_json::json!({ "orderId": order_id, "qty": qty })]
                    });
                cx.done(*id, Value::from(rows).to_string());
            }
            other => {
                if let Some(id) = other.completion_id() {
                    cx.done(id, "null".into());
                }
            }
        }
        self.commands.borrow_mut().push(command);
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
    fn order_minimum(
        &self,
        market: &Market,
        _: OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum {
        let minimum = safe_cex_engine::order_minimum::OrderMinimum::of_market(market);
        VENUE_MINIMUM
            .with(|cell| cell.get())
            .map_or(minimum, |finer| {
                safe_cex_engine::order_minimum::OrderMinimum {
                    step: finer,
                    amount: finer,
                    ..minimum
                }
            })
    }
}

fn market() -> Market {
    Market {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.5,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 1000.,
            },
            leverage: MinMax { min: 1., max: 100. },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn engine() -> (WasmEngine, Rc<RefCell<Vec<Command>>>) {
    let (engine, commands, _) = engine_on("testvenue");
    (engine, commands)
}

type RestFills = Rc<RefCell<HashMap<String, f64>>>;

/// A test engine whose algo store names `venue`, and the REST fills it reports.
fn engine_on(venue_name: &str) -> (WasmEngine, Rc<RefCell<Vec<Command>>>, RestFills) {
    let commands = Rc::new(RefCell::new(Vec::new()));
    let rest_fills = Rc::new(RefCell::new(HashMap::new()));
    let venue = TestVenue {
        commands: commands.clone(),
        next_order: 0,
        rest_fills: rest_fills.clone(),
    };
    let Ok(mut engine) = Engine::new(venue, Some(crate::production_entropy().unwrap())) else {
        panic!("test engine must construct");
    };
    engine.store_mut().set_markets(vec![market()]);
    engine.store_mut().set_tickers(vec![Ticker {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        bid: 100.0,
        ask: 100.5,
        last: 100.25,
        ..Ticker::default()
    }]);
    (
        WasmEngine::for_algo_tests(venue_name, Box::new(engine)),
        commands,
        rest_fills,
    )
}

fn emits(engine: &mut WasmEngine) -> Vec<Value> {
    let mut events = serde_json::from_str::<Vec<Value>>(&engine.algo_emits()).unwrap();
    assert!(
        !events.iter().any(|event| event["op"] == "store"),
        "store side channel removed"
    );
    // Inspect the actual native snapshot sections; algo lifecycle notifications
    // remain ordinary events, while account rows travel exclusively in SCXF.
    let frame = engine.inner.snapshot(0.0).to_vec();
    let frame = engine
        .store_frames
        .frame(frame, engine.inner.store(), true, 0.0);
    let mut rows = serde_json::Map::new();
    for (kind, payload) in safe_cex_engine::wire::sections(&frame) {
        let name = match kind {
            27 => "activeChasers",
            28 => "activeTWAPs",
            _ => continue,
        };
        let value = safe_cex_store_frames::decode_section(payload).unwrap();
        rows.insert(name.into(), serde_json::to_value(value).unwrap());
    }
    events.push(serde_json::json!({ "op": "frame", "data": rows }));
    events
}

fn placements(commands: &RefCell<Vec<Command>>) -> Vec<CommandId> {
    commands
        .borrow()
        .iter()
        .filter_map(|command| match command {
            Command::PlaceOrders { command, .. } => Some(*command),
            _ => None,
        })
        .collect()
}

const BUY_ONE: &str = r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0}"#;

fn saved_twap() -> Value {
    serde_json::json!({"id":"saved", "options": {
        "accountName":"acct", "activeMarket":{"symbol":"BTCUSDT"}, "size":1,
        "duration":0.5, "ordersCount":2, "side":"buy", "randomnessPercentage":0
    }, "state": {
        "accountName":"acct", "activeMarket":{"symbol":"BTCUSDT"}, "size":1,
        "ordersSizes":[0.5], "side":"buy", "status":"running", "ordersCount":2,
        "ordersExecuted":1, "nextOrderAt": WALL + 100.0
    }})
}

#[test]
fn legacy_algo_start_resumes_untagged_saved_twaps_without_backfilling_owner() {
    let (mut engine, commands) = engine();
    engine.algo_start("acct", 0.0, WALL).unwrap();
    engine
        .algo_op(
            "twap:state",
            &serde_json::json!([saved_twap()]).to_string(),
            0.0,
            WALL,
        )
        .unwrap();
    let rows = emits(&mut engine);
    let saved = rows
        .iter()
        .find(|row| row["op"] == "twap:stateUpdate")
        .expect("saved TWAP adopted");
    assert!(saved["data"]["saved"].get("ownerId").is_none());
    assert!(saved["data"]["saved"].get("ownerGeneration").is_none());
    engine.algo_advance(101.0, WALL + 101.0);
    assert_eq!(placements(&commands).len(), 1);
}

#[test]
fn bound_algo_start_resumes_only_the_original_owner_and_generation() {
    for case in ["same", "foreign", "stale", "untagged"] {
        let (mut source, source_commands) = engine();
        source
            .algo_start_owned("acct", r#"{"ownerId":"A","generation":7}"#, 0.0, WALL)
            .unwrap();
        let options = saved_twap()["options"].clone();
        source
            .algo_op("twap:start", &options.to_string(), 0.0, WALL)
            .unwrap();
        assert_eq!(placements(&source_commands).len(), 1);
        let rows = emits(&mut source);
        let state = rows
            .iter()
            .rev()
            .find(|row| row["op"] == "twap:stateUpdate")
            .unwrap();
        let (id, state) = state["data"].as_object().unwrap().iter().next().unwrap();
        assert_eq!(state["ownerId"], "A");
        assert_eq!(state["ownerGeneration"], 7);
        let mut row = state.clone();
        row["id"] = Value::from(id.clone());
        if case == "untagged" {
            row.as_object_mut().unwrap().remove("ownerId");
            row.as_object_mut().unwrap().remove("ownerGeneration");
        }
        source.algo_dispose(0.0, WALL, Some("owner retired".into()));
        let (mut target, commands) = engine();
        target
            .algo_start_owned(
                "acct",
                &serde_json::json!({"ownerId":if case == "foreign" { "B" } else { "A" }, "generation":if case == "stale" { 8 } else { 7 }}).to_string(),
                0.0,
                WALL,
            )
            .unwrap();
        target
            .algo_op(
                "twap:state",
                &serde_json::json!([row]).to_string(),
                0.0,
                WALL,
            )
            .unwrap();
        let rows = emits(&mut target);
        if case != "same" {
            assert!(
                rows.iter().any(|row| row["op"] == "error"
                    && row["data"].as_str().is_some_and(|message| message
                        .contains("persisted TWAP owner or generation does not match"))),
                "{case}: {rows:?}"
            );
        }
        target.algo_advance(15_001.0, WALL + 15_001.0);
        assert_eq!(
            placements(&commands).len(),
            usize::from(case == "same"),
            "{case}"
        );
        assert_eq!(
            placements(&source_commands).len(),
            1,
            "retired A must stay stopped"
        );
    }
}

#[test]
fn an_unowned_start_runs_algos_and_refuses_every_restore_visibly() {
    let (mut source, _) = engine();
    source
        .algo_start_owned("acct", r#"{"ownerId":"A","generation":7}"#, 0.0, WALL)
        .unwrap();
    let options = saved_twap()["options"].clone();
    source
        .algo_op("twap:start", &options.to_string(), 0.0, WALL)
        .unwrap();
    let rows = emits(&mut source);
    let state = rows
        .iter()
        .rev()
        .find(|row| row["op"] == "twap:stateUpdate")
        .unwrap();
    let (id, state) = state["data"].as_object().unwrap().iter().next().unwrap();
    let mut row = state.clone();
    row["id"] = Value::from(id.clone());
    source.algo_dispose(0.0, WALL, Some("owner retired".into()));
    // The host's owner hook has no owner yet: the account still starts its algos.
    let (mut target, commands) = engine();
    target.algo_start_unowned("acct", 0.0, WALL).unwrap();
    target
        .algo_op(
            "twap:state",
            &serde_json::json!([row]).to_string(),
            0.0,
            WALL,
        )
        .unwrap();
    let rows = emits(&mut target);
    assert!(
        rows.iter().any(|row| row["op"] == "error"
            && row["data"]
                .as_str()
                .is_some_and(|message| message.contains("current TWAP owner is unavailable"))),
        "{rows:?}"
    );
    target.algo_advance(15_001.0, WALL + 15_001.0);
    assert!(
        placements(&commands).is_empty(),
        "no slice before an owner exists"
    );
    // New algo work still runs while the owner is unavailable.
    target
        .algo_op("twap:start", &options.to_string(), 0.0, WALL + 15_001.0)
        .unwrap();
    assert_eq!(placements(&commands).len(), 1);
}

#[test]
fn a_chase_places_through_the_engine_and_completes_on_its_fill() {
    let (mut engine, commands) = engine();
    engine.algo_start("acct", 0.0, WALL).unwrap();
    let rows = emits(&mut engine);
    assert_eq!(rows.last().unwrap()["op"], "frame");
    assert_eq!(
        rows.last().unwrap()["data"]["activeChasers"],
        serde_json::json!([])
    );

    let actions = engine
        .algo_op("chaser:start", BUY_ONE, 10.0, WALL + 10.0)
        .unwrap();
    assert!(
        !actions.contains("\"done\""),
        "algo completions never reach the JS host: {actions}"
    );
    let placed = placements(&commands);
    assert_eq!(placed.len(), 1);
    assert!(
        placed[0] >= FIRST_COMMAND_ID,
        "id {} in the algo range",
        placed[0]
    );
    assert!(
        engine
            .algos
            .running
            .as_ref()
            .unwrap()
            .port
            .pending
            .borrow()
            .is_empty(),
        "the done notice settled the placement"
    );
    let started = emits(&mut engine);
    assert!(
        started.iter().any(|emit| emit["op"] == "log"
            && emit["data"]
                .as_str()
                .is_some_and(|line| line.contains("processInstance starting"))),
        "{started:?}"
    );
    let row = started
        .iter()
        .rev()
        .find(|emit| emit["op"] == "frame")
        .unwrap();
    assert_eq!(row["data"]["activeChasers"][0]["symbol"], "BTCUSDT");
    // The chase settles after placing: its timer is the next deadline.
    assert_eq!(engine.algo_deadline(), Some(1010.0));

    engine.algo_advance(1100.0, WALL + 1100.0);
    engine.ws_message(1.0, "fill o1", 1200.0).unwrap();
    let frame = engine
        .take_frame_with(1200.0, false, <[u8]>::to_vec)
        .unwrap();
    assert_eq!(safe_cex_engine::wire::fills(&frame).unwrap().len(), 1);
    assert_eq!(
        engine.algo_deadline(),
        Some(1100.0),
        "the frame woke the chase; work is due now"
    );
    engine.algo_advance(1200.0, WALL + 1200.0);
    let done = emits(&mut engine);
    let complete = done
        .iter()
        .find(|emit| emit["op"] == "chaser:complete")
        .unwrap_or_else(|| panic!("no chaser:complete in {done:?}"));
    assert_eq!(complete["data"]["symbol"], "BTCUSDT");
    let row = done
        .iter()
        .rev()
        .find(|emit| emit["op"] == "frame")
        .unwrap();
    assert_eq!(row["data"]["activeChasers"], serde_json::json!([]));
}

#[test]
fn a_twap_slice_fires_as_the_host_advances() {
    let (mut engine, commands) = engine();
    engine.algo_start("acct", 0.0, WALL).unwrap();
    let options = serde_json::json!({
        "accountName": "acct", "activeMarket": { "symbol": "BTCUSDT" }, "size": 1, "duration": 1,
        "ordersCount": 2, "side": "buy", "chaserDelay": 1000, "reduceOnly": false,
        "randomnessPercentage": 0, "useLimitOrders": false, "useChaserOrders": false,
    });
    engine
        .algo_op("twap:start", &options.to_string(), 0.0, WALL)
        .unwrap();
    assert_eq!(placements(&commands).len(), 1, "the first slice at once");
    engine.algo_advance(29_000.0, WALL + 29_000.0);
    assert_eq!(placements(&commands).len(), 1);
    engine.algo_advance(31_000.0, WALL + 31_000.0);
    let placed = placements(&commands);
    assert_eq!(placed.len(), 2, "the second slice 30 s later");
    assert!(placed.iter().all(|id| *id >= FIRST_COMMAND_ID));
    assert_ne!(placed[0], placed[1]);
}

#[test]
fn the_twap_gate_reads_the_engines_venue_minimum() {
    // 0.0005 slices: below the market's 0.001 step, above the venue's 0.0001.
    VENUE_MINIMUM.with(|cell| cell.set(Some(0.0001)));
    let (mut engine, commands) = engine();
    engine.algo_start("acct", 0.0, WALL).unwrap();
    let options = serde_json::json!({
        "accountName": "acct", "activeMarket": { "symbol": "BTCUSDT" }, "size": 0.001,
        "duration": 1, "ordersCount": 2, "side": "buy", "chaserDelay": 1000,
        "reduceOnly": false, "randomnessPercentage": 0, "useLimitOrders": false,
        "useChaserOrders": false,
    });
    let started = engine.algo_op("twap:start", &options.to_string(), 0.0, WALL);
    VENUE_MINIMUM.with(|cell| cell.set(None));
    started.unwrap();
    assert_eq!(placements(&commands).len(), 1, "{:?}", emits(&mut engine));
}

/// The page asks its worker too: it alone sends a chase's or TWAP's orders.
#[cfg(feature = "bybit")]
#[test]
fn a_chases_and_a_twaps_unanswered_order_is_named() {
    let twap = saved_twap()["options"].to_string();
    for (op, options) in [("chaser:start", BUY_ONE), ("twap:start", twap.as_str())] {
        PLACES_HELD.set(true);
        let (mut engine, commands) = engine();
        engine.algo_start("acct", 0.0, WALL).unwrap();
        assert_eq!(engine.inner.unconfirmed_orders().as_deref(), Some(""));
        engine.algo_op(op, options, 0.0, WALL).unwrap();
        assert_eq!(placements(&commands).len(), 1, "{op}");
        assert_eq!(
            engine.inner.unconfirmed_orders().as_deref(),
            Some("+BTCUSDT"),
            "{op}"
        );
        PLACES_HELD.set(false);
    }
}

/// A leverage or margin change holds the opening orders of its coin for up to 5 s before they are sent. A
/// chase and a TWAP only see a slow answer: they send nothing more, and go on once it comes.
#[test]
fn a_chase_and_a_twap_wait_for_a_placement_that_is_held_back() {
    let twap = serde_json::json!({
        "accountName": "acct", "activeMarket": { "symbol": "BTCUSDT" }, "size": 1, "duration": 1,
        "ordersCount": 2, "side": "buy", "chaserDelay": 1000, "reduceOnly": false,
        "randomnessPercentage": 0, "useLimitOrders": false, "useChaserOrders": false,
    })
    .to_string();
    for (op, options, rows) in [
        ("chaser:start", BUY_ONE, "activeChasers"),
        ("twap:start", twap.as_str(), "activeTWAPs"),
    ] {
        PLACES_HELD.set(true);
        let (mut engine, commands) = engine();
        engine.algo_start("acct", 0.0, WALL).unwrap();
        engine.algo_op(op, options, 0.0, WALL).unwrap();
        // The price moves away meanwhile, as a chase would follow.
        for step in 1..=10 {
            let now = f64::from(step) * 500.0;
            let bid = 100.0 + f64::from(step);
            (engine.ws_message(1.0, &format!("ticker {bid}"), now)).unwrap();
            engine.algo_advance(now, WALL + now);
        }
        assert_eq!(placements(&commands).len(), 1, "{op}");
        let running = |engine: &mut WasmEngine| {
            let events = emits(engine);
            let ended = |event: &Value| event["op"].as_str().unwrap().ends_with(":complete");
            assert!(!events.iter().any(ended), "{op}: {events:?}");
            events.last().unwrap()["data"][rows]
                .as_array()
                .unwrap()
                .len()
        };
        assert_eq!(running(&mut engine), 1, "{op}");

        PLACES_HELD.set(false);
        (engine.ws_message(1.0, "answer the held placement", 5_000.0)).unwrap();
        engine.algo_advance(5_000.0, WALL + 5_000.0);
        assert_eq!(running(&mut engine), 1, "{op}");
        assert!(engine.inner.store().unwrap().order("o1").is_some());
        // Then as ever: a chase follows the price, a TWAP sends its next part.
        engine.algo_advance(7_000.0, WALL + 7_000.0);
        (engine.ws_message(1.0, "ticker 120", 7_100.0)).unwrap();
        engine.algo_advance(7_200.0, WALL + 7_200.0);
        engine.algo_advance(36_000.0, WALL + 36_000.0);
        assert!(placements(&commands).len() >= 2, "{op}");
    }
}

#[test]
fn dispose_cancels_the_resting_chase_then_aborts_every_task() {
    let (mut engine, commands) = engine();
    engine.algo_start("acct", 0.0, WALL).unwrap();
    engine.algo_op("chaser:start", BUY_ONE, 0.0, WALL).unwrap();
    engine.algo_advance(1100.0, WALL + 1100.0);
    let executor = engine.algos.executor().unwrap();
    assert!(executor.live_tasks() > 0);
    emits(&mut engine);

    engine.algo_dispose(1200.0, WALL + 1200.0, None);
    let cancels: Vec<CommandId> = commands
        .borrow()
        .iter()
        .filter_map(|command| match command {
            Command::CancelOrders { command, ids } if ids == &["o1".to_owned()] => Some(*command),
            _ => None,
        })
        .collect();
    assert_eq!(
        cancels.len(),
        1,
        "the chase cancelled its order before stopping"
    );
    assert!(cancels[0] >= FIRST_COMMAND_ID);
    assert!(
        !engine.algo_running(),
        "shutdown finished and algos are gone"
    );
    assert_eq!(executor.live_tasks(), 0, "disposal aborted every task");
    assert_eq!(engine.algo_deadline(), None);
    let stopped = emits(&mut engine);
    assert!(stopped.contains(&serde_json::json!({
        "op": "error", "data": "Chases and TWAPs stopped: account disposed"
    })));
}

// TEAL-1190: a chase re-prices after its own post-only bounce, so only other orders are told.
#[test]
fn an_exchange_cancel_of_a_chases_order_is_quiet() {
    let (mut engine, _) = engine();
    engine.algo_start("acct", 0.0, WALL).unwrap();
    engine.algo_op("chaser:start", BUY_ONE, 0.0, WALL).unwrap();
    let mut level = |id: &str| {
        let out = engine
            .ws_message(1.0, &format!("exchange cancel {id}"), 1200.0)
            .unwrap();
        let actions: Vec<Value> = serde_json::from_str(&out).unwrap();
        let event = actions
            .iter()
            .find(|action| action["fields"]["orderId"] == id)
            .unwrap_or_else(|| panic!("{out}"));
        event["level"].as_str().unwrap().to_owned()
    };
    assert_eq!(level("o1"), "info");
    assert_eq!(level("mine"), "error");
}

#[test]
fn only_algo_completions_are_held_back_from_the_js_host() {
    let host = AlgoHost::new("testvenue");
    let kept = host.route(vec![
        Action::Notice(Notice::CommandDone {
            command: 7,
            result: "[]".into(),
        }),
        Action::Notice(Notice::CommandDone {
            command: FIRST_COMMAND_ID,
            result: "[]".into(),
        }),
        Action::Notice(Notice::CommandError {
            command: FIRST_COMMAND_ID + 1,
            message: "x".into(),
        }),
    ]);
    assert_eq!(
        kept,
        vec![Action::Notice(Notice::CommandDone {
            command: 7,
            result: "[]".into(),
        })]
    );
}

fn cancels_of(commands: &RefCell<Vec<Command>>, order_id: &str) -> usize {
    commands
        .borrow()
        .iter()
        .filter(|command| {
            matches!(command, Command::CancelOrders { ids, .. } if ids == &[order_id.to_owned()])
        })
        .count()
}

#[test]
fn stop_all_stops_twaps_and_chases_and_reports_once_cancels_settle() {
    let (mut engine, commands) = engine();
    engine.algo_start("acct", 0.0, WALL).unwrap();
    engine.algo_op("chaser:start", BUY_ONE, 0.0, WALL).unwrap();
    let twap = serde_json::json!({
        "accountName": "acct", "activeMarket": { "symbol": "BTCUSDT" }, "size": 1, "duration": 1,
        "ordersCount": 2, "side": "buy", "randomnessPercentage": 0,
    });
    engine
        .algo_op("twap:start", &twap.to_string(), 0.0, WALL)
        .unwrap();
    engine.algo_advance(1100.0, WALL + 1100.0);
    let rows = emits(&mut engine);
    let store = rows
        .iter()
        .rev()
        .find(|emit| emit["op"] == "frame")
        .unwrap();
    let chase_id = store["data"]["activeChasers"][0]["id"].clone();
    let twap_id = store["data"]["activeTWAPs"][0]["id"].clone();

    engine.algo_stop_all(1200.0, WALL + 1200.0, None).unwrap();
    assert_eq!(
        cancels_of(&commands, "o1"),
        1,
        "the chase cancelled its order"
    );
    let stopped = emits(&mut engine);
    let report = stopped
        .iter()
        .find(|emit| emit["op"] == "algos:stopped")
        .unwrap_or_else(|| panic!("no algos:stopped in {stopped:?}"));
    assert_eq!(
        report["data"],
        serde_json::json!({ "stoppedChasers": [chase_id], "stoppedTwaps": [twap_id], "settled": true, "placedSymbols": ["BTCUSDT"] })
    );
    assert!(stopped.contains(&serde_json::json!({ "op": "twap:stateUpdate", "data": {} })));
    let store = stopped
        .iter()
        .rev()
        .find(|emit| emit["op"] == "frame")
        .unwrap();
    assert_eq!(store["data"]["activeTWAPs"], serde_json::json!([]));
    assert_eq!(store["data"]["activeChasers"], serde_json::json!([]));
    assert!(
        !stopped.iter().any(|emit| emit["op"] == "error"),
        "a nuke is not a disposal: {stopped:?}"
    );

    // The account stays up: new ops still run.
    assert!(engine.algo_running());
    let before = placements(&commands).len();
    engine
        .algo_op("chaser:start", BUY_ONE, 1300.0, WALL + 1300.0)
        .unwrap();
    assert_eq!(placements(&commands).len(), before + 1);
}

#[test]
fn a_fill_tracked_chase_reports_its_rest_reconciled_fill_on_completion() {
    // TS `ChaserOrderManager.emitComplete` on FILL_RECONCILED_VENUES: a fill that
    // beat the final cancel reaches `chaser:complete` only over REST.
    let (mut engine, commands, rest_fills) = engine_on("hyperliquid");
    engine.algo_start("acct", 0.0, WALL).unwrap();
    let chase =
        r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#;
    engine.algo_op("chaser:start", chase, 0.0, WALL).unwrap();
    engine.algo_advance(1100.0, WALL + 1100.0);
    let rows = emits(&mut engine);
    let store = rows
        .iter()
        .rev()
        .find(|emit| emit["op"] == "frame")
        .unwrap();
    let chase_id = store["data"]["activeChasers"][0]["id"].to_string();
    rest_fills.borrow_mut().insert("o1".into(), 0.4);

    engine
        .algo_op("chaser:terminate", &chase_id, 1200.0, WALL + 1200.0)
        .unwrap();
    assert_eq!(cancels_of(&commands, "o1"), 1);
    let done = emits(&mut engine);
    let complete = done
        .iter()
        .find(|emit| emit["op"] == "chaser:complete")
        .unwrap_or_else(|| panic!("no chaser:complete in {done:?}"));
    assert_eq!(complete["data"]["clientId"], "c1");
    assert_eq!(complete["data"]["filled"], 0.4);
}

#[test]
fn a_failed_command_keeps_its_kind_for_the_chaser() {
    let mut error = VenueError::new("HTTP transport request failed");
    error.kind = Some(safe_cex_engine::ErrorKind::Network);
    error.outcome = Some(safe_cex_engine::Outcome::Unknown);
    error.protection = Some(safe_cex_engine::error::Protection::Restored);
    let settled = completion_error(&error);
    assert_eq!(settled.protection, error.protection);
    assert_eq!(settled.kind, Some(safe_cex_engine::ErrorKind::Network));
    assert_eq!(settled.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(settled.message, "HTTP transport request failed");
}

/// A TWAP names only the slices a batch cancel left open, from the per-element results.
#[test]
fn a_failed_batch_keeps_its_per_element_results_for_the_twap() {
    use safe_cex_engine::write_plan::{
        AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult,
    };
    let element = |index| Element {
        index,
        client_order_id: None,
        role: None,
    };
    let elements = ElementOutcomes(vec![
        ElementOutcome {
            element: element(0),
            result: ElementResult::Applied {
                effect: AppliedEffect::Cancel,
                target_order_id: Some("order-a".into()),
                position_key: None,
            },
        },
        ElementOutcome {
            element: element(1),
            result: ElementResult::NotSent { error: None },
        },
    ]);
    let mut error = VenueError::new("order-b was refused");
    error.outcome = Some(safe_cex_engine::Outcome::Rejected);
    error.elements = Some(Box::new(elements.clone()));
    let settled = completion_error(&error);
    assert_eq!(settled.elements.as_deref(), Some(&elements));
}

/// LOCAL, no STOP: a requote's cancel is lost to the outage, the order fills
/// at the venue meanwhile, and the store has not caught up at the reconnect.
#[test]
fn a_requote_cancel_retried_through_an_outage_ends_with_the_fill() {
    let (mut engine, _commands, rest_fills) = engine_on("bybit");
    engine.algo_start("acct", 0.0, WALL).unwrap();
    engine.algo_op("chaser:start", BUY_ONE, 0.0, WALL).unwrap();
    engine.algo_advance(1100.0, WALL + 1100.0);
    emits(&mut engine);
    CANCELS_DOWN.set(true);
    engine.ws_message(1.0, "ticker 101", 1200.0).unwrap();
    let mut now = 1200.0;
    let mut seen = Vec::new();
    let mut step = |engine: &mut WasmEngine, until: f64, seen: &mut Vec<Value>| {
        while now < until {
            let _ = engine.take_frame_with(now, false, <[u8]>::to_vec);
            engine.algo_advance(now, WALL + now);
            seen.extend(emits(engine));
            now += 250.0;
        }
    };
    step(&mut engine, 30_000.0, &mut seen);
    let warnings = |seen: &[Value]| -> Vec<String> {
        seen.iter()
            .filter(|emit| emit["op"] == "warning")
            .map(|emit| emit["data"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    assert_eq!(warnings(&seen).len(), 1, "{seen:?}");
    rest_fills.borrow_mut().insert("o1".into(), 1.0);
    CANCELS_DOWN.set(false);
    step(&mut engine, 45_000.0, &mut seen);
    let told = warnings(&seen);
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[1].contains("filled 1 before its cancel"), "{told:?}");
    assert!(
        seen.iter().any(|emit| emit["op"] == "chaser:complete"),
        "{seen:?}"
    );
}

/// TEAL-836: the policy reads the account through the algos' port, the same before and after the
/// algos start (a projection of the engine store, then the running port's own store).
#[test]
fn enforced_risk_reads_the_account_through_the_algo_port() {
    let (mut engine, _, _) = engine_on("bybit");
    let opening = |symbol: &str| {
        serde_json::json!({
            "account": "acct", "symbol": symbol, "policy": {"mode": {"enabled": false}},
            "candidate": {"side": "buy", "legs": [{"price": 100.25, "nativeSize": 1, "marketFilled": true}]},
            "gateMode": "refuse", "now": WALL,
        })
        .to_string()
    };
    let answer = |engine: &WasmEngine, symbol: &str| -> Value {
        serde_json::from_str(&engine.enforced_risk_opening(&opening(symbol)).unwrap()).unwrap()
    };
    let before = answer(&engine, "BTCUSDT");
    assert_eq!(before["kind"], "decision", "{before}");
    assert_eq!(before["outcome"]["send"], true, "{before}");
    assert_eq!(answer(&engine, "ETHUSDT")["kind"], "noMarket");
    engine.algo_start("acct", 0.0, WALL).unwrap();
    assert_eq!(answer(&engine, "BTCUSDT"), before);
    // a frame the running port has not taken yet is already read
    engine.ws_message(1.0, "ticker 101", 1200.0).unwrap();
    let bid = engine
        .algos
        .read_store(&*engine.inner, |store| store.tickers["BTCUSDT"].bid);
    assert_eq!(bid, Some(101.0));

    let auto_stop = serde_json::json!({
        "account": "acct", "symbol": "BTCUSDT", "side": "long",
        "policy": {"mode": {"enabled": false}}, "now": WALL,
    });
    let planned: Value = serde_json::from_str(
        &engine
            .enforced_risk_auto_stop(&auto_stop.to_string())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(planned["kind"], "notPlanned", "{planned}");
}

/// TEAL-836: Auto SL's memory is the module's, as the web keeps it per page, so an engine
/// replaced for the same account keeps what the earlier one saw.
#[test]
fn enforced_risk_memory_outlives_the_engine() {
    let auto_stop = serde_json::json!({
        "account": "acct", "symbol": "BTCUSDT", "side": "long",
        "policy": {"mode": {"enabled": false}}, "now": WALL,
    })
    .to_string();
    let (engine, _, _) = engine_on("bybit");
    engine.enforced_risk_auto_stop(&auto_stop).unwrap();
    drop(engine);
    assert!(crate::enforced_risk_port::risk_session_started());
    let (replaced, _, _) = engine_on("bybit");
    replaced.enforced_risk_auto_stop(&auto_stop).unwrap();
    assert!(crate::enforced_risk_port::risk_session_started());
}

#[test]
fn the_slice_minimum_is_the_venues_own_and_unknown_markets_have_none() {
    let (engine, _) = engine();
    assert_eq!(
        engine.slice_minimum("BTCUSDT", true, false, 2),
        Some(vec![0.001, 0.001, 0.0])
    );
    VENUE_MINIMUM.with(|cell| cell.set(Some(0.01)));
    assert_eq!(
        engine.slice_minimum("BTCUSDT", true, false, 2),
        Some(vec![0.01, 0.01, 0.0])
    );
    VENUE_MINIMUM.with(|cell| cell.set(None));
    assert_eq!(engine.slice_minimum("NOPE", true, false, 2), None);
}

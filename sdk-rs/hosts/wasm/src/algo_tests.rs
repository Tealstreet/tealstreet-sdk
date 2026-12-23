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
    /// The venue states this minimum, finer than the market's 0.001, while set.
    static VENUE_MINIMUM: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
    /// Set while nothing streams BTCUSDT, and how the venue answers a read of its price.
    static UNSTREAMED: std::cell::Cell<Option<PriceRead>> = const { std::cell::Cell::new(None) };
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

struct TestVenue {
    commands: Rc<RefCell<Vec<Command>>>,
    next_order: u32,
    /// What a REST fills query reports per order id.
    rest_fills: RestFills,
}

impl Venue for TestVenue {
    type Pending = ();
    fn start(&mut self, _: &mut Cx<'_, ()>) {}
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, cx: &mut Cx<'_, ()>, _: SocketId, text: &str) {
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
        if let Some(last) = text.strip_prefix("price ") {
            let Some(PriceRead::Held(Some(command))) = UNSTREAMED.get() else {
                panic!("no price read is waiting");
            };
            return answer_price(cx, command, last.parse().unwrap());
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
    fn stale_tickers(&self, _: &safe_cex_engine::Store) -> Vec<String> {
        UNSTREAMED
            .get()
            .map(|_| "BTCUSDT".to_owned())
            .into_iter()
            .collect()
    }
    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, ()>,
        command: CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        assert!(
            matches!(&action, safe_cex_engine::VenueAction::ReadTicker { symbol } if symbol == "BTCUSDT")
        );
        self.commands
            .borrow_mut()
            .push(Command::Venue { command, action });
        match UNSTREAMED.get() {
            Some(PriceRead::At(last)) => answer_price(cx, command, last),
            Some(PriceRead::Fails) => cx.fail(
                command,
                VenueError::new("Couldn't read the price")
                    .outcome(safe_cex_engine::Outcome::NotSent),
            ),
            Some(PriceRead::Held(_)) => UNSTREAMED.set(Some(PriceRead::Held(Some(command)))),
            None => panic!("a live price is never read"),
        }
    }
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        match &command {
            Command::PlaceOrders {
                command: id,
                orders,
            } => {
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
                cx.done(*id, serde_json::to_string(&ids).unwrap());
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
    let settled = completion_error(&error);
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
    engine.store_mut().set_markets(vec![market()]);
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

fn exec(command: &str) -> String {
    serde_json::json!({"symbol": "BTCUSDT", "command": command, "reqId": "r"}).to_string()
}

fn reads(commands: &RefCell<Vec<Command>>) -> usize {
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
        assert_eq!(reads(&commands), 1, "{command}: {said:?}");
        let orders = placed(&commands);
        let first = orders
            .first()
            .unwrap_or_else(|| panic!("{command}: nothing placed, {said:?}"));
        wrong.extend((first != &expected).then(|| format!("{command}: {orders:?}")));
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[test]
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
        assert_eq!(reads(&commands), 1, "{command}: {said:?}");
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
fn a_command_that_uses_no_price_reads_none() {
    for (command, amount) in [("close", 10.0), ("close 50%", 5.0)] {
        let (_, commands, said) = unstreamed(PriceRead::Fails, "exec", &exec(command));
        assert_eq!(reads(&commands), 0, "{command}: {said:?}");
        assert_eq!(placed(&commands), [(OrderType::Market, None, None, amount)]);
    }
}

#[test]
fn an_exec_chain_waits_for_the_read_and_then_runs_in_order() {
    let (mut engine, commands, _) = unstreamed(
        PriceRead::Held(None),
        "exec",
        &exec("buy $500 at 1%; lev 3"),
    );
    assert_eq!((reads(&commands), commands.borrow().len()), (1, 1));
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
    assert!(reads(&commands) <= 4, "a failing read is not hammered");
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

/// The resting order stays: neither moved nor ended on a price nothing streams.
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

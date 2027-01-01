//! `close` says closed only when a current position list shows it gone (TEAL-1180).
#![cfg(not(target_arch = "wasm32"))]
use safe_cex_algos::{AccountPort, AlgoCx, AlgoStore, Change, CommandFuture, Scope};
use safe_cex_engine::engine::{Command, CommandId};
use safe_cex_engine::error::{Outcome, VenueError};
use safe_cex_engine::model::{
    Limits, Loaded, Market, MinMax, Order, OrderSide, OrderStatus, OrderType, Position,
    PositionMode, PositionSide, Precision, Ticker,
};
use safe_cex_exec::native::{ActionFenceError, ExecFactory};
use serde_json::{Value, json};
use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

#[derive(Clone, Copy, PartialEq)]
enum Read {
    /// The venue has no such read.
    None,
    Answers,
    Fails,
    Hangs,
    Skips,
    OtherShape,
}
struct Venue {
    store: RefCell<AlgoStore>,
    /// What the exchange itself holds, whatever the store says.
    truth: RefCell<Vec<(String, f64)>>,
    fill: f64,
    read: Read,
    /// The store loses its rows and its proof when a close is sent.
    resync: bool,
    /// A read puts its rows in the store, as the engine does; false while the store lags behind.
    lists: bool,
    /// The rows of reads that fail, which the store shows all the same, before any read answers.
    failing: RefCell<Vec<Vec<Position>>>,
    refuse: Vec<(&'static str, Outcome)>,
    null_reply: bool,
    /// What the reads answer in turn, before `read` decides; the last one stays.
    answers: RefCell<Vec<Value>>,
    sent: RefCell<Vec<(String, f64)>>,
    reads: Cell<u32>,
    events: RefCell<Vec<(String, Value)>>,
    next: Cell<u32>,
    expired: Cell<bool>,
}
fn market(symbol: &str) -> Market {
    Market {
        id: symbol.into(),
        symbol: symbol.into(),
        pretty_symbol: None,
        base: symbol.trim_end_matches("USDT").into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 1.,
            price: 0.0001,
        },
        limits: Limits {
            amount: MinMax { min: 1., max: 1e9 },
            leverage: MinMax { min: 1., max: 20. },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: None,
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: true,
        taker_fee: None,
        maker_fee: None,
    }
}
fn long(symbol: &str) -> Position {
    Position {
        id: symbol.into(),
        symbol: symbol.into(),
        side: PositionSide::Long,
        contracts: 100.,
        entry_price: 0.12,
        notional: 12.,
        leverage: 1.,
        margin_type: None,
        position_mode: Some(PositionMode::Hedged),
        unrealized_pnl: 0.,
        realized_pnl: None,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
    }
}
fn resting(amount: f64) -> Order {
    Order {
        id: "limit".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "XLMUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Sell,
        price: 0.1,
        amount,
        filled: 0.,
        remaining: amount,
        reduce_only: true,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}
impl Venue {
    fn new(symbols: &[&str]) -> Self {
        let mut store = AlgoStore {
            venue: "bitget".into(),
            unified_account: true,
            ..Default::default()
        };
        for symbol in ["XLMUSDT", "ADAUSDT"] {
            store.markets.insert(symbol.into(), market(symbol));
            let ticker = Ticker {
                symbol: symbol.into(),
                last: 0.12,
                mark: 0.12,
                ..Default::default()
            };
            store.tickers.insert(symbol.into(), ticker);
        }
        store.positions = symbols.iter().map(|s| long(s)).collect();
        store.loaded = Some(Loaded {
            positions: true,
            positions_complete: true,
            ..Default::default()
        });
        Self {
            store: RefCell::new(store),
            truth: RefCell::new(symbols.iter().map(|s| (s.to_string(), 100.)).collect()),
            fill: 1.,
            read: Read::None,
            resync: false,
            lists: true,
            failing: Default::default(),
            refuse: Vec::new(),
            null_reply: false,
            answers: Default::default(),
            sent: Default::default(),
            reads: Default::default(),
            events: Default::default(),
            next: Default::default(),
            expired: Default::default(),
        }
    }
    /// The store after a read: only a complete one ends "out of date", as Coinbase does.
    fn listed(&self, rows: Vec<Position>, complete: bool) {
        let mut store = self.store.borrow_mut();
        store.positions = rows;
        let loaded = store.loaded.as_mut().unwrap();
        loaded.positions_complete = complete;
        loaded.positions_stale &= !complete;
    }
    fn answer(&self) -> String {
        let mut answers = self.answers.borrow_mut();
        if !answers.is_empty() {
            let next = match answers.len() {
                1 => answers[0].clone(),
                _ => answers.remove(0),
            };
            return next.to_string();
        }
        let truth = self.truth.borrow();
        let open: Vec<_> = truth
            .iter()
            .filter(|(_, size)| *size > 0.)
            .map(|(symbol, size)| json!({"symbol":symbol,"side":"long","contracts":size}))
            .collect();
        match self.read {
            Read::Skips => json!({"skipped":["XLMUSDT"],"open":[]}).to_string(),
            Read::OtherShape => "[]".into(),
            _ => json!({"skipped":[],"open":open}).to_string(),
        }
    }
}
/// The port keeps its venue shared, so an accepted order can fill 50 ms later.
struct Port(Rc<Venue>);
impl AccountPort for Port {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.0.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        mpsc::unbounded_channel().1
    }
    fn next_command_id(&self) -> CommandId {
        self.0.next.set(self.0.next.get() + 1);
        self.0.next.get()
    }
    fn command(&self, command: Command) -> CommandFuture {
        let venue = self.0.clone();
        let Command::PlaceOrders { orders, .. } = command else {
            venue.reads.set(venue.reads.get() + 1);
            if !venue.failing.borrow().is_empty() {
                let rows = venue.failing.borrow_mut().remove(0);
                venue.listed(rows, false);
                return Box::pin(async { Err(VenueError::new("a row could not be mapped")) });
            }
            let answer = venue.answer();
            let read: Value = serde_json::from_str(&answer).unwrap();
            if venue.lists && read.is_object() && !matches!(venue.read, Read::Fails | Read::Hangs) {
                let modes = venue.store.borrow().positions.clone();
                let mode = |symbol: &Value| {
                    let row = modes.iter().find(|p| *symbol == *p.symbol);
                    row.and_then(|p| p.margin_type)
                };
                let rows = read["open"].as_array().unwrap().iter().map(|row| Position {
                    margin_type: mode(&row["symbol"]),
                    contracts: row["contracts"].as_f64().unwrap(),
                    side: match row["side"].as_str() {
                        Some("short") => PositionSide::Short,
                        _ => PositionSide::Long,
                    },
                    ..long(row["symbol"].as_str().unwrap())
                });
                let mut rows: Vec<_> = rows.collect();
                let skipped = read["skipped"].as_array().unwrap();
                let left_out = |p: &&Position| skipped.iter().any(|s| *s == *p.symbol);
                let kept = venue.store.borrow().positions.clone();
                rows.extend(kept.iter().filter(left_out).cloned());
                venue.listed(rows, skipped.is_empty());
            }
            return Box::pin(async move {
                match venue.read {
                    Read::Fails => Err(VenueError::new("down")),
                    Read::Hangs => std::future::pending().await,
                    _ => Ok(answer),
                }
            });
        };
        let order = &orders[0];
        assert_eq!(order.reduce_only, Some(true));
        let (symbol, amount) = (order.symbol.clone(), order.amount);
        venue.sent.borrow_mut().push((symbol.clone(), amount));
        if let Some((_, outcome)) = venue.refuse.iter().find(|(s, _)| *s == symbol) {
            let error = VenueError::new("refused").outcome(*outcome);
            return Box::pin(async move { Err(error) });
        }
        if venue.resync {
            let mut store = venue.store.borrow_mut();
            store.positions.clear();
            store.loaded = Some(Loaded::default());
        }
        let reply = if venue.null_reply {
            "null".to_owned()
        } else {
            json!([format!("{symbol}-id")]).to_string()
        };
        tokio::task::spawn_local(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut truth = venue.truth.borrow_mut();
            let held = truth.iter_mut().find(|(s, _)| *s == symbol).unwrap();
            held.1 -= amount * venue.fill;
            if !venue.resync {
                let mut store = venue.store.borrow_mut();
                store.positions.iter_mut().for_each(|p| {
                    if p.symbol == symbol && p.side == PositionSide::Long {
                        p.contracts = held.1;
                    }
                });
                store.positions.retain(|p| p.contracts > 0.);
                // As OKX's engine: the second position is listed once the first is gone.
                if held.1 <= 0.
                    && let Some(second) = store.second_positions.pop()
                {
                    held.1 = second.contracts;
                    store.positions.push(Position {
                        margin_type: Some(second.margin_type),
                        contracts: second.contracts,
                        ..long(&symbol)
                    });
                }
            }
        });
        Box::pin(async move { Ok(reply) })
    }
    fn emit(&self, op: &str, data: String) {
        let data = serde_json::from_str(&data).unwrap();
        self.0.events.borrow_mut().push((op.into(), data));
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            fresh_positions: self.0.read != Read::None,
            ..safe_cex_engine::Capabilities::BASE
        }
    }
}
fn start(venue: &Rc<Venue>, command: &str) -> AlgoCx {
    let port = Rc::new(Port(venue.clone()));
    let cx = AlgoCx::new(port.clone(), Scope::new());
    let fence = venue.clone();
    let fence = Rc::new(move || match fence.expired.get() {
        true => Err(ActionFenceError::Deadline),
        false => Ok(()),
    });
    let request = json!({"symbol":"XLMUSDT","command":command,"reqId":"r"});
    ExecFactory::default()
        .handle_guarded(&request.to_string(), &cx, port, fence)
        .unwrap();
    cx
}
fn result(venue: &Venue) -> Option<Value> {
    let events = venue.events.borrow();
    let result = events.iter().find(|(op, _)| op == "exec-result");
    result.map(|(_, data)| data.clone())
}
async fn run(venue: Venue, command: &str) -> (Rc<Venue>, Value) {
    run_again(Rc::new(venue), command).await
}
async fn run_again(venue: Rc<Venue>, command: &str) -> (Rc<Venue>, Value) {
    venue.events.borrow_mut().clear();
    LocalSet::new()
        .run_until(async {
            let _cx = start(&venue, command);
            for _ in 0..600 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if let Some(result) = result(&venue) {
                    return (venue.clone(), result);
                }
            }
            panic!("{command} never answered");
        })
        .await
}
fn said(venue: &Venue) -> String {
    let events = venue.events.borrow();
    let logs = events.iter().filter(|(op, _)| op == "exec-log");
    logs.filter_map(|(_, data)| data["message"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
fn failed_with(result: &Value, text: &str, outcome: &str) {
    assert_eq!(result["success"], false, "{result}");
    let error = result["error"].as_str().unwrap();
    assert!(error.contains(text), "{error}");
    assert_eq!(result["errorDetails"]["outcome"], outcome, "{result}");
}

#[tokio::test(start_paused = true)]
async fn a_close_succeeds_only_once_the_position_is_gone_and_says_which_kind_it_was() {
    for (command, text) in [
        ("close", "Positions closed"),
        ("close 100%", "Positions closed"),
        ("close 200%", "Positions closed"),
        ("close 70%", "Partial close placed"),
        ("close all", "Closed 1 open position(s)"),
        ("close longs 100%", "Closed 1 long position(s)"),
        (
            "close all 70%",
            "Partial close placed on 1 open position(s)",
        ),
    ] {
        let (venue, result) = run(Venue::new(&["XLMUSDT"]), command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
        assert_eq!(said(&venue), text, "{command}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_unfinished_close_fails_names_what_is_open_and_is_never_resent() {
    for (fill, text) in [
        (
            0.6,
            "Your XLMUSDT long is only partly closed: 40 of 100 is still open.",
        ),
        (0., "we haven’t seen it fill. 100 may still be open."),
        (0.997, "is only partly closed: 0.2"),
        (
            -0.5,
            "still open, and larger than before: 150, up from 100.",
        ),
    ] {
        for command in ["close", "close all", "close 100%"] {
            let mut venue = Venue::new(&["XLMUSDT"]);
            venue.fill = fill;
            let (venue, result) = run(venue, command).await;
            failed_with(&result, text, "unknown");
            assert_eq!(
                result["errorDetails"]["partialOrderIds"],
                json!(["XLMUSDT-id"])
            );
            assert_eq!(venue.sent.borrow().len(), 1);
            assert!(!said(&venue).contains("Positions closed"));
            let events = venue.events.borrow();
            assert!(events.iter().any(|(op, _)| op == "error"), "{command}");
        }
    }
}

const UNCONFIRMED: &str =
    "The close for XLMUSDT long was placed, but isn’t confirmed yet. It may still be open.";

#[tokio::test(start_paused = true)]
async fn an_emptied_store_or_a_read_that_proves_nothing_is_not_a_close() {
    for (resync, read) in [
        (true, Read::None),
        (false, Read::Fails),
        (false, Read::Hangs),
        (false, Read::Skips),
        (false, Read::OtherShape),
    ] {
        let mut venue = Venue::new(&["XLMUSDT"]);
        (venue.resync, venue.read) = (resync, read);
        let (venue, result) = run(venue, "close").await;
        failed_with(&result, UNCONFIRMED, "unknown");
        assert_eq!(venue.sent.borrow().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_side_seen_flat_is_asked_again_with_the_others() {
    let row = |symbol: &str| json!({"symbol":symbol,"side":"long","contracts":100.});
    for last in [
        json!({"skipped":[],"open":[row("XLMUSDT")]}),
        json!({"skipped":["XLMUSDT"],"open":[]}),
    ] {
        let mut venue = Venue::new(&["XLMUSDT", "ADAUSDT"]);
        venue.read = Read::Answers;
        let first = json!({"skipped":[],"open":[row("ADAUSDT")]});
        venue.answers = RefCell::new(vec![first, last]);
        let (venue, result) = run(venue, "close XLMUSDT,ADAUSDT").await;
        failed_with(&result, "XLMUSDT long", "unknown");
        assert!(!said(&venue).contains("Positions closed"));
        assert_eq!(venue.sent.borrow().len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_fresh_read_speaks_over_an_emptied_store() {
    let mut venue = Venue::new(&["XLMUSDT"]);
    (venue.resync, venue.read, venue.lists) = (true, Read::Answers, false);
    let (venue, result) = run(venue, "close").await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(
        venue.reads.get(),
        3,
        "for the other side, before the fill, after it"
    );
    let mut venue = Venue::new(&["XLMUSDT"]);
    (venue.resync, venue.read, venue.fill) = (true, Read::Answers, 0.6);
    venue.lists = false;
    let (_, result) = run(venue, "close").await;
    failed_with(&result, "40 of 100 is still open", "unknown");
}

#[tokio::test(start_paused = true)]
async fn a_cut_is_always_shown() {
    let cut =
        "Reduced from 100 to 50: 50 of your XLMUSDT position is reserved by 1 open close order";
    let venue = |unified| {
        let venue = Venue::new(&["XLMUSDT"]);
        venue.store.borrow_mut().unified_account = unified;
        venue.store.borrow_mut().orders = vec![resting(50.)];
        venue
    };
    let (sent, result) = run(venue(false), "close").await;
    assert_eq!(sent.sent.borrow()[0].1, 50.);
    failed_with(&result, cut, "unknown");
    failed_with(&result, "50 of 100 is still open", "unknown");
    let (sent, result) = run(venue(false), "close 70%").await;
    assert_eq!(result["success"], true);
    assert_eq!(
        said(&sent),
        format!(
            "{}\nPartial close placed",
            cut.replace("from 100 to 50", "from 70 to 20")
        )
    );
    let (sent, result) = run(venue(true), "close").await;
    assert_eq!(sent.sent.borrow()[0].1, 100.);
    assert_eq!(
        (result["success"].clone(), said(&sent)),
        (json!(true), "Positions closed".into())
    );
}

/// OKX can hold a cross and an isolated position on one side and we list one (TEAL-1317). Once it is
/// closed the other takes its place, which is not a close that failed.
#[tokio::test(start_paused = true)]
async fn closing_one_of_two_positions_on_a_side_says_the_other_is_still_open() {
    use safe_cex_engine::model::{MarginType, SecondPosition};
    let second = || {
        vec![SecondPosition {
            id: "XLMUSDT".into(),
            symbol: "XLMUSDT".into(),
            side: PositionSide::Long,
            margin_type: MarginType::Isolated,
            contracts: 40.,
        }]
    };
    // After a partial close the listed position still stands for both.
    let venue = Venue::new(&["XLMUSDT"]);
    venue.store.borrow_mut().second_positions = second();
    let (sent, result) = run(venue, "close 50%").await;
    assert_eq!(result["success"], true);
    assert_eq!(said(&sent), "Partial close placed");
    for (command, closed) in [
        ("close", "Positions closed"),
        ("close all", "Closed 1 open position(s)"),
    ] {
        for read in [Read::None, Read::Answers] {
            for (fill, success) in [(1., true), (0.5, false)] {
                let mut venue = Venue::new(&["XLMUSDT"]);
                (venue.read, venue.fill) = (read, fill);
                {
                    let mut store = venue.store.borrow_mut();
                    store.positions[0].margin_type = Some(MarginType::Cross);
                    store.second_positions = second();
                }
                let other = "Your other XLMUSDT long position (isolated, 40) is still open.";
                let (sent, result) = run(venue, command).await;
                assert_eq!(*sent.sent.borrow(), [("XLMUSDT".into(), 100.)], "{command}");
                assert_eq!(result["success"], success, "{command} {fill}: {result}");
                if success {
                    assert_eq!(said(&sent), format!("{closed}\n{other}"));
                } else {
                    failed_with(&result, other, "unknown");
                    failed_with(&result, "50 of 100 is still open", "unknown");
                }
            }
        }
    }
}

/// Float noise between the position and its rounded size must not turn a full close into a cut one.
#[tokio::test(start_paused = true)]
async fn half_a_step_short_is_still_a_full_close() {
    let venue = Venue::new(&["XLMUSDT"]);
    venue.store.borrow_mut().positions[0].contracts = 100.3;
    venue.store.borrow_mut().orders = vec![resting(50.)];
    let (venue, _) = run(venue, "close").await;
    assert_eq!(venue.sent.borrow()[0].1, 100.);
}

#[tokio::test(start_paused = true)]
async fn a_refused_leg_fails_the_command_without_hiding_the_accepted_ones() {
    for (command, refused, outcome) in [
        ("close all", Outcome::Rejected, "rejected"),
        ("close all", Outcome::Unknown, "unknown"),
        ("close XLMUSDT,ADAUSDT", Outcome::NotSent, "rejected"),
    ] {
        let mut venue = Venue::new(&["XLMUSDT", "ADAUSDT"]);
        venue.refuse = vec![("ADAUSDT", refused)];
        let (venue, result) = run(venue, command).await;
        failed_with(&result, "ADAUSDT: refused", outcome);
        assert_eq!(
            result["errorDetails"]["partialOrderIds"],
            json!(["XLMUSDT-id"])
        );
        assert_eq!(venue.sent.borrow().len(), 2);
    }
    // A sweep goes on past a refusal; named symbols stop at it.
    for (command, legs) in [("close all", 2), ("close XLMUSDT,ADAUSDT", 1)] {
        let mut venue = Venue::new(&["XLMUSDT", "ADAUSDT"]);
        venue.refuse = vec![("XLMUSDT", Outcome::Rejected)];
        let (venue, result) = run(venue, command).await;
        assert_eq!(result["success"], false);
        assert_eq!(result["errorDetails"]["outcome"], "rejected");
        assert_eq!(venue.sent.borrow().len(), legs, "{command}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_symbol_without_a_market_does_not_stop_a_sweep() {
    let venue = Venue::new(&["MISSING", "XLMUSDT"]);
    let (venue, result) = run(venue, "close all").await;
    assert_eq!(*venue.sent.borrow(), [("XLMUSDT".to_owned(), 100.)]);
    failed_with(&result, "MISSING: Market not found", "rejected");
}

#[tokio::test(start_paused = true)]
async fn an_empty_reply_is_unknown() {
    let mut venue = Venue::new(&["XLMUSDT"]);
    venue.null_reply = true;
    let (_, result) = run(venue, "close").await;
    failed_with(&result, "didn’t confirm this order", "unknown");
}

/// A list that is loaded but not proven complete.
fn incomplete(symbols: &[&str], read: Read) -> Venue {
    let mut venue = Venue::new(symbols);
    venue.read = read;
    venue.store.borrow_mut().loaded = Some(Loaded {
        positions: true,
        positions_complete: false,
        ..Default::default()
    });
    venue
}

#[tokio::test(start_paused = true)]
async fn a_close_that_matches_nothing_says_so_only_on_proof() {
    for (command, none) in [
        ("close", "No open position on XLMUSDT"),
        ("close 50%", "No open position on XLMUSDT"),
        ("close short", "No open short position on XLMUSDT"),
        ("close all", "No open positions"),
        ("close longs", "No open long positions"),
    ] {
        for venue in [Venue::new(&[]), incomplete(&[], Read::Answers)] {
            let (venue, result) = run(venue, command).await;
            assert_eq!(result["success"], true, "{command}: {result}");
            assert_eq!(said(&venue), none);
            assert!(venue.sent.borrow().is_empty());
        }
        for read in [Read::None, Read::Fails, Read::Hangs, Read::Skips] {
            let (venue, result) = run(incomplete(&[], read), command).await;
            let text = "so one may still be open. Nothing was closed. Check your positions.";
            failed_with(&result, text, "unknown");
            assert!(venue.sent.borrow().is_empty());
        }
    }
    // The read shows a position the store never lists.
    let mut venue = incomplete(&[], Read::Answers);
    venue.lists = false;
    venue.truth.borrow_mut().push(("XLMUSDT".into(), 100.));
    let (_, result) = run(venue, "close").await;
    failed_with(&result, "Nothing was closed", "unknown");
    let (venue, result) = run(Venue::new(&["XLMUSDT"]), "close XLMUSDT,ADAUSDT").await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(
        said(&venue),
        "Positions closed\nNo open position on ADAUSDT"
    );
}

#[tokio::test(start_paused = true)]
async fn an_incomplete_list_closes_what_it_shows_then_says_others_may_be_open() {
    let ada = |read| {
        let mut venue = incomplete(&["XLMUSDT"], read);
        venue.lists = false;
        venue.truth.borrow_mut().push(("ADAUSDT".into(), 100.));
        venue
    };
    for (command, read, text) in [
        (
            "close",
            Read::None,
            "Only one side is listed on XLMUSDT, but",
        ),
        (
            "close 50%",
            Read::None,
            "Only one side is listed on XLMUSDT, but",
        ),
        (
            "close all",
            Read::None,
            "so another position may still be open",
        ),
        ("close longs", Read::None, "so another long position may"),
        ("close all 50%", Read::None, "so another position may"),
        ("close all", Read::Answers, "so another position may"),
        (
            "close 50% XLMUSDT,ADAUSDT",
            Read::None,
            "No position is listed on ADAUSDT, but the position list couldn't be confirmed",
        ),
    ] {
        let (venue, result) = run(ada(read), command).await;
        failed_with(&result, text, "unknown");
        let ids = &result["errorDetails"]["partialOrderIds"];
        assert_eq!(ids, &json!(["XLMUSDT-id"]), "{command}");
        assert_eq!(venue.sent.borrow().len(), 1);
    }
    let oneway = || {
        let venue = Venue::new(&["XLMUSDT"]);
        venue.store.borrow_mut().positions[0].position_mode = Some(PositionMode::Oneway);
        venue
    };
    for (venue, command) in [
        (incomplete(&["XLMUSDT"], Read::Answers), "close all"),
        (ada(Read::Answers), "close"),
        (ada(Read::Answers), "close 50%"),
        (oneway(), "close"),
    ] {
        let (_, result) = run(venue, command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_expired_action_stops_waiting_and_claims_nothing() {
    let mut venue = Venue::new(&["XLMUSDT"]);
    venue.fill = 0.;
    let venue = Rc::new(venue);
    LocalSet::new()
        .run_until(async {
            let _cx = start(&venue, "close; buy $100");
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(result(&venue).is_none(), "still waiting for proof");
            venue.expired.set(true);
            tokio::time::sleep(Duration::from_millis(500)).await;
            let result = result(&venue).unwrap();
            failed_with(&result, "100 may still be open", "unknown");
            assert_eq!(venue.sent.borrow().len(), 1, "nothing after the close");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_position_only_the_read_shows_is_closed_too() {
    for (command, listed, legs, text) in [
        ("close", &[][..], 1, "Positions closed"),
        ("close 50%", &[], 1, "Partial close placed"),
        ("close all", &["XLMUSDT"], 2, "Closed 2 open position(s)"),
        ("close XLMUSDT,ADAUSDT", &["XLMUSDT"], 2, "Positions closed"),
    ] {
        let mut venue = incomplete(listed, Read::Answers);
        let truth = match legs {
            1 => vec!["XLMUSDT"],
            _ => vec!["XLMUSDT", "ADAUSDT"],
        };
        venue.truth = RefCell::new(truth.iter().map(|s| (s.to_string(), 100.)).collect());
        let (venue, result) = run(venue, command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
        assert_eq!(said(&venue), text, "{command}");
        assert_eq!(venue.sent.borrow().len(), legs, "each leg once: {command}");
    }
}

/// The engine's flag can be older than the position: where the exchange can be asked, it is.
#[tokio::test(start_paused = true)]
async fn a_fresh_read_speaks_over_the_complete_flag() {
    for command in ["close", "close all"] {
        let mut venue = Venue::new(&[]);
        venue.read = Read::Answers;
        venue.truth.borrow_mut().push(("XLMUSDT".into(), 100.));
        let (venue, result) = run(venue, command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
        assert_eq!(venue.sent.borrow().len(), 1);
        let mut venue = Venue::new(&[]);
        venue.read = Read::Fails;
        let (_, result) = run(venue, command).await;
        failed_with(&result, "Nothing was closed", "unknown");
    }
}

#[tokio::test(start_paused = true)]
async fn two_rows_of_one_leg_close_as_one() {
    let mut venue = Venue::new(&["XLMUSDT", "XLMUSDT"]);
    (venue.fill, venue.read) = (0.5, Read::Answers);
    venue.truth.replace(vec![("XLMUSDT".into(), 200.)]);
    let (venue, result) = run(venue, "close").await;
    assert_eq!(venue.sent.borrow().len(), 2);
    failed_with(&result, "100 of 200 is still open", "unknown");
}

/// Hedge mode: the other side stays open, and neither blocks nor proves this one.
#[tokio::test(start_paused = true)]
async fn closing_one_side_ignores_the_other() {
    let row = |side: &str| json!({"symbol":"XLMUSDT","side":side,"contracts":100.});
    let hedged = |read, open: Value| {
        let mut venue = Venue::new(&["XLMUSDT"]);
        venue.read = read;
        if read == Read::Answers {
            venue.answers = RefCell::new(vec![json!({"skipped":[],"open":open})]);
        }
        let mut short = long("XLMUSDT");
        short.side = PositionSide::Short;
        venue.store.borrow_mut().positions.push(short);
        venue
    };
    for venue in [
        hedged(Read::None, Value::Null),
        hedged(Read::Answers, json!([row("short")])),
    ] {
        let (venue, result) = run(venue, "close long").await;
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(said(&venue), "Positions closed");
        assert_eq!(*venue.sent.borrow(), [("XLMUSDT".to_owned(), 100.)]);
        let left = &venue.store.borrow().positions;
        assert!(left.iter().all(|p| p.side == PositionSide::Short) && left.len() == 1);
    }
    let venue = hedged(Read::Answers, json!([row("long"), row("short")]));
    let (_, result) = run(venue, "close long").await;
    failed_with(&result, "XLMUSDT long was accepted, but", "unknown");
    assert!(!result["error"].as_str().unwrap().contains("short"));
}

/// The engine keeps the complete flag when the private stream drops: only the stale one says it is old.
fn out_of_date(symbols: &[&str], read: Read) -> Venue {
    let mut venue = Venue::new(symbols);
    venue.read = read;
    let mut store = venue.store.borrow_mut();
    store.loaded.as_mut().unwrap().positions_stale = true;
    for position in &mut store.positions {
        position.position_mode = Some(PositionMode::Oneway);
    }
    drop(store);
    venue
}

#[tokio::test(start_paused = true)]
async fn an_out_of_date_list_never_says_nothing_is_open() {
    for command in [
        "close",
        "close short",
        "close all",
        "close longs",
        "close 50%",
    ] {
        let (venue, result) = run(out_of_date(&[], Read::None), command).await;
        failed_with(
            &result,
            "the position list couldn't be confirmed",
            "unknown",
        );
        failed_with(&result, "Nothing was closed", "unknown");
        assert!(!said(&venue).contains("No open"), "{command}");
        let (venue, result) = run(out_of_date(&[], Read::Answers), command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
        assert!(said(&venue).contains("No open"), "{command}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_out_of_date_list_does_not_prove_a_close() {
    let (venue, result) = run(out_of_date(&["XLMUSDT"], Read::None), "close").await;
    assert_eq!(venue.sent.borrow().len(), 1);
    failed_with(&result, UNCONFIRMED, "unknown");
    // The listed side is gone and nothing says the other one is not open.
    let (_, result) = run(out_of_date(&["XLMUSDT"], Read::Answers), "close").await;
    assert_eq!(result["success"], true, "{result}");
    let short = json!([{"symbol":"XLMUSDT","side":"short","contracts":100.}]);
    let mut venue = out_of_date(&["XLMUSDT"], Read::Answers);
    venue.lists = false;
    venue
        .answers
        .replace(vec![json!({"skipped":[],"open":short})]);
    let (_, result) = run(venue, "close").await;
    failed_with(&result, "the other may still be open", "unknown");
}

#[tokio::test(start_paused = true)]
async fn a_partial_close_reads_an_out_of_date_size_first() {
    for command in ["close 50%", "close all 50%"] {
        let venue = out_of_date(&["XLMUSDT"], Read::Answers);
        venue.truth.borrow_mut()[0].1 = 60.;
        let (venue, _) = run(venue, command).await;
        assert_eq!(venue.reads.get(), 1, "{command}");
        assert_eq!(*venue.sent.borrow(), [("XLMUSDT".to_owned(), 30.)]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_part_of_an_out_of_date_size_is_not_sent_without_a_read() {
    let parts = [
        "close 50%",
        "close long 50%",
        "close $5",
        "close all 50%",
        "close longs 50%",
    ];
    for (read, cause) in [
        (Read::None, "the position list is out of date."),
        (Read::Fails, "down."),
        (Read::Hangs, "the exchange didn’t answer in time."),
        (Read::OtherShape, "Invalid positions read result."),
        (Read::Skips, "the exchange’s answer left it out."),
    ] {
        for command in parts {
            let (venue, result) = run(out_of_date(&["XLMUSDT"], read), command).await;
            let text =
                format!("Couldn’t read your XLMUSDT position, so the close wasn’t sent: {cause}");
            // A sweep whose list left a symbol out can't say nothing else is open.
            let others = matches!(read, Read::Skips)
                && (command.contains("all") || command.contains("longs"));
            let outcome = if others { "unknown" } else { "notSent" };
            failed_with(&result, &text, outcome);
            assert!(venue.sent.borrow().is_empty(), "{command}");
        }
        for command in ["close 100%", "close all 100%"] {
            let (venue, _) = run(out_of_date(&["XLMUSDT"], read), command).await;
            assert_eq!(*venue.sent.borrow(), [("XLMUSDT".to_owned(), 100.)]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_part_waiting_for_its_size_is_not_sent_at_the_deadline() {
    let venue = Rc::new(out_of_date(&["XLMUSDT"], Read::Hangs));
    LocalSet::new()
        .run_until(async {
            let _cx = start(&venue, "close 50%");
            tokio::time::sleep(Duration::from_millis(300)).await;
            venue.expired.set(true);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let result = result(&venue).expect("answered at the deadline");
            failed_with(
                &result,
                "so the close wasn’t sent: This action expired",
                "notSent",
            );
            assert!(venue.sent.borrow().is_empty());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_later_read_proves_what_the_first_one_could_not() {
    let flat = || json!({"skipped":[],"open":[]});
    let other = json!({"skipped":[],"open":[{"symbol":"ADAUSDT","side":"long","contracts":100.}]});
    for command in ["close", "close all"] {
        let mut venue = Venue::new(&["XLMUSDT"]);
        venue.read = Read::Answers;
        venue.answers.replace(vec![json!([]), flat()]);
        let (_, result) = run(venue, command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
    }
    let mut venue = Venue::new(&["XLMUSDT"]);
    venue.read = Read::Answers;
    venue.answers.replace(vec![json!([]), other]);
    let (_, result) = run(venue, "close all").await;
    failed_with(&result, "another position may still be open", "unknown");
}

#[tokio::test(start_paused = true)]
async fn a_whole_close_says_what_rounding_left() {
    for command in ["close", "close 100%", "close 100%pos", "close all 100%"] {
        let venue = Venue::new(&["XLMUSDT"]);
        venue.store.borrow_mut().positions[0].contracts = 100.3;
        venue.truth.borrow_mut()[0].1 = 100.3;
        let (venue, result) = run(venue, command).await;
        assert_eq!(venue.sent.borrow()[0].1, 100.);
        failed_with(&result, "is only partly closed: 0.", "unknown");
        assert!(!said(&venue).contains("Partial close placed"), "{command}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_close_stops_the_steps_after_it_and_names_them() {
    let skipped = "Chain stopped after a failed step. Not run: buy $100; echo done";
    for head in ["close", "c", "close all"] {
        let mut venue = Venue::new(&["XLMUSDT"]);
        venue.fill = 0.;
        let (venue, result) = run(venue, &format!("{head}; buy $100; echo done")).await;
        failed_with(&result, "100 may still be open", "unknown");
        failed_with(&result, skipped, "unknown");
        assert_eq!(venue.sent.borrow().len(), 1, "nothing after {head}");
        let events = venue.events.borrow();
        let mut errors = events.iter().filter(|(op, _)| op == "error");
        assert!(errors.any(|(_, data)| data.as_str().unwrap().contains(skipped)));
    }
    // Refused before anything is sent: the same rule.
    let venue = Venue::new(&["XLMUSDT"]);
    let mut short = long("XLMUSDT");
    short.side = PositionSide::Short;
    venue.store.borrow_mut().positions.push(short);
    let (venue, result) = run(venue, "close 50%; echo done").await;
    assert!(venue.sent.borrow().is_empty());
    let error = result["error"].as_str().unwrap();
    assert!(
        error.contains("Multiple positions") && error.contains("Not run: echo done"),
        "{error}"
    );
    let (venue, result) = run(Venue::new(&["XLMUSDT"]), "close; echo done").await;
    assert_eq!(result["success"], true, "{result}");
    assert!(said(&venue).contains("done"), "a proven close goes on");
}

#[tokio::test(start_paused = true)]
async fn an_expired_action_does_not_wait_for_a_read() {
    let mut venue = Venue::new(&["XLMUSDT"]);
    venue.read = Read::Hangs;
    let venue = Rc::new(venue);
    LocalSet::new()
        .run_until(async {
            let _cx = start(&venue, "close; buy $100");
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(venue.reads.get(), 1, "a read is out");
            assert!(result(&venue).is_none());
            venue.expired.set(true);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let result = result(&venue).expect("ends at the deadline, not at the read's limit");
            failed_with(&result, "Not run: buy $100.", "unknown");
            assert_eq!(venue.sent.borrow().len(), 1);
        })
        .await;
}

/// Coinbase US futures: a close there is a plain order, so past the position's size it opens the other side.
fn plain_closes(symbols: &[&str], read: Read) -> Venue {
    let venue = out_of_date(symbols, read);
    let mut store = venue.store.borrow_mut();
    let markets = store.markets.values_mut();
    markets.for_each(|market| market.reduce_only_market = false);
    drop(store);
    venue
}
fn held(venue: &Venue, size: f64) {
    venue.truth.borrow_mut()[0].1 = size;
}
fn answers(venue: &Venue, side: &str, size: f64) {
    let row = json!({"symbol":"XLMUSDT","side":side,"contracts":size});
    *venue.answers.borrow_mut() = vec![json!({"skipped":[],"open":[row]})];
}

#[tokio::test(start_paused = true)]
async fn a_plain_close_from_an_out_of_date_list_is_sized_from_a_read_first() {
    for command in [
        "close",
        "close long",
        "close 100%",
        "close all",
        "close longs",
    ] {
        let venue = plain_closes(&["XLMUSDT"], Read::Answers);
        held(&venue, 40.);
        let (venue, result) = run(venue, command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
        assert_eq!(*venue.sent.borrow(), [("XLMUSDT".into(), 40.)], "{command}");
    }
    let venue = plain_closes(&["XLMUSDT"], Read::Answers);
    held(&venue, 40.);
    let (venue, _) = run(venue, "close 50%").await;
    assert_eq!(*venue.sent.borrow(), [("XLMUSDT".into(), 20.)]);
}

#[tokio::test(start_paused = true)]
async fn a_plain_close_sends_nothing_once_the_side_is_closed_or_flipped() {
    for (command, text) in [
        ("close", "No open position on XLMUSDT"),
        ("close all", "No open positions"),
    ] {
        let venue = plain_closes(&["XLMUSDT"], Read::Answers);
        held(&venue, 0.);
        let (venue, result) = run(venue, command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
        assert_eq!(said(&venue), text);
        assert!(venue.sent.borrow().is_empty());
    }
    for command in ["close", "close all", "close 50%", "close all 50%"] {
        let venue = plain_closes(&["XLMUSDT"], Read::Answers);
        answers(&venue, "short", 30.);
        let (venue, result) = run(venue, command).await;
        failed_with(&result, "Your XLMUSDT position is now short", "notSent");
        assert!(venue.sent.borrow().is_empty(), "{command}");
    }
    let venue = plain_closes(&["XLMUSDT"], Read::Answers);
    held(&venue, 0.);
    let (venue, _) = run(venue, "close long").await;
    assert_eq!(said(&venue), "No open long position on XLMUSDT");
}

#[tokio::test(start_paused = true)]
async fn a_plain_close_whose_read_fails_or_hangs_is_not_sent_and_says_why() {
    for command in [
        "close",
        "close long",
        "close all",
        "close 50%",
        "close all 50%",
    ] {
        for (read, cause) in [
            (Read::Fails, "the close wasn’t sent: down."),
            (Read::Hangs, "the exchange didn’t answer in time."),
            (Read::OtherShape, "Invalid positions read result."),
            (Read::Skips, "the exchange’s answer left it out."),
        ] {
            let (venue, result) = run(plain_closes(&["XLMUSDT"], read), command).await;
            // A sweep whose list left a symbol out can't say nothing else is open.
            let others = matches!(read, Read::Skips) && command.contains("all");
            failed_with(&result, cause, if others { "unknown" } else { "notSent" });
            assert!(venue.sent.borrow().is_empty(), "{command}");
        }
    }
}

/// A failed read still shows the rows it could map, and the old row of the one it could not.
#[tokio::test(start_paused = true)]
async fn a_plain_close_after_a_failed_read_reads_again() {
    for command in ["close", "close long", "close all", "nuke pos"] {
        let venue = plain_closes(&["XLMUSDT"], Read::Answers);
        held(&venue, 40.);
        let old = || vec![long("XLMUSDT")];
        let fails = if command == "nuke pos" { 20 } else { 2 };
        venue.failing.replace((0..fails).map(|_| old()).collect());
        let mut venue = Rc::new(venue);
        for _ in 0..2 {
            let result;
            (venue, result) = run_again(venue, command).await;
            assert_eq!(result["success"], false, "{command}: {result}");
            let why = result.to_string();
            assert!(why.contains("a row could not be mapped"), "{why}");
            assert!(venue.sent.borrow().is_empty(), "{command}");
        }
        venue.failing.borrow_mut().clear();
        let (venue, result) = run_again(venue, command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
        assert_eq!(*venue.sent.borrow(), [("XLMUSDT".into(), 40.)], "{command}");
    }
}

/// The row maps only on the second read, which shows the other side open.
#[tokio::test(start_paused = true)]
async fn a_side_that_changed_is_never_called_closed_after_a_failed_read() {
    for command in ["close", "close all"] {
        let venue = plain_closes(&["XLMUSDT"], Read::Answers);
        venue.failing.replace(vec![vec![long("XLMUSDT")]]);
        answers(&venue, "short", 30.);
        let (venue, _) = run(venue, command).await;
        let (venue, result) = run_again(venue, command).await;
        failed_with(&result, "Your XLMUSDT position is now short", "notSent");
        assert!(venue.sent.borrow().is_empty() && !said(&venue).contains("closed"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_plain_close_waits_only_until_the_actions_deadline() {
    let venue = Rc::new(plain_closes(&["XLMUSDT"], Read::Hangs));
    LocalSet::new()
        .run_until(async {
            let _cx = start(&venue, "close");
            tokio::time::sleep(Duration::from_millis(300)).await;
            venue.expired.set(true);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let result = result(&venue).expect("answered at the deadline");
            assert_eq!(result["success"], false);
            assert_eq!(result["errorDetails"]["outcome"], "notSent", "{result}");
            assert!(venue.sent.borrow().is_empty());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn only_a_plain_close_from_an_out_of_date_list_waits() {
    // A real reduce-only flag: sent at once, even with the read down.
    let (venue, _) = run(out_of_date(&["XLMUSDT"], Read::Fails), "close").await;
    assert_eq!(venue.sent.borrow().len(), 1);
    // A current list, and a venue with nothing to ask.
    let venue = plain_closes(&["XLMUSDT"], Read::Fails);
    let current = Loaded {
        positions: true,
        positions_complete: true,
        ..Default::default()
    };
    venue.store.borrow_mut().loaded = Some(current);
    let (venue, _) = run(venue, "close").await;
    assert_eq!(venue.sent.borrow().len(), 1);
    let (venue, _) = run(plain_closes(&["XLMUSDT"], Read::None), "close").await;
    assert_eq!(venue.sent.borrow().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn nuke_never_succeeds_from_an_out_of_date_list() {
    let (venue, result) = run(out_of_date(&["XLMUSDT"], Read::None), "nuke pos").await;
    assert_eq!(venue.sent.borrow().len(), 1);
    assert_eq!(result["success"], false, "{result}");
    let error = result["error"].as_str().unwrap();
    assert!(
        error.contains("couldn’t confirm all positions were closed"),
        "{error}"
    );
    let (_, result) = run(Venue::new(&["XLMUSDT"]), "nuke pos").await;
    assert_eq!(result["success"], true, "{result}");
}

#[tokio::test(start_paused = true)]
async fn nuke_reads_before_a_plain_close_from_an_out_of_date_list() {
    let venue = plain_closes(&["XLMUSDT"], Read::Answers);
    held(&venue, 40.);
    let (venue, result) = run(venue, "nuke pos").await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(*venue.sent.borrow(), [("XLMUSDT".into(), 40.)]);
    let venue = plain_closes(&["XLMUSDT"], Read::Answers);
    held(&venue, 0.);
    let (venue, result) = run(venue, "nuke pos").await;
    assert_eq!(result["success"], true, "{result}");
    assert!(venue.sent.borrow().is_empty());
    for (read, cause) in [
        (Read::Fails, "down"),
        (Read::Hangs, "didn’t answer in time"),
    ] {
        let (venue, result) = run(plain_closes(&["XLMUSDT"], read), "nuke pos").await;
        assert_eq!(result["success"], false, "{result}");
        assert!(venue.sent.borrow().is_empty());
        let leg = &result["errorDetails"]["failedLegs"][1];
        assert_eq!(leg["outcome"], "notSent", "{result}");
        let text = leg["message"].as_str().unwrap();
        assert!(
            text.starts_with("XLMUSDT close: not sent, ") && text.contains(cause),
            "{text}"
        );
    }
}

/// An account holding `held` XLMUSDT, whose lot is 1.
fn holding(held: f64) -> Venue {
    let venue = Venue::new(&["XLMUSDT"]);
    venue.store.borrow_mut().positions[0].contracts = held;
    venue.truth.borrow_mut()[0].1 = held;
    venue
}

#[tokio::test(start_paused = true)]
async fn a_close_under_one_lot_is_sent_only_for_the_whole_position() {
    for command in ["close", "close 100%", "close long", "close all", "close $5"] {
        let (venue, result) = run(holding(0.3), command).await;
        assert_eq!(*venue.sent.borrow(), [("XLMUSDT".to_owned(), 0.3)]);
        assert_eq!(result["success"], true, "{command}: {result}");
    }
    for (held, command) in [
        (0.6, "close 50%"),
        (0.6, "close all 50%"),
        (3., "close 10%"),
    ] {
        let (venue, result) = run(holding(held), command).await;
        assert!(venue.sent.borrow().is_empty(), "{command}");
        failed_with(&result, "below the venue lot step", "notSent");
    }
}

#[tokio::test(start_paused = true)]
async fn a_close_under_one_lot_is_not_sent_from_an_out_of_date_list() {
    let text = "Your XLMUSDT position is out of date, so this close under one lot wasn’t sent. Try again in a moment.";
    for command in ["close", "close 100%", "close all"] {
        let venue = holding(0.3);
        venue
            .store
            .borrow_mut()
            .loaded
            .as_mut()
            .unwrap()
            .positions_stale = true;
        let (venue, result) = run(venue, command).await;
        assert!(venue.sent.borrow().is_empty(), "{command}");
        assert!(
            result["error"].as_str().unwrap().contains(text),
            "{command}: {result}"
        );
    }
}

/// A plain close under one lot reads first too, and that current list then proves it is whole.
#[tokio::test(start_paused = true)]
async fn a_plain_close_under_one_lot_from_an_out_of_date_list_reads_first() {
    for command in ["close", "close all", "nuke pos"] {
        let venue = plain_closes(&["XLMUSDT"], Read::Answers);
        held(&venue, 0.3);
        let (venue, result) = run(venue, command).await;
        assert_eq!(result["success"], true, "{command}: {result}");
        assert_eq!(*venue.sent.borrow(), [("XLMUSDT".into(), 0.3)], "{command}");
        let (venue, _) = run(plain_closes(&["XLMUSDT"], Read::Fails), command).await;
        assert!(venue.sent.borrow().is_empty(), "{command}");
    }
}

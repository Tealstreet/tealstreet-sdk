//! `be` never leaves a position without a stop it had (TEAL-1179).
#![cfg(not(target_arch = "wasm32"))]
use safe_cex_algos::{AccountPort, AlgoCx, AlgoStore, Change, CommandFuture, Scope};
use safe_cex_engine::engine::{Command, CommandId};
use safe_cex_engine::error::{Outcome, Protection, VenueError};
use safe_cex_engine::model::{
    Limits, Market, MinMax, Order, OrderExtra, OrderSide, OrderStatus, OrderType, Position,
    PositionSide, Precision, Ticker,
};
use safe_cex_exec::native::{ActionFenceError, ExecFactory};
use serde_json::{Value, json};
use std::cell::{Cell, Ref, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

/// What an accepted command does to the order list.
type Edit = Box<dyn FnOnce(&mut Vec<Order>)>;
/// How the exchange answers one command; without a script it does what it is asked.
enum Answer {
    Fail(VenueError),
    /// Accepted, but the order list does not show it.
    Unlisted,
}
/// An exchange holding one long BTCUSDT position. Every command and every change of its order
/// list checks that the long still has a stop.
struct Venue {
    store: RefCell<AlgoStore>,
    script: RefCell<VecDeque<Answer>>,
    sent: RefCell<Vec<String>>,
    events: RefCell<Vec<(String, Value)>>,
    next: Cell<u32>,
    had_stop: bool,
    /// The side that closes the position `be` protects.
    closes: OrderSide,
    /// The exchange holds one whole-position stop: a second placement is a test failure.
    one_whole_stop: bool,
}
fn order(id: &str, side: OrderSide, price: f64, amount: f64) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::StopLoss,
        side,
        price,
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
fn stop(id: &str, price: f64, amount: f64) -> Order {
    order(id, OrderSide::Sell, price, amount)
}
fn position(side: PositionSide, entry_price: f64) -> Position {
    Position {
        id: format!("{side:?}"),
        symbol: "BTCUSDT".into(),
        side,
        contracts: 0.02,
        entry_price,
        notional: 1000.,
        leverage: 2.,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.,
        realized_pnl: None,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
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
            price: 0.1,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 1000.,
            },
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
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}
impl Venue {
    /// Long from 50000 with the market at 51000, so break-even is a stop.
    fn new(name: &str, orders: Vec<Order>) -> Self {
        let mut store = AlgoStore {
            venue: name.into(),
            positions: vec![position(PositionSide::Long, 50_000.)],
            ..Default::default()
        };
        store.markets.insert("BTCUSDT".into(), market());
        store.tickers.insert(
            "BTCUSDT".into(),
            Ticker {
                symbol: "BTCUSDT".into(),
                last: 51_000.,
                mark: 51_000.,
                ..Default::default()
            },
        );
        store.orders = orders;
        let mut venue = Self {
            store: RefCell::new(store),
            script: RefCell::default(),
            sent: RefCell::default(),
            events: RefCell::default(),
            next: Cell::new(0),
            had_stop: false,
            closes: OrderSide::Sell,
            one_whole_stop: name != "bingx",
        };
        venue.had_stop = venue.has_stop();
        venue
    }
    /// Break-even above the market, where it can only be a take profit.
    fn underwater(orders: Vec<Order>) -> Self {
        let venue = Self::new("okx", orders);
        venue.store.borrow_mut().positions[0].entry_price = 52_000.;
        venue
    }
    fn short(name: &str, entry_price: f64, orders: Vec<Order>) -> Self {
        let mut venue = Self::new(name, orders);
        venue.store.borrow_mut().positions = vec![position(PositionSide::Short, entry_price)];
        venue.closes = OrderSide::Buy;
        venue.had_stop = venue.has_stop();
        venue
    }
    fn answers(self, answers: impl IntoIterator<Item = Answer>) -> Self {
        self.script.borrow_mut().extend(answers);
        self
    }
    fn fails(self, error: VenueError) -> Self {
        self.answers([Answer::Fail(error)])
    }
    fn has_stop(&self) -> bool {
        self.store.borrow().orders.iter().any(|o| {
            o.symbol == "BTCUSDT" && o.kind == OrderType::StopLoss && o.side == self.closes
        })
    }
    fn check(&self) {
        assert!(
            !self.had_stop || self.has_stop(),
            "the position lost its stop after {:?}",
            self.sent.borrow()
        );
    }
    fn list(&self, order: Order) {
        self.store.borrow_mut().orders.push(order);
        self.check();
    }
    fn rows(&self) -> Vec<(String, f64)> {
        let store = self.store.borrow();
        store
            .orders
            .iter()
            .map(|o| (o.id.clone(), o.price))
            .collect()
    }
    fn sent(&self) -> Vec<String> {
        self.sent.borrow().clone()
    }
    fn apply(&self, command: Command) -> Result<String, VenueError> {
        let (text, change): (String, Edit) = match command {
            Command::PlaceOrders { orders, .. } => {
                assert_eq!(orders.len(), 1);
                let sent = &orders[0];
                assert_eq!((sent.amount, sent.reduce_only), (0., Some(true)));
                let price = sent.trigger_price.unwrap();
                assert_eq!(sent.price, Some(price));
                let mut new = order("new", sent.side, price, sent.amount);
                new.kind = sent.kind;
                assert!(
                    !self.one_whole_stop
                        || !self.store.borrow().orders.iter().any(|o| {
                            o.status == OrderStatus::Open
                                && o.amount == 0.
                                && o.kind == new.kind
                                && o.side == new.side
                                && o.extra.is_none()
                        }),
                    "a second whole-position stop was placed"
                );
                let kind = if new.kind == OrderType::TakeProfit {
                    "tp"
                } else {
                    "stop"
                };
                (
                    format!("place {kind} {price}"),
                    Box::new(move |rows| rows.push(new)),
                )
            }
            Command::AmendOrder {
                id, price, amount, ..
            } => {
                assert_eq!(amount, None);
                let price = price.unwrap();
                (
                    format!("edit {id} {price}"),
                    Box::new(move |rows| {
                        rows.iter_mut().find(|o| o.id == id).unwrap().price = price;
                    }),
                )
            }
            Command::CancelOrders { ids, .. } => (
                format!("cancel {}", ids.join(",")),
                Box::new(move |rows| rows.retain(|o| !ids.contains(&o.id))),
            ),
            other => panic!("unexpected {other:?}"),
        };
        self.sent.borrow_mut().push(text);
        let answer = self.script.borrow_mut().pop_front();
        match answer {
            Some(Answer::Fail(error)) => return Err(error),
            Some(Answer::Unlisted) => {}
            None => change(&mut self.store.borrow_mut().orders),
        }
        self.check();
        Ok(r#"["new"]"#.into())
    }
}
impl AccountPort for Venue {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        mpsc::unbounded_channel().1
    }
    fn next_command_id(&self) -> CommandId {
        self.next.set(self.next.get() + 1);
        self.next.get()
    }
    fn command(&self, command: Command) -> CommandFuture {
        let reply = self.apply(command);
        Box::pin(async move { reply })
    }
    fn emit(&self, op: &str, data: String) {
        let data = serde_json::from_str(&data).unwrap();
        self.events.borrow_mut().push((op.into(), data));
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities::BASE
    }
}

struct Run {
    venue: Rc<Venue>,
    cx: AlgoCx,
    expired: Rc<Cell<bool>>,
}
impl Run {
    fn start(venue: Venue, command: &str) -> Self {
        let venue = Rc::new(venue);
        let cx = AlgoCx::new(venue.clone(), Scope::new());
        let expired = Rc::new(Cell::new(false));
        let fence = {
            let expired = expired.clone();
            Rc::new(move || match expired.get() {
                true => Err(ActionFenceError::Deadline),
                false => Ok(()),
            })
        };
        let payload = json!({"symbol":"BTCUSDT","command":command,"reqId":"r"}).to_string();
        ExecFactory::default()
            .handle_guarded(&payload, &cx, venue.clone(), fence)
            .unwrap();
        Self { venue, cx, expired }
    }
    async fn wait(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    fn result(&self) -> Option<Value> {
        let events = self.venue.events.borrow();
        let mut results = events.iter().filter(|(op, _)| op == "exec-result");
        let result = results.next().map(|(_, data)| data.clone());
        assert!(results.next().is_none());
        result
    }
    fn said(&self) -> String {
        let events = self.venue.events.borrow();
        let logs = events.iter().filter(|(op, _)| op == "exec-log");
        logs.map(|(_, data)| data["message"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }
    async fn finish(&self) -> Value {
        for _ in 0..200 {
            if let Some(result) = self.result() {
                self.venue.check();
                self.cx.scope.dispose();
                return result;
            }
            self.wait(100).await;
        }
        panic!("no result after 20 s");
    }
    async fn ok(&self) -> String {
        let result = self.finish().await;
        assert_eq!(result["success"], true, "{result}");
        self.said()
    }
    /// The failure's text and outcome; it must also reach the `error` channel once.
    async fn error(&self) -> (String, String) {
        let result = self.finish().await;
        assert_eq!(result["success"], false, "{result}");
        let error = result["error"].as_str().unwrap().to_owned();
        let events = self.venue.events.borrow();
        let notices: Vec<_> = events.iter().filter(|(op, _)| op == "error").collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].1, json!(error));
        let outcome = result["errorDetails"]["outcome"].as_str().unwrap();
        (error, outcome.to_owned())
    }
}
fn refusal(outcome: Outcome) -> VenueError {
    VenueError::new("venue said no").outcome(outcome)
}
fn protection(outcome: Outcome, protection: Protection) -> VenueError {
    let mut error = refusal(outcome);
    error.protection = Some(protection);
    error
}
async fn local(test: impl Future<Output = ()>) {
    LocalSet::new().run_until(test).await;
}
fn row(id: &str, price: f64) -> (String, f64) {
    (id.into(), price)
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_covers_the_position_is_edited_and_never_joined_by_a_second() {
    local(async {
        // OKX lists a market stop with a limit price of -1.
        let mut okx = stop("sl", 47_000., 0.);
        okx.extra = Some(OrderExtra {
            conditional_order_price: Some(-1.),
            ..Default::default()
        });
        for old in [stop("sl", 47_000., 0.), stop("sl", 47_000., 0.02), okx] {
            let run = Run::start(Venue::new("okx", vec![old]), "be");
            assert!(run.ok().await.contains("Stop moved to 50000"));
            assert_eq!(run.venue.sent(), ["edit sl 50000"]);
            assert_eq!(run.venue.rows(), [row("sl", 50_000.)]);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_edit_keeps_the_old_stop_says_so_and_is_never_resent() {
    local(async {
        let cases = [
            (
                refusal(Outcome::NotSent),
                "notSent",
                "Your stop is unchanged: 47000 (sl)",
            ),
            (
                refusal(Outcome::Rejected),
                "rejected",
                "Your stop is unchanged: 47000 (sl)",
            ),
            (
                protection(Outcome::Rejected, Protection::Restored),
                "rejected",
                "Your old stop was put back: 47000 (sl)",
            ),
            (
                refusal(Outcome::Unknown),
                "unknown",
                "not confirmed. Stops listed now: 47000 (sl)",
            ),
        ];
        for (error, outcome, says) in cases {
            let venue = Venue::new("okx", vec![stop("sl", 47_000., 0.)]).fails(error);
            let run = Run::start(venue, "be");
            let (message, ended) = run.error().await;
            assert!(message.contains(says), "{message}");
            assert!(message.contains("venue said no"), "{message}");
            assert_eq!(ended, outcome);
            assert_eq!(run.venue.sent(), ["edit sl 50000"]);
            assert_eq!(run.venue.rows(), [row("sl", 47_000.)]);
        }
    })
    .await;
}

/// Hosts send an error naming a put-back order as JSON text, with no outcome (Phemex).
#[tokio::test(start_paused = true)]
async fn a_put_back_stop_is_told_in_plain_words() {
    local(async {
        let mut error = VenueError::new(
            json!({"message":"venue said no","partialOrderIds":["sl"],"partialOrderCount":1})
                .to_string(),
        );
        error.protection = Some(Protection::Restored);
        let venue = Venue::new("phemex", vec![stop("sl", 47_000., 0.)]).fails(error);
        let result = Run::start(venue, "be").finish().await;
        assert_eq!(
            result["error"],
            "BTCUSDT: the stop was not moved to 50000. Your old stop was put back: 47000 (sl): venue said no"
        );
        assert_eq!(result["errorDetails"]["partialOrderIds"], json!(["sl"]));
        assert_eq!(result["errorDetails"]["protection"], "restored");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_engine_failing_to_put_the_stop_back_is_said_plainly() {
    local(async {
        // The engine's own replace lost the stop, so the check on this list is off.
        let mut venue = Venue::new("okx", vec![stop("sl", 47_000., 0.)])
            .fails(protection(Outcome::Rejected, Protection::Unprotected));
        venue.had_stop = false;
        let run = Run::start(venue, "be");
        run.venue.store.borrow_mut().orders.clear();
        let (message, _) = run.error().await;
        // The stop was already gone, so nothing was left to edit.
        assert!(
            message.contains("position unprotected; no stop is in place"),
            "{message}"
        );
        assert_eq!(run.venue.sent().len(), 1);
    })
    .await;
}

/// The engine says the edited stop is gone while the order list still shows stops.
#[tokio::test(start_paused = true)]
async fn a_lost_stop_is_never_called_unchanged_whatever_is_still_listed() {
    local(async {
        for outcome in [Outcome::Rejected, Outcome::Unknown] {
            let lost = || protection(outcome, Protection::Unprotected);
            // A smaller stop is left; the edited one is only listed because the list trails.
            let old = vec![stop("sl", 47_000., 0.), stop("small", 48_000., 0.01)];
            let run = Run::start(Venue::new("okx", old).fails(lost()), "be");
            let (message, _) = run.error().await;
            assert!(
                message.contains(
                    "your old stop was lost, and the one at 50000 is not in place. \
                     Stops listed now: 48000 (small). Check your open orders"
                ),
                "{message}"
            );
            assert!(!message.contains("unchanged"), "{message}");
            assert!(!message.contains("(sl)"), "{message}");
            assert_eq!(run.venue.sent(), ["edit sl 50000"]);

            let old = vec![stop("sl", 47_000., 0.)];
            let run = Run::start(Venue::new("okx", old).fails(lost()), "be");
            let (message, _) = run.error().await;
            assert!(
                message.contains("position unprotected; no stop is in place"),
                "{message}"
            );
            assert!(!message.contains("(sl)"), "{message}");
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_old_stops_go_only_once_the_new_one_is_listed() {
    local(async {
        let mut limited = stop("a", 47_000., 0.);
        limited.extra = Some(OrderExtra {
            conditional_order_price: Some(46_900.),
            ..Default::default()
        });
        let cases = [
            (
                "okx",
                vec![stop("a", 47_000., 0.01), stop("b", 48_000., 0.01)],
                "cancel a,b",
            ),
            ("okx", vec![limited], "cancel a"),
            // BingX never puts an edited stop back.
            ("bingx", vec![stop("a", 47_000., 0.)], "cancel a"),
        ];
        for (name, old, cancel) in cases {
            let before: Vec<_> = old.iter().map(|o| row(&o.id, o.price)).collect();
            let run = Run::start(Venue::new(name, old).answers([Answer::Unlisted]), "be");
            run.wait(5_000).await;
            assert_eq!(run.venue.sent(), ["place stop 50000"]);
            assert_eq!(run.venue.rows(), before);
            assert!(run.result().is_none());
            run.venue.list(stop("new", 50_000., 0.));
            assert!(run.ok().await.contains("Stop moved to 50000"));
            assert_eq!(run.venue.sent(), ["place stop 50000", cancel]);
            assert_eq!(run.venue.rows(), [row("new", 50_000.)]);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_placement_keeps_every_old_stop_and_is_never_resent() {
    local(async {
        for (outcome, ended, says) in [
            (
                Outcome::NotSent,
                "notSent",
                "Your stop is unchanged: 47000 (a)",
            ),
            (
                Outcome::Rejected,
                "rejected",
                "Your stop is unchanged: 47000 (a)",
            ),
            (
                Outcome::Unknown,
                "unknown",
                "was not confirmed. Stops listed now: 47000 (a)",
            ),
        ] {
            let old = vec![stop("a", 47_000., 0.01)];
            let run = Run::start(Venue::new("okx", old).fails(refusal(outcome)), "be");
            let (message, outcome) = run.error().await;
            assert!(message.contains(says), "{message}");
            assert_eq!(outcome, ended);
            assert_eq!(run.venue.sent(), ["place stop 50000"]);
            assert_eq!(run.venue.rows(), [row("a", 47_000.)]);
        }
        let run = Run::start(
            Venue::new("okx", vec![]).fails(refusal(Outcome::Rejected)),
            "be",
        );
        let (message, _) = run.error().await;
        assert!(
            message.contains("The position has no stop loss"),
            "{message}"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_accepted_stop_that_is_never_listed_fails_as_unknown_and_keeps_the_old_one() {
    local(async {
        for (old, sent) in [
            (stop("a", 47_000., 0.01), "place stop 50000"),
            (stop("a", 47_000., 0.), "edit a 50000"),
        ] {
            let venue = Venue::new("okx", vec![old]).answers([Answer::Unlisted]);
            let run = Run::start(venue, "be");
            let (message, outcome) = run.error().await;
            assert!(
                message.contains("doesn't list it yet. Stops listed now: 47000 (a)"),
                "{message}"
            );
            assert_eq!(outcome, "unknown");
            assert_eq!(run.venue.sent(), [sent]);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_old_stop_that_could_not_be_cancelled_is_named() {
    local(async {
        let venue = Venue::new("bingx", vec![stop("a", 47_000., 0.)]);
        let run = Run::start(
            venue.answers([Answer::Unlisted, Answer::Fail(refusal(Outcome::Rejected))]),
            "be",
        );
        run.wait(300).await;
        run.venue.list(stop("new", 50_000., 0.));
        let (message, outcome) = run.error().await;
        assert!(
            message.contains(
                "new stop at 50000 is in place, but old stops may still be open. Stops listed now: 47000 (a), 50000 (new)"
            ),
            "{message}"
        );
        assert_eq!(outcome, "unknown");
        assert_eq!(run.venue.sent().len(), 2);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn beyond_the_market_a_take_profit_is_placed_and_every_stop_stays() {
    local(async {
        let run = Run::start(Venue::underwater(vec![stop("sl", 47_000., 0.)]), "be");
        let said = run.ok().await;
        assert!(said.contains("Take profit placed at 52000"), "{said}");
        assert!(said.contains("Your stop stays at 47000"), "{said}");
        assert!(!said.contains("Stop moved"), "{said}");
        assert_eq!(run.venue.sent(), ["place tp 52000"]);
        assert_eq!(run.venue.rows(), [row("sl", 47_000.), row("new", 52_000.)]);

        let run = Run::start(Venue::underwater(vec![]), "be");
        assert!(run.ok().await.contains("The position has no stop loss"));

        for (outcome, ended, says) in [
            (Outcome::Rejected, "rejected", "at 52000 was refused"),
            (Outcome::Unknown, "unknown", "at 52000 was not confirmed"),
        ] {
            let venue = Venue::underwater(vec![stop("sl", 47_000., 0.)]);
            let run = Run::start(venue.fails(refusal(outcome)), "be");
            let (message, outcome) = run.error().await;
            assert!(message.contains(says), "{message}");
            assert!(message.contains("Your stop stays at 47000"), "{message}");
            assert_eq!(outcome, ended);
            assert_eq!(run.venue.rows(), [row("sl", 47_000.)]);
        }

        let venue = Venue::underwater(vec![stop("sl", 47_000., 0.)]);
        let run = Run::start(venue.answers([Answer::Unlisted]), "be");
        let (message, outcome) = run.error().await;
        assert!(message.contains("doesn't list it yet"), "{message}");
        assert!(message.contains("Your stop stays at 47000"), "{message}");
        assert_eq!(outcome, "unknown");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_already_at_break_even_sends_nothing_and_spare_stops_still_go() {
    local(async {
        for name in ["okx", "bingx"] {
            let run = Run::start(Venue::new(name, vec![stop("sl", 50_000., 0.)]), "be");
            assert!(run.ok().await.contains("Stop moved to 50000"));
            assert!(run.venue.sent().is_empty());
        }
        let old = vec![stop("sl", 50_000., 0.), stop("part", 47_000., 0.01)];
        let run = Run::start(Venue::new("okx", old), "be");
        run.ok().await;
        assert_eq!(run.venue.sent(), ["cancel part"]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn only_the_protected_side_and_market_are_touched() {
    local(async {
        // Long from 50000: the short side's stop and another market's stop stay.
        let mut other = stop("eth", 47_000., 0.01);
        other.symbol = "ETHUSDT".into();
        let old = vec![
            stop("long", 47_000., 0.01),
            order("short", OrderSide::Buy, 53_000., 0.),
            other.clone(),
        ];
        let run = Run::start(Venue::new("bingx", old), "be");
        run.ok().await;
        assert_eq!(run.venue.sent(), ["place stop 50000", "cancel long"]);
        assert_eq!(
            run.venue.rows(),
            [
                row("short", 53_000.),
                row("eth", 47_000.),
                row("new", 50_000.)
            ]
        );

        // Short from 52000: its stop is a buy, and the long side's sell stop stays.
        let venue = Venue::short(
            "okx",
            52_000.,
            vec![
                stop("long", 47_000., 0.),
                order("short", OrderSide::Buy, 53_000., 0.),
                other,
            ],
        );
        assert!(venue.had_stop);
        let run = Run::start(venue, "be");
        run.ok().await;
        assert_eq!(run.venue.sent(), ["edit short 52000"]);
        assert_eq!(
            run.venue.rows(),
            [
                row("long", 47_000.),
                row("short", 52_000.),
                row("eth", 47_000.)
            ]
        );

        // Both sides open: it can't tell which one, so it sends nothing.
        let venue = Venue::new("okx", vec![stop("long", 47_000., 0.)]);
        venue
            .store
            .borrow_mut()
            .positions
            .push(position(PositionSide::Short, 52_000.));
        let run = Run::start(venue, "be");
        let result = run.finish().await;
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("More than one position")
        );
        assert!(run.venue.sent().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn finished_stops_and_an_open_entrys_own_stop_are_left_alone() {
    local(async {
        let mut ended = stop("ended", 46_000., 0.);
        ended.status = OrderStatus::Canceled;
        let mut entry = order("e", OrderSide::Buy, 45_000., 2.);
        entry.kind = OrderType::Limit;
        entry.reduce_only = false;
        let mut leg = stop("e__sl", 44_000., 2.);
        leg.parent_id = Some("e".into());
        leg.reduce_only = false;
        let run = Run::start(Venue::new("okx", vec![entry, leg]), "be");
        run.venue.store.borrow_mut().orders.push(ended);
        run.ok().await;
        assert_eq!(run.venue.sent(), ["place stop 50000"]);
    })
    .await;
}

/// Bitunix and KuCoin name a leg's entry only in its id (TEAL-1183).
#[tokio::test(start_paused = true)]
async fn a_waiting_entrys_own_stop_is_never_moved_or_cancelled() {
    fn entry() -> Order {
        let mut entry = order("e", OrderSide::Buy, 45_000., 2.);
        entry.kind = OrderType::Limit;
        entry.reduce_only = false;
        entry
    }
    local(async {
        let mut copy = stop("e__stop_loss", 44_000., 2.);
        copy.reduce_only = false;
        let mut native = stop("native", 44_000., 1.);
        native.parent_id = Some("e".into());
        for leg in [stop("e__sl", 44_000., 2.), copy, native] {
            for (own, sent) in [
                (vec![], vec!["place stop 50000"]),
                (vec![stop("own", 47_000., 0.)], vec!["edit own 50000"]),
                (
                    vec![stop("own", 47_000., 0.01)],
                    vec!["place stop 50000", "cancel own"],
                ),
            ] {
                let rows = [vec![entry(), leg.clone()], own].concat();
                let run = Run::start(Venue::new("bitunix", rows), "be");
                run.ok().await;
                assert_eq!(run.venue.sent(), sent, "{}", leg.id);
            }
        }
    })
    .await;
}
/// Without a waiting entry that opens the position, the same stop is the position's.
#[tokio::test(start_paused = true)]
async fn a_stop_whose_entry_no_longer_waits_is_the_positions() {
    type Change = fn(&mut Order);
    let changes: [Change; 6] = [
        |entry| entry.id = "other".into(),
        |entry| entry.status = OrderStatus::Closed,
        |entry| entry.side = OrderSide::Sell,
        |entry| entry.symbol = "ETHUSDT".into(),
        |entry| entry.reduce_only = true,
        |entry| entry.close = Some(true),
    ];
    local(async {
        for (index, change) in changes.into_iter().enumerate() {
            let mut entry = order("e", OrderSide::Buy, 45_000., 2.);
            entry.kind = OrderType::Limit;
            entry.reduce_only = false;
            change(&mut entry);
            let leg = stop("e__sl", 44_000., 2.);
            let run = Run::start(Venue::new("bitunix", vec![entry, leg]), "be");
            run.ok().await;
            assert_eq!(run.venue.sent(), ["edit e__sl 50000"], "case {index}");
        }
    })
    .await;
}

#[test]
fn an_attached_leg_is_told_apart_by_the_auto_stop_rule() {
    use safe_cex_enforced_risk::{attached_legs::attached_leg_entry, port::order_of};
    let mut entry = order("e", OrderSide::Buy, 45_000., 2.);
    entry.kind = OrderType::Limit;
    let mut leg = stop("leg", 44_000., 2.);
    leg.parent_id = Some("e".into());
    leg.reduce_only = false;
    type Change = fn(&mut Order, &mut Order);
    let cases: [(bool, Change); 11] = [
        (true, |_, _| {}),
        (true, |leg, _| leg.kind = OrderType::TakeProfit),
        (true, |_, entry| entry.parent_id = Some("e".into())),
        (false, |leg, _| leg.kind = OrderType::TrailingStopLoss),
        (false, |leg, _| leg.parent_id = None),
        (false, |leg, _| leg.parent_id = Some("leg".into())),
        (false, |leg, _| leg.reduce_only = true),
        (false, |leg, _| leg.close = Some(true)),
        (false, |leg, _| leg.amount = 1.),
        (false, |leg, _| leg.symbol = "ETHUSDT".into()),
        (false, |leg, entry| {
            entry.side = leg.side;
            entry.parent_id = Some("other".into());
        }),
    ];
    for (index, (expected, change)) in cases.into_iter().enumerate() {
        let (mut leg, mut entry) = (leg.clone(), entry.clone());
        change(&mut leg, &mut entry);
        let rows = [Rc::new(order_of(&leg)), Rc::new(order_of(&entry))];
        assert_eq!(
            attached_leg_entry(&rows[0], &rows).is_some(),
            expected,
            "case {index}"
        );
        assert_eq!(
            safe_cex_exec::is_leg_of(&leg, &entry),
            expected,
            "case {index}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_disconnect_between_placing_and_cancelling_keeps_the_old_stop() {
    local(async {
        let venue = Venue::new("bingx", vec![stop("a", 47_000., 0.)]).answers([Answer::Unlisted]);
        let run = Run::start(venue, "be");
        run.wait(300).await;
        assert_eq!(run.venue.sent(), ["place stop 50000"]);
        run.cx.scope.dispose();
        run.venue.list(stop("new", 50_000., 0.));
        run.wait(20_000).await;
        assert_eq!(run.venue.sent(), ["place stop 50000"]);
        assert_eq!(run.venue.rows(), [row("a", 47_000.), row("new", 50_000.)]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn past_its_time_limit_the_command_cancels_nothing() {
    local(async {
        for listed in [false, true] {
            let venue = Venue::new("bingx", vec![stop("a", 47_000., 0.)]);
            let run = Run::start(venue.answers([Answer::Unlisted]), "be");
            run.wait(300).await;
            run.expired.set(true);
            if listed {
                run.venue.list(stop("new", 50_000., 0.));
            }
            let (message, outcome) = run.error().await;
            assert!(
                message.starts_with("Command reached its time limit."),
                "{message}"
            );
            assert!(message.contains("47000 (a)"), "{message}");
            assert_eq!(outcome, "unknown");
            assert_eq!(run.venue.sent(), ["place stop 50000"]);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_position_closed_meanwhile_is_not_reported_as_unprotected() {
    local(async {
        let venue = Venue::new("okx", vec![stop("a", 47_000., 0.01)]).answers([Answer::Unlisted]);
        let run = Run::start(venue, "be");
        run.wait(300).await;
        run.venue.store.borrow_mut().positions.clear();
        assert!(run.ok().await.contains("position has closed"));
        assert_eq!(run.venue.sent(), ["place stop 50000"]);
    })
    .await;
}

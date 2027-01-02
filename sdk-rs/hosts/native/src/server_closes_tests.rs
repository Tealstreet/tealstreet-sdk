//! `server_closes.rs`: a close or a stop beside an order that never got an answer.
use super::*;
use crate::Events;
use safe_cex_engine::book::Book;
use safe_cex_engine::error::{ErrorCause, Outcome};
use safe_cex_engine::model::{PlaceOrderOpts, Position, PositionSide};
use safe_cex_engine::{
    Capabilities, CommandId, Cx, HttpRequest, Response, SocketId, TimerId, VenueAction,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

/// Every order that can open loses its answer; every other one is taken. Each position read ends
/// with the next of `answers`, `None` for a failed one.
#[derive(Clone, Default)]
struct Script {
    sent: Rc<RefCell<Vec<PlaceOrderOpts>>>,
    answers: Rc<RefCell<VecDeque<Option<&'static str>>>>,
    reads: Rc<RefCell<u32>>,
    /// A right to trade that ends while the next read runs.
    ends_with_read: Rc<RefCell<Option<Arc<std::sync::atomic::AtomicBool>>>>,
    /// Orders that only reduce get no answer yet.
    is_slow: Rc<std::cell::Cell<bool>>,
    /// The exchange refuses orders that only reduce.
    refuses: Rc<std::cell::Cell<bool>>,
}

impl Venue for Script {
    type Pending = ();
    fn fence_uncertain_placements(&self) -> bool {
        true
    }
    fn fences_command_writes() -> bool {
        true
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            fresh_positions: true,
            ..Capabilities::BASE
        }
    }
    fn start(&mut self, _: &mut Cx<'_, ()>) {}
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        let Command::PlaceOrders { command, orders } = command else {
            return;
        };
        let opens = orders.iter().any(|order| order.reduce_only != Some(true));
        self.sent.borrow_mut().extend(orders);
        if opens {
            cx.fail(command, VenueError::new("lost").outcome(Outcome::Unknown));
        } else if self.refuses.get() {
            cx.fail(
                command,
                VenueError::new("margin").outcome(Outcome::Rejected),
            );
        } else if !self.is_slow.get() {
            cx.done(command, r#"["1"]"#.into());
        }
    }
    fn on_venue_action(&mut self, cx: &mut Cx<'_, ()>, command: CommandId, action: VenueAction) {
        assert_eq!(action, VenueAction::ReadPositions);
        *self.reads.borrow_mut() += 1;
        if let Some(may) = self.ends_with_read.borrow_mut().take() {
            may.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        match self.answers.borrow_mut().pop_front().flatten() {
            Some(body) => cx.done(command, body.into()),
            None => cx.fail(command, VenueError::new("busy").outcome(Outcome::NotSent)),
        }
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

struct NoTransport;
impl Transport for NoTransport {
    fn connect(&self, _: SocketId, _: String, _: Events) -> mpsc::UnboundedSender<String> {
        mpsc::unbounded_channel().0
    }
    fn request(&self, _: HttpRequest, _: Events) {}
}

const CLIENT: u64 = 1;
const OPEN: &str = r#"{"skipped":[],"open":[{"symbol":"XRP","side":"long","contracts":5}]}"#;
const FLAT: &str = r#"{"skipped":[],"open":[]}"#;

struct Rig {
    actor: Account<Script, NoTransport>,
    script: Script,
    told: mpsc::Receiver<Outgoing>,
    /// The size of each order sent.
    amount: f64,
}

/// A long of 5 whose last opening order never got an answer.
fn rig(answers: &[Option<&'static str>]) -> Rig {
    let script = Script::default();
    script.answers.borrow_mut().extend(answers);
    let engine = safe_cex_engine::test_support::seeded_engine(script.clone());
    let mut actor = Account::new(Host::new(engine, NoTransport), ServerConfig::default());
    let store = actor.host.engine.store_mut();
    store.set_markets(vec![
        serde_json::from_value(serde_json::json!({
            "id": "XRP", "symbol": "XRP", "base": "XRP", "quote": "USD", "active": true,
            "isSpot": false, "precision": {"amount": 1, "price": 1},
            "limits": {"amount": {"min": 1, "max": 1000}, "leverage": {"min": 1, "max": 10}}
        }))
        .unwrap(),
    ]);
    store.set_positions(vec![Position {
        id: "XRP".into(),
        symbol: "XRP".into(),
        side: PositionSide::Long,
        entry_price: 1.,
        notional: 5.,
        leverage: 1.,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.,
        realized_pnl: None,
        contracts: 5.,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
    }]);
    let (outgoing, told) = mpsc::channel(64);
    actor.peers.insert(
        CLIENT,
        Peer {
            outgoing,
            cancel: watch::channel(false).0,
            books: HashSet::new(),
            candles: HashSet::new(),
            tickers: None,
            account_auth: false,
        },
    );
    let mut rig = Rig {
        actor,
        script,
        told,
        amount: 8.,
    };
    rig.send(1, "limit", "buy", false, None);
    assert_eq!(rig.answers()[0]["detail"]["outcome"], "unknown");
    rig.script.sent.borrow_mut().clear();
    rig
}

impl Rig {
    fn send(
        &mut self,
        command: u32,
        kind: &str,
        side: &str,
        reduce_only: bool,
        authority: Option<safe_cex_engine::CommandAuthority>,
    ) {
        let order = serde_json::from_value(serde_json::json!({
            "symbol": "XRP", "type": kind, "side": side, "amount": self.amount, "price": 1,
            "reduceOnly": reduce_only
        }));
        let mut order: PlaceOrderOpts = order.unwrap();
        if kind == "stop_market" {
            order.trigger_price = order.price;
        }
        let orders = vec![order];
        let command = Command::PlaceOrders { command, orders };
        self.actor.command_guarded(CLIENT, command, authority, None);
        self.actor.execute();
    }

    /// The client leaves before the read it waits for ends; `may`, if given, ends with it.
    fn leave_after_sending(&mut self, kind: &str, may: Option<Arc<std::sync::atomic::AtomicBool>>) {
        use std::sync::atomic::Ordering;
        let order = serde_json::from_value(serde_json::json!({
            "symbol": "XRP", "type": kind, "side": "sell", "amount": self.amount, "price": 1,
            "reduceOnly": true
        }));
        let mut order: PlaceOrderOpts = order.unwrap();
        if kind == "stop_market" {
            order.trigger_price = order.price;
        }
        let command = Command::PlaceOrders {
            command: 2,
            orders: vec![order],
        };
        let authority = may.clone().map(|may| {
            Arc::new(move || {
                let guard: safe_cex_engine::AuthorityGuard = Box::new(());
                may.load(Ordering::SeqCst).then_some(guard)
            }) as _
        });
        self.actor.command_guarded(CLIENT, command, authority, None);
        self.actor.leave(CLIENT);
        *self.script.ends_with_read.borrow_mut() = may;
        self.actor.execute();
    }

    /// The events a client hears as it joins.
    fn rejoin(&mut self) -> Vec<serde_json::Value> {
        let (outgoing, mut told) = mpsc::channel(64);
        let joined = (self.actor).join(CLIENT + 1, outgoing, watch::channel(false).0, false);
        assert!(joined.is_ok());
        self.actor.leave(CLIENT + 1);
        std::iter::from_fn(|| told.try_recv().ok())
            .filter_map(|message| match message {
                Outgoing::Text(text) => serde_json::from_str::<serde_json::Value>(&text).ok(),
                _ => None,
            })
            .filter(|notice| notice["type"] == "event")
            .collect()
    }

    /// The `done` notices told since the last look.
    fn answers(&mut self) -> Vec<serde_json::Value> {
        std::iter::from_fn(|| self.told.try_recv().ok())
            .filter_map(|message| match message {
                Outgoing::Text(text) => serde_json::from_str::<serde_json::Value>(&text).ok(),
                _ => None,
            })
            .filter(|notice| notice["type"] == "done")
            .collect()
    }

    fn sent(&self) -> Vec<f64> {
        (self.script.sent.borrow().iter())
            .map(|order| order.amount)
            .collect()
    }
}

#[tokio::test]
async fn a_held_close_goes_out_once_what_is_open_was_read() {
    let mut rig = rig(&[Some(OPEN)]);
    rig.send(2, "market", "sell", true, None);
    assert_eq!(rig.sent(), [5.], "no more than is open");
    let told = rig.answers();
    assert_eq!(told.len(), 1, "one answer: {told:?}");
    assert_eq!(
        (&told[0]["command"], &told[0]["error"]),
        (&2.into(), &serde_json::Value::Null)
    );
    assert_eq!(*rig.script.reads.borrow(), 1);
    assert!(rig.actor.pending.is_empty());
}

#[tokio::test]
async fn a_close_that_cannot_go_out_says_why_once() {
    for (answer, reads) in [(None, 1), (Some("[]"), 1), (Some(FLAT), 1)] {
        let mut rig = rig(&[answer]);
        rig.send(2, "market", "sell", true, None);
        assert_eq!(rig.sent(), Vec::<f64>::new(), "{answer:?}");
        let told = rig.answers();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["command"], 2);
        assert_eq!(told[0]["detail"]["outcome"], "notSent");
        let fenced = serde_json::to_value(ErrorCause::OrderFenced).unwrap();
        assert_eq!(told[0]["detail"]["causeCode"], fenced);
        assert_eq!(*rig.script.reads.borrow(), reads);
        assert!(rig.actor.pending.is_empty());
    }
}

#[tokio::test]
async fn a_first_stop_goes_out_after_two_reads_failed() {
    let mut rig = rig(&[None, None]);
    rig.send(2, "stop_market", "sell", true, None);
    assert_eq!(*rig.script.reads.borrow(), 2);
    // the position may have grown unseen, so its size is never cut without a word
    assert_eq!(rig.sent(), [8.]);
    assert_eq!(rig.answers().len(), 1);
    // what was listed says nothing for a close after it
    rig.send(3, "market", "sell", true, None);
    assert_eq!(rig.sent(), [8.]);
    assert_eq!(rig.answers()[0]["detail"]["outcome"], "notSent");
}

#[tokio::test]
async fn a_stop_goes_out_once_a_second_read_lands() {
    // no more than is open; a larger one waits, since the entry may still add to the position
    for (amount, sent) in [(5., vec![5.]), (8., vec![])] {
        let mut rig = rig(&[None, Some(OPEN)]);
        rig.amount = amount;
        rig.send(2, "stop_market", "sell", true, None);
        assert_eq!((rig.sent(), *rig.script.reads.borrow()), (sent, 2));
        assert_eq!(rig.answers().len(), 1);
    }
}

#[tokio::test]
async fn an_order_that_can_open_reads_nothing() {
    let mut rig = rig(&[Some(OPEN)]);
    rig.send(2, "market", "sell", false, None);
    assert_eq!(*rig.script.reads.borrow(), 0);
    assert_eq!(rig.sent(), Vec::<f64>::new());
    assert_eq!(rig.answers()[0]["detail"]["outcome"], "notSent");
}

/// A phone that goes to the background must not lose its stop, nor its close.
#[tokio::test]
async fn a_held_order_goes_out_though_its_client_left() {
    for (kind, answers, sent) in [
        ("market", vec![Some(OPEN)], vec![5.]),
        ("stop_market", vec![None, None], vec![8.]),
    ] {
        let mut rig = rig(&answers);
        rig.leave_after_sending(kind, None);
        assert_eq!(rig.sent(), sent, "{kind}");
        assert!(rig.actor.pending.is_empty());
        assert!(rig.rejoin().is_empty(), "nothing to tell");
    }
}

#[tokio::test]
async fn a_client_that_left_hears_later_why_its_order_was_not_sent() {
    let mut rig = rig(&[Some(FLAT)]);
    rig.leave_after_sending("stop_market", None);
    assert_eq!(rig.sent(), Vec::<f64>::new());
    let told = rig.rejoin();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["code"], "close.after_leave");
    let message = told[0]["message"].as_str().unwrap();
    assert!(
        message.starts_with("Your XRP order from before you disconnected: "),
        "{message}"
    );
    // the engine's own reason, not that something changed
    assert!(message.contains("hasn’t been confirmed"), "{message}");
    assert!(rig.rejoin().is_empty(), "told once");
}

/// Its right to trade is checked again on the way out.
#[tokio::test]
async fn a_held_order_whose_right_to_trade_ended_is_not_sent_and_says_so() {
    let may = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut rig = rig(&[Some(OPEN)]);
    rig.leave_after_sending("stop_market", Some(may));
    assert_eq!(rig.sent(), Vec::<f64>::new());
    assert_eq!(*rig.script.reads.borrow(), 1, "it was held");
    assert!(rig.actor.pending.is_empty());
    assert_eq!(rig.rejoin().len(), 1);
}

/// The trader hears nothing for some seconds and presses again: one stop goes out, whether or not the
/// exchange has answered it when the other one is judged.
#[tokio::test]
async fn of_two_held_stops_one_goes_out_after_two_failed_reads() {
    for (slow, left) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut rig = rig(&[None, None]);
        rig.script.is_slow.set(slow);
        for id in [2, 3] {
            let order = serde_json::json!({
                "symbol": "XRP", "type": "stop_market", "side": "sell", "amount": 8, "price": 1,
                "triggerPrice": 1, "reduceOnly": true
            });
            let command = Command::PlaceOrders {
                command: id,
                orders: vec![serde_json::from_value(order).unwrap()],
            };
            rig.actor.command_guarded(CLIENT, command, None, None);
        }
        if left {
            rig.actor.leave(CLIENT);
        }
        rig.actor.execute();
        assert_eq!(rig.sent(), [8.], "slow {slow}, left {left}");
        let refusal = if left {
            let told = rig.rejoin();
            assert_eq!(told.len(), 1, "{told:?}");
            told[0]["message"].as_str().unwrap().to_owned()
        } else {
            let told = rig.answers();
            let refused: Vec<_> = (told.iter())
                .filter(|done| !done["error"].is_null())
                .collect();
            assert_eq!(
                (refused.len(), &refused[0]["command"]),
                (1, &3.into()),
                "{told:?}"
            );
            refused[0]["error"].as_str().unwrap().to_owned()
        };
        assert!(refusal.contains("hasn’t been confirmed"), "{refusal}");
    }
}

impl Rig {
    fn hold_stop(&mut self, id: u32, side: &str) {
        let order = serde_json::json!({
            "symbol": "XRP", "type": "stop_market", "side": side, "amount": 8, "price": 1,
            "triggerPrice": 1, "reduceOnly": true
        });
        let command = Command::PlaceOrders {
            command: id,
            orders: vec![serde_json::from_value(order).unwrap()],
        };
        self.actor.command_guarded(CLIENT, command, None, None);
    }
}

/// The second press comes when the first stop is out already, with an answer or without.
#[tokio::test]
async fn a_stop_pressed_after_the_first_one_went_out_is_refused() {
    for slow in [false, true] {
        let mut rig = rig(&[None, None, None, None]);
        rig.script.is_slow.set(slow);
        rig.hold_stop(2, "sell");
        rig.actor.execute();
        assert_eq!(rig.sent(), [8.]);
        rig.answers();
        rig.hold_stop(3, "sell");
        rig.actor.execute();
        assert_eq!(*rig.script.reads.borrow(), 4, "it waited for its own reads");
        assert_eq!(rig.sent(), [8.], "slow {slow}");
        let told = rig.answers();
        assert_eq!(
            (told.len(), &told[0]["command"]),
            (1, &3.into()),
            "{told:?}"
        );
        let reason = told[0]["error"].as_str().unwrap();
        assert!(reason.contains("hasn’t been confirmed"), "{reason}");
    }
}

/// One the exchange refused leaves the position without a stop, so the next one may go.
#[tokio::test]
async fn a_first_stop_the_exchange_refused_makes_room_for_another() {
    let mut rig = rig(&[None, None, None, None]);
    rig.script.refuses.set(true);
    rig.hold_stop(2, "sell");
    rig.actor.execute();
    rig.script.refuses.set(false);
    rig.hold_stop(3, "sell");
    rig.actor.execute();
    assert_eq!(rig.sent(), [8., 8.]);
}

/// Long and short of one coin are two positions: each gets its stop.
#[tokio::test]
async fn both_sides_of_a_coin_get_their_first_stop() {
    for slow in [false, true] {
        let mut rig = rig(&[None, None]);
        rig.script.is_slow.set(slow);
        let store = rig.actor.host.engine.store_mut();
        let long = store.positions()[0].clone();
        let short = Position {
            id: "XRP-short".into(),
            side: PositionSide::Short,
            ..long.clone()
        };
        store.set_positions(vec![long, short]);
        rig.hold_stop(2, "sell");
        rig.hold_stop(3, "buy");
        rig.actor.execute();
        assert_eq!(rig.sent(), [8., 8.], "slow {slow}");
    }
}

/// On a server an algo is connected nearly always. Nobody reads what it is told.
#[tokio::test]
async fn an_algo_does_not_hear_for_the_trader() {
    const ALGO: u64 = 9;
    let mut rig = rig(&[Some(FLAT)]);
    let (outgoing, _algo) = mpsc::channel(64);
    rig.actor.hearing.insert(ALGO, Hearing::Never);
    let joined = (rig.actor).join(ALGO, outgoing, watch::channel(false).0, false);
    assert!(joined.is_ok());
    rig.leave_after_sending("stop_market", None);
    let (outgoing, _algo) = mpsc::channel(64);
    rig.actor.hearing.insert(ALGO + 1, Hearing::Never);
    assert!(
        (rig.actor
            .join(ALGO + 1, outgoing, watch::channel(false).0, false))
        .is_ok()
    );
    assert_eq!(rig.rejoin().len(), 1);
}

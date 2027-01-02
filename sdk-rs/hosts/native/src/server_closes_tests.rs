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
}

impl Venue for Script {
    type Pending = ();
    fn fence_uncertain_placements(&self) -> bool {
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
        } else {
            cx.done(command, r#"["1"]"#.into());
        }
    }
    fn on_venue_action(&mut self, cx: &mut Cx<'_, ()>, command: CommandId, action: VenueAction) {
        assert_eq!(action, VenueAction::ReadPositions);
        *self.reads.borrow_mut() += 1;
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
    assert_eq!(rig.sent(), [5.], "the size last listed");
    assert_eq!(rig.answers().len(), 1);
    // what was listed says nothing for a close after it
    rig.send(3, "market", "sell", true, None);
    assert_eq!(rig.sent(), [5.]);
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

/// The account may change while a close waits: it goes the whole way again.
#[tokio::test]
async fn a_held_close_whose_client_left_is_not_sent() {
    let mut rig = rig(&[Some(OPEN)]);
    rig.script.answers.borrow_mut().clear();
    let order = serde_json::json!({
        "symbol": "XRP", "type": "market", "side": "sell", "amount": 5, "reduceOnly": true
    });
    let command = Command::PlaceOrders {
        command: 2,
        orders: vec![serde_json::from_value(order).unwrap()],
    };
    rig.script.answers.borrow_mut().push_back(Some(OPEN));
    rig.actor.command_guarded(CLIENT, command, None, None);
    rig.actor.leave(CLIENT);
    rig.actor.execute();
    assert_eq!(rig.sent(), Vec::<f64>::new());
    assert!(rig.actor.pending.is_empty());
}

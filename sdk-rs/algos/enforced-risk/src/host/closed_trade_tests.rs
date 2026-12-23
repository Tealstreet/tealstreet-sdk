//! Ports of the TEAL-1071 cases in `autoStopAsyncAdds.test.ts`: an open trade keeps the max loss it was opened
//! with, and the next trade never gets it, on an account whose position list is never proven complete too.
//! 0.1 long from 60,000 stops 1,000 away for a max loss of 100, 500 for 50.

use std::rc::Rc;

use serde_json::json;

use super::closed_trade::{SidePosition, TradesView};
use super::fixtures::*;
use super::flat_side_tests::{Scene, percent};
use super::state::HostPosition;
use crate::settings::MaxLoss;
use crate::types::{Leg, Order};

/// One frame's gap: a host that sees every frame follows this often.
const STEP: f64 = 5_000.0;

struct Trade {
    scene: Scene,
    /// What the exchange answers a positions read; None: it has no such read.
    answer: Option<SidePosition>,
    reads: usize,
    may_ask: bool,
}

fn trade_stop(price: f64) -> Vec<Rc<Order>> {
    vec![Rc::new(stop("auto", price))]
}

fn market_leg(native_size: f64) -> Leg {
    Leg {
        price: 60_000.0,
        native_size,
        market_filled: true,
        trigger: None,
    }
}

/// An own resting entry of 0.1 at 59,000 and its stop leg at `stop_price`.
fn resting_entry(stop_price: f64) -> Vec<Rc<Order>> {
    let sized = |order: Order| Order {
        amount: 0.1,
        remaining: 0.1,
        ..order
    };
    vec![
        Rc::new(Order {
            price: 59_000.0,
            ..sized(entry("e1", Some("tsasl1234567890123456")))
        }),
        Rc::new(sized(leg("e1__stop_loss", "e1", stop_price))),
    ]
}

/// `expected` is the web test's price, which has no buffer or fees; the real core's here is a little nearer.
#[track_caller]
fn near(price: f64, expected: f64) {
    assert!(
        (0.0..150.0).contains(&(price - expected)),
        "{price}, not {expected}"
    );
}

impl Trade {
    /// A long of 0.1 opened at a balance of 10,000, on a list never proven complete.
    fn open(max_loss: MaxLoss) -> Self {
        let mut scene = Scene::new();
        scene.positions_complete = false;
        scene.max_loss = max_loss.clone();
        scene.state.mode.max_loss = max_loss;
        let mut trade = Trade {
            scene,
            answer: None,
            reads: 0,
            may_ask: true,
        };
        trade.frame(vec![long(0.1)], trade_stop(59_000.0));
        assert_eq!(trade.frozen(), Some(100.0));
        trade.tick(0.0);
        trade
    }

    fn frozen(&self) -> Option<f64> {
        self.scene.frozen(false)
    }

    /// A frame that changes no order or position, `ms` after the last.
    fn tick(&mut self, ms: f64) {
        self.scene.now += ms;
        let (now, may_ask) = (self.scene.now, self.may_ask);
        self.scene.view(|scene, view| {
            let trades = TradesView {
                orders: view.orders,
                positions: view.positions,
                positions_loaded: view.positions_loaded,
                positions_complete: view.positions_complete,
                orders_loaded: view.orders_loaded,
                market_of: &|symbol| (symbol == SYMBOL).then(market),
                remaining_native: view.remaining_native,
            };
            scene
                .state
                .follow_closed_trades(ACCOUNT, None, &trades, may_ask, now);
        });
        for ask in self.scene.state.take_side_asks(ACCOUNT) {
            self.reads += 1;
            if let Some(answer) = self.answer {
                self.scene.state.note_side_answer(ACCOUNT, &ask, answer);
            }
        }
    }

    /// A frame that brought these rows, and the round it wakes; the prices its amends sent.
    fn frame(&mut self, positions: Vec<HostPosition>, orders: Vec<Rc<Order>>) -> Vec<f64> {
        (self.scene.positions, self.scene.orders) = (positions, orders);
        self.tick(0.0);
        let moves = self.scene.round_now();
        self.scene.now += 300.0;
        moves
    }

    fn wait(&mut self, ms: f64) {
        for _ in 0..(ms / STEP).ceil() as usize {
            self.tick(STEP);
        }
    }

    /// A new host: its memory is gone, the settings' record is not.
    fn restart(&mut self, positions_loaded: bool, orders: Vec<Rc<Order>>) {
        let frozen = self.scene.state.frozen().clone();
        let mode = self.scene.state.mode.clone();
        self.scene.state =
            super::state::AutoStopState::new(mode, &json!(null), &frozen, &json!({}));
        self.scene.maintainer = Default::default();
        self.scene.positions = Vec::new();
        self.scene.orders = orders;
        self.scene.positions_loaded = positions_loaded;
    }

    /// The stop an opening of `size` at the market is sent with.
    fn next_stop(&mut self, size: f64) -> f64 {
        self.scene.price_opening(&market_leg(size))
    }
}

// TS: "opens the next trade at its own balance of $balance, unproven"
#[test]
fn the_next_trade_opens_at_its_own_balance() {
    for (balance, stop, budget) in [
        (5_000.0, 59_500.0, 50.0),
        (9_000.0, 59_100.0, 90.0),
        (20_000.0, 58_000.0, 200.0),
    ] {
        let mut trade = Trade::open(percent(1.0));
        trade.frame(vec![], vec![]);
        assert_eq!(trade.frozen(), None);
        trade.scene.balance = balance;
        near(trade.next_stop(0.1), stop);
        trade.frame(vec![long(0.1)], trade_stop(stop));
        assert_eq!(trade.frozen(), Some(budget));
        trade.wait(30_000.0);
        assert_eq!(trade.frozen(), Some(budget));
    }
}

// TS: "keeps an open trade at the max loss it was opened with through every balance move"
#[test]
fn an_open_trade_keeps_its_max_loss_through_every_balance_move() {
    let mut trade = Trade::open(percent(1.0));
    for balance in [5_000.0, 9_000.0, 20_000.0] {
        trade.scene.balance = balance;
        trade.frame(vec![long(0.1)], trade_stop(59_000.0));
        trade.wait(60_000.0);
        assert_eq!(trade.frozen(), Some(100.0), "at {balance}");
    }
}

// TS: "ends with the position while the order list is $list, for a next one opened elsewhere"
#[test]
fn it_ends_with_the_position_whatever_the_order_list_says() {
    for (loaded, stale, proven) in [
        (true, true, false),
        (false, false, false),
        (true, true, true),
    ] {
        let mut trade = Trade::open(percent(1.0));
        trade.scene.orders_loaded = loaded;
        trade.scene.orders_stale = stale;
        trade.scene.positions_complete = proven;
        trade.scene.positions = vec![];
        trade.tick(0.0);
        trade.scene.balance = 5_000.0;
        // the next position comes from the exchange's own app, one frame later
        trade.frame(vec![long(0.1)], trade_stop(59_000.0));
        (trade.scene.orders_loaded, trade.scene.orders_stale) = (true, false);
        trade.scene.positions_complete = false;
        trade.frame(vec![long(0.1)], vec![]);
        assert_eq!(trade.frozen(), Some(50.0), "{loaded} {stale} {proven}");
    }
}

// TS: "keeps it through a reconnect that unloads the positions for minutes"
#[test]
fn it_is_kept_while_positions_are_not_loaded() {
    let mut trade = Trade::open(percent(1.0));
    trade.scene.balance = 5_000.0;
    trade.scene.positions_loaded = false;
    trade.scene.orders_loaded = false;
    trade.frame(vec![], vec![]);
    trade.wait(120_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.scene.positions_loaded = true;
    trade.scene.orders_loaded = true;
    trade.frame(vec![long(0.1)], trade_stop(59_000.0));
    assert_eq!(trade.frozen(), Some(100.0));
}

// TS: "keeps it across a reload where orders load first and the position row comes late", and "keeps a fixed
// max loss through a reload while the position is briefly unknown"
#[test]
fn it_is_kept_across_a_restart_whose_position_row_comes_late() {
    for max_loss in [percent(1.0), MaxLoss::Amount { value: 100.0 }] {
        let mut trade = Trade::open(max_loss);
        trade.restart(false, trade_stop(59_000.0));
        trade.scene.balance = 5_000.0;
        trade.wait(20_000.0);
        trade.scene.positions_loaded = true;
        trade.wait(20_000.0);
        assert_eq!(trade.frozen(), Some(100.0));
        trade.frame(vec![long(0.1)], trade_stop(59_000.0));
        trade.wait(30_000.0);
        assert_eq!(trade.frozen(), Some(100.0));
    }
}

// TS: "keeps it for as long as the exchange says the position is open, or cannot say"
#[test]
fn it_is_kept_while_the_exchange_says_open_or_cannot_say() {
    for answer in [SidePosition::Open, SidePosition::Unlisted] {
        let mut trade = Trade::open(percent(1.0));
        trade.restart(true, vec![]);
        trade.answer = Some(answer);
        trade.scene.balance = 5_000.0;
        trade.wait(300_000.0);
        assert_eq!(trade.frozen(), Some(100.0), "{answer:?}");
        assert_eq!(trade.reads, 20, "asked every 15 s");
        trade.frame(vec![long(0.1)], trade_stop(59_000.0));
        trade.wait(30_000.0);
        assert_eq!(trade.frozen(), Some(100.0), "{answer:?}");
    }
}

// TS: "ends a trade that closed while no page watched once the exchange says the side is flat"
#[test]
fn it_ends_once_the_exchange_says_flat() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.answer = Some(SidePosition::Flat);
    trade.scene.balance = 5_000.0;
    trade.tick(10.0);
    assert_eq!(trade.reads, 1);
    assert_eq!(trade.frozen(), None);
    near(trade.next_stop(0.1), 59_500.0);
}

// `followClosedTrades`: an answer counts only for the ask, and the record, it was given for
#[test]
fn an_answer_to_an_older_ask_says_nothing() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, trade_stop(59_000.0));
    trade.may_ask = false;
    trade.tick(0.0);
    trade.scene.round_now();
    let asks = trade.scene.state.take_side_asks(ACCOUNT);
    assert_eq!(asks.len(), 1, "the round's own follow asked");
    trade.may_ask = true;
    trade.wait(20_000.0);
    let late = |trade: &mut Trade| {
        trade
            .scene
            .state
            .note_side_answer(ACCOUNT, &asks[0], SidePosition::Flat)
    };
    assert!(!late(&mut trade), "asked again since");
    trade.frame(vec![long(0.1)], trade_stop(59_000.0));
    trade.wait(30_000.0);
    assert!(!late(&mut trade), "its row is here");
    assert_eq!(trade.frozen(), Some(100.0));
}

// TS: "ends it after a minute without a row where the exchange has no such read"
#[test]
fn it_ends_after_a_minute_without_a_row_where_there_is_no_read() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.balance = 5_000.0;
    trade.wait(55_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.wait(10_000.0);
    assert_eq!(trade.frozen(), None);
}

// Rust only: a host that may not ask (a page writes) learns nothing from the time either
#[test]
fn time_ends_nothing_while_the_host_may_not_ask() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.may_ask = false;
    trade.wait(300_000.0);
    assert_eq!((trade.frozen(), trade.reads), (Some(100.0), 0));
    // it may now: the exchange is asked before anything is dropped
    trade.may_ask = true;
    trade.tick(0.0);
    assert_eq!((trade.frozen(), trade.reads), (Some(100.0), 1));
    trade.wait(60_000.0);
    assert_eq!(trade.frozen(), None);
}

// TS: "prices an order sent before that is known from the current max loss, and its fill is the next trade"
#[test]
fn an_order_sent_before_it_is_known_is_the_next_trades() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.balance = 5_000.0;
    trade.tick(1_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    near(trade.next_stop(0.1), 59_500.0);
    trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    assert_eq!(trade.frozen(), Some(50.0));
}

// TS: "keeps it when the late row is larger than what was sent meanwhile: that is the old trade's"
#[test]
fn a_late_row_larger_than_what_was_sent_is_the_old_trades() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.balance = 5_000.0;
    trade.tick(1_000.0);
    trade.next_stop(0.05);
    trade.frame(vec![long(0.15)], trade_stop(59_000.0));
    trade.wait(30_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
}

// `follow`'s `rested`: a resting entry that filled while the side showed no row opened the next trade
#[test]
fn a_resting_entrys_fill_is_the_next_trades() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, resting_entry(58_500.0));
    trade.scene.balance = 5_000.0;
    trade.wait(10_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.frame(vec![long(0.1)], trade_stop(58_500.0));
    assert_eq!(trade.frozen(), Some(50.0));
}

// TS: "never moves a resting entry while it cannot tell, and moves it at the current max loss once it can"
#[test]
fn a_resting_entrys_stop_waits_until_it_is_known() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.balance = 5_000.0;
    assert!(trade.frame(vec![], resting_entry(58_000.0)).is_empty());
    for _ in 0..6 {
        trade.tick(STEP);
        assert!(trade.scene.round_now().is_empty());
    }
    trade.wait(40_000.0);
    assert_eq!(trade.frozen(), None);
    let moves = trade.scene.round_now();
    assert_eq!(moves.len(), 1);
    near(moves[0], 58_500.0);
}

// TS: "gives the next trade the fixed max loss as it is set now: $change"
#[test]
fn a_fixed_max_loss_is_the_one_set_now() {
    for (value, stop) in [(100.0, 59_000.0), (40.0, 59_600.0)] {
        let mut trade = Trade::open(MaxLoss::Amount { value: 100.0 });
        trade.scene.balance = 5_000.0;
        trade.frame(vec![long(0.1)], trade_stop(59_000.0));
        assert_eq!(trade.frozen(), Some(100.0));
        trade.frame(vec![], vec![]);
        assert_eq!(trade.frozen(), None);
        trade.scene.max_loss = MaxLoss::Amount { value };
        trade.scene.state.mode.max_loss = MaxLoss::Amount { value };
        near(trade.next_stop(0.1), stop);
    }
}

// `follow`: a row that cannot be read is not a missing one
#[test]
fn an_unreadable_row_ends_nothing() {
    let mut trade = Trade::open(percent(1.0));
    trade.frame(vec![long(f64::NAN)], trade_stop(59_000.0));
    trade.wait(120_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
}

// `PROVEN_FLAT_MS`: a fresh record may be ahead of a list proven complete, for a moment
#[test]
fn a_list_proven_complete_ends_an_unseen_record_after_a_moment() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.positions_complete = true;
    trade.tick(0.0);
    let due = trade.scene.state.closed_trades_due(ACCOUNT);
    assert_eq!(due, Some(trade.scene.now + 2_000.0));
    trade.tick(1_999.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.tick(1.0);
    assert_eq!((trade.frozen(), trade.reads), (None, 0));
    assert_eq!(trade.scene.state.closed_trades_due(ACCOUNT), None);
}

// Rust only: a resident cannot save the end of a trade, so the settings hand the record back
#[test]
fn a_delivery_never_brings_back_a_trade_the_resident_saw_end() {
    let mut trade = Trade::open(percent(1.0));
    let settings = trade.scene.state.frozen().clone();
    trade.restart(true, trade_stop(59_000.0));
    trade.scene.state = trade.scene.state.clone().resident();
    trade.frame(vec![long(0.1)], trade_stop(59_000.0));
    trade.frame(vec![], vec![]);
    trade.scene.state.set_frozen_max_loss(&settings);
    assert_eq!(trade.frozen(), None);
    // nor once its own next trade is open, or over again
    trade.scene.balance = 5_000.0;
    trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    trade.scene.state.set_frozen_max_loss(&settings);
    assert_eq!(trade.frozen(), Some(50.0));
    trade.tick(0.0);
    trade.frame(vec![], vec![]);
    trade.scene.state.set_frozen_max_loss(&settings);
    assert_eq!(trade.frozen(), None);
    // another record there is a page's word on the trade now open
    let mut newer = settings.clone();
    newer[ACCOUNT][SYMBOL]["long"]["value"] = json!(70.0);
    trade.scene.state.set_frozen_max_loss(&newer);
    assert_eq!(trade.frozen(), Some(70.0));
}

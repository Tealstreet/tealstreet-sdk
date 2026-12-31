//! Ports of the TEAL-1071 cases in `autoStopAsyncAdds.test.ts`: an open trade keeps the max loss it was opened
//! with, and the next trade never gets it, on an account whose position list is never proven complete too.
//! 0.1 long from 60,000 stops 1,000 away for a max loss of 100, 500 for 50.

use std::rc::Rc;

use serde_json::json;

use super::closed_trade::{SideAsk, SidePosition, TradesView, lists_live};
use super::fixtures::*;
use super::flat_side_tests::{Scene, percent};
use super::maintainer::{CorePricing, MaintainerState, plan_side};
use super::state::{AutoStopState, AutoStopTradeState, HostPosition};
use crate::settings::MaxLoss;
use crate::types::{Leg, Order, PositionSide};

/// One frame's gap: a host that sees every frame follows this often.
const STEP: f64 = 5_000.0;

struct Trade {
    scene: Scene,
    /// What the exchange answers a positions read; None: it has no such read.
    answer: Option<SidePosition>,
    reads: usize,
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
        let now = self.scene.now;
        self.scene.view(|scene, view| {
            let trades = TradesView {
                positions: view.positions,
                positions_loaded: view.positions_loaded,
                positions_cover: view.positions_cover,
                positions_stale: view.positions_stale,
                balance_loaded: view.balance_loaded,
                live: lists_live(view.private_live, view.orders_stale, view.positions_stale),
                positions_requested_at: view.positions_requested_at,
                positions_undated: view.positions_undated,
                has_market: &|symbol| symbol == SYMBOL,
            };
            scene
                .state
                .follow_closed_trades(ACCOUNT, None, &trades, now);
        });
        for ask in self.scene.state.take_side_asks(ACCOUNT, now) {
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

    /// The position closed: a complete and current list no longer has its row.
    fn closed(&mut self) {
        self.scene.positions_complete = true;
        self.frame(vec![], vec![]);
        self.scene.positions_complete = false;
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
        self.scene.state = AutoStopState::new(mode, &json!(null), &frozen, &json!({}));
        self.scene.maintainer = Default::default();
        self.scene.positions = Vec::new();
        self.scene.orders = orders;
        self.scene.positions_loaded = positions_loaded;
    }

    /// The account's engine was built again: what this host knows goes on, with no row or list of the old one.
    fn rebuild(&mut self) {
        let known = self.scene.state.trade_memory();
        self.restart(false, vec![]);
        self.scene.state.take_on_trades(&known);
        self.scene.positions_requested_at = None;
        self.tick(STEP);
        self.scene.positions_loaded = true;
    }

    /// A complete list asked for just now landed, whether or not a row in it changed.
    fn read_list(&mut self) {
        self.scene.positions_complete = true;
        self.scene.positions_requested_at = Some(self.scene.now);
    }

    /// The old trade's row comes late: its max loss is still the one it was opened with, and no stop loosens.
    #[track_caller]
    fn the_late_row_keeps_it(&mut self) {
        let moves = self.frame(vec![long(0.1)], trade_stop(59_000.0));
        self.wait(30_000.0);
        assert_eq!(self.frozen(), Some(100.0));
        assert!(
            moves.iter().all(|price| *price > 58_999.0),
            "loosened to {moves:?}"
        );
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
        trade.closed();
        assert_eq!(trade.frozen(), None);
        trade.scene.balance = balance;
        near(trade.next_stop(0.1), stop);
        trade.frame(vec![long(0.1)], trade_stop(stop));
        assert_eq!(trade.frozen(), Some(budget));
        trade.wait(30_000.0);
        assert_eq!(trade.frozen(), Some(budget));
    }
}

// TEAL-1258: a list that is not complete may only lack the row, so the trade is held until something proves it closed
#[test]
fn a_position_missing_from_an_incomplete_list_ends_no_trade() {
    let mut trade = Trade::open(percent(1.0));
    trade.scene.balance = 5_000.0;
    trade.frame(vec![], vec![]);
    trade.wait(600_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    let unsettled = |trade: &Trade| {
        let state = &trade.scene.state;
        state.closed_trade_unsettled(ACCOUNT, SYMBOL, PositionSide::Long)
    };
    assert!(unsettled(&trade));
    near(trade.next_stop(0.1), 59_500.0);
    // the row that shows next may be another trade's: its stop is not moved away
    let moves = trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    assert!(moves.is_empty() && !unsettled(&trade), "moved to {moves:?}");
    assert_eq!(trade.frozen(), Some(100.0));
    trade.closed();
    assert_eq!(trade.frozen(), None);
}

#[test]
fn the_exchange_is_asked_at_once_when_a_position_leaves_an_incomplete_list() {
    for (answer, left) in [
        (SidePosition::Flat, None),
        (SidePosition::Open, Some(100.0)),
        (SidePosition::Unlisted, Some(100.0)),
    ] {
        let mut trade = Trade::open(percent(1.0));
        trade.answer = Some(answer);
        trade.frame(vec![], vec![]);
        assert_eq!((trade.reads, trade.frozen()), (1, left), "{answer:?}");
    }
}

#[test]
fn a_wait_from_before_the_row_showed_never_delays_the_ask_when_it_leaves() {
    let mut trade = Trade::open(percent(1.0));
    trade.answer = Some(SidePosition::Open);
    trade.frame(vec![], vec![]);
    trade.wait(100_000.0);
    let due = trade.scene.state.closed_trades_due(ACCOUNT);
    assert!(
        due.is_some_and(|due| due > trade.scene.now + 1_000.0),
        "a wait runs"
    );
    trade.frame(vec![long(0.1)], trade_stop(59_000.0));
    let before = trade.reads;
    trade.answer = Some(SidePosition::Flat);
    trade.frame(vec![], vec![]);
    assert_eq!((trade.reads, trade.frozen()), (before + 1, None));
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
    for (loaded, stale) in [(true, true), (false, false)] {
        let mut trade = Trade::open(percent(1.0));
        trade.scene.orders_loaded = loaded;
        trade.scene.orders_stale = stale;
        trade.scene.positions_complete = true;
        trade.scene.positions = vec![];
        trade.tick(0.0);
        trade.scene.balance = 5_000.0;
        // the next position comes from the exchange's own app, one frame later
        trade.frame(vec![long(0.1)], trade_stop(59_000.0));
        (trade.scene.orders_loaded, trade.scene.orders_stale) = (true, false);
        trade.scene.positions_complete = false;
        trade.frame(vec![long(0.1)], vec![]);
        assert_eq!(trade.frozen(), Some(50.0), "{loaded} {stale}");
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
    // read again, the list may lack the row for a while: what was seen before says nothing now
    trade.scene.positions_loaded = true;
    trade.scene.orders_loaded = true;
    trade.wait(60_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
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
        trade.the_late_row_keeps_it();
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

// TS: "never ends it on time alone, where the exchange has no such read"
#[test]
fn time_alone_never_ends_it() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.balance = 20_000.0;
    trade.wait(600_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.the_late_row_keeps_it();
}

// TS: "asks the exchange less and less often while it cannot say"
#[test]
fn the_exchange_is_asked_less_and_less_often() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    assert_eq!(trade.scene.state.closed_trades_due(ACCOUNT), None);
    trade.tick(0.0);
    let start = trade.scene.now;
    let mut asked = vec![0.0];
    while trade.reads < 9 {
        let due = trade.scene.state.closed_trades_due(ACCOUNT).unwrap();
        trade.tick(due - trade.scene.now - 1.0);
        assert_eq!(trade.reads, asked.len(), "not before it is due");
        trade.tick(1.0);
        asked.push((trade.scene.now - start) / 1_000.0);
    }
    assert_eq!(
        asked,
        [
            0.0, 15.0, 45.0, 105.0, 225.0, 465.0, 765.0, 1_065.0, 1_365.0
        ]
    );
}

// TS: "keeps it when the old trade's row comes late, after an opening that $opening": what was sent from here
// decides nothing, however it ended
#[test]
fn an_opening_sent_meanwhile_ends_nothing() {
    for size in [0.05, 0.1, 500.0] {
        let mut trade = Trade::open(percent(1.0));
        trade.restart(true, vec![]);
        trade.scene.balance = 20_000.0;
        trade.tick(1_000.0);
        trade.scene.view(|scene, view| {
            super::maintainer::plan_side(
                &super::maintainer::CorePricing,
                &mut scene.state,
                ACCOUNT,
                &view,
                SYMBOL,
                PositionSide::Long,
                Some(&[market_leg(size)]),
                scene.now,
            );
        });
        assert_eq!(trade.frozen(), Some(100.0), "{size}");
        trade.the_late_row_keeps_it();
    }
}

// TS: "keeps it when the old trade's row comes late, after a resting entry was cancelled"
#[test]
fn a_cancelled_entry_ends_nothing() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.balance = 20_000.0;
    trade.frame(vec![], resting_entry(58_500.0));
    trade.frame(vec![], vec![]);
    trade.the_late_row_keeps_it();
}

// TS: "keeps it while the exchange says open, though an entry rests on the side and its row takes minutes"
#[test]
fn a_resting_entry_never_outweighs_an_open_answer() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.answer = Some(SidePosition::Open);
    trade.scene.balance = 20_000.0;
    trade.frame(vec![], resting_entry(58_500.0));
    trade.wait(120_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.the_late_row_keeps_it();
}

// TS: "keeps it on a list proven complete while $state"
#[test]
fn a_complete_list_without_a_live_connection_or_a_new_read_ends_nothing() {
    for (state, live, orders_stale, positions_stale, reads) in [
        ("its private connection is down", false, false, false, true),
        ("its order list is out of date", true, true, false, true),
        ("its positions list is out of date", true, false, true, true),
        ("no list was asked for since", true, false, false, false),
    ] {
        let mut trade = Trade::open(percent(1.0));
        trade.restart(true, vec![]);
        trade.scene.positions_complete = true;
        trade.scene.private_live = live;
        trade.scene.orders_stale = orders_stale;
        trade.scene.positions_stale = positions_stale;
        trade.scene.balance = 20_000.0;
        for _ in 0..24 {
            if reads {
                trade.read_list();
            }
            trade.tick(STEP);
            trade.scene.round_now();
        }
        // the gate plans too
        trade.next_stop(0.01);
        assert_eq!(trade.frozen(), Some(100.0), "{state}");
        trade.the_late_row_keeps_it();
    }
}

// The trade closed while no host watched, on a venue without a positions read: the first complete list settles it,
// so the next trade opens at its own balance.
#[test]
fn the_first_complete_list_after_a_restart_ends_it() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(false, vec![]);
    trade.tick(0.0); // the settings are here before any list
    trade.scene.balance = 5_000.0;
    trade.scene.now += 1.0;
    trade.read_list();
    trade.scene.positions_loaded = true;
    trade.tick(0.0);
    assert_eq!(trade.frozen(), None);
    near(trade.next_stop(0.1), 59_500.0);
    trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    assert_eq!(trade.frozen(), Some(50.0));
}

// A list on its way when the record arrived may be older than the trade, however long ago it landed.
#[test]
fn a_complete_list_asked_for_before_the_record_was_held_ends_nothing() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(false, vec![]);
    trade.read_list();
    let held_at = trade.scene.now;
    trade.tick(0.0);
    trade.scene.positions_requested_at = Some(held_at - 200.0);
    trade.scene.positions_loaded = true;
    trade.tick(STEP);
    trade.scene.now += 100.0;
    trade.read_list();
    trade.tick(0.0);
    assert_eq!(trade.frozen(), Some(100.0), "the next, too soon after it");
    trade.scene.positions_requested_at = Some(held_at - 100.0);
    trade.wait(600_000.0);
    assert_eq!(trade.frozen(), Some(100.0), "another as old");
    trade.read_list();
    trade.tick(0.0);
    assert_eq!(trade.frozen(), None);
}

// Reviewer B on #12301: a record pushed once the engine has its list needs one that lands 2 s after the side was first
// seen empty, however soon the next was asked for: an exchange can lag a trade that just opened.
#[test]
fn a_record_pushed_later_needs_a_list_that_lands_later() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.tick(0.0);
    trade.scene.now += 100.0;
    trade.read_list();
    trade.tick(1_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.wait(600_000.0);
    assert_eq!(trade.frozen(), Some(100.0), "time alone");
    trade.read_list();
    trade.tick(0.0);
    assert_eq!(trade.frozen(), None);
}

// A list no request dates, as a stream's: only one that lands 2 s after the side was first seen empty counts.
#[test]
fn an_undated_list_counts_only_when_it_lands_later() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(false, vec![]);
    trade.scene.positions_complete = true;
    trade.tick(0.0);
    let land = |trade: &mut Trade, ms: f64| {
        trade.scene.positions_undated += 1;
        trade.scene.positions_loaded = true;
        trade.tick(ms);
        trade.frozen()
    };
    assert_eq!(land(&mut trade, STEP), Some(100.0), "the first one");
    assert_eq!(land(&mut trade, 1_900.0), Some(100.0), "too soon");
    trade.wait(600_000.0);
    assert_eq!(trade.frozen(), Some(100.0), "time alone");
    trade.scene.private_live = false;
    assert_eq!(land(&mut trade, STEP), Some(100.0), "the link is down");
    trade.scene.private_live = true;
    trade.tick(STEP);
    trade.scene.positions_complete = false;
    assert_eq!(land(&mut trade, STEP), Some(100.0), "not complete");
    trade.scene.positions_complete = true;
    trade.tick(STEP);
    assert_eq!(trade.frozen(), Some(100.0), "no list since");
    assert_eq!(land(&mut trade, STEP), None);
}

// The list was proven complete while the connection was down, and no longer is when it comes back.
#[test]
fn a_list_no_longer_complete_ends_nothing() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(false, vec![]);
    trade.tick(0.0);
    trade.scene.positions_loaded = true;
    trade.scene.private_live = false;
    trade.tick(STEP);
    trade.read_list();
    trade.scene.positions_complete = false;
    trade.scene.private_live = true;
    trade.wait(60_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
}

// A complete list says nothing while the connection is down; one asked for since the record came counts once it is back.
#[test]
fn a_complete_list_counts_only_once_the_connection_is_back() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(false, vec![]);
    trade.tick(0.0);
    trade.scene.positions_loaded = true;
    trade.scene.private_live = false;
    trade.tick(STEP);
    trade.read_list();
    trade.wait(60_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.scene.private_live = true;
    trade.tick(0.0);
    assert_eq!(trade.frozen(), None);
}

/// A trade frozen at 100 closed unseen, the balance halved, and the next one opened at 50 before anything proved it.
fn next_trade_on_an_unproven_record(answer: Option<SidePosition>) -> Trade {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.answer = answer;
    trade.scene.balance = 5_000.0;
    trade.tick(STEP);
    near(trade.next_stop(0.1), 59_500.0);
    let moves = trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    assert!(moves.is_empty(), "moved to {moves:?}");
    trade
}

/// Rounds for `ms`; the prices their amends sent.
fn rounds(trade: &mut Trade, ms: f64) -> Vec<f64> {
    let mut moves = Vec::new();
    for _ in 0..(ms / STEP).ceil() as usize {
        trade.tick(STEP);
        moves.extend(trade.scene.round_now());
    }
    moves
}

// TS: "never has its stop moved away: $after", "still has its stop moved nearer"
#[test]
fn the_next_trades_stop_never_loosens_on_an_unproven_record() {
    for answer in [None, Some(SidePosition::Open), Some(SidePosition::Unlisted)] {
        let mut trade = next_trade_on_an_unproven_record(answer);
        assert_eq!(rounds(&mut trade, 600_000.0), Vec::<f64>::new());
        trade.scene.positions_loaded = false;
        trade.tick(STEP);
        trade.scene.positions_loaded = true;
        assert_eq!(rounds(&mut trade, 60_000.0), Vec::<f64>::new());
        assert_eq!(trade.frozen(), Some(100.0));
        // a stop farther than the record allows still comes nearer
        trade.scene.orders = trade_stop(58_000.0);
        let moves = rounds(&mut trade, 60_000.0);
        near(moves[0], 59_000.0);
        assert_eq!(moves.len(), 1);
    }
}

// TS: "gets its whole stop where its entry's own stop rests, not at the old trade's"
#[test]
fn a_whole_stop_goes_where_the_next_trades_own_stop_rests() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.balance = 5_000.0;
    trade.tick(STEP);
    let sized = Order {
        amount: 0.1,
        remaining: 0.1,
        close: None,
        ..Order::clone(&stop("auto", 59_500.0))
    };
    let mut moves = trade.frame(vec![long(0.1)], vec![Rc::new(sized)]);
    moves.extend(rounds(&mut trade, 10_000.0));
    assert!(moves.is_empty(), "moved to {moves:?}");
    assert!(!trade.scene.placed.is_empty());
    for price in &trade.scene.placed {
        near(*price, 59_500.0);
    }
}

// Rust only: a farther replacement sent for the old trade shows once the trade there may be the next one, so the
// nearer stop is not let go for it. Coinbase, as the other venues drop such a cancel before they get to it.
#[test]
fn a_resident_keeps_the_nearer_stop_when_the_trade_may_be_the_next_one() {
    for next in [false, true] {
        let sized = |id: &str, price: f64| {
            Rc::new(Order {
                amount: 0.1,
                remaining: 0.1,
                close: None,
                ..Order::clone(&stop(id, price))
            })
        };
        let mut trade = Trade::open(percent(1.0));
        trade.scene.exchange = "coinbase".into();
        trade.scene.maintainer = MaintainerState::arriving_by_id();
        trade.frame(vec![long(0.1)], vec![sized("old", 59_500.0)]);
        rounds(&mut trade, 60_000.0);
        let sent = trade.scene.placed.clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        near(sent[0], 59_000.0);
        assert_eq!(trade.scene.cancels, 0);
        if next {
            let maintainer = std::mem::take(&mut trade.scene.maintainer);
            trade.restart(true, vec![sized("old", 59_500.0)]);
            trade.scene.maintainer = maintainer;
            trade.tick(STEP);
        }
        let rows = vec![sized("old", 59_500.0), sized("new", sent[0])];
        trade.frame(vec![long(0.1)], rows);
        assert_eq!(trade.scene.cancels, usize::from(!next), "next: {next}");
    }
}

// The same for a cancel the venue refused before: it goes again only while the replacement is as near as the stop held.
#[test]
fn a_refused_cancel_is_not_sent_again_for_a_farther_stop_when_the_trade_may_be_the_next_one() {
    for next in [false, true] {
        let sized = |id: &str, price: f64| {
            Rc::new(Order {
                amount: 0.1,
                remaining: 0.1,
                close: None,
                ..Order::clone(&stop(id, price))
            })
        };
        let mut trade = Trade::open(percent(1.0));
        trade.scene.exchange = "bitrue".into();
        trade.scene.cancels_refused = true;
        trade.frame(vec![long(0.1)], vec![sized("old", 58_500.0)]);
        let sent = trade.scene.placed.clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        near(sent[0], 59_000.0);
        let rows = vec![sized("old", 58_500.0), sized("new", sent[0])];
        trade.frame(vec![long(0.1)], rows.clone());
        assert_eq!(trade.scene.cancels, 1);
        if next {
            let maintainer = std::mem::take(&mut trade.scene.maintainer);
            trade.restart(true, rows);
            trade.scene.maintainer = maintainer;
            trade.tick(STEP);
        }
        // half the position is planned at 58,000, and the replacement was moved to 58,200
        let rows = vec![sized("old", 58_500.0), sized("new", 58_200.0)];
        trade.frame(vec![long(0.05)], rows);
        assert_eq!(trade.scene.cancels, 1 + usize::from(!next), "next: {next}");
    }
}

// An unread list and an engine built again leave the doubt where it was.
#[test]
fn the_hold_survives_an_engine_built_again() {
    let mut trade = next_trade_on_an_unproven_record(None);
    trade.rebuild();
    let moves = trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    assert!(moves.is_empty(), "moved to {moves:?}");
    assert_eq!(rounds(&mut trade, 600_000.0), Vec::<f64>::new());
    assert_eq!(trade.frozen(), Some(100.0));

    // the old engine's row is no evidence in the new one
    trade.rebuild();
    trade.wait(60_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    let known = trade.scene.state.trade_memory();
    trade.scene.state.take_on_trades(&known);
    trade.frame(vec![], vec![]);
    assert_eq!(
        trade.frozen(),
        Some(100.0),
        "nor where its first list is read at once"
    );
    // its first complete list is: this host held the record before it was asked for
    trade.read_list();
    trade.tick(0.0);
    assert_eq!(trade.frozen(), None);
}

// A question the last engine was asked says nothing to the next one's watch.
#[test]
fn an_answer_for_the_last_engine_settles_nothing_in_the_next() {
    let mut trade = Trade::open(percent(1.0));
    let ask = asked(&mut trade);
    let known = trade.scene.state.trade_memory();
    trade.scene.state.take_on_trades(&known);
    assert!(!flat(&mut trade, &ask));
    trade.tick(0.0);
    assert_eq!(trade.frozen(), Some(100.0));
}

// TS: "gets its first stop at the smaller of the frozen and the current max loss: $limit"
#[test]
fn the_next_trades_first_stop_takes_the_smaller_max_loss() {
    for (limit, last, balance, expected) in [
        ("the current, the smaller", 60_000.0, 5_000.0, 59_500.0),
        ("the frozen, the smaller", 60_000.0, 20_000.0, 59_000.0),
        (
            "the market is past the current",
            59_400.0,
            5_000.0,
            59_000.0,
        ),
    ] {
        let mut trade = Trade::open(percent(1.0));
        trade.restart(true, vec![]);
        (trade.scene.balance, trade.scene.last) = (balance, last);
        trade.tick(1_000.0);
        trade.scene.placed.clear();
        trade.frame(vec![long(0.1)], vec![]);
        rounds(&mut trade, 10_000.0);
        let placed = std::mem::take(&mut trade.scene.placed);
        assert!(!placed.is_empty(), "{limit}");
        placed.iter().for_each(|price| near(*price, expected));
        let mut moves = trade.frame(vec![long(0.1)], trade_stop(placed[0]));
        moves.extend(rounds(&mut trade, 30_000.0));
        assert!(moves.is_empty(), "{limit}: moved to {moves:?}");
        assert!(trade.scene.placed.is_empty(), "{limit}");
        assert_eq!(trade.frozen(), Some(100.0), "{limit}");
    }
}

// TS: "gets its first stop at the frozen max loss while the balance $state"
// An unread balance is a max loss of 0, which fits at the entry price once the trade is in profit.
#[test]
fn the_next_trades_first_stop_is_never_priced_from_an_unread_balance() {
    for (state, balance, loaded) in [
        ("is no finite number", f64::NAN, false),
        ("has not loaded", 0.0, false),
        ("has not loaded, and its last one was half", 5_000.0, false),
        ("is no finite number in a loaded store", f64::NAN, true),
    ] {
        let mut trade = Trade::open(percent(1.0));
        trade.restart(true, vec![]);
        trade.scene.last = 62_000.0;
        trade.tick(1_000.0);
        (trade.scene.balance, trade.scene.balance_loaded) = (balance, loaded);
        trade.scene.placed.clear();
        trade.frame(vec![long(0.1)], vec![]);
        rounds(&mut trade, 10_000.0);
        assert!(!trade.scene.placed.is_empty(), "{state}");
        for price in &trade.scene.placed {
            assert!((59_000.0..59_150.0).contains(price), "{state}: {price}");
        }
        assert_eq!(trade.frozen(), Some(100.0), "{state}");
    }
}

// A fixed amount needs no balance: the smaller max loss still prices the first stop.
#[test]
fn a_fixed_amounts_first_stop_needs_no_balance() {
    let mut trade = Trade::open(MaxLoss::Amount { value: 100.0 });
    let mut frozen = trade.scene.state.frozen().clone();
    frozen[ACCOUNT][SYMBOL]["long"]["value"] = json!(200.0);
    let mode = trade.scene.state.mode.clone();
    trade.scene.state = AutoStopState::new(mode, &json!(null), &frozen, &json!({}));
    trade.restart(true, vec![]);
    assert_eq!(trade.frozen(), Some(200.0));
    trade.tick(1_000.0);
    (trade.scene.balance, trade.scene.balance_loaded) = (0.0, false);
    trade.scene.placed.clear();
    trade.frame(vec![long(0.1)], vec![]);
    near(trade.scene.placed[0], 59_000.0);
}

// TS: "gets it there again when the trader cancels it"
#[test]
fn a_cancelled_stop_comes_back_where_it_was() {
    let mut trade = next_trade_on_an_unproven_record(None);
    rounds(&mut trade, 20_000.0);
    trade.scene.placed.clear();
    trade.frame(vec![long(0.1)], vec![]);
    rounds(&mut trade, 10_000.0);
    near(trade.scene.placed[0], 59_500.0);
}

// An unfilled entry's own stop is not the position's first, which is still priced at the smaller max loss.
#[test]
fn a_resting_entrys_stop_is_not_the_positions_first() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.balance = 5_000.0;
    trade.tick(1_000.0);
    trade.scene.placed.clear();
    let nearer_and_smaller = |order: &Rc<Order>| {
        Rc::new(Order {
            amount: 0.01,
            remaining: 0.01,
            price: if order.price == 59_000.0 {
                59_800.0
            } else {
                order.price
            },
            ..Order::clone(order)
        })
    };
    let orders = resting_entry(58_000.0)
        .iter()
        .map(nearer_and_smaller)
        .collect();
    let mut stops = trade.frame(vec![long(0.1)], orders);
    stops.extend(rounds(&mut trade, 10_000.0));
    stops.append(&mut trade.scene.placed);
    assert!(!stops.is_empty());
    // both share the 50 set now
    stops.iter().for_each(|price| near(*price, 59_527.0));
}

/// A resting add of 0.001 and its own stop at `price`, listed with no `parent_id` as KuCoin and Hyperliquid do.
fn add_with_unnamed_stop(exchange: &str, price: f64) -> [Rc<Order>; 2] {
    let (id, tag) = match exchange {
        "kucoin" => ("e1__stop_loss", "tsasl1234567890123456".to_owned()),
        _ => ("child", format!("0x74736173{}", "a".repeat(24))),
    };
    let add = Order {
        price: 59_900.0,
        ..entry("e1", Some(&tag))
    };
    let own = Order {
        client_order_id: Some(tag),
        amount: 0.001,
        remaining: 0.001,
        ..stop(id, price)
    };
    [Rc::new(add), Rc::new(own)]
}

/// The next trade beside such an add, on a record nothing has proven over.
fn beside_an_unnamed_stop(exchange: &str, price: f64, own: Option<Order>) -> (Trade, Vec<f64>) {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.exchange = exchange.into();
    trade.scene.balance = 5_000.0;
    trade.tick(1_000.0);
    trade.scene.placed.clear();
    trade.scene.placed_amounts.clear();
    let mut orders: Vec<Rc<Order>> = own.into_iter().map(Rc::new).collect();
    orders.extend(add_with_unnamed_stop(exchange, price));
    let mut moves = trade.frame(vec![long(0.1)], orders);
    moves.extend(rounds(&mut trade, 30_000.0));
    (trade, moves)
}

// TS: "on $name, beside a resting add's own stop": "$where, still gets its first stop at the smaller max loss"
#[test]
fn a_stop_that_names_no_entry_is_not_the_positions_first_on_kucoin() {
    first_beside_an_unnamed_stop("kucoin", 59_000.0);
}

#[test]
fn a_nearer_stop_that_names_no_entry_is_not_the_positions_first_on_kucoin() {
    first_beside_an_unnamed_stop("kucoin", 59_250.0);
}

#[test]
fn a_stop_that_names_no_entry_is_not_the_positions_first_on_hyperliquid() {
    first_beside_an_unnamed_stop("hyperliquid", 59_000.0);
}

#[test]
fn a_nearer_stop_that_names_no_entry_is_not_the_positions_first_on_hyperliquid() {
    first_beside_an_unnamed_stop("hyperliquid", 59_250.0);
}

#[track_caller]
fn first_beside_an_unnamed_stop(exchange: &str, price: f64) {
    let (trade, moves) = beside_an_unnamed_stop(exchange, price, None);
    assert!(!trade.scene.placed.is_empty());
    near(trade.scene.placed[0], 59_500.0);
    assert_eq!(trade.scene.placed_amounts[0], 0.0);
    assert_eq!(trade.scene.cancels, 0);
    assert!(moves.is_empty(), "moved to {moves:?}");
}

// TS: "on $name, beside a resting add's own stop": "does not hold the position's stop to it"
#[test]
fn a_stop_that_names_no_entry_holds_nothing_on_kucoin() {
    no_hold_to_an_unnamed_stop("kucoin", "tsasl123456789012345b");
}

#[test]
fn a_stop_that_names_no_entry_holds_nothing_on_hyperliquid() {
    let tag = format!("0x74736173{}b", "a".repeat(23));
    no_hold_to_an_unnamed_stop("hyperliquid", &tag);
}

#[track_caller]
fn no_hold_to_an_unnamed_stop(exchange: &str, tag: &str) {
    let own = Order {
        client_order_id: Some(tag.into()),
        ..stop("own", 59_500.0)
    };
    let (trade, moves) = beside_an_unnamed_stop(exchange, 59_800.0, Some(own));
    assert!(moves.is_empty(), "moved to {moves:?}");
    let placed = &trade.scene.placed;
    assert!(placed.is_empty(), "placed at {placed:?}");
}

// TS: "takes a farther stop again once the exchange says the old trade closed"
#[test]
fn the_hold_ends_with_the_record() {
    let mut trade = next_trade_on_an_unproven_record(None);
    trade.closed();
    assert_eq!(trade.frozen(), None);
    let moves = trade.frame(vec![long(0.1)], trade_stop(59_800.0));
    assert_eq!(trade.frozen(), Some(50.0));
    near(moves[0], 59_500.0);
}

// A trade whose row a restarted host finds in its first list was never in doubt: its stop follows as before.
#[test]
fn a_row_in_the_first_list_holds_nothing() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(false, vec![]);
    trade.tick(0.0);
    trade.scene.positions_loaded = true;
    let moves = trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    near(moves[0], 59_000.0);
}

// TS: "keeps it through the empty list an engine publishes before its first account read"
#[test]
fn an_empty_list_before_the_first_account_read_ends_nothing() {
    for (max_loss, frozen) in [
        (percent(1.0), 100.0),
        (MaxLoss::Amount { value: 100.0 }, 100.0),
    ] {
        for proven in [false, true] {
            let mut trade = Trade::open(max_loss.clone());
            trade.scene.balance_loaded = false;
            trade.scene.positions_complete = proven;
            trade.frame(vec![], vec![]);
            // the gate and the passes both plan on it, with and without an entry
            trade.next_stop(0.01);
            trade.frame(vec![], resting_entry(58_500.0));
            trade.frame(vec![], vec![]);
            trade.wait(30_000.0);
            assert_eq!((trade.frozen(), trade.reads), (Some(frozen), 0));
            trade.scene.balance_loaded = true;
            trade.scene.positions_complete = false;
            trade.scene.balance = 20_000.0;
            trade.the_late_row_keeps_it();
        }
    }
}

/// An ask made on an unproven list just after a restart, its answer still on its way.
fn asked(trade: &mut Trade) -> SideAsk {
    trade.restart(true, vec![]);
    trade.scene.balance = 5_000.0;
    trade.scene.round_now();
    let now = trade.scene.now;
    trade.scene.view(|scene, view| {
        scene
            .state
            .follow_closed_trades_on(ACCOUNT, SYMBOL, &view, now)
    });
    let mut asks = trade.scene.state.take_side_asks(ACCOUNT, now);
    assert_eq!(asks.len(), 1);
    asks.remove(0)
}

fn flat(trade: &mut Trade, ask: &SideAsk) -> bool {
    let state = &mut trade.scene.state;
    state.note_side_answer(ACCOUNT, ask, SidePosition::Flat)
}

// TS: "ends it when the exchange answers flat after the next trade already shows"
#[test]
fn a_flat_answer_counts_after_the_next_trade_shows_and_a_newer_ask() {
    for asked_again in [false, true] {
        let mut trade = Trade::open(percent(1.0));
        let ask = asked(&mut trade);
        near(trade.next_stop(0.1), 59_500.0);
        if asked_again {
            trade.wait(20_000.0);
            assert_eq!(trade.reads, 1);
        }
        trade.frame(vec![long(0.1)], trade_stop(59_500.0));
        assert_eq!(trade.frozen(), Some(100.0));
        assert!(flat(&mut trade, &ask));
        trade.frame(vec![long(0.1)], trade_stop(59_500.0));
        assert_eq!(trade.frozen(), Some(50.0));
        assert!(!flat(&mut trade, &ask), "that is the next trade's record");
        assert_eq!(trade.frozen(), Some(50.0));
    }
}

// A flat answer counts for the record it was asked about, also when the list was unread in between
#[test]
fn a_flat_answer_never_settles_another_record() {
    let mut trade = Trade::open(percent(1.0));
    let ask = asked(&mut trade);
    trade.scene.positions_loaded = false;
    trade.tick(STEP);
    trade.scene.positions_loaded = true;
    trade.tick(STEP);
    assert!(flat(&mut trade, &ask));
    // and an answer that comes while it is unread ends it at the next loaded one
    let mut trade = Trade::open(percent(1.0));
    let ask = asked(&mut trade);
    trade.scene.positions_loaded = false;
    trade.tick(STEP);
    assert!(!flat(&mut trade, &ask));
    assert_eq!(trade.frozen(), Some(100.0));
    trade.scene.positions_loaded = true;
    trade.tick(STEP);
    assert_eq!(trade.frozen(), None);
    let mut trade = Trade::open(percent(1.0));
    // another session's record arrived, not followed yet
    let ask = asked(&mut trade);
    let mut newer = trade.scene.state.frozen().clone();
    newer[ACCOUNT][SYMBOL]["long"]["value"] = json!(70.0);
    trade.scene.state.set_frozen_max_loss(&newer);
    assert!(!flat(&mut trade, &ask));
    assert_eq!(trade.frozen(), Some(70.0));
}

// Rust only: the exchange is asked about a side only while it shows no row at all
#[test]
fn a_side_with_a_row_is_not_asked_about() {
    for row in [long(0.1), long(f64::NAN)] {
        let mut trade = Trade::open(percent(1.0));
        trade.restart(true, trade_stop(59_000.0));
        trade.scene.positions = vec![row];
        trade.wait(60_000.0);
        assert_eq!(trade.reads, 0);
        assert_eq!(trade.scene.state.closed_trades_due(ACCOUNT), None);
    }
}

// TS: "keeps it when the position is only partly closed"
#[test]
fn a_partial_close_ends_nothing() {
    let mut trade = Trade::open(percent(1.0));
    trade.scene.balance = 20_000.0;
    trade.frame(vec![long(0.04)], trade_stop(59_000.0));
    trade.wait(30_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
}

// TS: "ends only the long's where a hedged long closes beside its short"
#[test]
fn a_hedged_long_ends_without_its_short() {
    let mut trade = Trade::open(percent(1.0));
    let mut short = long(0.1);
    short.position.side = PositionSide::Short;
    let max_loss = percent(1.0);
    trade.scene.state.note_auto_stop_trade(
        ACCOUNT,
        SYMBOL,
        PositionSide::Short,
        Some(AutoStopTradeState::Open),
        &max_loss,
        Some(100.0),
        false,
        "USD",
    );
    trade.frame(vec![long(0.1), short.clone()], trade_stop(59_000.0));
    trade.scene.positions_complete = true;
    trade.frame(vec![short], vec![]);
    trade.wait(30_000.0);
    let left = trade
        .scene
        .state
        .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, false, None);
    assert_eq!((left.long, left.short), (None, Some(100.0)));
}

// TS: "while it cannot tell, a resting entry's own stop follows it both ways: $balance"
#[test]
fn a_resting_entrys_own_stop_follows_it_both_ways() {
    for (balance, proven, stop) in [
        (5_000.0, false, 58_500.0),
        (20_000.0, false, 57_000.0),
        (5_000.0, true, 58_500.0),
        (20_000.0, true, 57_000.0),
    ] {
        let mut trade = Trade::open(percent(1.0));
        trade.restart(true, vec![]);
        trade.scene.positions_complete = proven;
        trade.scene.balance = balance;
        let mut moves = trade.frame(vec![], resting_entry(58_000.0));
        moves.extend(rounds(&mut trade, 120_000.0));
        assert_eq!(moves.len(), 1, "{moves:?}");
        near(moves[0], stop);
        assert_eq!(trade.frozen(), Some(100.0));
    }
}

// TS: "lets a resting add's own stop follow its entry farther, and holds the position's"
#[test]
fn a_resting_adds_own_stop_follows_its_entry_and_the_positions_is_held() {
    let mut trade = next_trade_on_an_unproven_record(None);
    let own = |order: Order| {
        Rc::new(Order {
            amount: 0.01,
            remaining: 0.01,
            ..order
        })
    };
    let orders = vec![
        Rc::new(stop("next", 59_500.0)),
        own(Order {
            price: 59_300.0,
            ..entry("e1", Some("tsasl1234567890123456"))
        }),
        own(leg("e1__stop_loss", "e1", 59_290.0)),
    ];
    trade.frame(vec![long(0.1)], orders);
    rounds(&mut trade, 30_000.0);
    assert_eq!(trade.scene.orders[0].price, 59_500.0);
    let leg = trade.scene.orders[2].price;
    assert!(leg < 59_290.0, "{leg}");
}

// TS: "uses a record held at the start up once a list shows its row"
#[test]
fn a_list_that_shows_the_row_uses_up_what_was_asked_before_it() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(false, vec![]);
    trade.tick(0.0);
    trade.scene.now += 1.0;
    trade.read_list();
    trade.scene.positions_loaded = true;
    trade.scene.now += 1.0;
    trade.frame(vec![long(0.1)], trade_stop(59_000.0));
    trade.scene.positions_loaded = false;
    trade.tick(0.0);
    trade.scene.positions = vec![];
    trade.scene.positions_loaded = true;
    trade.scene.now += 1.0;
    trade.read_list();
    trade.tick(0.0);
    assert_eq!(trade.frozen(), Some(100.0), "no longer its first list");
    trade.wait(60_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.read_list();
    trade.tick(0.0);
    assert_eq!(trade.frozen(), None);
}

// Reviewer B on #12301: until a proof, a complete empty list leaves the side unproven, not flat.
#[test]
fn a_complete_empty_list_reads_unproven_until_a_proof() {
    let mut trade = Trade::open(percent(1.0));
    trade.restart(true, vec![]);
    trade.scene.positions_complete = true;
    let open = |trade: &mut Trade| {
        let now = trade.scene.now;
        trade.scene.view(|scene, view| {
            let (state, side) = (&mut scene.state, PositionSide::Long);
            plan_side(&CorePricing, state, ACCOUNT, &view, SYMBOL, side, None, now)
                .unwrap()
                .open
        })
    };
    trade.scene.now += 1.0;
    assert_eq!(open(&mut trade), None);
    trade.scene.now += STEP;
    trade.read_list();
    assert_eq!(open(&mut trade), Some(false));
    assert_eq!(trade.frozen(), None);
}

// TS: "gives the next trade the fixed max loss as it is set now: $change"
#[test]
fn a_fixed_max_loss_is_the_one_set_now() {
    for (value, stop) in [(100.0, 59_000.0), (40.0, 59_600.0)] {
        let mut trade = Trade::open(MaxLoss::Amount { value: 100.0 });
        trade.scene.balance = 5_000.0;
        trade.frame(vec![long(0.1)], trade_stop(59_000.0));
        assert_eq!(trade.frozen(), Some(100.0));
        trade.closed();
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

// Rust only: a resident cannot save the end of a trade, so the settings hand the record back
#[test]
fn a_delivery_never_brings_back_a_trade_the_resident_saw_end() {
    let mut trade = Trade::open(percent(1.0));
    let settings = trade.scene.state.frozen().clone();
    trade.restart(true, trade_stop(59_000.0));
    trade.scene.state = trade.scene.state.clone().resident();
    trade.frame(vec![long(0.1)], trade_stop(59_000.0));
    trade.closed();
    trade.scene.state.set_frozen_max_loss(&settings);
    assert_eq!(trade.frozen(), None);
    // nor once its own next trade is open, or over again
    trade.scene.balance = 5_000.0;
    trade.frame(vec![long(0.1)], trade_stop(59_500.0));
    trade.scene.state.set_frozen_max_loss(&settings);
    assert_eq!(trade.frozen(), Some(50.0));
    trade.tick(0.0);
    trade.closed();
    trade.scene.state.set_frozen_max_loss(&settings);
    assert_eq!(trade.frozen(), None);
    // nor on an engine built again, whose settings are the page's
    let known = trade.scene.state.trade_memory();
    let mode = trade.scene.state.mode.clone();
    let built = || AutoStopState::new(mode.clone(), &json!(null), &settings, &json!({})).resident();
    let mut next = built();
    assert!(next.has_open_frozen_max_loss(ACCOUNT), "control");
    next.take_on_trades(&known);
    assert!(!next.has_open_frozen_max_loss(ACCOUNT));
    next.set_frozen_max_loss(&settings);
    assert!(!next.has_open_frozen_max_loss(ACCOUNT));
    // another record there is a page's word on the trade now open
    let mut newer = settings.clone();
    newer[ACCOUNT][SYMBOL]["long"]["value"] = json!(70.0);
    trade.scene.state.set_frozen_max_loss(&newer);
    assert_eq!(trade.frozen(), Some(70.0));
}

// TEAL-1099, NX #12522: a row that left an out-of-date list is no close, and the first current list decides
fn left_an_out_of_date_list(rows: Vec<HostPosition>) -> Trade {
    let mut trade = Trade::open(percent(1.0));
    trade.read_list();
    trade.frame(vec![long(0.1)], trade_stop(59_000.0));
    trade.scene.positions_stale = true;
    trade.scene.balance = 20_000.0;
    trade.frame(rows, trade_stop(59_000.0));
    trade
}

#[test]
fn a_position_missing_from_an_out_of_date_list_ends_no_trade() {
    for rows in [Vec::new(), vec![long(0.0)]] {
        let mut trade = left_an_out_of_date_list(rows.clone());
        trade.wait(120_000.0);
        assert_eq!(trade.frozen(), Some(100.0));
        assert!(
            trade
                .scene
                .state
                .closed_trade_unsettled(ACCOUNT, SYMBOL, PositionSide::Long)
        );
        // back once the list is current: the same trade, whose stop may move farther again
        trade.scene.positions_stale = false;
        for moved in trade.frame(vec![long(0.1)], trade_stop(59_000.0)) {
            near(moved, 59_000.0);
        }
        assert_eq!(trade.frozen(), Some(100.0));
        assert!(
            !trade
                .scene
                .state
                .may_be_next_trade(ACCOUNT, SYMBOL, PositionSide::Long)
        );

        // or gone from it: over
        let mut trade = left_an_out_of_date_list(rows);
        trade.wait(30_000.0);
        trade.scene.positions_stale = false;
        trade.tick(0.0);
        assert_eq!(trade.frozen(), None);
    }
}

#[test]
fn after_a_gap_a_list_not_complete_ends_no_trade_but_the_exchange_is_asked_at_once() {
    let mut trade = left_an_out_of_date_list(Vec::new());
    trade.wait(300_000.0);
    (trade.scene.positions_stale, trade.scene.positions_complete) = (false, false);
    trade.answer = Some(SidePosition::Open);
    let before = trade.reads;
    trade.tick(10.0);
    assert_eq!(trade.reads, before + 1);
    trade.wait(60_000.0);
    assert_eq!(trade.frozen(), Some(100.0));
    trade.answer = Some(SidePosition::Flat);
    trade.wait(120_000.0);
    assert_eq!(trade.frozen(), None);
}

#[test]
fn a_short_missing_from_an_out_of_date_list_ends_only_once_it_is_current() {
    let mut trade = Trade::open(percent(1.0));
    trade.read_list();
    let mut short = long(0.1);
    short.position.side = PositionSide::Short;
    let max_loss = percent(1.0);
    trade.scene.state.note_auto_stop_trade(
        ACCOUNT,
        SYMBOL,
        PositionSide::Short,
        Some(AutoStopTradeState::Open),
        &max_loss,
        Some(100.0),
        false,
        "USD",
    );
    let of_short = |trade: &Trade| {
        let state = &trade.scene.state;
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, false, None)
            .short
    };
    trade.frame(vec![long(0.1), short], trade_stop(59_000.0));
    trade.scene.positions_stale = true;
    trade.frame(vec![long(0.1)], trade_stop(59_000.0));
    trade.wait(120_000.0);
    assert_eq!(of_short(&trade), Some(100.0));
    trade.scene.positions_stale = false;
    trade.tick(0.0);
    assert_eq!(of_short(&trade), None);
    assert_eq!(trade.frozen(), Some(100.0), "the long is still open");
}

//! Ports of `enforcedRiskAutoStop.flatSide.test.ts` (TEAL-633): a resting entry's stop keeps the max loss
//! it was placed at, on the real core and through whole account rounds. Each test names the TS test it ports.

use std::cell::Cell;
use std::rc::Rc;

use super::fixtures::*;
use super::maintainer::{
    Action, AmountLimits, Connection, CorePricing, MaintainerState, ORDERS_WAIT_MS, OrdersRead,
    PassContext, PassStep, SendResult, SidePass, StoreView, opening_on_its_way, plan_side,
};
use super::state::{AutoStopState, AutoStopTradeState, HostPosition};
use crate::attached_legs::fold_attached_legs;
use crate::settings::MaxLoss;
use crate::types::{
    AutoStopOrRefused, Book, Leg, Market, Order, OrderSide, OrderType, PositionSide, WorkingEntry,
};

const FAR_STOP: f64 = 50_000.0;

pub(super) fn percent(value: f64) -> MaxLoss {
    MaxLoss::PercentOfAdjustedBalance { value }
}

/// The TS suite's module state: one account, a resting long of 0.01 at 59,000 and its attached stop.
pub(super) struct Scene {
    pub(super) state: AutoStopState,
    pub(super) maintainer: MaintainerState,
    pub(super) orders: Vec<Rc<Order>>,
    pub(super) positions: Vec<HostPosition>,
    pub(super) positions_loaded: bool,
    pub(super) balance_loaded: bool,
    pub(super) positions_complete: bool,
    /// When the last list proven complete was asked for, and whether the private connection is up.
    pub(super) positions_requested_at: Option<f64>,
    pub(super) positions_undated: u64,
    pub(super) private_live: bool,
    pub(super) orders_loaded: bool,
    pub(super) orders_stale: bool,
    pub(super) positions_stale: bool,
    pub(super) balance: f64,
    /// The market's price.
    pub(super) last: f64,
    pub(super) max_loss: MaxLoss,
    /// An unread bracket makes the budget unreadable.
    pub(super) unread: bool,
    /// An opening order sent that no row shows yet.
    pub(super) sending: Vec<Rc<WorkingEntry>>,
    /// Rows the live book holds before the venue's list does (a page's optimistic rows).
    pub(super) optimistic: Vec<Rc<Order>>,
    pub(super) now: f64,
    /// The prices of the stops the passes placed.
    pub(super) placed: Vec<f64>,
    pub(super) placed_amounts: Vec<f64>,
    pub(super) cancels: usize,
    /// The venue refuses every cancel.
    pub(super) cancels_refused: bool,
    pub(super) exchange: String,
    pub(super) market: Market,
    /// The balance is dollars, or the coin the market is margined in.
    pub(super) balance_in_quote: bool,
}

impl Scene {
    pub(super) fn new() -> Self {
        let mut scene = Scene {
            state: state(),
            maintainer: MaintainerState::default(),
            orders: Vec::new(),
            positions: Vec::new(),
            positions_loaded: true,
            balance_loaded: true,
            positions_complete: true,
            positions_requested_at: None,
            positions_undated: 0,
            private_live: true,
            orders_loaded: true,
            orders_stale: false,
            positions_stale: false,
            balance: 10_000.0,
            last: 60_000.0,
            max_loss: percent(1.0),
            unread: false,
            sending: Vec::new(),
            optimistic: Vec::new(),
            now: T0,
            placed: Vec::new(),
            placed_amounts: Vec::new(),
            cancels: 0,
            cancels_refused: false,
            exchange: "bybit".into(),
            market: market(),
            balance_in_quote: true,
        };
        scene.state.mode.max_loss = percent(1.0);
        scene.rest(FAR_STOP);
        scene
    }

    /// The entry rests, its own stop at `price`.
    fn rest(&mut self, price: f64) {
        let sized = |order: Order| Order {
            amount: 0.01,
            remaining: 0.01,
            ..order
        };
        let entry = Order {
            price: 59_000.0,
            ..sized(entry("e1", Some("tsasl1234567890123456")))
        };
        self.orders = vec![
            Rc::new(entry),
            Rc::new(sized(leg("e1__stop_loss", "e1", price))),
        ];
    }

    fn stop(&self) -> f64 {
        self.orders[1].price
    }

    fn book(&self) -> Book {
        let rows: Vec<Rc<Order>> = self
            .orders
            .iter()
            .chain(&self.optimistic)
            .cloned()
            .collect();
        let mut book = book(&fold_attached_legs(&rows), self.max_loss.clone());
        book.adjusted_balance = self.balance;
        book.ctx.market = self.market.clone();
        book.ctx.balance_in_quote = self.balance_in_quote;
        book.reference_price = Some(self.last);
        book.positions = self.positions.iter().map(|p| p.position.clone()).collect();
        book.positions_loaded = self.positions_loaded;
        book.extra_entries = Some(self.sending.clone());
        if self.unread {
            book.bracket_unread_of = Some(Rc::new(|_: &Rc<Order>| true));
        }
        book
    }

    pub(super) fn view<T>(&mut self, run: impl FnOnce(&mut Self, StoreView<'_>) -> T) -> T {
        let (book, market) = (self.book(), self.market.clone());
        let (orders, positions) = (self.orders.clone(), self.positions.clone());
        let exchange = self.exchange.clone();
        let (covered, remaining_native) = (self.positions_complete, |_: &Order| None);
        let view = StoreView {
            exchange_name: &exchange,
            orders: &orders,
            positions: &positions,
            positions_loaded: self.positions_loaded,
            balance_loaded: self.balance_loaded,
            positions_cover: &|_| covered,
            positions_requested_at: self.positions_requested_at,
            positions_undated: self.positions_undated,
            private_live: self.private_live,
            orders_loaded: self.orders_loaded,
            orders_list_read: self.orders_loaded,
            orders_stale: self.orders_stale,
            positions_stale: self.positions_stale,
            account_orders_read_at: None,
            orders_read: &|_| OrdersRead::Pending,
            market: Some(&market),
            amount_limits: AmountLimits::default(),
            live_book: Some(&book),
            remaining_native: &remaining_native,
            count_may_be_low: false,
            price_is_old: false,
        };
        run(self, view)
    }

    fn begin_round(&mut self) -> Vec<String> {
        let book = self.book();
        self.maintainer.begin_account_round(
            &mut self.state,
            ACCOUNT,
            &self.exchange,
            &self.orders,
            &self.positions,
            self.positions_loaded,
            &|_| self.positions_complete,
            self.orders_loaded,
            self.orders_stale,
            self.positions_stale,
            &|symbol, side| symbol == SYMBOL && opening_on_its_way(&book, symbol, side),
            self.now,
        )
    }

    /// An amend lands on its own row, as the venue's next frame would show it.
    fn land(&mut self, id: &str, price: f64) {
        let row = self.orders.iter_mut().find(|o| o.id == id);
        let row = row.expect("the amended row rests");
        *row = Rc::new(Order {
            price,
            ..Order::clone(row)
        });
    }

    /// Another own entry rests like the first, its stop at `price`.
    fn rest_another(&mut self, id: &str, price: f64) {
        let (entry, leg) = (self.orders[0].clone(), self.orders[1].clone());
        self.orders.push(Rc::new(Order {
            id: id.into(),
            client_order_id: Some(format!("tsasl{id:a<16}")),
            ..Order::clone(&entry)
        }));
        self.orders.push(Rc::new(Order {
            id: format!("{id}__stop_loss"),
            parent_id: Some(id.into()),
            price,
            ..Order::clone(&leg)
        }));
    }

    /// Every stop on the side, by row.
    fn stops(&self) -> Vec<f64> {
        let stops = self.orders.iter();
        stops
            .filter(|o| o.order_type == OrderType::StopLoss)
            .map(|o| o.price)
            .collect()
    }

    fn round(&mut self) -> Vec<f64> {
        let moves = self.round_now();
        // past every loosening hold and wait
        self.now += 60_000.0;
        moves
    }

    /// One account round; any amend lands on the leg, as the venue's next frame would show it.
    pub(super) fn round_now(&mut self) -> Vec<f64> {
        let moves = Cell::new(Vec::new());
        for symbol in self.begin_round() {
            let mut pass = SidePass::new(ACCOUNT, &symbol, PositionSide::Long, K, M);
            let mut step = self.step(|ctx| pass.begin(ctx));
            while let PassStep::Send(action) = step {
                if let Action::PlaceStop { price, amount, .. } = &action {
                    self.placed.push(*price);
                    self.placed_amounts.push(*amount);
                }
                let cancel = matches!(action, Action::Cancel { .. });
                self.cancels += usize::from(cancel);
                if let Action::Amend {
                    order,
                    price: Some(price),
                    ..
                } = action
                {
                    let mut sent = moves.take();
                    sent.push(price);
                    moves.set(sent);
                    self.land(&order.id, price);
                }
                let answer = if cancel && self.cancels_refused {
                    SendResult::Failed {
                        message: "cancel refused".into(),
                        may_have_taken_effect: false,
                        fields: Default::default(),
                    }
                } else {
                    SendResult::Done { ids: Vec::new() }
                };
                step = self.step(|ctx| pass.resolve(ctx, answer));
            }
        }
        moves.into_inner()
    }

    pub(super) fn step(
        &mut self,
        run: impl FnOnce(&mut PassContext<'_, '_>) -> PassStep,
    ) -> PassStep {
        self.view(|scene, view| {
            run(&mut PassContext {
                pricing: &CorePricing,
                maintainer: &mut scene.maintainer,
                state: &mut scene.state,
                view,
                settings_current: true,
                now: scene.now,
            })
        })
    }

    /// TS `tightenAutoStopBeforeOpening`'s plan: the opening is priced and its record renewed.
    pub(super) fn price_opening(&mut self, leg: &Leg) -> f64 {
        let plan = self.view(|scene, view| {
            plan_side(
                &CorePricing,
                &mut scene.state,
                ACCOUNT,
                &view,
                SYMBOL,
                PositionSide::Long,
                Some(std::slice::from_ref(leg)),
                scene.now,
            )
        });
        match plan.expect("an enforced account plans").result {
            AutoStopOrRefused::Price(at) => at.price,
            other => panic!("expected a price: {other:?}"),
        }
    }

    pub(super) fn note_open(&mut self, resolved: f64) {
        self.state.note_auto_stop_trade(
            ACCOUNT,
            SYMBOL,
            PositionSide::Long,
            Some(AutoStopTradeState::Open),
            &self.max_loss.clone(),
            Some(resolved),
            false,
            "USD",
        );
    }

    pub(super) fn frozen(&self, include_resting: bool) -> Option<f64> {
        self.state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &self.max_loss, include_resting, None)
            .long
    }

    /// TS `openThenClose`: a trade this host saw open, whose row is gone from the list since.
    fn open_then_close(&mut self) {
        let orders = std::mem::take(&mut self.orders);
        self.positions = vec![long(0.01)];
        self.note_open(100.0);
        self.round();
        assert_eq!(self.frozen(false), Some(100.0));
        self.positions.clear();
        self.orders = orders;
    }

    #[track_caller]
    fn holds_across_balance_moves(&mut self) {
        assert_eq!(self.round().len(), 1, "the stop moves to its price once");
        for balance in [9_500.0, 9_000.0, 10_500.0, 11_000.0] {
            self.balance = balance;
            assert_eq!(
                self.round(),
                Vec::<f64>::new(),
                "moved at a balance of {balance}"
            );
        }
    }
}

fn opening_leg() -> Leg {
    Leg {
        price: 59_000.0,
        native_size: 0.01,
        market_filled: false,
        trigger: None,
    }
}

fn sent_entry(stop: f64) -> Rc<WorkingEntry> {
    Rc::new(WorkingEntry {
        price: 59_000.0,
        native_size: 0.01,
        market_filled: false,
        trigger: None,
        side: OrderSide::Buy,
        id: None,
        stop: Some(Some(stop)),
        known_stops: None,
        bracket_unread: false,
        close_only: false,
        filled: false,
        worst_fill: None,
        latest_rest: None,
        alternate_terms: false,
    })
}

// TS: "never amends the entry stop because the balance moved"
#[test]
fn a_balance_move_never_moves_the_entry_stop_on_a_flat_side() {
    Scene::new().holds_across_balance_moves();
}

// TS: "moves it when the max loss setting changes"
#[test]
fn a_new_max_loss_setting_moves_the_entry_stop() {
    let mut scene = Scene::new();
    scene.round();
    let before = scene.stop();
    scene.max_loss = percent(0.5);
    scene.state.mode.max_loss = percent(0.5);
    let moves = scene.round();
    assert_eq!(moves.len(), 1);
    assert!(moves[0] > before, "half the loss is a nearer stop");
}

// TS: "never amends the entry stop on a balance move while the side is not proven flat"
#[test]
fn a_balance_move_never_moves_the_entry_stop_while_the_side_is_unproven() {
    let mut scene = Scene::new();
    scene.positions_complete = false;
    scene.holds_across_balance_moves();
}

// TS: "never amends the entry stop on a balance move while the budget cannot be read"
#[test]
fn a_balance_move_never_moves_the_entry_stop_while_the_budget_is_unread() {
    let mut scene = Scene::new();
    scene.unread = true;
    scene.holds_across_balance_moves();
}

// TS: "keeps the max loss the entry was placed at while its row has not shown"
#[test]
fn a_sent_entry_keeps_its_max_loss_until_its_row_shows() {
    for positions_complete in [true, false] {
        let mut scene = Scene::new();
        scene.positions_complete = positions_complete;
        scene.round();
        let at_ten_k = scene.stop();
        scene.orders.clear();
        scene.round();
        // placed at a balance of 10,000, its stop priced from it
        scene.price_opening(&opening_leg());
        scene.sending = vec![sent_entry(at_ten_k)];
        // the balance moves, and rounds run, before the entry's row arrives
        scene.balance = 9_500.0;
        scene.round();
        scene.rest(at_ten_k);
        scene.sending.clear();
        assert_eq!(
            scene.round(),
            Vec::<f64>::new(),
            "positions_complete {positions_complete}"
        );
    }
}

// The same gap in a pass: an excluded or otherwise visited symbol plans its side with no row to see
#[test]
fn a_pass_over_a_sent_entry_keeps_its_max_loss() {
    let mut scene = Scene::new();
    scene.orders.clear();
    scene.price_opening(&opening_leg());
    assert_eq!(scene.frozen(true), Some(100.0));
    scene.sending = vec![sent_entry(FAR_STOP)];
    scene.balance = 9_500.0;
    let mut pass = SidePass::new(ACCOUNT, SYMBOL, PositionSide::Long, K, M);
    scene.step(|ctx| pass.begin(ctx));
    assert_eq!(scene.frozen(true), Some(100.0));
}

// TS: "through the pass behind its send and a balance move after its answer, until its row shows"
#[test]
fn an_answered_entry_keeps_its_max_loss_until_the_venue_lists_it() {
    for positions_complete in [true, false] {
        let mut scene = Scene::new();
        scene.positions_complete = positions_complete;
        let rows = std::mem::take(&mut scene.orders);
        scene.price_opening(&opening_leg());
        // answered: its optimistic row stands in for the send, and the venue's own list lacks it
        scene.optimistic = rows;
        scene.balance = 9_500.0;
        scene.round();
        assert_eq!(scene.frozen(true), Some(100.0));
        // a pass on the side reads the same book
        let mut pass = SidePass::new(ACCOUNT, SYMBOL, PositionSide::Long, K, M);
        scene.step(|ctx| pass.begin(ctx));
        assert_eq!(scene.frozen(true), Some(100.0));
        scene.orders = std::mem::take(&mut scene.optimistic);
        scene.round();
        assert_eq!(scene.frozen(true), Some(100.0));
    }
}

// TS: "prices a new trade from the balance at its first entry, not a stale one", and "… on a side never
// proven flat"
#[test]
fn the_next_trade_is_priced_from_the_balance_at_its_first_entry() {
    for positions_complete in [true, false] {
        let mut scene = Scene::new();
        scene.positions_complete = positions_complete;
        scene.round();
        let at_ten_k = scene.stop();
        scene.orders.clear();
        scene.round();
        scene.balance = 5_000.0;
        scene.rest(FAR_STOP);
        let moves = scene.round();
        assert_eq!(moves.len(), 1);
        assert!(moves[0] > at_ten_k, "1% of 5,000 is a nearer stop");
    }
}

// TEAL-1099: an out-of-date or unread list proves no entry gone or filled, however long it lasts; the first current
// ones do.
#[test]
fn only_current_lists_drop_a_resting_record() {
    for positions_complete in [true, false] {
        for (list, spoil) in [
            (
                "orders out of date",
                (|s| s.orders_stale = true) as fn(&mut Scene),
            ),
            ("orders unread", |s| s.orders_loaded = false),
            ("positions out of date", |s| s.positions_stale = true),
            ("positions unread", |s| s.positions_loaded = false),
        ] {
            let mut scene = Scene::new();
            scene.positions_complete = positions_complete;
            scene.round();
            scene.orders.clear();
            spoil(&mut scene);
            for _ in 0..3 {
                scene.begin_round();
                let mut pass = SidePass::new(ACCOUNT, SYMBOL, PositionSide::Long, K, M);
                scene.step(|ctx| pass.begin(ctx));
                assert_eq!(scene.frozen(true), Some(100.0), "{list}");
                scene.now += ORDERS_WAIT_MS;
            }
            (scene.orders_loaded, scene.orders_stale) = (true, false);
            (scene.positions_loaded, scene.positions_stale) = (true, false);
            scene.begin_round();
            assert_eq!(scene.frozen(true), None, "{list}");
        }
    }
}

// TEAL-1099, NX #12522: a position only an out-of-date list shows may be the last trade's. It freezes a side with no
// record, so a balance tick cannot move its stop, and replaces none a side already has.
#[test]
fn a_position_on_an_out_of_date_list_replaces_no_record() {
    let mut resting = Scene::new();
    resting.round();
    let mut bare = Scene::new();
    bare.orders.clear();
    for (mut scene, case) in [(resting, "a resting entry's"), (bare, "none")] {
        let before = scene.frozen(true);
        scene.positions = vec![long(0.01)];
        scene.positions_stale = true;
        scene.balance = 20_000.0;
        scene.round();
        assert_eq!(scene.frozen(true), before.or(Some(200.0)), "{case}");
        scene.balance = 30_000.0;
        scene.round();
        assert_eq!(scene.frozen(true), before.or(Some(200.0)), "{case}");
    }
}

// What the record is kept for: an entry an out-of-date order list missed still rests at the stop it was placed with
#[test]
fn an_entry_back_on_the_list_after_a_long_gap_keeps_its_stop() {
    let mut scene = Scene::new();
    scene.round();
    let entry = std::mem::take(&mut scene.orders);
    scene.orders_stale = true;
    scene.round();
    scene.round();
    scene.balance = 20_000.0;
    scene.orders = entry;
    scene.orders_stale = false;
    assert!(scene.round().is_empty());
    assert_eq!(scene.frozen(true), Some(100.0));
}

// TS staleOrdersWaited: an outage is counted apart, and a long one, or a drop after a steady minute,
// starts the wait over once, whether the drop was seen or only its close was counted
#[test]
fn a_reconnect_starts_the_wait_on_a_stale_order_list_over() {
    let (up, down) = (true, false);
    for (what, looks, left) in [
        ("never dropped", vec![(5_000.0, up, 0)], 10_000.0),
        (
            "still down",
            vec![(5_000.0, down, 1), (6_000.0, down, 1)],
            9_000.0,
        ),
        (
            "a short outage",
            vec![(5_000.0, down, 1), (6_000.0, up, 1)],
            10_000.0,
        ),
        (
            "a long outage",
            vec![(5_000.0, down, 1), (20_000.0, up, 1)],
            15_000.0,
        ),
        ("one between two looks", vec![(20_000.0, up, 1)], 15_000.0),
        (
            "a steady connection",
            vec![(60_000.0, down, 1), (1_000.0, up, 1)],
            15_000.0,
        ),
        (
            "a second long outage",
            vec![
                (5_000.0, down, 1),
                (20_000.0, up, 1),
                (5_000.0, down, 2),
                (20_000.0, up, 2),
            ],
            10_000.0,
        ),
    ] {
        let mut scene = Scene::new();
        scene.round();
        scene.orders.clear();
        scene.orders_stale = true;
        let look = |scene: &mut Scene, connected, closes| {
            let connection = Connection { connected, closes };
            let retry = scene
                .maintainer
                .note_connection(ACCOUNT, connection, true, true, scene.now);
            assert!(!retry, "{what}: the list is out of date");
        };
        look(&mut scene, up, 0);
        for (after, connected, closes) in looks {
            scene.now += after;
            look(&mut scene, connected, closes);
        }
        let ends = scene.maintainer.stale_orders_wait_ends(ACCOUNT, scene.now);
        assert_eq!(ends, Some(scene.now + left), "{what}");
        // read off the wait itself: it no longer drops the entry's record (TEAL-1099)
        scene.now += left - 1.0;
        scene.begin_round();
        let ends = scene.maintainer.stale_orders_wait_ends(ACCOUNT, scene.now);
        assert_eq!(ends, Some(scene.now + 1.0), "{what}");
        scene.now += 1.0;
        scene.begin_round();
        let ends = scene.maintainer.stale_orders_wait_ends(ACCOUNT, scene.now);
        assert_eq!(ends, None, "{what}");
    }
}

// `planSide`'s `ordersRead`: only a loaded, current list with no entry ends a resting record
#[test]
fn a_pass_drops_an_unproven_sides_resting_record_only_on_a_read_order_list() {
    for (loaded, stale, kept) in [
        (false, false, true),
        (true, true, true),
        (true, false, false),
    ] {
        let mut scene = Scene::new();
        scene.positions_complete = false;
        scene.round();
        scene.orders.clear();
        (scene.orders_loaded, scene.orders_stale) = (loaded, stale);
        let mut pass = SidePass::new(ACCOUNT, SYMBOL, PositionSide::Long, K, M);
        scene.step(|ctx| pass.begin(ctx));
        assert_eq!(scene.frozen(true).is_some(), kept, "{loaded} {stale}");
    }
}

// TS: "never takes an open trade's record for a resting one while its position is not shown", and "keeps an
// open trade's record while positions are not loaded yet (orders first on a reload)"
#[test]
fn an_open_trades_record_outlives_a_position_that_does_not_show() {
    for positions_loaded in [true, false] {
        let mut scene = Scene::new();
        scene.note_open(100.0);
        scene.balance = 20_000.0;
        scene.positions_loaded = positions_loaded;
        scene.positions_complete = false;
        scene.round();
        assert_eq!(scene.frozen(false), Some(100.0));
        scene.orders.clear();
        scene.round();
        assert_eq!(scene.frozen(false), Some(100.0));
    }
}

// TS: "drops the closed trade's record when the add's budget cannot be read on the closing pass"
#[test]
fn an_unread_add_takes_its_own_max_loss_not_the_closed_trades() {
    let mut scene = Scene::new();
    scene.open_then_close();
    scene.balance = 5_000.0;
    scene.unread = true;
    let moves = scene.round();
    assert_eq!(scene.frozen(false), None);
    assert_eq!(scene.frozen(true), Some(50.0));
    assert_eq!(moves.len(), 1);
    assert!((moves[0] - 54_000.0).abs() < 200.0, "{}", moves[0]);
}

// TS: "moves it with the entry price, keeping the loss frozen at the first entry"
#[test]
fn a_moved_entry_moves_its_stop_and_keeps_its_max_loss() {
    let mut scene = Scene::new();
    scene.round();
    let before = scene.stop();
    // the balance moves too: only the entry may move the stop
    scene.balance = 5_000.0;
    scene.land("e1", 58_000.0);
    let moves = scene.round();
    assert_eq!(moves.len(), 1);
    // the same 100 of loss from an entry 1,000 lower; 50 would land about 5,000 nearer
    assert!((moves[0] - (before - 1_000.0)).abs() < 100.0);
    assert_eq!(scene.frozen(true), Some(100.0));
}

// TEAL-1011: the record is a loss, not a price, so a resized entry's stop still moves, by the size alone.
#[test]
fn a_resized_entry_moves_its_stop_and_keeps_its_max_loss() {
    for positions_complete in [true, false] {
        for (size, distance) in [(0.02, 5_000.0), (0.005, 20_000.0)] {
            let mut scene = Scene::new();
            scene.positions_complete = positions_complete;
            scene.round();
            // the balance moves too: only the entry's size may move the stop
            scene.balance = 5_000.0;
            for row in &mut scene.orders {
                *row = Rc::new(Order {
                    amount: size,
                    remaining: size,
                    ..Order::clone(row)
                });
            }
            let moves = scene.round();
            assert_eq!(moves.len(), 1, "size {size}");
            // 100 of loss from 59,000, less the fees; at 1% of the new balance it would be half as far
            let from = 59_000.0 - moves[0];
            assert!(
                from < distance && from > distance * 0.95 - 100.0,
                "size {size}: {from}"
            );
            assert_eq!(scene.frozen(true), Some(100.0));
            assert_eq!(scene.round(), Vec::<f64>::new(), "it then holds");
        }
    }
}

// Rust only: TEAL-1039's wait for a balance leaves a resting entry's stop and record as they are.
#[test]
fn an_unread_balance_leaves_the_entry_stop_and_its_max_loss_alone() {
    let mut scene = Scene::new();
    scene.round();
    scene.balance_loaded = false;
    scene.balance = f64::NAN;
    assert_eq!(scene.round(), Vec::<f64>::new());
    assert_eq!(scene.frozen(true), Some(100.0));
    scene.balance_loaded = true;
    scene.balance = 5_000.0;
    assert_eq!(scene.round(), Vec::<f64>::new());
}

// TS: "prices the position at its fill from the current max loss, not the one frozen for the resting entry"
#[test]
fn a_fill_takes_the_current_max_loss() {
    let mut scene = Scene::new();
    scene.positions_complete = false;
    scene.round();
    assert_eq!(scene.frozen(true), Some(100.0));
    scene.balance = 5_000.0;
    scene.positions = vec![long(0.01)];
    scene.orders.clear();
    scene.round();
    assert_eq!(scene.frozen(false), Some(50.0));
}

// TEAL-633 with TEAL-736: an add moves the resting entry's own stop to the price both share, from the
// max loss at the add. From then on that stop holds again.
#[test]
fn an_add_moves_the_resting_entrys_stop_once_and_it_then_holds() {
    for positions_complete in [true, false] {
        let mut scene = Scene::new();
        scene.positions_complete = positions_complete;
        scene.holds_across_balance_moves();
        let alone = scene.stop();
        scene.balance = 9_500.0;
        let shared = scene.price_opening(&opening_leg());
        assert!(shared > alone, "two entries share a nearer stop");
        assert_eq!(scene.frozen(true), Some(95.0), "renewed at the add");
        // the tighten lands on the resting entry, and the add is sent with the same stop
        scene.land("e1__stop_loss", shared);
        scene.sending = vec![sent_entry(shared)];
        for balance in [9_000.0, 11_000.0] {
            scene.balance = balance;
            assert_eq!(scene.round(), Vec::<f64>::new(), "sent, at {balance}");
        }
        scene.sending.clear();
        scene.rest_another("e2", shared);
        for balance in [8_500.0, 12_000.0] {
            scene.balance = balance;
            assert_eq!(scene.round(), Vec::<f64>::new(), "resting, at {balance}");
        }
        assert_eq!(scene.stops(), vec![shared, shared]);
    }
}

// TEAL-736 with TEAL-633: once a position is open, its resting entries' own stops move with the
// position's stop, all from the open trade's max loss, and a balance move moves none of them.
#[test]
fn an_open_trades_entry_stops_move_with_its_stop_and_hold_across_balance_moves() {
    let mut scene = Scene::new();
    scene.round();
    let resting = scene.stop();
    // the first entry fills at a lower balance while a second one rests
    scene.balance = 8_000.0;
    scene.positions = vec![long(0.01)];
    scene.orders.push(Rc::new(stop("whole", resting)));
    let moves = scene.round();
    assert_eq!(scene.frozen(false), Some(80.0), "the fill's own max loss");
    let shared = scene.stop();
    assert!(shared > resting, "more size and less max loss is nearer");
    assert_eq!(moves, vec![shared, shared]);
    assert_eq!(scene.stops(), vec![shared, shared]);
    for balance in [7_000.0, 12_000.0] {
        scene.balance = balance;
        assert_eq!(scene.round(), Vec::<f64>::new(), "at {balance}");
    }
}

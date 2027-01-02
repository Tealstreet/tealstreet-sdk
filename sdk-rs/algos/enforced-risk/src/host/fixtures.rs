//! Test scenes shaped like the TS maintainer tests' fixtures (`enforcedRiskAutoStop.maintainer.test.ts`):
//! account `main`, BTCUSDT at a 0.1 tick, a long of 1, and the core's price mocked where TS mocks it.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use serde_json::{Value, json};

use super::maintainer::{
    Action, AmountLimits, Connection, Event, MaintainerState, OrdersRead, PassContext, PassStep,
    Pricing, SendResult, SidePass, StoreView,
};
use super::saved_max_loss::SavedMaxLoss;
use super::state::{AutoStopState, HostPosition};
use crate::currency::RiskCurrencyContext;
use crate::settings::{
    AccountPolicy, EnforcedPolicy, MaxLoss, ModeSettings, default_enforced_risk_mode,
};
use crate::types::{
    AutoStopAt, AutoStopOpening, AutoStopOpeningAt, AutoStopOpeningOptions, AutoStopOptions,
    AutoStopOrRefused, Book, Budget, Leg, Market, Order, OrderExtra, OrderSide, OrderStatus,
    OrderStopScope, OrderType, PerSide, Position, PositionSide, Precision, StopState, WorkingEntry,
};

type PricedAnswer = Box<dyn Fn(&Book) -> AutoStopOrRefused>;
pub(super) type VenueAnswer = Box<dyn FnMut(&Action, &mut Vec<Rc<Order>>) -> SendResult>;

pub const ACCOUNT: &str = "main";
pub const SYMBOL: &str = "BTCUSDT";
pub const K: &str = "owner\u{0}main\u{0}BTCUSDT\u{0}long";
pub const M: &str = "1\u{0}owner\u{0}main\u{0}BTCUSDT\u{0}long";
pub const T0: f64 = 1_765_800_000_000.0;

pub fn market() -> Market {
    Market {
        symbol: SYMBOL.into(),
        base: "BTC".into(),
        quote: "USDT".into(),
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        contract_size: None,
        is_inverse: None,
        is_spot: None,
        option: None,
        info: None,
        taker_fee: None,
    }
}

/// The mode on, auto stop loss on, `max_loss` governing every account.
pub fn mode() -> ModeSettings {
    let mut mode = default_enforced_risk_mode();
    mode.enabled = true;
    mode.auto_stop_loss = true;
    mode
}

/// The fixtures' account and symbol, with no row to read a liquidation price from.
pub fn saved_on(pricing: &dyn Pricing) -> SavedMaxLoss<'_> {
    SavedMaxLoss {
        pricing,
        account: ACCOUNT,
        symbol: SYMBOL,
        positions: &[],
        now: T0,
    }
}

pub fn state() -> AutoStopState {
    AutoStopState::new(mode(), &Value::Null, &json!({}), &json!({}))
}

/// TS `stop(id, price)`: a tagged Full sell stop.
pub fn stop(id: &str, price: f64) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: SYMBOL.into(),
        order_type: OrderType::StopLoss,
        side: OrderSide::Sell,
        price,
        amount: 0.0,
        filled: 0.0,
        remaining: 0.0,
        reduce_only: true,
        close: None,
        client_order_id: Some(format!("tsasl{id:a<16}")),
        last_update: 0.0,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

pub fn untagged(order: Order) -> Order {
    Order {
        client_order_id: None,
        ..order
    }
}

/// Bybit's Partial position stop of `size`.
pub fn partial(id: &str, size: f64, price: f64) -> Order {
    Order {
        amount: size,
        remaining: size,
        extra: Some(OrderExtra {
            stop_scope: Some(OrderStopScope::Position),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..stop(id, price)
    }
}

/// Bybit's untagged Full position stop.
pub fn full(id: &str, price: f64) -> Order {
    Order {
        close: Some(true),
        extra: Some(OrderExtra {
            stop_scope: Some(OrderStopScope::Position),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..untagged(stop(id, price))
    }
}

/// A resting buy entry.
pub fn entry(id: &str, client_order_id: Option<&str>) -> Order {
    Order {
        order_type: OrderType::Limit,
        side: OrderSide::Buy,
        reduce_only: false,
        amount: 0.001,
        remaining: 0.001,
        price: 60_000.0,
        client_order_id: client_order_id.map(str::to_owned),
        ..stop(id, 60_000.0)
    }
}

/// An entry's attached stop leg.
pub fn leg(id: &str, parent: &str, price: f64) -> Order {
    Order {
        parent_id: Some(parent.into()),
        reduce_only: false,
        amount: 0.001,
        remaining: 0.001,
        ..untagged(stop(id, price))
    }
}

pub fn long(contracts: f64) -> HostPosition {
    HostPosition {
        position: Position {
            symbol: SYMBOL.into(),
            side: PositionSide::Long,
            entry_price: 60_000.0,
            notional: Some(contracts * 60_000.0),
            contracts,
            position_mode: None,
            extra: None,
        },
        liquidation_price: None,
    }
}

pub fn book(orders: &[Rc<Order>], max_loss: MaxLoss) -> Book {
    Book {
        ctx: RiskCurrencyContext {
            market: market(),
            balance_in_quote: true,
            btc_price: None,
        },
        policy: AccountPolicy::Enforced(EnforcedPolicy {
            max_loss,
            buffer_bps: 5.0,
            min_stop_distance_percent: None,
        }),
        adjusted_balance: 10_000.0,
        positions: Vec::new(),
        positions_loaded: true,
        orders: orders.to_vec(),
        native_remaining: Rc::new(|order: &Rc<Order>| order.remaining),
        reference_price: Some(60_000.0),
        lot_step: None,
        planned_stops: None,
        farthest_brackets: PerSide::default(),
        reduce_only_market: false,
        attached_stop_on_resting: false,
        entry_stop_refused: None,
        partial_stop_minimum: None,
        entry_stop_replacement_of: None,
        bracket_stop_of: None,
        known_stops_of: None,
        bracket_unread_of: None,
        leg_of: None,
        worst_fill_of: None,
        extra_entries: None,
        reservation_of: None,
        frozen_max_loss: None,
        auto_stop_max_adverse_move_bps: None,
        auto_stop_loss: false,
    }
}

/// TS's mocked core: `{ kind: 'price', price: autoPrice }`, and no budget.
pub struct FixedPrice {
    pub price: Rc<Cell<f64>>,
    pub clamped: Cell<bool>,
    /// Prices answered before falling back to `price` (TS `mockReturnValueOnce`).
    pub once: RefCell<Vec<f64>>,
    /// `readEnforcedRiskBudget`'s `committedLoss`, where TS mocks a budget.
    pub committed_loss: Cell<Option<f64>>,
    /// A whole answer in place of the price (TS `mockImplementation`).
    pub answer: RefCell<Option<PricedAnswer>>,
}

impl FixedPrice {
    fn at(&self) -> AutoStopAt {
        let mut once = self.once.borrow_mut();
        let price = if once.is_empty() {
            self.price.get()
        } else {
            once.remove(0)
        };
        AutoStopAt {
            price,
            clamped_by_liquidation: self.clamped.get(),
            clamped_by_venue_band: false,
        }
    }
}

impl Pricing for FixedPrice {
    fn auto_stop_price(
        &self,
        book: &Book,
        _: PositionSide,
        _: &AutoStopOptions,
    ) -> AutoStopOrRefused {
        if let Some(answer) = self.answer.borrow().as_ref() {
            return answer(book);
        }
        AutoStopOrRefused::Price(self.at())
    }

    fn auto_stop_opening(
        &self,
        _: &Book,
        _: PositionSide,
        legs: &[Leg],
        _: &AutoStopOpeningOptions,
    ) -> AutoStopOpening {
        let at = self.at();
        AutoStopOpening::Price(AutoStopOpeningAt {
            min_stop_distance_percent: None,
            price: at.price,
            clamped_by_liquidation: at.clamped_by_liquidation,
            clamped_by_venue_band: false,
            legs: legs.to_vec(),
            requested_size: 0.0,
            sent_size: 0.0,
        })
    }

    fn read_budget(&self, _: &Book, side: PositionSide) -> Option<Budget> {
        Some(Budget {
            side,
            stop_state: StopState::Fully,
            committed_loss: self.committed_loss.get()?,
            max_loss: 100.0,
            remaining: 0.0,
            over_by: 0.0,
            resting_entries_risk: 0.0,
            entries_beyond_last_stop: 0,
            slices: Vec::new(),
            warning: None,
            available_size: None,
            available_size_is_lower_bound: None,
        })
    }
}

/// One account's world: the store, the maintainer's memory and a venue that answers each write.
pub struct World {
    pub state: AutoStopState,
    pub maintainer: MaintainerState,
    pub exchange: String,
    pub orders: Vec<Rc<Order>>,
    /// Openings the live book holds that no list shows.
    pub sending: Vec<Rc<WorkingEntry>>,
    /// Venue-native leaves by order id, as the resident's snapshot keeps them.
    pub native: BTreeMap<String, f64>,
    pub positions: Vec<HostPosition>,
    pub positions_complete: bool,
    /// The markets a list that is otherwise whole could not show.
    pub positions_missed: Vec<String>,
    pub positions_stale: bool,
    /// `StoreView::positions_undated`.
    pub positions_undated: u64,
    pub balance_loaded: bool,
    pub adjusted_balance: f64,
    pub market: Market,
    pub amount_limits: AmountLimits,
    pub pricing: FixedPrice,
    pub settings_current: bool,
    /// `StoreView::orders_stale` and `account_orders_read_at`, as the venue's census sets them.
    pub orders_stale: bool,
    pub orders_read_at: Option<f64>,
    pub count_may_be_low: bool,
    pub price_is_old: bool,
    pub now: f64,
    pub sent: Vec<Action>,
    pub events: Vec<Event>,
    /// Where each orders read stands.
    pub orders_read: Box<dyn Fn(u64) -> OrdersRead>,
    /// The venue's answer to each write; `Done { ids: ["stop"] }` for a placement by default.
    pub venue: VenueAnswer,
}

pub fn ok_venue(action: &Action, _: &mut Vec<Rc<Order>>) -> SendResult {
    match action {
        Action::PlaceStop { .. } => SendResult::Done {
            ids: vec!["stop".into()],
        },
        _ => SendResult::Done { ids: Vec::new() },
    }
}

impl World {
    /// TS `beforeEach`: bybit, a long of 1, stops `a` and `b` at 57,000, the auto price 58,000.
    pub fn new() -> Self {
        World {
            state: state(),
            maintainer: MaintainerState::default(),
            exchange: "bybit".into(),
            orders: vec![Rc::new(stop("a", 57_000.0)), Rc::new(stop("b", 57_000.0))],
            sending: Vec::new(),
            native: BTreeMap::new(),
            positions: vec![long(1.0)],
            positions_complete: true,
            positions_missed: Vec::new(),
            positions_stale: false,
            positions_undated: 0,
            balance_loaded: true,
            adjusted_balance: 10_000.0,
            market: market(),
            amount_limits: AmountLimits::default(),
            pricing: FixedPrice {
                price: Rc::new(Cell::new(58_000.0)),
                clamped: Cell::new(false),
                once: RefCell::new(Vec::new()),
                committed_loss: Cell::new(None),
                answer: RefCell::new(None),
            },
            settings_current: true,
            orders_stale: false,
            orders_read_at: None,
            count_may_be_low: false,
            price_is_old: false,
            now: T0,
            sent: Vec::new(),
            events: Vec::new(),
            orders_read: Box::new(|_| OrdersRead::Pending),
            venue: Box::new(ok_venue),
        }
    }

    pub fn set_orders(&mut self, orders: Vec<Order>) {
        self.orders = orders.into_iter().map(Rc::new).collect();
    }

    /// One maintainer round on the long side (TS `runScheduled`), sends answered by `venue`.
    pub fn pass(&mut self) {
        self.pass_on(PositionSide::Long, K, M);
    }

    pub fn pass_on(&mut self, side: PositionSide, k: &str, m: &str) {
        self.pass_for(SYMBOL, side, k, m);
    }

    pub fn pass_for(&mut self, symbol: &str, side: PositionSide, k: &str, m: &str) {
        let mut pass = SidePass::new(ACCOUNT, symbol, side, k, m);
        let mut step = self.step(|pass, ctx| pass.begin(ctx), &mut pass);
        while let PassStep::Send(action) = step {
            self.sent.push(action.clone());
            let result = (self.venue)(&action, &mut self.orders);
            step = self.step(|pass, ctx| pass.resolve(ctx, result.clone()), &mut pass);
        }
    }

    pub fn step(
        &mut self,
        run: impl FnOnce(&mut SidePass, &mut PassContext<'_, '_>) -> PassStep,
        pass: &mut SidePass,
    ) -> PassStep {
        let mut book = book(&self.orders, self.state.mode.max_loss.clone());
        book.extra_entries = (!self.sending.is_empty()).then(|| self.sending.clone());
        book.adjusted_balance = self.adjusted_balance;
        book.positions = self.positions.iter().map(|p| p.position.clone()).collect();
        let remaining_native = |order: &Order| self.native.get(&order.id).copied();
        let view = StoreView {
            exchange_name: &self.exchange,
            orders: &self.orders,
            positions: &self.positions,
            positions_loaded: true,
            balance_loaded: self.balance_loaded,
            positions_cover: &|symbol| {
                let missed = &self.positions_missed;
                let named = !symbol.is_empty() && !missed.iter().any(|name| name == symbol);
                self.positions_complete && (missed.is_empty() || named)
            },
            positions_requested_at: None,
            positions_undated: self.positions_undated,
            private_live: true,
            orders_loaded: true,
            orders_list_read: true,
            orders_stale: self.orders_stale,
            positions_stale: self.positions_stale,
            account_orders_read_at: self.orders_read_at,
            orders_read: &|read| (self.orders_read)(read),
            market: Some(&self.market),
            amount_limits: self.amount_limits,
            live_book: Some(&book),
            remaining_native: &remaining_native,
            count_may_be_low: self.count_may_be_low,
            price_is_old: self.price_is_old,
        };
        let mut ctx = PassContext {
            pricing: &self.pricing,
            maintainer: &mut self.maintainer,
            state: &mut self.state,
            view,
            settings_current: self.settings_current,
            now: self.now,
        };
        let step = run(pass, &mut ctx);
        self.events.extend(self.maintainer.take_events());
        step
    }

    /// The pass's plan alone, before any write.
    pub fn plan(&mut self, pass: &mut SidePass) -> Option<PassStep> {
        let mut out = None;
        self.step(
            |pass, ctx| {
                out = pass.plan(ctx);
                PassStep::Finished
            },
            pass,
        );
        out
    }

    pub fn amends(&self) -> Vec<(String, Option<f64>, Option<f64>)> {
        self.sent
            .iter()
            .filter_map(|action| match action {
                Action::Amend {
                    order,
                    price,
                    amount,
                } => Some((order.id.clone(), *price, *amount)),
                _ => None,
            })
            .collect()
    }

    pub fn placed(&self) -> Vec<(f64, f64)> {
        self.sent
            .iter()
            .filter_map(|action| match action {
                Action::PlaceStop { price, amount, .. } => Some((*price, *amount)),
                _ => None,
            })
            .collect()
    }

    pub fn cancelled(&self) -> Vec<String> {
        self.sent
            .iter()
            .filter_map(|action| match action {
                Action::Cancel { orders } => Some(orders.iter().map(|o| o.id.clone())),
                _ => None,
            })
            .flatten()
            .collect()
    }

    pub fn warnings(&self) -> Vec<super::messages::RuntimeMessage> {
        self.events
            .iter()
            .filter_map(|event| match event {
                Event::Warn { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    /// The telemetry records so far, as the web's `AutoStopRecord` JSON (TEAL-631).
    pub fn records(&self) -> Vec<Value> {
        self.events
            .iter()
            .filter_map(|event| match event {
                Event::Record(record) => Some(serde_json::to_value(record).unwrap()),
                _ => None,
            })
            .collect()
    }

    /// The latest recheck the pass asked for on `K`.
    pub fn recheck(&self) -> Option<f64> {
        self.events.iter().rev().find_map(|event| match event {
            Event::RecheckAfter { k, delay_ms } if k == K => Some(*delay_ms),
            _ => None,
        })
    }

    /// Tells the maintainer of the private connection; true when it owes a round.
    pub fn reconnect(&mut self, connected: bool, orders_stale: bool) -> bool {
        let connection = Connection {
            connected,
            closes: 0,
        };
        self.maintainer
            .note_connection(ACCOUNT, connection, true, orders_stale, self.now)
    }

    pub fn advance(&mut self, ms: f64) {
        self.now += ms;
    }

    pub fn clear(&mut self) {
        self.sent.clear();
        self.events.clear();
    }
}

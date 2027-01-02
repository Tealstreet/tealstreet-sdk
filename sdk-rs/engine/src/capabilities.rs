//! What a venue answers beyond the commands every venue implements. Hosts
//! route their client surface from this record instead of venue names. Snapshot
//! frames carry it (`section::CAPABILITIES`), so frame consumers learn it too.

use crate::model::{OrderType, PlaceOrderOpts, TimeInForce};
use crate::wire::{FrameWriter, section};
use serde::{Serialize, Serializer};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub account: AccountLookup,
    /// `FindOrderByClientOrderId` asks the venue rather than the local store.
    pub client_order_lookup: bool,
    pub fill_history: bool,
    pub order_history: bool,
    pub income_history: bool,
    /// `FetchFills` filters by `orderId`.
    pub fills_by_order_id: bool,
    pub cancel_all: CancelAll,
    pub leverage_query: LeverageQuery,
    pub max_leverage: MaxLeverage,
    /// `SetLeverage` with an empty symbol sets the whole account.
    pub account_leverage: bool,
    /// `SetMarginType` with an empty symbol sets the whole account.
    pub account_margin_type: bool,
    /// Cancels need each order's symbol: `CancelOrdersWithSymbols`.
    pub cancel_with_symbols: bool,
    /// Amendments need the order's symbol: `AmendOrderWithSymbol`.
    pub amend_with_symbol: bool,
    /// `FetchOrderBook` answers a REST snapshot.
    pub order_book_query: bool,
    /// The option order shapes and reads this venue answers; `None` when it lists
    /// no options. JSON keeps the `options` boolean beside the record (see
    /// [`option_keys`]).
    #[serde(flatten, serialize_with = "option_keys")]
    pub options: Option<OptionCapabilities>,
    /// The quantity convention of every market's orders and positions.
    pub quantity_units: QuantityUnits,
    /// `FetchAccountTier` / `SetAccountTier` venue actions (Lighter).
    pub account_tier: bool,
    /// The `FetchClosedPositions` venue action: venue-reported closed-position rows.
    pub closed_positions: bool,
    /// The `FetchBalanceInfo` venue action: the raw account payload for `balance.info`.
    pub balance_info: bool,
    /// Explicit public catalogue refresh through VenueAction::RefreshMarkets.
    pub market_refresh: bool,
    /// Host journal adapter and whether fill folding is account- or symbol-scoped.
    pub position_history: PositionHistory,
    pub closed_position_format: ClosedPositionFormat,
    /// Legacy SDK time-bound normalization expected by FetchFills.
    pub fill_history_time: FillHistoryTime,
    pub stp_controls: bool,
    pub bybit_execution_controls: bool,
    pub reject_client_slippage: bool,
    pub finite_command_numbers: bool,
    pub finite_history_bounds: bool,
    pub reject_order_history_filters: bool,
    pub public_catalogue_validation: bool,
    pub isolated_book_subscriptions: bool,
    pub inverse_closed_positions: bool,
    /// Signed account-wide absolute cancellation scheduling (Hyperliquid perps).
    pub schedule_cancel: bool,
    /// Order history answers only per symbol; a no-symbol read proves nothing.
    pub order_history_needs_symbol: bool,
    /// The `ReadPositions` venue action: a positions read issued after the command.
    pub fresh_positions: bool,
    /// The `CancelAccountOrders` venue action, which only a nuke sends.
    pub nuke_account_cancel: bool,
    /// A symbol cancel acts on the store's rows, so it can miss an order the store
    /// has not seen yet (one placed seconds ago, its frame still in flight).
    pub symbol_cancel_misses_unseen: bool,
    /// The data source writes `ORDERS_READ` read covers, and a page lifts its
    /// uncertain fences on them alone (docs/plans/RUST_FRAME_FED_READ_COVER.md §9).
    pub order_read_covers: bool,
    /// The venue itself refuses or clips a reduce-only order that would open or
    /// increase a position, so a resting one cannot open a position once flat.
    /// Only where the venue gets reduce-only as a real flag and documents this
    /// (TEAL-486); unknown venues stay `false`. It describes the venue's derivative
    /// markets: Hyperliquid's perp engine also lists spot markets, whose orders carry
    /// no flag, so hosts read each order's own recorded `reduce_only` there.
    pub enforces_reduce_only: bool,
    /// Conservative default for reduce-only MARKET support; individual Market records take precedence.
    pub reduce_only_market: bool,
    /// A stop-loss or take-profit cannot ride a limit order that may rest: the venue ties none to
    /// the entry and refuses it while flat. The engine refuses such an order whole, unsent
    /// (TEAL-1181); market entries still carry legs, and so do IOC and FOK where the venue
    /// `enforces_reduce_only`. Unknown venues read `false`.
    pub refuses_resting_entry_legs: bool,
    /// An entry's attached stop works only once the entry has filled whole, and goes when a
    /// part-filled entry is cancelled, though the venue lists it from the start (TEAL-1267). A
    /// cancel through the engine gives the filled part its own stop first. Unknown reads `false`.
    pub attached_stop_starts_when_whole: bool,
    /// One `conditional` sell carrying a stop-loss and a take-profit, with no price or trigger of
    /// its own, is placed as one linked pair: the venue cancels one side when the other triggers
    /// (TEAL-1285). Elsewhere the engine refuses it unsent, never as two orders.
    pub linked_sell_exits: bool,
    /// That pair may name a resting stop-loss or take-profit in `replaces_order_id`: the resting
    /// order becomes one side of the pair (TEAL-1285). A venue that must cancel it first puts it back
    /// if the pair is refused, and sends nothing more once an answer is unknown.
    pub links_resting_exits: bool,
    /// A plain market, limit, stop-loss or take-profit order marked reduce-only can only close, in
    /// every position mode this account can use (TEAL-1409). Narrower than `enforces_reduce_only`:
    /// trailing stops and attached legs stay out. Cite the code and the venue's docs beside a `true`.
    pub closing_orders_only_close: bool,
    /// The same of a plain stop-loss or take-profit alone (TEAL-1409): market and limit closes stay
    /// out as well. Cite the code and the venue's docs beside a `true`.
    pub closing_stops_only_close: bool,
    /// The same of a plain stop-loss or take-profit that names its size (TEAL-1409): one of amount 0,
    /// which covers the whole position, stays out as well. Cite the code and a live check beside a `true`.
    pub closing_sized_stops_only_close: bool,
    /// The `EnsureReferrer` venue action (Hyperliquid). Not in frames: only the
    /// engine that reads and signs for the account sends it, never a mirror.
    pub referrer: bool,
}

/// What a venue accepts on an option market. The engine refuses any other shape
/// `NotSent` before I/O; hosts read it to hide controls the venue would refuse.
/// Each venue fills it from its own documentation, cited where it is declared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionCapabilities {
    /// `FetchOptionChains` and `FetchOptionChain` answer.
    pub chain: bool,
    pub account_greeks: OptionGreeksSource,
    /// Limit orders priced by `implied_volatility`, never converted locally.
    pub iv_orders: bool,
    pub market_orders: bool,
    /// Trigger orders, and stop-loss or take-profit legs attached to an entry.
    pub trigger_orders: bool,
    /// Reduce-only on an order that can rest (a GTC or post-only limit). Without
    /// it, reduce-only is accepted only on market, IOC and FOK orders.
    pub resting_reduce_only: bool,
    /// An amendment changes the order in place rather than cancelling and placing.
    pub native_amend: bool,
    /// The time-in-force values a limit option order may carry.
    pub time_in_force: &'static [TimeInForce],
    pub rfq: OptionRfq,
}

/// Where a venue's account greeks come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OptionGreeksSource {
    None,
    /// `FetchAccountGreeks` asks the venue.
    Venue,
    /// The venue reports position greeks only; hosts sum them, the engine does not.
    Derived,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OptionRfq {
    None,
    Taker,
}

impl OptionCapabilities {
    /// Every time-in-force value, in wire bit order.
    pub const EVERY_TIME_IN_FORCE: [TimeInForce; 4] = [
        TimeInForce::GoodTillCancel,
        TimeInForce::ImmediateOrCancel,
        TimeInForce::FillOrKill,
        TimeInForce::PostOnly,
    ];

    /// Why this venue would refuse `order` on an option market, before any I/O.
    pub fn order_refusal(&self, order: &PlaceOrderOpts) -> Option<&'static str> {
        if order.implied_volatility.is_some() && !self.iv_orders {
            return Some("accept no implied-volatility price");
        }
        if order.kind == OrderType::Market && !self.market_orders {
            return Some("accept limit orders only");
        }
        let trigger = !matches!(order.kind, OrderType::Limit | OrderType::Market)
            || order.trigger_price.is_some()
            || order.has_attached_legs();
        if trigger && !self.trigger_orders {
            return Some("accept no trigger, stop-loss or take-profit order");
        }
        let time_in_force = order.time_in_force.unwrap_or(TimeInForce::GoodTillCancel);
        if order.kind == OrderType::Limit && !self.time_in_force.contains(&time_in_force) {
            return Some("accept no such time in force");
        }
        let rests = order.kind != OrderType::Market
            && matches!(
                time_in_force,
                TimeInForce::GoodTillCancel | TimeInForce::PostOnly
            );
        if order.reduce_only == Some(true) && rests && !self.resting_reduce_only {
            return Some("accept reduce-only only on market, IOC and FOK orders");
        }
        None
    }

    /// The record's wire word: flags in bits 0-5, the time-in-force set in 8-11,
    /// then the greek source and RFQ as four-bit fields at 12 and 16.
    fn word(&self) -> u32 {
        let flags = [
            self.chain,
            self.iv_orders,
            self.market_orders,
            self.trigger_orders,
            self.resting_reduce_only,
            self.native_amend,
        ]
        .iter()
        .enumerate()
        .fold(0u32, |bits, (bit, set)| bits | (u32::from(*set) << bit));
        let time_in_force = Self::EVERY_TIME_IN_FORCE
            .iter()
            .enumerate()
            .filter(|(_, tif)| self.time_in_force.contains(tif))
            .fold(0u32, |bits, (bit, _)| bits | 1 << (8 + bit));
        flags | time_in_force | (self.account_greeks as u32) << 12 | (self.rfq as u32) << 16
    }
}

/// Deployed DELEGATED clients validate `options` as a boolean, so the record
/// travels beside it as `optionCapabilities` (null without options).
fn option_keys<S: Serializer>(
    options: &Option<OptionCapabilities>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Keys<'a> {
        options: bool,
        option_capabilities: &'a Option<OptionCapabilities>,
    }
    Keys {
        options: options.is_some(),
        option_capabilities: options,
    }
    .serialize(serializer)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PositionHistory {
    Unsupported,
    FillsAccount,
    FillsSymbol,
    Bybit,
    Okx,
    Blofin,
    WooOrders,
    Bitunix,
    /// Bybit rows whose execution and ledger evidence joins them into lifecycles.
    BybitLifecycles,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ClosedPositionFormat {
    Unsupported,
    Bybit,
    Okx,
    Blofin,
    Bitunix,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FillHistoryTime {
    AsProvided,
    SecondsOrMilliseconds,
    NonnegativeSecondsOrMilliseconds,
}

/// How a market's order and position quantities relate to its placement units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QuantityUnits {
    Base,
    /// Placement is in contracts of `contractSize` base; frames stay in base.
    NativePlacement,
    /// Inverse quantities are native quote contracts (Bitget inverse).
    InverseNative,
    /// Placement is in contract counts of `ctVal` (OKX).
    ContractCount,
    /// Inverse contracts of a fixed USD `contractSize` (Binance COIN-M).
    InverseContractSized,
}

/// How the host cancels every open order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CancelAll {
    /// `CancelSymbolOrders` for each symbol with an open order.
    EachOpenSymbol,
    /// Also each symbol a placement was attempted on, since frames can lag the ACK.
    EachPlacedSymbol,
    /// `CancelSymbolOrders` with an empty symbol cancels every open order.
    Native,
}

/// How `FetchAccount` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountLookup {
    Unsupported,
    Query,
    /// The identity is discovered during startup; ask once the account loads.
    AfterLoad,
}

/// When `FetchLeverage` reads the venue; otherwise rails come from settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LeverageQuery {
    Settings,
    OnRead,
    /// Rails are read when a symbol's metadata refreshes, then served from settings.
    OnMetadata,
    /// Explicit reads are fresh, and selecting a symbol also refreshes its metadata.
    OnReadAndMetadata,
}

/// Where a symbol's maximum leverage comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MaxLeverage {
    Market,
    /// `FetchMaxLeverage` on private accounts; the market limit otherwise.
    Query,
    /// The larger side of `FetchLeverage`.
    Rails,
    Unsupported,
}

impl Capabilities {
    pub const BASE: Self = Self {
        account: AccountLookup::Unsupported,
        client_order_lookup: false,
        fill_history: true,
        order_history: true,
        income_history: true,
        fills_by_order_id: false,
        cancel_all: CancelAll::EachOpenSymbol,
        leverage_query: LeverageQuery::Settings,
        max_leverage: MaxLeverage::Market,
        account_leverage: false,
        account_margin_type: false,
        cancel_with_symbols: false,
        amend_with_symbol: false,
        order_book_query: false,
        options: None,
        quantity_units: QuantityUnits::Base,
        account_tier: false,
        closed_positions: false,
        balance_info: false,
        market_refresh: false,
        position_history: PositionHistory::Unsupported,
        closed_position_format: ClosedPositionFormat::Unsupported,
        fill_history_time: FillHistoryTime::AsProvided,
        stp_controls: false,
        bybit_execution_controls: false,
        reject_client_slippage: false,
        finite_command_numbers: false,
        finite_history_bounds: false,
        reject_order_history_filters: false,
        public_catalogue_validation: false,
        isolated_book_subscriptions: false,
        inverse_closed_positions: false,
        schedule_cancel: false,
        order_history_needs_symbol: false,
        fresh_positions: false,
        nuke_account_cancel: false,
        symbol_cancel_misses_unseen: false,
        order_read_covers: false,
        enforces_reduce_only: false,
        reduce_only_market: false,
        refuses_resting_entry_legs: false,
        attached_stop_starts_when_whole: false,
        linked_sell_exits: false,
        links_resting_exits: false,
        closing_orders_only_close: false,
        closing_stops_only_close: false,
        closing_sized_stops_only_close: false,
        referrer: false,
    };

    /// No history axis: fills, orders and income are all unavailable.
    pub const NO_HISTORY: Self = Self {
        fill_history: false,
        order_history: false,
        income_history: false,
        ..Self::BASE
    };
}

impl Default for Capabilities {
    fn default() -> Self {
        Self::BASE
    }
}

impl Capabilities {
    /// `order_read_covers`' bit in the CAPABILITIES record's flag word.
    pub const ORDER_READ_COVERS_BIT: u32 = 30;
    /// `enforces_reduce_only`' bit, the flag word's last.
    pub const ENFORCES_REDUCE_ONLY_BIT: u32 = 31;

    /// The venue itself keeps reduce-only `order` from opening: the record says so for its
    /// shape and the order is on a known non-spot market. The uncertain-placement fence
    /// lets an order pass only on this answer, so it never differs from what hosts
    /// read (TEAL-488). An unknown market, like an unknown venue, reads `false`.
    pub fn reduce_only_enforced(&self, store: &crate::Store, order: &PlaceOrderOpts) -> bool {
        let plain = !order.reduce_only_with_attached_legs();
        let covered = match order.kind {
            OrderType::StopLoss | OrderType::TakeProfit => {
                let sized = self.closing_sized_stops_only_close && order.amount > 0.0;
                plain && (self.plain_stops_only_close() || sized)
            }
            OrderType::Market | OrderType::Limit => plain && self.closing_orders_only_close,
            _ => false,
        };
        order.reduce_only == Some(true)
            && (self.enforces_reduce_only || covered)
            && known_derivative(store, &order.symbol)
    }

    /// A plain stop-loss or take-profit of any size, marked reduce-only, can only close on `symbol`.
    pub fn plain_stops_enforced(&self, store: &crate::Store, symbol: &str) -> bool {
        self.plain_stops_only_close() && known_derivative(store, symbol)
    }

    /// A stop that goes out only because the venue's stops never open is first sized from a position
    /// read: some venues refuse one larger than its position, and the trader would have none.
    #[cfg(feature = "order-locks")]
    pub(crate) fn reads_before_stops(&self) -> bool {
        self.fresh_positions && !self.enforces_reduce_only && !self.closing_orders_only_close
    }

    fn plain_stops_only_close(&self) -> bool {
        self.enforces_reduce_only || self.closing_orders_only_close || self.closing_stops_only_close
    }

    /// Flags, enums, options, then extra flags (bit 0: reduce-only MARKET,
    /// bit 1: refuses legs on a resting entry).
    /// The fourth word was zero padding, so old frames default to false and
    /// old readers ignore it. Option layout is documented in wire.mjs.
    pub fn write(&self, w: &mut FrameWriter<'_>) {
        let flags = [
            self.client_order_lookup,
            self.fill_history,
            self.order_history,
            self.income_history,
            self.fills_by_order_id,
            self.account_leverage,
            self.account_margin_type,
            self.cancel_with_symbols,
            self.amend_with_symbol,
            self.order_book_query,
            self.options.is_some(),
            self.account_tier,
            self.closed_positions,
            self.balance_info,
            false, // Bit 14 reserved: retired per-venue host-clock policy.
            self.market_refresh,
            self.stp_controls,
            self.bybit_execution_controls,
            self.reject_client_slippage,
            self.finite_command_numbers,
            self.finite_history_bounds,
            self.reject_order_history_filters,
            self.public_catalogue_validation,
            self.isolated_book_subscriptions,
            self.inverse_closed_positions,
            self.schedule_cancel,
            self.order_history_needs_symbol,
            self.fresh_positions,
            self.nuke_account_cancel,
            self.symbol_cancel_misses_unseen,
            self.order_read_covers,
            self.enforces_reduce_only,
        ]
        .iter()
        .enumerate()
        .fold(0u32, |bits, (bit, set)| bits | (u32::from(*set) << bit));
        let enums = self.account as u32
            | (self.cancel_all as u32) << 4
            | (self.leverage_query as u32) << 8
            | (self.max_leverage as u32) << 12
            | (self.quantity_units as u32) << 16
            | (self.position_history as u32) << 20
            | (self.closed_position_format as u32) << 24
            | (self.fill_history_time as u32) << 28;
        let options = self.options.as_ref().map_or(0, OptionCapabilities::word);
        w.begin(section::CAPABILITIES);
        let extra = u32::from(self.reduce_only_market)
            | u32::from(self.refuses_resting_entry_legs) << 1
            | u32::from(self.attached_stop_starts_when_whole) << 2
            | u32::from(self.linked_sell_exits) << 3
            | u32::from(self.links_resting_exits) << 4
            | u32::from(self.closing_orders_only_close) << 5
            | u32::from(self.closing_stops_only_close) << 8
            | u32::from(self.closing_sized_stops_only_close) << 9;
        w.u32s([flags, enums, options, extra]);
        w.end();
    }
}

/// A market this engine has loaded and knows is not spot.
fn known_derivative(store: &crate::Store, symbol: &str) -> bool {
    store
        .market(symbol)
        .is_some_and(|market| market.is_spot != Some(true))
}

#[cfg(test)]
#[path = "option_capabilities_tests.rs"]
mod option_capabilities_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::OrderSide;
    use crate::wire::{FrameWriter, sections};

    /// Binance Options' shape: limit only, no trigger, no IV, cancel-and-place amends.
    const LIMIT_ONLY: OptionCapabilities = OptionCapabilities {
        chain: true,
        account_greeks: OptionGreeksSource::Venue,
        iv_orders: false,
        market_orders: false,
        trigger_orders: false,
        resting_reduce_only: true,
        native_amend: false,
        time_in_force: &OptionCapabilities::EVERY_TIME_IN_FORCE,
        rfq: OptionRfq::None,
    };

    fn order(kind: OrderType) -> PlaceOrderOpts {
        PlaceOrderOpts {
            symbol: "BTC-261225-100000-C".into(),
            kind,
            side: OrderSide::Buy,
            amount: 0.1,
            price: Some(1000.),
            trigger_price: None,
            max_slippage_pct: None,
            stop_loss: None,
            take_profit: None,
            reduce_only: None,
            time_in_force: None,
            trigger_type: None,
            tp_trigger_type: None,
            sl_trigger_type: None,
            client_order_id: None,
            close: None,
            stp_mode: None,
            bybit_bbo: None,
            bybit_slippage_tolerance_ticks: None,
            implied_volatility: None,
            attached_stop_scope: None,
            replaces_order_id: None,
        }
    }

    #[test]
    fn option_refusals_name_each_shape_the_record_lacks() {
        let none = OptionCapabilities {
            time_in_force: &[TimeInForce::GoodTillCancel, TimeInForce::ImmediateOrCancel],
            resting_reduce_only: false,
            ..LIMIT_ONLY
        };
        assert_eq!(none.order_refusal(&order(OrderType::Limit)), None);
        let iv = PlaceOrderOpts {
            implied_volatility: Some(0.5),
            ..order(OrderType::Limit)
        };
        assert!(
            none.order_refusal(&iv)
                .unwrap()
                .contains("implied-volatility")
        );
        assert!(
            none.order_refusal(&order(OrderType::Market))
                .unwrap()
                .contains("limit orders only")
        );
        for trigger in [
            order(OrderType::StopLoss),
            PlaceOrderOpts {
                trigger_price: Some(900.),
                ..order(OrderType::Limit)
            },
            PlaceOrderOpts {
                stop_loss: Some(500.),
                ..order(OrderType::Limit)
            },
        ] {
            assert!(
                none.order_refusal(&trigger).unwrap().contains("trigger"),
                "{trigger:?}"
            );
        }
        // A zero leg is the app's "no leg", not a protective order.
        let zero_leg = PlaceOrderOpts {
            take_profit: Some(0.),
            ..order(OrderType::Limit)
        };
        assert_eq!(none.order_refusal(&zero_leg), None);
        let post_only = PlaceOrderOpts {
            time_in_force: Some(TimeInForce::PostOnly),
            ..order(OrderType::Limit)
        };
        assert!(
            none.order_refusal(&post_only)
                .unwrap()
                .contains("time in force")
        );
        let resting_reduce = PlaceOrderOpts {
            reduce_only: Some(true),
            ..order(OrderType::Limit)
        };
        assert!(
            none.order_refusal(&resting_reduce)
                .unwrap()
                .contains("reduce-only")
        );
        let ioc_reduce = PlaceOrderOpts {
            time_in_force: Some(TimeInForce::ImmediateOrCancel),
            ..resting_reduce.clone()
        };
        assert_eq!(none.order_refusal(&ioc_reduce), None);
        assert_eq!(LIMIT_ONLY.order_refusal(&resting_reduce), None);
        assert_eq!(LIMIT_ONLY.order_refusal(&post_only), None);
    }

    #[test]
    fn option_json_keeps_the_boolean_beside_the_record() {
        let without = serde_json::to_value(Capabilities::BASE).unwrap();
        assert_eq!(without["options"], false);
        assert!(without["optionCapabilities"].is_null());
        let with = serde_json::to_value(Capabilities {
            options: Some(OptionCapabilities {
                account_greeks: OptionGreeksSource::Derived,
                rfq: OptionRfq::Taker,
                ..LIMIT_ONLY
            }),
            ..Capabilities::BASE
        })
        .unwrap();
        assert_eq!(with["options"], true);
        assert_eq!(
            with["optionCapabilities"],
            serde_json::json!({
                "chain": true,
                "accountGreeks": "derived",
                "ivOrders": false,
                "marketOrders": false,
                "triggerOrders": false,
                "restingReduceOnly": true,
                "nativeAmend": false,
                "timeInForce": ["GoodTillCancel", "ImmediateOrCancel", "FillOrKill", "PostOnly"],
                "rfq": "taker"
            })
        );
        // Flattening keeps the struct's key order, so the record sits where the flag did.
        let text = serde_json::to_string(&Capabilities::BASE).unwrap();
        assert!(text.contains(
            r#""orderBookQuery":false,"options":false,"optionCapabilities":null,"quantityUnits""#
        ));
    }

    #[test]
    fn the_option_word_packs_flags_tif_then_greek_source_and_rfq() {
        let record = OptionCapabilities {
            chain: false,
            account_greeks: OptionGreeksSource::Derived,
            iv_orders: true,
            market_orders: true,
            trigger_orders: true,
            resting_reduce_only: false,
            native_amend: true,
            time_in_force: &[TimeInForce::PostOnly, TimeInForce::GoodTillCancel],
            rfq: OptionRfq::Taker,
        };
        assert_eq!(
            record.word(),
            1 << 1 | 1 << 2 | 1 << 3 | 1 << 5 | 1 << 8 | 1 << 11 | 2 << 12 | 1 << 16
        );
        assert_eq!(OptionGreeksSource::None as u32, 0);
        assert_eq!(OptionGreeksSource::Venue as u32, 1);
        assert_eq!(OptionRfq::None as u32, 0);
    }

    #[test]
    fn the_wire_record_packs_flags_then_enum_fields() {
        let record = Capabilities {
            account: AccountLookup::AfterLoad,
            client_order_lookup: true,
            options: Some(LIMIT_ONLY),
            closed_positions: true,
            market_refresh: true,
            cancel_all: CancelAll::EachPlacedSymbol,
            leverage_query: LeverageQuery::OnMetadata,
            max_leverage: MaxLeverage::Unsupported,
            quantity_units: QuantityUnits::InverseContractSized,
            ..Capabilities::NO_HISTORY
        };
        let mut w = FrameWriter::new(vec![], 0.0);
        record.write(&mut w);
        let frame = w.finish();
        let (kind, payload) = sections(&frame).next().unwrap();
        assert_eq!(kind, section::CAPABILITIES);
        let word = |at: usize| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
        assert_eq!(word(0), 1 | 1 << 10 | 1 << 12 | 1 << 15);
        assert_eq!(word(4), 2 | 1 << 4 | 2 << 8 | 3 << 12 | 4 << 16);
        assert_eq!(
            word(8),
            1 | 1 << 4 | 1 << 8 | 1 << 9 | 1 << 10 | 1 << 11 | 1 << 12
        );
        // Sections pad to eight bytes; an older reader stops after its two words.
        assert_eq!(payload.len(), 16);
        assert_eq!(word(0) & (1 << 14), 0);
        // Append the combined policy without changing any existing wire discriminant.
        assert_eq!(LeverageQuery::Settings as u32, 0);
        assert_eq!(LeverageQuery::OnRead as u32, 1);
        assert_eq!(LeverageQuery::OnMetadata as u32, 2);
        assert_eq!(LeverageQuery::OnReadAndMetadata as u32, 3);
    }

    #[test]
    fn bridge_policies_append_to_the_existing_two_words() {
        let record = Capabilities {
            position_history: PositionHistory::WooOrders,
            closed_position_format: ClosedPositionFormat::Blofin,
            fill_history_time: FillHistoryTime::NonnegativeSecondsOrMilliseconds,
            stp_controls: true,
            bybit_execution_controls: true,
            reject_client_slippage: true,
            finite_command_numbers: true,
            finite_history_bounds: true,
            reject_order_history_filters: true,
            public_catalogue_validation: true,
            isolated_book_subscriptions: true,
            inverse_closed_positions: true,
            schedule_cancel: true,
            order_history_needs_symbol: true,
            fresh_positions: true,
            nuke_account_cancel: true,
            symbol_cancel_misses_unseen: true,
            order_read_covers: true,
            enforces_reduce_only: true,
            ..Capabilities::NO_HISTORY
        };
        let mut w = FrameWriter::new(vec![], 0.0);
        record.write(&mut w);
        let frame = w.finish();
        let (kind, payload) = sections(&frame).next().unwrap();
        assert_eq!(kind, section::CAPABILITIES);
        assert_eq!(payload.len(), 16);
        assert_eq!(
            u32::from_le_bytes(payload[..4].try_into().unwrap()),
            (0x1ff << 16) | (0x7f << 25)
        );
        assert_eq!(
            u32::from_le_bytes(payload[4..8].try_into().unwrap()),
            6 << 20 | 3 << 24 | 2 << 28
        );
        assert_eq!(u32::from_le_bytes(payload[8..12].try_into().unwrap()), 0);
    }

    #[test]
    fn reduce_only_market_defaults_false_and_uses_the_extension_word() {
        assert!(!Capabilities::default().reduce_only_market);
        for enabled in [false, true] {
            let record = Capabilities {
                reduce_only_market: enabled,
                ..Capabilities::BASE
            };
            let mut writer = FrameWriter::new(vec![], 0.0);
            record.write(&mut writer);
            let frame = writer.finish();
            let (_, bytes) = sections(&frame).next().unwrap();
            assert_eq!(
                u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
                u32::from(enabled)
            );
            assert_eq!(
                serde_json::to_value(record).unwrap()["reduceOnlyMarket"],
                enabled
            );
        }
    }

    #[test]
    fn linked_exit_flags_default_false_and_take_extension_bits_three_and_four() {
        for (sells, resting, word) in [(false, false, 0), (true, false, 8), (true, true, 24)] {
            let record = Capabilities {
                linked_sell_exits: sells,
                links_resting_exits: resting,
                ..Capabilities::default()
            };
            let mut writer = FrameWriter::new(vec![], 0.0);
            record.write(&mut writer);
            let frame = writer.finish();
            let (_, bytes) = sections(&frame).next().unwrap();
            assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), word);
            let json = serde_json::to_value(record).unwrap();
            assert_eq!(json["linkedSellExits"], sells);
            assert_eq!(json["linksRestingExits"], resting);
        }
        assert_eq!(Capabilities::default(), Capabilities::BASE);
    }

    #[test]
    fn closing_orders_only_close_defaults_false_and_takes_extension_bit_five() {
        assert!(!Capabilities::default().closing_orders_only_close);
        let record = Capabilities {
            closing_orders_only_close: true,
            ..Capabilities::BASE
        };
        let mut writer = FrameWriter::new(vec![], 0.0);
        record.write(&mut writer);
        let frame = writer.finish();
        let (_, bytes) = sections(&frame).next().unwrap();
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), 32);
        let json = serde_json::to_value(record).unwrap();
        assert_eq!(json["closingOrdersOnlyClose"], true);
        assert_eq!(json["enforcesReduceOnly"], false);
    }

    #[test]
    fn closing_stops_only_close_defaults_false_and_takes_extension_bit_eight() {
        assert!(!Capabilities::default().closing_stops_only_close);
        let record = Capabilities {
            closing_stops_only_close: true,
            ..Capabilities::BASE
        };
        let mut writer = FrameWriter::new(vec![], 0.0);
        record.write(&mut writer);
        let frame = writer.finish();
        let (_, bytes) = sections(&frame).next().unwrap();
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), 256);
        let json = serde_json::to_value(record).unwrap();
        assert_eq!(json["closingStopsOnlyClose"], true);
        assert_eq!(json["closingOrdersOnlyClose"], false);
        assert_eq!(json["enforcesReduceOnly"], false);
    }

    #[test]
    fn closing_sized_stops_only_close_defaults_false_and_takes_extension_bit_nine() {
        assert!(!Capabilities::default().closing_sized_stops_only_close);
        let record = Capabilities {
            closing_sized_stops_only_close: true,
            ..Capabilities::BASE
        };
        let mut writer = FrameWriter::new(vec![], 0.0);
        record.write(&mut writer);
        let frame = writer.finish();
        let (_, bytes) = sections(&frame).next().unwrap();
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), 512);
        let json = serde_json::to_value(record).unwrap();
        assert_eq!(json["closingSizedStopsOnlyClose"], true);
        assert_eq!(json["closingStopsOnlyClose"], false);
        assert_eq!(json["closingOrdersOnlyClose"], false);
        assert_eq!(json["enforcesReduceOnly"], false);
    }

    #[test]
    fn refuses_resting_entry_legs_defaults_false_and_takes_extension_bit_one() {
        assert!(!Capabilities::default().refuses_resting_entry_legs);
        let record = Capabilities {
            refuses_resting_entry_legs: true,
            ..Capabilities::BASE
        };
        let mut writer = FrameWriter::new(vec![], 0.0);
        record.write(&mut writer);
        let frame = writer.finish();
        let (_, bytes) = sections(&frame).next().unwrap();
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), 2);
        assert_eq!(
            serde_json::to_value(record).unwrap()["refusesRestingEntryLegs"],
            true
        );
    }

    #[test]
    fn attached_stop_starts_when_whole_defaults_false_and_takes_extension_bit_two() {
        assert!(!Capabilities::default().attached_stop_starts_when_whole);
        let record = Capabilities {
            attached_stop_starts_when_whole: true,
            ..Capabilities::BASE
        };
        let mut writer = FrameWriter::new(vec![], 0.0);
        record.write(&mut writer);
        let frame = writer.finish();
        let (_, bytes) = sections(&frame).next().unwrap();
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), 4);
        assert_eq!(
            serde_json::to_value(record).unwrap()["attachedStopStartsWhenWhole"],
            true
        );
    }

    #[test]
    fn enforces_reduce_only_defaults_false_and_takes_the_last_flag_bit() {
        const { assert!(!Capabilities::BASE.enforces_reduce_only) };
        const { assert!(!Capabilities::NO_HISTORY.enforces_reduce_only) };
        assert!(!Capabilities::default().enforces_reduce_only);
        let flag_word = |record: Capabilities| {
            let mut w = FrameWriter::new(vec![], 0.0);
            record.write(&mut w);
            let frame = w.finish();
            let (_, payload) = sections(&frame).next().unwrap();
            u32::from_le_bytes(payload[..4].try_into().unwrap())
        };
        let bit = 1 << Capabilities::ENFORCES_REDUCE_ONLY_BIT;
        assert_eq!(flag_word(Capabilities::BASE) & bit, 0);
        let enforcing = Capabilities {
            enforces_reduce_only: true,
            ..Capabilities::BASE
        };
        assert_eq!(flag_word(enforcing) & bit, bit);
        assert_eq!(
            serde_json::to_value(enforcing).unwrap()["enforcesReduceOnly"],
            true
        );
    }

    #[test]
    fn bitunix_journal_and_closed_format_append_new_discriminants() {
        let record = Capabilities {
            closed_positions: true,
            position_history: PositionHistory::Bitunix,
            closed_position_format: ClosedPositionFormat::Bitunix,
            ..Capabilities::BASE
        };
        let mut w = FrameWriter::new(vec![], 0.0);
        record.write(&mut w);
        let frame = w.finish();
        let (_, payload) = sections(&frame).next().unwrap();
        // Existing discriminants keep their wire values; Bitunix appends to each.
        assert_eq!(PositionHistory::WooOrders as u32, 6);
        assert_eq!(PositionHistory::BybitLifecycles as u32, 8);
        assert_eq!(ClosedPositionFormat::Blofin as u32, 3);
        let enums = u32::from_le_bytes(payload[4..8].try_into().unwrap());
        assert_eq!((enums >> 20) & 0xf, 7);
        assert_eq!((enums >> 24) & 0xf, 4);
        assert_ne!(
            u32::from_le_bytes(payload[..4].try_into().unwrap()) & (1 << 12),
            0
        );
        let json = serde_json::to_value(record).unwrap();
        assert_eq!(json["positionHistory"], "bitunix");
        assert_eq!(json["closedPositionFormat"], "bitunix");
    }
}

//! Store-facing records. Field names and enum spellings serialize to exactly the
//! shapes `packages/safe-cex/src/types.ts` gives the main thread.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OrderIdentityKind {
    ClientOrderId,
    ClientOrderIndex,
    OrderCode,
}

/// Native identity selected for a write; this is not a venue acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OrderIdentityReceipt {
    pub symbol: String,
    pub kind: OrderIdentityKind,
    pub identity: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderSide {
    Buy,
    Sell,
}

impl OrderSide {
    pub fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }
}

/// What the exchange's own clock last said, as opposed to ours.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExchangeTime {
    /// The latest time the exchange gave, in milliseconds; 0 before the first.
    pub at: f64,
    /// When that arrived, on the engine's clock.
    pub seen_at: f64,
    /// When the exchange last refused a write because the account has used up its requests.
    pub requests_refused_at: Option<f64>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ExchangeTime {
    /// One further from our clock than this is taken for a wrong value, not for the time.
    const MOST_APART_MS: f64 = 60_000.0;
    /// Beyond this too much of an estimate would be our own clock.
    const RECENT_MS: f64 = 30_000.0;

    /// An older one can come from a server that lags, and says nothing new.
    pub fn see(&mut self, at: f64, now: f64) {
        if at > self.at && (at - now).abs() <= Self::MOST_APART_MS {
            (self.at, self.seen_at) = (at, now);
        }
    }

    /// The exchange's time now, if it gave one a moment ago. Only for choosing an expiry: that one
    /// has passed is known from `at` alone.
    pub fn estimate(&self, now: f64) -> Option<f64> {
        let since = now - self.seen_at;
        (self.at > 0.0 && (0.0..=Self::RECENT_MS).contains(&since)).then_some(self.at + since)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod exchange_time_tests {
    use super::ExchangeTime;

    #[test]
    fn only_a_newer_and_plausible_time_counts_and_only_for_a_while() {
        let mut time = ExchangeTime::default();
        assert_eq!(time.estimate(10.0), None);
        time.see(1_002_000.0, 1_000_000.0);
        assert_eq!(time.estimate(1_005_000.0), Some(1_007_000.0));
        // From a server that lags, and one that can't be right.
        time.see(1_001_000.0, 1_006_000.0);
        time.see(9_000_000.0, 1_006_000.0);
        time.see(f64::NAN, 1_006_000.0);
        assert_eq!((time.at, time.seen_at), (1_002_000.0, 1_000_000.0));
        assert_eq!(time.estimate(1_030_001.0), None);
        // Our own clock went back.
        assert_eq!(time.estimate(999_999.0), None);
    }
}

/// One causal orders read the store's rows are at least as new as.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, PartialEq)]
pub struct OrdersReadCover {
    pub token: String,
    /// The symbols it speaks for; `None` is the whole account.
    pub symbols: Option<Vec<String>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl OrdersReadCover {
    pub fn covers(&self, symbol: &str) -> bool {
        self.symbols
            .as_ref()
            .is_none_or(|symbols| symbols.iter().any(|covered| covered == symbol))
    }
}

/// A terminal stop execution and corroborating position close for an acknowledged group.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilledStopGroup {
    pub group_id: String,
    pub symbol: String,
    pub side: OrderSide,
}

/// A candle interval: the TS `AnyTimeframe` spellings, parsed once where a
/// command enters the engine. Venues map it to their own codes and reject
/// what they cannot serve instead of substituting another interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Interval {
    S1,
    S5,
    S15,
    S30,
    M1,
    M3,
    M5,
    M15,
    M30,
    H1,
    H2,
    H3,
    H4,
    H5,
    H6,
    H7,
    H8,
    H9,
    H10,
    H11,
    H12,
    H24,
    D1,
    D2,
    D3,
    W1,
    Mo1,
}

impl Interval {
    pub const ALL: [Self; 27] = [
        Self::S1,
        Self::S5,
        Self::S15,
        Self::S30,
        Self::M1,
        Self::M3,
        Self::M5,
        Self::M15,
        Self::M30,
        Self::H1,
        Self::H2,
        Self::H3,
        Self::H4,
        Self::H5,
        Self::H6,
        Self::H7,
        Self::H8,
        Self::H9,
        Self::H10,
        Self::H11,
        Self::H12,
        Self::H24,
        Self::D1,
        Self::D2,
        Self::D3,
        Self::W1,
        Self::Mo1,
    ];

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|i| i.as_str() == text)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::S1 => "1s",
            Self::S5 => "5s",
            Self::S15 => "15s",
            Self::S30 => "30s",
            Self::M1 => "1m",
            Self::M3 => "3m",
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::M30 => "30m",
            Self::H1 => "1h",
            Self::H2 => "2h",
            Self::H3 => "3h",
            Self::H4 => "4h",
            Self::H5 => "5h",
            Self::H6 => "6h",
            Self::H7 => "7h",
            Self::H8 => "8h",
            Self::H9 => "9h",
            Self::H10 => "10h",
            Self::H11 => "11h",
            Self::H12 => "12h",
            Self::H24 => "24h",
            Self::D1 => "1d",
            Self::D2 => "2d",
            Self::D3 => "3d",
            Self::W1 => "1w",
            Self::Mo1 => "1M",
        }
    }

    /// Nominal length; a month counts as 30 days, as the TS SDK's
    /// `timeframeToSeconds` does. Calendar-exact windows use `time::sub_months`.
    pub fn ms(self) -> f64 {
        const S: f64 = 1000.0;
        const M: f64 = 60.0 * S;
        const H: f64 = 60.0 * M;
        const D: f64 = 24.0 * H;
        match self {
            Self::S1 => S,
            Self::S5 => 5.0 * S,
            Self::S15 => 15.0 * S,
            Self::S30 => 30.0 * S,
            Self::M1 => M,
            Self::M3 => 3.0 * M,
            Self::M5 => 5.0 * M,
            Self::M15 => 15.0 * M,
            Self::M30 => 30.0 * M,
            Self::H1 => H,
            Self::H2 => 2.0 * H,
            Self::H3 => 3.0 * H,
            Self::H4 => 4.0 * H,
            Self::H5 => 5.0 * H,
            Self::H6 => 6.0 * H,
            Self::H7 => 7.0 * H,
            Self::H8 => 8.0 * H,
            Self::H9 => 9.0 * H,
            Self::H10 => 10.0 * H,
            Self::H11 => 11.0 * H,
            Self::H12 => 12.0 * H,
            Self::H24 | Self::D1 => D,
            Self::D2 => 2.0 * D,
            Self::D3 => 3.0 * D,
            Self::W1 => 7.0 * D,
            Self::Mo1 => 30.0 * D,
        }
    }

    /// The error a venue returns for an interval it cannot serve.
    pub fn unsupported(self, venue: &str) -> String {
        format!("{venue} does not support {} candles", self.as_str())
    }
}

impl std::fmt::Display for Interval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Interval {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = std::borrow::Cow::<str>::deserialize(d)?;
        Self::parse(&text).ok_or_else(|| {
            serde::de::Error::custom(format!("Unsupported candle interval {text:?}"))
        })
    }
}

impl Serialize for Interval {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderStatus {
    Open,
    Closed,
    Canceled,
    Creating,
    Updating,
    Canceling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderType {
    #[serde(rename = "market")]
    Market,
    #[serde(rename = "limit")]
    Limit,
    #[serde(rename = "conditional")]
    Conditional,
    #[serde(rename = "stop_market")]
    StopLoss,
    #[serde(rename = "take_profit_market")]
    TakeProfit,
    #[serde(rename = "trailing_stop_market")]
    TrailingStopLoss,
}

impl OrderType {
    /// Its serialized name, which hosts read as their own `OrderType`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Market => "market",
            Self::Limit => "limit",
            Self::Conditional => "conditional",
            Self::StopLoss => "stop_market",
            Self::TakeProfit => "take_profit_market",
            Self::TrailingStopLoss => "trailing_stop_market",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeInForce {
    GoodTillCancel,
    ImmediateOrCancel,
    FillOrKill,
    PostOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopTriggerType {
    MarkPrice,
    LastPrice,
    IndexPrice,
}

/// Account or per-order self-trade prevention policy where supported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StpMode {
    ExpireTaker,
    ExpireMaker,
    ExpireBoth,
}

impl StpMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExpireTaker => "EXPIRE_TAKER",
            Self::ExpireMaker => "EXPIRE_MAKER",
            Self::ExpireBoth => "EXPIRE_BOTH",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    PostOnly,
    InsufficientBalance,
    ReduceOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PositionSide {
    Long,
    Short,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PositionMode {
    Hedged,
    Oneway,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarginType {
    Isolated,
    Cross,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MinMax {
    pub min: f64,
    pub max: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Min {
    pub min: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Precision {
    pub amount: f64,
    pub price: f64,
}

impl Precision {
    /// Orders round to these steps; a market without two positive finite steps is malformed.
    pub fn is_tradable(&self) -> bool {
        [self.amount, self.price]
            .iter()
            .all(|step| step.is_finite() && *step > 0.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub amount: MinMax,
    pub leverage: MinMax,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<Min>,
}

/// Native semantic labels; an absent label differs from an explicitly empty one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstrumentClassification {
    pub market: u32,
    pub symbol_type: Option<String>,
    pub market_region: Option<String>,
    pub underlying_ticker: Option<String>,
}

/// The venue token behind a market whose display name differs from it, such as
/// Hyperliquid's Unit-bridged `UBTC` behind `BTC/USDC`: a risk disclosure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnderlyingToken {
    pub market: u32,
    pub name: String,
    pub full_name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProductKind {
    Future,
    Call,
    Put,
}

/// Native derivative terms. Unknown expiry/settlement remain absent.
#[derive(Clone, Debug, PartialEq)]
pub struct DerivativeProduct {
    pub market: u32,
    pub kind: ProductKind,
    pub underlying: String,
    pub expiry: Option<f64>,
    pub strike: Option<f64>,
    pub settlement_asset: Option<String>,
    pub premium_asset: Option<String>,
    pub style: Option<String>,
    pub settlement: Option<String>,
    /// Options only: the venue-scoped chain this instrument belongs to (every expiry
    /// and strike sharing underlying, index and settlement), never the EIP-712 chain.
    pub chain: Option<String>,
    /// Options only: the price index the option settles against.
    pub index: Option<String>,
    /// Published after settlement; absent before.
    pub settlement_price: Option<f64>,
}

/// The scale a venue's greeks are in (TS `GreekConvention`). A venue
/// claims one only from a measurement or its own documents; nothing sums across them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GreekConvention {
    BsQuote,
    PaPremium,
    Unmeasured,
}

/// Greeks as the venue publishes them; `None` is unpublished, never zero.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OptionGreeks {
    pub delta: Option<f64>,
    pub gamma: Option<f64>,
    pub vega: Option<f64>,
    pub theta: Option<f64>,
    pub rho: Option<f64>,
    pub convention: GreekConvention,
    pub units: String,
}

/// Position-specific Greeks keyed by position ID, never only by market.
#[derive(Clone, Debug, PartialEq)]
pub struct PositionGreeks {
    pub position_id: String,
    pub greeks: OptionGreeks,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionChainQuery {
    pub underlying: String,
    /// Required when the underlying has more than one chain.
    pub chain: Option<String>,
    pub expiry: Option<f64>,
    #[serde(default, deserialize_with = "replayed_enum::optional")]
    pub right: Option<OptionRight>,
    pub strike_min: Option<f64>,
    pub strike_max: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OptionRight {
    Call,
    Put,
}

/// Typed outcome metadata for prediction markets; ordinary venues allocate none.
/// `market` is an index in the store's current market table.
#[derive(Clone, Debug, PartialEq)]
pub struct PredictionMarket {
    pub market: u32,
    pub condition_id: String,
    pub outcome: String,
    pub question: String,
    pub description: String,
    pub end_date: String,
    pub slug: String,
    pub tick_size: f64,
    pub neg_risk: bool,
}

/// Settlement capabilities of one prediction outcome holding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredictionHolding {
    pub market: u32,
    pub redeemable: bool,
    pub mergeable: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Market {
    pub id: String,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pretty_symbol: Option<String>,
    pub base: String,
    pub quote: String,
    pub active: bool,
    pub precision: Precision,
    pub limits: Limits,
    /// What one unit of an order amount is worth: base, or quote on an inverse market.
    /// Every size conversion scales by it, so a venue whose amounts are coin publishes 1
    /// whatever contract value its own catalogue names (TEAL-1113).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_size: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_expiring: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_inverse: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_spot: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_perpetual: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_read_only: Option<bool>,
    /// The venue refuses cross margin on this market; only isolated is offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolated_only: Option<bool>,
    /// Whether this market accepts a reduce-only MARKET order. Unknown is false.
    #[serde(default)]
    pub reduce_only_market: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_fee: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_fee: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ticker {
    pub id: String,
    pub symbol: String,
    pub bid: f64,
    pub ask: f64,
    pub last: f64,
    pub mark: f64,
    pub index: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mid_price: Option<f64>,
    pub percentage: f64,
    pub open_interest: f64,
    pub funding_rate: f64,
    pub funding_time: f64,
    pub volume: f64,
    pub quote_volume: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StopScope {
    Position = 1,
    Standalone = 2,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderExtra {
    /// Native lifetime evidence travels through ORDERS, like native_algo, not JSON.
    #[serde(skip)]
    pub stop_scope: Option<StopScope>,
    #[serde(skip)]
    pub take_profit_known: bool,
    #[serde(skip)]
    pub stop_loss_known: bool,
    /// The venue's own row says this order has no stop-loss (Bybit's empty or `0`), as
    /// opposed to not saying. ORDERS bit 19; readers publish it as an own undefined
    /// `stopLoss` (TEAL-963).
    #[serde(skip)]
    pub stop_loss_absent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_type: Option<StopTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_type: Option<StopTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_native: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filled_in_placement_units: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_notional: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conditional_order_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reject_reason: Option<RejectReason>,
    /// Routed through the venue's algo endpoints rather than its order endpoint, as a
    /// Binance COIN-M algo row beside stops placed before the migration. ORDERS carries
    /// it as bit 16 of the trigger word, which older decoders mask away.
    #[serde(skip)]
    pub native_algo: bool,
    /// The hedge leg the venue's own row names, published as `Order.positionSide`. None for a
    /// one-way or unknown row: enforced risk trusts a set leg in any position mode (TEAL-487).
    #[serde(skip)]
    pub position_side: Option<PositionSide>,
    /// The venue's own row says it has taken this order: resting, or waiting for its trigger or
    /// entry. False says nothing: the venue is still processing it, or its adapter does not tell.
    #[serde(skip)]
    pub taken: bool,
}

/// ORDERS' per-row trigger word: bits 0-7 the take-profit trigger and 8-15 the
/// stop-loss trigger (0 none, else the type + 1), bit 16 `OrderExtra::native_algo`,
/// bits 17-18 the stop scope (0 unknown, 1 position, 2 standalone), bit 19
/// `OrderExtra::stop_loss_absent`, bits 20-21 the hedge leg (0 none, 1 long, 2 short) and
/// bit 22 `OrderExtra::taken`.
/// Decoders mask each field, so a bit an older build does not know is ignored.
pub mod order_trigger_word {
    pub const TP_SHIFT: u32 = 0;
    pub const SL_SHIFT: u32 = 8;
    pub const TRIGGER_MASK: u32 = 0xff;
    pub const NATIVE_ALGO: u32 = 1 << 16;
    pub const STOP_SCOPE_SHIFT: u32 = 17;
    pub const STOP_SCOPE_MASK: u32 = 3;
    pub const STOP_LOSS_ABSENT: u32 = 1 << 19;
    pub const POSITION_SIDE_SHIFT: u32 = 20;
    pub const POSITION_SIDE_MASK: u32 = 3;
    pub const TAKEN: u32 = 1 << 22;

    pub fn stop_scope(word: u32) -> Option<super::StopScope> {
        match (word >> STOP_SCOPE_SHIFT) & STOP_SCOPE_MASK {
            1 => Some(super::StopScope::Position),
            2 => Some(super::StopScope::Standalone),
            _ => None,
        }
    }

    pub fn scope_word(scope: Option<super::StopScope>) -> u32 {
        scope.map_or(0, |scope| scope as u32) << STOP_SCOPE_SHIFT
    }

    pub fn position_side(word: u32) -> Option<super::PositionSide> {
        match (word >> POSITION_SIDE_SHIFT) & POSITION_SIDE_MASK {
            1 => Some(super::PositionSide::Long),
            2 => Some(super::PositionSide::Short),
            _ => None,
        }
    }

    pub fn position_side_word(side: Option<super::PositionSide>) -> u32 {
        side.map_or(0, |side| side as u32 + 1) << POSITION_SIDE_SHIFT
    }

    /// The word for one order's extra fields.
    pub fn encode(extra: &super::OrderExtra) -> u32 {
        let trigger = |t: Option<super::StopTriggerType>| t.map_or(0, |t| t as u32 + 1);
        (trigger(extra.tp_trigger_type) << TP_SHIFT)
            | (trigger(extra.sl_trigger_type) << SL_SHIFT)
            | scope_word(extra.stop_scope)
            | position_side_word(extra.position_side)
            | if extra.native_algo { NATIVE_ALGO } else { 0 }
            | if extra.stop_loss_absent {
                STOP_LOSS_ABSENT
            } else {
                0
            }
            | if extra.taken { TAKEN } else { 0 }
    }
}

impl Order {
    /// The order this one is part of. A standalone stop may name its filled entry too, but is an
    /// order of its own, with its own edit and cancel (TEAL-1252).
    pub fn attached_to(&self) -> Option<&str> {
        let scope = self.extra.as_ref().and_then(|extra| extra.stop_scope);
        self.parent_id
            .as_deref()
            .filter(|_| scope != Some(StopScope::Standalone))
    }

    /// The price no fill of this order can be past; none unless it is a limit order.
    pub fn limit_price(&self) -> Option<f64> {
        (self.kind == OrderType::Limit && self.price > 0.0).then_some(self.price)
    }
}

/// Order identity supplied by the caller when cancellation precedes reconciliation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelOrderRef {
    pub id: String,
    pub symbol: String,
}

impl CancelOrderRef {
    /// A row to plan this cancel from when the store has none: an algo's own
    /// resting limit order, known only by its id and symbol.
    pub fn limit_stand_in(&self) -> Order {
        Order {
            id: self.id.clone(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: self.symbol.clone(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            price: 0.0,
            amount: 0.0,
            filled: 0.0,
            remaining: 0.0,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub status: OrderStatus,
    pub symbol: String,
    #[serde(rename = "type")]
    pub kind: OrderType,
    pub side: OrderSide,
    pub price: f64,
    pub amount: f64,
    pub filled: f64,
    pub remaining: f64,
    pub reduce_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<TimeInForce>,
    pub last_update: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_type: Option<StopTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<OrderExtra>,
}

/// An open position the store does not list, because the listed one has the same ID: OKX holds cross and
/// isolated apart (TEAL-1317). Nothing here manages or protects it. In one-way mode it can be on the other side.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecondPosition {
    /// The listed position's too.
    pub id: String,
    pub symbol: String,
    pub side: PositionSide,
    pub margin_type: MarginType,
    /// In the coin, like `Position::contracts`.
    pub contracts: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    pub id: String,
    pub symbol: String,
    pub side: PositionSide,
    pub entry_price: f64,
    pub notional: f64,
    #[serde(serialize_with = "crate::position_output::serialize_display")]
    pub leverage: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_type: Option<MarginType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_mode: Option<PositionMode>,
    #[serde(serialize_with = "crate::position_output::serialize_display")]
    pub unrealized_pnl: f64,
    #[serde(skip_serializing_if = "crate::position_output::optional_absent")]
    pub realized_pnl: Option<f64>,
    pub contracts: f64,
    #[serde(serialize_with = "crate::position_output::serialize_liquidation")]
    pub liquidation_price: f64,
    #[serde(skip_serializing_if = "crate::position_output::optional_absent")]
    pub margin_size: Option<f64>,
    #[serde(skip_serializing_if = "crate::position_output::optional_absent")]
    pub last_update: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Balance {
    pub used: f64,
    pub free: f64,
    pub total: f64,
    pub upnl: f64,
}

/// Collateral holdings alongside the account's aggregate balance.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CoinBalance {
    pub base: String,
    pub amount: f64,
    pub notional: f64,
}

/// Full per-currency account balances, alongside the aggregate balance.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CurrencyBalance {
    pub currency: String,
    pub balance: Balance,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Loaded {
    pub balance: bool,
    pub orders: bool,
    pub markets: bool,
    pub tickers: bool,
    pub positions: bool,
    #[serde(rename = "positionsComplete")]
    pub positions_complete: bool,
    /// The private stream dropped and no full order list has arrived since: `orders` stays
    /// loaded with the last rows, which may miss what changed during the gap.
    #[serde(rename = "ordersStale")]
    pub orders_stale: bool,
    /// The private stream dropped and the account's positions have not been listed since:
    /// `positions` stays loaded with the last rows, which may miss what changed during the gap.
    /// Whether every row of a list could be read is `positions_complete`'s to say.
    #[serde(rename = "positionsStale")]
    pub positions_stale: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct UpdateIds {
    pub positions: u64,
    pub orders: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Candle {
    pub timestamp: f64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// Oldest first, stable (equal timestamps keep their input order), by `f64::total_cmp`.
/// One concrete copy for every venue: a per-site closure would monomorphize the sort each time.
#[inline(never)]
pub fn sort_candles_by_time(rows: &mut [Candle]) {
    rows.sort_by(|a, b| a.timestamp.total_cmp(&b.timestamp));
}

/// Which quantity an entry's attached stop-loss/take-profit covers once the entry fills
/// (TEAL-644). `Position` asks for one whole-position stop that each fill replaces; `Order`
/// covers only that order. Bybit linear/inverse reads it. On a standalone Hyperliquid or KuCoin
/// futures stop, `Order` keeps the size as sent (contract: Strategy Bots, section 12): without
/// it a reduce-only stop at least as large as the position is sent for the whole position
/// (`whole_stop.rs`). Every other venue ignores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttachedStopScope {
    Position,
    Order,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitBbo {
    pub side_type: String,
    pub level: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaceOrderOpts {
    pub symbol: String,
    #[serde(rename = "type", deserialize_with = "replayed_enum::required")]
    pub kind: OrderType,
    #[serde(deserialize_with = "replayed_enum::required")]
    pub side: OrderSide,
    pub amount: f64,
    #[serde(default)]
    pub price: Option<f64>,
    #[serde(default)]
    pub trigger_price: Option<f64>,
    /// A venue's protected market-order slippage, in percentage points.
    #[serde(default)]
    pub max_slippage_pct: Option<f64>,
    #[serde(default)]
    pub stop_loss: Option<f64>,
    #[serde(default)]
    pub take_profit: Option<f64>,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    #[serde(default, deserialize_with = "replayed_enum::optional")]
    pub time_in_force: Option<TimeInForce>,
    #[serde(default, deserialize_with = "replayed_enum::optional")]
    pub trigger_type: Option<StopTriggerType>,
    #[serde(default, deserialize_with = "replayed_enum::optional")]
    pub tp_trigger_type: Option<StopTriggerType>,
    #[serde(default, deserialize_with = "replayed_enum::optional")]
    pub sl_trigger_type: Option<StopTriggerType>,
    #[serde(
        default,
        deserialize_with = "caller_client_order_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_order_id: Option<String>,
    #[serde(default)]
    pub close: Option<bool>,
    #[serde(default, deserialize_with = "replayed_enum::optional")]
    pub stp_mode: Option<StpMode>,
    #[serde(default)]
    pub bybit_bbo: Option<BybitBbo>,
    #[serde(default)]
    pub bybit_slippage_tolerance_ticks: Option<f64>,
    #[serde(default)]
    pub implied_volatility: Option<f64>,
    #[serde(
        default,
        deserialize_with = "replayed_enum::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub attached_stop_scope: Option<AttachedStopScope>,
    /// The resting stop this one replaces. Read by Coinbase (TEAL-1122) and on a linked pair, where
    /// it names the resting stop or take profit that becomes one side of the pair (TEAL-1285).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces_order_id: Option<String>,
}

/// Why a venue that can't put `reduceOnly` on a trigger order refuses one (TEAL-1194, TEAL-1232).
pub fn reduce_only_trigger_refusal(venue: &str) -> String {
    format!(
        "{venue} can't hold a reduce-only order with a trigger price. Use a stop-loss or take-profit instead."
    )
}

/// How a venue takes a limit or market order that waits for `triggerPrice` (TEAL-1194).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerEntries {
    /// Refused `NotSent`: the adapter has no opening trigger order.
    Unsupported,
    /// Sent as `OrderType::Conditional`. Each flag says whether the adapter's conditional
    /// carries that field; an order needing one it drops is refused.
    Conditional {
        reduce_only: bool,
        time_in_force: bool,
    },
    /// The adapter formats the limit or market order's own trigger.
    AsTyped,
}

impl PlaceOrderOpts {
    /// The app sends protective orders with `triggerPrice` equal to `price`;
    /// venues that trigger on `price` accept that redundancy and nothing else.
    pub fn redundant_protective_trigger(&self) -> bool {
        matches!(
            self.kind,
            OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
        ) && self.trigger_price.is_some()
            && self.trigger_price == self.price
    }

    /// The level a standalone stop-loss or take-profit fires at: `triggerPrice`, else `price`.
    pub fn stop_trigger(&self) -> Option<f64> {
        self.trigger_price
            .filter(|trigger| *trigger != 0.0)
            .or(self.price)
    }

    /// TEAL-1178: the limit price of a stop-loss or take-profit that fires at one price and
    /// rests at another. `None` for a market stop, whose two prices agree.
    pub fn stop_limit_price(&self) -> Option<f64> {
        let trigger = self.trigger_price.filter(|trigger| *trigger != 0.0)?;
        self.price.filter(|price| {
            matches!(self.kind, OrderType::StopLoss | OrderType::TakeProfit)
                && *price != 0.0
                && *price != trigger
        })
    }

    /// The one rule for an order carrying both `price` and `triggerPrice` (TEAL-1178, TEAL-1194),
    /// judged before any venue sees it: an adapter that reads only one of them places a different
    /// order. Rewrites a triggered entry to the venue's own shape, or says why it can't be sent.
    pub(crate) fn settle_trigger(
        &mut self,
        venue: Option<&str>,
        stop_limits: bool,
        entries: TriggerEntries,
    ) -> Option<String> {
        let venue = venue.unwrap_or("this exchange");
        if matches!(
            self.kind,
            OrderType::Limit | OrderType::Market | OrderType::Conditional
        ) {
            return self.settle_trigger_entry(venue, entries);
        }
        self.stop_limit_price()?;
        if !stop_limits {
            return Some(format!(
                "Stops with a limit price aren't supported on {venue}. Use one price for a market stop."
            ));
        }
        if self.amount == 0.0 {
            return Some(format!(
                "A stop with a limit price needs a size on {venue}. Only a market stop can cover the whole position."
            ));
        }
        self.leaves_good_till_cancelled()
            .then(|| format!("A stop with a limit price must be good till cancelled on {venue}."))
    }

    /// A limit or market order with a non-zero `triggerPrice` waits for the trigger, then goes
    /// out at its limit price or at market: the order type `Conditional` already names. One typed
    /// `Conditional` is left to its adapter, unless that would drop its reduce-only flag.
    fn settle_trigger_entry(&mut self, venue: &str, entries: TriggerEntries) -> Option<String> {
        self.trigger_price.filter(|trigger| *trigger != 0.0)?;
        let market = self.kind == OrderType::Market;
        let typed = self.kind == OrderType::Conditional;
        let (reduce_only, time_in_force) = match entries {
            TriggerEntries::AsTyped => return None,
            // An adapter without opening triggers refuses the type itself.
            TriggerEntries::Unsupported if typed => return None,
            TriggerEntries::Unsupported => {
                let kind = if market { "Market" } else { "Limit" };
                return Some(format!(
                    "{kind} orders with a trigger price aren't supported on {venue}. Remove the trigger price to send it now."
                ));
            }
            TriggerEntries::Conditional {
                reduce_only,
                time_in_force,
            } => (reduce_only, time_in_force),
        };
        let closing = self.close == Some(true);
        if (closing || self.reduce_only == Some(true)) && !reduce_only {
            return Some(reduce_only_trigger_refusal(venue));
        }
        if typed {
            return None;
        }
        if closing {
            return Some(format!(
                "A closing order can't wait for a trigger price on {venue}. Use a stop-loss or take-profit instead."
            ));
        }
        if !market && !time_in_force && self.leaves_good_till_cancelled() {
            return Some(format!(
                "A limit order with a trigger price must be good till cancelled on {venue}."
            ));
        }
        self.kind = OrderType::Conditional;
        if market {
            // A conditional with a price would rest at it instead of running at market.
            self.price = None;
            self.time_in_force = None;
        }
        None
    }

    fn leaves_good_till_cancelled(&self) -> bool {
        self.time_in_force
            .is_some_and(|tif| tif != TimeInForce::GoodTillCancel)
    }

    /// AGT-115: a stop-type, trigger or trailing entry carrying a non-zero attached
    /// stop-loss or take-profit. An adapter that would place it without those legs
    /// refuses it before any write with [`stop_entry_legs_refusal`].
    pub fn stop_entry_with_attached_legs(&self) -> bool {
        !matches!(self.kind, OrderType::Limit | OrderType::Market) && self.has_attached_legs()
    }

    /// AGT-120: an order that can only reduce the position (`reduceOnly` or `close`)
    /// carrying a non-zero stop-loss or take-profit. Its legs would outlive the position
    /// as stray reduce-only triggers, so the engine refuses it before any venue sees it.
    pub fn reduce_only_with_attached_legs(&self) -> bool {
        (self.reduce_only == Some(true) || self.close == Some(true)) && self.has_attached_legs()
    }

    /// TEAL-1255: why a buy marked `reduceOnly` or `close` is refused on Spot, which holds no
    /// short: it would spend cash under a label that promises it can't. A sell is never refused.
    pub fn position_only_buy(&self) -> Option<&'static str> {
        if self.side != OrderSide::Buy {
            None
        } else if self.reduce_only == Some(true) {
            Some("Reduce only can't be used on a Spot buy: there is no position to reduce.")
        } else if self.close == Some(true) {
            Some("Close can't be used on a Spot buy: there is no position to close.")
        } else {
            None
        }
    }

    /// TEAL-1181: a limit order that may rest carrying a non-zero stop-loss or take-profit.
    /// IOC and FOK never rest. A price that would cross counts too: its remainder can rest.
    pub fn resting_entry_with_attached_legs(&self) -> bool {
        self.kind == OrderType::Limit
            && !matches!(
                self.time_in_force,
                Some(TimeInForce::ImmediateOrCancel | TimeInForce::FillOrKill)
            )
            && self.has_attached_legs()
    }

    /// TEAL-1285: a stop-loss and a take-profit on one conditional order with no price or
    /// trigger of its own: one linked pair, where the venue cancels one when the other triggers.
    pub fn linked_exit_pair(&self) -> bool {
        self.kind == OrderType::Conditional
            && self.price.is_none()
            && self.trigger_price.is_none()
            && self.stop_loss.is_some_and(|price| price != 0.0)
            && self.take_profit.is_some_and(|price| price != 0.0)
    }

    /// Why a linked pair can't go out, if it can't. Never answered by placing two orders.
    /// `links_resting`: the venue can turn the order named by `replaces_order_id` into the pair.
    pub fn linked_exit_refusal(
        &self,
        links_sells: bool,
        links_resting: bool,
        venue: Option<&str>,
    ) -> Option<String> {
        if !self.linked_exit_pair() {
            return None;
        }
        if self.replaces_order_id.is_some() && !links_resting {
            let venue = venue.unwrap_or("This exchange");
            return Some(format!(
                "{venue} can't link a take profit or stop loss to an order that is already open."
            ));
        }
        if self.side != OrderSide::Sell || !links_sells {
            let venue = venue.unwrap_or("This exchange");
            let side = if self.side == OrderSide::Sell {
                "sell"
            } else {
                "buy"
            };
            return Some(format!(
                "{venue} can't place a linked take profit and stop loss for a {side}. Place just one of them."
            ));
        }
        let ordered = matches!((self.stop_loss, self.take_profit), (Some(sl), Some(tp)) if sl > 0.0 && tp > sl);
        (!ordered).then(|| "On a sell, the take profit must be above the stop loss.".to_owned())
    }

    /// A limit order whose non-zero stop-loss or take-profit can be left without its fill, where
    /// the venue ties none to the entry. An IOC or FOK that ends unfilled leaves its legs too, unless
    /// the venue itself refuses a reduce-only order with nothing to reduce (TEAL-1285).
    pub fn limit_with_untied_legs(&self, venue_enforces_reduce_only: bool) -> bool {
        self.kind == OrderType::Limit
            && self.has_attached_legs()
            && (!venue_enforces_reduce_only || self.resting_entry_with_attached_legs())
    }

    /// A non-zero attached stop-loss or take-profit, which split-bracket venues place as
    /// their own legs (AGT-214 names them in the write plan).
    pub fn has_attached_legs(&self) -> bool {
        [self.stop_loss, self.take_profit]
            .iter()
            .any(|leg| leg.is_some_and(|price| price != 0.0))
    }
}

/// AGT-120: one copy for every venue. Like [`stop_entry_legs_refusal`] it omits "nothing
/// was sent": the outcome is `NotSent` and the app's placement toast already says so.
pub const REDUCE_ONLY_LEGS_REFUSAL: &str = "A stop-loss or take-profit can't be attached to a reduce-only order. Place it as its own order.";

/// The refusal where [`crate::Capabilities::refuses_resting_entry_legs`] holds (TEAL-1181).
pub fn resting_entry_legs_refusal(venue: Option<&str>, venue_enforces_reduce_only: bool) -> String {
    let venue = venue.unwrap_or("This exchange");
    if !venue_enforces_reduce_only {
        return format!(
            "{venue} can't attach a stop-loss or take-profit to this limit order. Place it after the order fills."
        );
    }
    format!(
        "{venue} can't attach a stop-loss or take-profit to a limit order that may rest. Place it after the order fills, or use a market order."
    )
}

/// One refusal copy for every venue that cannot attach legs to a stop entry (AGT-115).
/// It omits "nothing was sent": the outcome is `NotSent`, and the app's placement
/// toast already says the order was not sent and nothing was placed.
pub fn stop_entry_legs_refusal(venue: &str) -> String {
    format!(
        "Attaching a stop-loss or take-profit to a stop entry isn't supported on {venue}. Place the stop-loss after the entry fills."
    )
}

fn caller_client_order_id<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candles_sort_oldest_first_stably_with_total_cmp_placement() {
        let candle = |timestamp: f64, close: f64| Candle {
            timestamp,
            open: 0.,
            high: 0.,
            low: 0.,
            close,
            volume: 0.,
        };
        let mut rows = vec![
            candle(2., 1.),
            candle(f64::NAN, 2.),
            candle(0., 3.),
            candle(1., 4.),
            candle(-f64::NAN, 5.),
            candle(f64::INFINITY, 6.),
            candle(-0., 7.),
            candle(2., 8.),
            candle(f64::NEG_INFINITY, 9.),
            candle(1., 10.),
        ];
        let mut inline = rows.clone();
        inline.sort_by(|a, b| a.timestamp.total_cmp(&b.timestamp));
        sort_candles_by_time(&mut rows);
        let closes: Vec<_> = rows.iter().map(|row| row.close).collect();
        // -NaN, -inf, -0 before +0, ties in input order, +inf, +NaN.
        assert_eq!(closes, [5., 9., 7., 3., 4., 10., 1., 8., 6., 2.]);
        assert_eq!(
            rows.iter()
                .map(|row| row.timestamp.to_bits())
                .collect::<Vec<_>>(),
            inline
                .iter()
                .map(|row| row.timestamp.to_bits())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            closes,
            inline.iter().map(|row| row.close).collect::<Vec<_>>()
        );
    }

    #[test]
    fn only_a_non_plain_entry_with_a_non_zero_leg_is_a_stop_entry_bracket() {
        let order = |kind: &str, legs: &str| -> PlaceOrderOpts {
            serde_json::from_str(&format!(
                r#"{{"symbol":"X","type":"{kind}","side":"buy","amount":1{legs}}}"#
            ))
            .unwrap()
        };
        for kind in [
            "conditional",
            "stop_market",
            "take_profit_market",
            "trailing_stop_market",
        ] {
            for legs in [
                r#","stopLoss":1"#,
                r#","takeProfit":2"#,
                r#","stopLoss":0,"takeProfit":2"#,
            ] {
                assert!(
                    order(kind, legs).stop_entry_with_attached_legs(),
                    "{kind}{legs}"
                );
            }
            for legs in ["", r#","stopLoss":0"#, r#","stopLoss":null,"takeProfit":0"#] {
                assert!(
                    !order(kind, legs).stop_entry_with_attached_legs(),
                    "{kind}{legs}"
                );
            }
        }
        for kind in ["limit", "market"] {
            assert!(
                !order(kind, r#","stopLoss":1,"takeProfit":2"#).stop_entry_with_attached_legs()
            );
        }
        for (reduce, legs, expected) in [
            (r#","reduceOnly":true"#, r#","stopLoss":1"#, true),
            (r#","close":true"#, r#","takeProfit":2"#, true),
            (
                r#","reduceOnly":true"#,
                r#","stopLoss":0,"takeProfit":2"#,
                true,
            ),
            (r#","reduceOnly":true"#, "", false),
            (
                r#","reduceOnly":true"#,
                r#","stopLoss":0,"takeProfit":null"#,
                false,
            ),
            (
                r#","reduceOnly":false,"close":false"#,
                r#","stopLoss":1"#,
                false,
            ),
            ("", r#","stopLoss":1,"takeProfit":2"#, false),
        ] {
            for kind in ["limit", "market", "stop_market"] {
                assert_eq!(
                    order(kind, &format!("{reduce}{legs}")).reduce_only_with_attached_legs(),
                    expected,
                    "{kind}{reduce}{legs}"
                );
            }
        }
        assert_eq!(
            stop_entry_legs_refusal("OKX"),
            "Attaching a stop-loss or take-profit to a stop entry isn't supported on OKX. Place the stop-loss after the entry fills."
        );
    }

    #[test]
    fn a_linked_pair_goes_only_where_the_venue_links_that_side() {
        let order = |side: &str, extra: &str| -> PlaceOrderOpts {
            serde_json::from_str(&format!(
                r#"{{"symbol":"BTCUSDT","type":"conditional","side":"{side}","amount":1{extra}}}"#
            ))
            .unwrap()
        };
        let both = r#","stopLoss":1,"takeProfit":2"#;
        for (extra, pair) in [
            ("", true),
            (r#","reduceOnly":true"#, true),
            (r#","price":3"#, false),
            (r#","triggerPrice":3"#, false),
        ] {
            let order = order("sell", &format!("{both}{extra}"));
            assert_eq!(order.linked_exit_pair(), pair, "{extra}");
            assert_eq!(
                order.linked_exit_refusal(true, false, None),
                None,
                "{extra}"
            );
        }
        for one in [r#","stopLoss":1"#, r#","stopLoss":1,"takeProfit":0"#] {
            assert!(!order("sell", one).linked_exit_pair(), "{one}");
        }
        assert_eq!(
            order("sell", both).linked_exit_refusal(false, false, Some("WEEX")),
            Some("WEEX can't place a linked take profit and stop loss for a sell. Place just one of them.".into())
        );
        assert_eq!(
            order("buy", both).linked_exit_refusal(true, true, Some("OKX")),
            Some("OKX can't place a linked take profit and stop loss for a buy. Place just one of them.".into())
        );
        let joining = order("sell", &format!(r#"{both},"replacesOrderId":"7""#));
        assert_eq!(joining.linked_exit_refusal(true, true, None), None);
        assert_eq!(
            joining.linked_exit_refusal(true, false, Some("Binance")),
            Some(
                "Binance can't link a take profit or stop loss to an order that is already open."
                    .into()
            )
        );
        for crossed in [
            r#","stopLoss":2,"takeProfit":1"#,
            r#","stopLoss":2,"takeProfit":2"#,
            r#","stopLoss":-1,"takeProfit":2"#,
        ] {
            assert_eq!(
                order("sell", crossed).linked_exit_refusal(true, true, None),
                Some("On a sell, the take profit must be above the stop loss.".into()),
                "{crossed}"
            );
        }
    }

    #[test]
    fn only_a_buy_marked_reduce_only_or_close_is_a_position_only_buy() {
        for (side, fields, expected) in [
            ("buy", r#","reduceOnly":true"#, Some("Reduce only")),
            ("buy", r#","close":true"#, Some("Close")),
            (
                "buy",
                r#","reduceOnly":true,"close":true"#,
                Some("Reduce only"),
            ),
            ("buy", r#","reduceOnly":false,"close":false"#, None),
            ("buy", "", None),
            ("sell", r#","reduceOnly":true,"close":true"#, None),
        ] {
            for kind in ["limit", "market", "conditional", "stop_market"] {
                let order: PlaceOrderOpts = serde_json::from_str(&format!(
                    r#"{{"symbol":"A","type":"{kind}","side":"{side}","amount":1{fields}}}"#
                ))
                .unwrap();
                let reason = order.position_only_buy();
                assert_eq!(reason.is_some(), expected.is_some(), "{kind}{side}{fields}");
                assert!(
                    reason
                        .unwrap_or_default()
                        .starts_with(expected.unwrap_or_default()),
                    "{kind}{side}{fields}"
                );
            }
        }
    }

    #[test]
    fn only_a_limit_that_may_rest_with_a_non_zero_leg_is_a_resting_entry() {
        for (kind, extra, expected) in [
            ("limit", r#","stopLoss":1"#, true),
            ("limit", r#","takeProfit":2"#, true),
            (
                "limit",
                r#","timeInForce":"GoodTillCancel","stopLoss":1"#,
                true,
            ),
            ("limit", r#","timeInForce":"PostOnly","takeProfit":2"#, true),
            (
                "limit",
                r#","timeInForce":"ImmediateOrCancel","stopLoss":1"#,
                false,
            ),
            (
                "limit",
                r#","timeInForce":"FillOrKill","stopLoss":1"#,
                false,
            ),
            ("limit", r#","stopLoss":0,"takeProfit":null"#, false),
            ("limit", "", false),
            ("market", r#","stopLoss":1"#, false),
        ] {
            let order: PlaceOrderOpts = serde_json::from_str(&format!(
                r#"{{"symbol":"BTCUSDT","type":"{kind}","side":"buy","amount":1{extra}}}"#
            ))
            .unwrap();
            assert_eq!(
                order.resting_entry_with_attached_legs(),
                expected,
                "{kind}{extra}"
            );
            assert_eq!(
                order.limit_with_untied_legs(true),
                expected,
                "{kind}{extra}"
            );
            // Without reduce-only enforcement an unfilled IOC or FOK leaves its legs too (TEAL-1285).
            assert_eq!(
                order.limit_with_untied_legs(false),
                kind == "limit" && order.has_attached_legs(),
                "{kind}{extra}"
            );
        }
        for enforces_reduce_only in [true, false] {
            assert!(
                resting_entry_legs_refusal(None, enforces_reduce_only)
                    .starts_with("This exchange can't attach")
            );
        }
    }

    #[test]
    fn only_two_positive_finite_steps_are_tradable() {
        let precision = |amount, price| Precision { amount, price };
        assert!(precision(0.001, 0.1).is_tradable());
        for (amount, price) in [
            (0.0, 0.1),
            (0.001, -0.1),
            (f64::NAN, 0.1),
            (0.001, f64::INFINITY),
        ] {
            assert!(!precision(amount, price).is_tradable(), "{amount} {price}");
        }
    }

    #[test]
    fn order_options_round_trip_without_turning_absent_identity_into_caller_null() {
        for id in ["", r#","clientOrderId":"caller-1""#] {
            let json =
                format!(r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1{id}}}"#);
            let opts: PlaceOrderOpts = serde_json::from_str(&json).unwrap();
            let encoded = serde_json::to_string(&opts).unwrap();
            assert_eq!(
                serde_json::from_str::<PlaceOrderOpts>(&encoded).unwrap(),
                opts
            );
        }
        assert!(serde_json::from_str::<PlaceOrderOpts>(
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"clientOrderId":null}"#,
        ).is_err());
    }

    #[test]
    fn a_limit_or_market_order_with_a_trigger_becomes_conditional_or_is_refused() {
        let parse = |kind: &str, fields: &str| {
            serde_json::from_str::<PlaceOrderOpts>(&format!(
                r#"{{"symbol":"BTCUSDT","type":"{kind}","side":"buy","amount":1{fields}}}"#
            ))
            .unwrap()
        };
        let settle = |kind: &str, fields: &str, entries| {
            let mut order = parse(kind, fields);
            let refusal = order.settle_trigger(Some("Venue"), false, entries);
            (order, refusal)
        };
        let conditional = |reduce_only, time_in_force| TriggerEntries::Conditional {
            reduce_only,
            time_in_force,
        };
        let two = r#","price":90,"triggerPrice":110"#;

        let (order, refusal) = settle("limit", two, conditional(false, false));
        assert_eq!(refusal, None);
        assert_eq!(order.kind, OrderType::Conditional);
        assert_eq!((order.price, order.trigger_price), (Some(90.), Some(110.)));

        let market = r#","price":90,"triggerPrice":110,"timeInForce":"ImmediateOrCancel""#;
        let (order, refusal) = settle("market", market, conditional(false, false));
        assert_eq!(refusal, None);
        assert_eq!(order.kind, OrderType::Conditional);
        assert_eq!((order.price, order.time_in_force), (None, None));

        for kind in ["limit", "market"] {
            let (order, refusal) = settle(kind, two, TriggerEntries::Unsupported);
            assert!(
                refusal
                    .unwrap()
                    .contains("trigger price aren't supported on Venue")
            );
            assert_ne!(order.kind, OrderType::Conditional);
            assert_eq!(
                settle(kind, two, TriggerEntries::AsTyped),
                (parse(kind, two), None)
            );
            // No trigger, or a zero one, is an ordinary order everywhere.
            for plain in [r#","price":90"#, r#","price":90,"triggerPrice":0"#] {
                let kept = settle(kind, plain, TriggerEntries::Unsupported);
                assert_eq!(kept, (parse(kind, plain), None));
            }
        }

        let reduce = r#","price":90,"triggerPrice":110,"reduceOnly":true"#;
        let (order, refusal) = settle("limit", reduce, conditional(true, false));
        assert_eq!((refusal, order.reduce_only), (None, Some(true)));
        let (_, refusal) = settle("limit", reduce, conditional(false, true));
        assert!(refusal.unwrap().contains("reduce-only"));
        let close = r#","price":90,"triggerPrice":110,"close":true"#;
        let (_, refusal) = settle("limit", close, conditional(true, true));
        assert!(refusal.unwrap().contains("closing order"));

        // A typed conditional is the adapter's own, except for a reduce-only flag it would drop.
        for fields in [reduce, close] {
            let (_, refusal) = settle("conditional", fields, conditional(false, false));
            assert!(refusal.unwrap().contains("reduce-only"));
            for entries in [conditional(true, false), TriggerEntries::Unsupported] {
                let kept = settle("conditional", fields, entries);
                assert_eq!(kept, (parse("conditional", fields), None));
            }
        }
        let opening = settle("conditional", two, conditional(false, false));
        assert_eq!(opening, (parse("conditional", two), None));

        let post = r#","price":90,"triggerPrice":110,"timeInForce":"PostOnly""#;
        let (order, refusal) = settle("limit", post, conditional(false, true));
        assert_eq!(
            (refusal, order.time_in_force),
            (None, Some(TimeInForce::PostOnly))
        );
        let (_, refusal) = settle("limit", post, conditional(true, false));
        assert!(refusal.unwrap().contains("good till cancelled"));
    }

    #[test]
    fn a_stop_with_two_prices_is_a_stop_limit_and_refused_where_unsupported() {
        let parse = |kind: &str, fields: &str| {
            serde_json::from_str::<PlaceOrderOpts>(&format!(
                r#"{{"symbol":"BTCUSDT","type":"{kind}","side":"sell"{fields}}}"#
            ))
            .unwrap()
        };
        let two = r#","amount":1,"price":95,"triggerPrice":96"#;
        for kind in ["stop_market", "take_profit_market"] {
            let order = parse(kind, two);
            assert_eq!(order.stop_limit_price(), Some(95.));
            assert_eq!(order.stop_trigger(), Some(96.));
            assert_eq!(
                order
                    .clone()
                    .settle_trigger(Some("OKX"), true, TriggerEntries::Unsupported),
                None
            );
            let refusal = order
                .clone()
                .settle_trigger(Some("Bybit"), false, TriggerEntries::Unsupported)
                .unwrap();
            assert!(refusal.contains("supported on Bybit"), "{refusal}");
        }
        for (kind, fields) in [
            ("stop_market", r#","amount":1,"price":95,"triggerPrice":95"#),
            ("stop_market", r#","amount":0,"price":95"#),
            ("stop_market", r#","amount":1,"triggerPrice":95"#),
            ("stop_market", r#","amount":1,"price":95,"triggerPrice":0"#),
            ("trailing_stop_market", two),
            ("conditional", two),
        ] {
            let order = parse(kind, fields);
            assert_eq!(order.stop_limit_price(), None, "{kind} {fields}");
            assert_eq!(
                order
                    .clone()
                    .settle_trigger(None, false, TriggerEntries::Unsupported),
                None
            );
        }
        assert_eq!(
            parse("stop_market", r#","amount":1,"price":95,"triggerPrice":0"#).stop_trigger(),
            Some(95.)
        );
    }

    #[test]
    fn only_protective_orders_with_matching_prices_carry_a_redundant_trigger() {
        let parse = |kind: &str, fields: &str| {
            serde_json::from_str::<PlaceOrderOpts>(&format!(
                r#"{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","amount":1{fields}}}"#
            ))
            .unwrap()
            .redundant_protective_trigger()
        };
        let app = r#","price":95,"triggerPrice":95"#;
        assert!(parse("stop_market", app));
        assert!(parse("take_profit_market", app));
        assert!(parse("trailing_stop_market", app));
        assert!(!parse("stop_market", r#","price":95,"triggerPrice":94"#));
        assert!(!parse("stop_market", r#","triggerPrice":95"#));
        assert!(!parse("stop_market", r#","price":95"#));
        assert!(!parse("limit", app));
        assert!(!parse("conditional", app));
    }
}

/// Command wire enums decode as serde's buffered internally tagged command
/// enum did: a string names the variant, a single-key map with a null value
/// is the variant's map form, and anything else is `invalid type: X, expected
/// string or map`. Only command payload fields use this; the enums' own
/// `Deserialize` stays unchanged for every other caller.
pub(crate) mod replayed_enum {
    use serde::de::{self, Deserialize, Deserializer, IntoDeserializer, Unexpected, Visitor};
    use std::fmt;
    use std::marker::PhantomData;

    pub(crate) fn required<'de, D, E>(deserializer: D) -> Result<E, D::Error>
    where
        D: Deserializer<'de>,
        E: Deserialize<'de>,
    {
        // Only naming the variant is per enum; the replay rules are shared.
        let (variant, shape) = deserializer.deserialize_any(Replayed)?;
        let value = E::deserialize(variant.into_deserializer())?;
        match shape.as_ref().and_then(Shape::unexpected) {
            None => Ok(value),
            Some(unexpected) => Err(de::Error::invalid_type(unexpected, &"unit")),
        }
    }

    pub(crate) fn optional<'de, D, E>(deserializer: D) -> Result<Option<E>, D::Error>
    where
        D: Deserializer<'de>,
        E: Deserialize<'de>,
    {
        struct Optional<E>(PhantomData<E>);
        impl<'de, E: Deserialize<'de>> Visitor<'de> for Optional<E> {
            type Value = Option<E>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("option")
            }
            fn visit_none<X: de::Error>(self) -> Result<Option<E>, X> {
                Ok(None)
            }
            fn visit_unit<X: de::Error>(self) -> Result<Option<E>, X> {
                Ok(None)
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Option<E>, D::Error> {
                required(d).map(Some)
            }
        }
        deserializer.deserialize_option(Optional(PhantomData))
    }

    /// The variant name, and for a map form the variant's value shape.
    struct Replayed;

    /// Just enough of a value to name it in a type error.
    enum Shape {
        Unit,
        Bool(bool),
        Signed(i64),
        Unsigned(u64),
        Float(f64),
        Str(String),
        Seq,
        Map,
    }

    impl Shape {
        fn unexpected(&self) -> Option<Unexpected<'_>> {
            Some(match self {
                Shape::Unit => return None,
                Shape::Bool(v) => Unexpected::Bool(*v),
                Shape::Signed(v) => Unexpected::Signed(*v),
                Shape::Unsigned(v) => Unexpected::Unsigned(*v),
                Shape::Float(v) => Unexpected::Float(*v),
                Shape::Str(v) => Unexpected::Str(v),
                Shape::Seq => Unexpected::Seq,
                Shape::Map => Unexpected::Map,
            })
        }
    }

    impl<'de> Deserialize<'de> for Shape {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Shape, D::Error> {
            struct ShapeVisitor;
            impl<'de> Visitor<'de> for ShapeVisitor {
                type Value = Shape;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("any value")
                }
                fn visit_unit<X>(self) -> Result<Shape, X> {
                    Ok(Shape::Unit)
                }
                fn visit_bool<X>(self, v: bool) -> Result<Shape, X> {
                    Ok(Shape::Bool(v))
                }
                fn visit_i64<X>(self, v: i64) -> Result<Shape, X> {
                    Ok(Shape::Signed(v))
                }
                fn visit_u64<X>(self, v: u64) -> Result<Shape, X> {
                    Ok(Shape::Unsigned(v))
                }
                fn visit_f64<X>(self, v: f64) -> Result<Shape, X> {
                    Ok(Shape::Float(v))
                }
                fn visit_str<X>(self, v: &str) -> Result<Shape, X> {
                    Ok(Shape::Str(v.to_owned()))
                }
                fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Shape, A::Error> {
                    while seq.next_element::<de::IgnoredAny>()?.is_some() {}
                    Ok(Shape::Seq)
                }
                fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Shape, A::Error> {
                    while map
                        .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                        .is_some()
                    {}
                    Ok(Shape::Map)
                }
            }
            deserializer.deserialize_any(ShapeVisitor)
        }
    }

    impl<'de> Visitor<'de> for Replayed {
        type Value = (String, Option<Shape>);
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("string or map")
        }
        fn visit_str<X: de::Error>(self, v: &str) -> Result<Self::Value, X> {
            Ok((v.to_owned(), None))
        }
        fn visit_bool<X: de::Error>(self, v: bool) -> Result<Self::Value, X> {
            Err(X::invalid_type(Unexpected::Bool(v), &self))
        }
        fn visit_i64<X: de::Error>(self, v: i64) -> Result<Self::Value, X> {
            Err(X::invalid_type(Unexpected::Signed(v), &self))
        }
        fn visit_u64<X: de::Error>(self, v: u64) -> Result<Self::Value, X> {
            Err(X::invalid_type(Unexpected::Unsigned(v), &self))
        }
        fn visit_f64<X: de::Error>(self, v: f64) -> Result<Self::Value, X> {
            Err(X::invalid_type(Unexpected::Float(v), &self))
        }
        fn visit_unit<X: de::Error>(self) -> Result<Self::Value, X> {
            Err(X::invalid_type(Unexpected::Unit, &self))
        }
        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<de::IgnoredAny>()?.is_some() {}
            Err(de::Error::invalid_type(Unexpected::Seq, &self))
        }
        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            // The buffer checked the entry count, then the variant name, then
            // that the variant's value was unit.
            let mut first: Option<(String, Shape)> = None;
            let mut entries = 0usize;
            while let Some(key) = map.next_key::<String>()? {
                let shape = map.next_value::<Shape>()?;
                entries += 1;
                first.get_or_insert((key, shape));
            }
            match first {
                Some((variant, shape)) if entries == 1 => Ok((variant, Some(shape))),
                _ => Err(de::Error::invalid_value(
                    Unexpected::Map,
                    &"map with a single key",
                )),
            }
        }
    }
}

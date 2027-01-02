//! The private side: socket auth and topics, the REST snapshots of orders,
//! positions and the unified wallet, and the reconciliation that keeps them
//! honest against the stream.
use crate::sign::Query;
use crate::venue_state::category_code;
use crate::wire::*;
use crate::{
    AccountRead, BybitLinear, Category, Channel, Pending, Rest, Then, leverage,
    unanswered_pause_ms, venue_error,
};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::coverage::{RowAdmission, RowRepeat, RowReports, row_skipped};
use safe_cex_engine::execution::{Arithmetic, CumulativePrice, Cursor, Rejection, Report};
use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    Balance, CoinBalance, CurrencyBalance, MarginType, OptionGreeks, Order, OrderExtra, OrderSide,
    OrderStatus, OrderType, Position, PositionGreeks, PositionMode, PositionSide, RejectReason,
    StopScope, StopTriggerType, TimeInForce,
};
use safe_cex_engine::store::MarketSetting;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::{Cx, ErrorKind, Fill, Response, SocketId, Store, TimerId, VenueError, num};
use std::collections::{HashMap, HashSet, VecDeque};

/// Account info that got no answer (`unanswered_pause_ms`) is read again after this wait, doubling to the cap.
const ACCOUNT_INFO_RETRY_MIN_MS: f64 = 5_000.0;
/// Orders can still be sent and cancelled while the account is unread, so the trader must know.
const ROWS_MAY_BE_MISSING: &str = "Your positions and open orders may be missing until this works.";
/// Code-less auth refusals in a row after which the stream is reported at error,
/// as the key's only for unrecognised words: a private stream is never silent.
const UNVERIFIED_AUTH_REFUSALS: u8 = 3;
/// A request signed too long ago, by its REST code.
const LAPSED_CODE: &str = "10002";
const ACCOUNT_INFO_RETRY_MAX_MS: f64 = 60_000.0;
/// Positions and the wallet are re-read this often; the stream carries
/// changes in between, so this only repairs what a dropped frame missed.
const RECONCILE_INTERVAL_MS: f64 = 5_000.0;
/// HyroTrader publishes no rate limit: snapshots that outside asks start stay this far
/// from the previous one, so any number of asks costs at most one (three reads) a second.
const HYRO_REFRESH_SPACING_MS: f64 = 1_000.0;
/// While the private topics are live and no position is open, positions and the
/// wallet come from them; REST re-reads them only this often as a safety
/// reconcile (TS polled every tick). An open position keeps both per-tick reads.
const SAFETY_RECONCILE_MS: f64 = 60_000.0;
/// /v5/position/list lags the private stream: a read issued this soon after a
/// symbol's frame may omit it, so the frame wins (TS merges for the same 1 s).
pub(crate) const POSITION_FRAME_GUARD_MS: f64 = 1_000.0;
/// How long the per-tick position read outlives the last open position, so a
/// lagging read that wrongly showed flat is repaired before the safety reconcile.
const POSITION_READ_TAIL_MS: f64 = 30_000.0;
/// A wallet read sent this close to a positions read counts as read alongside it.
const CONCURRENT_READ_MS: f64 = 1_000.0;
/// How soon `readPositions` tries again after a read a stream frame overrode.
const FRESH_POSITIONS_RETRY_MS: f64 = 500.0;
/// Consecutive Hyro reads the private stream may overtake before one is admitted.
const HYRO_OVERTAKEN_READS: u8 = 2;
/// A HyroTrader private-auth key denial: the key is wrong, or its challenge was disabled.
const HYRO_KEY_REJECTED: &str = "HyroTrader rejected your API key. Its challenge may be inactive: check its status on HyroTrader or contact HyroTrader support";

/// Which code fields a Hyro reply has, even as `null`: `OpFrame` reads a null as absent.
#[derive(serde::Deserialize)]
struct HyroCodeFields {
    #[serde(default, deserialize_with = "field_present")]
    ret_code: bool,
    #[serde(default, rename = "retCode", deserialize_with = "field_present")]
    camel_ret_code: bool,
}

fn field_present<'de, D: serde::Deserializer<'de>>(value: D) -> Result<bool, D::Error> {
    <serde::de::IgnoredAny as serde::Deserialize>::deserialize(value).map(|_| true)
}

/// Hyro's private-auth key denial: native 10003, or live (2026-12-01) no code field
/// and exactly "invalid api key". A null, malformed or conflicting code, or any other
/// denial, stays an uncertain stream failure.
fn hyro_key_refused(frame: &OpFrame<'_>, text: &str) -> bool {
    let Ok(fields) = serde_json::from_str::<HyroCodeFields>(text) else {
        return false;
    };
    if fields.ret_code || fields.camel_ret_code {
        let null = (fields.ret_code && frame.ret_code.is_none())
            || (fields.camel_ret_code && frame.camel_ret_code.is_none());
        return !null && frame.venue_code().as_deref() == Some("10003");
    }
    frame
        .ret_msg
        .as_deref()
        .is_some_and(|text| text.eq_ignore_ascii_case("invalid api key"))
}
const FILL_REPAIR_GRACE_MS: f64 = 8_000.0;
/// A failed order snapshot is retried this often until one succeeds.
const ORDERS_RETRY_MS: f64 = 15_000.0;
const ORDERS_PAGE_LIMIT: u32 = 50;
/// The window for a whole paged account read; each page keeps its own 20 s.
const ACCOUNT_READ_WINDOW_MS: u32 = 60_000;
/// Public traffic cannot keep a failed private bootstrap pending forever.
const PRIVATE_STARTUP_TIMEOUT_MS: f64 = 60_000.0;
const POSITIONS_PAGE_LIMIT: u32 = 200;
const EXECUTION_CACHE_LIMIT: usize = 4096;
const TERMINAL_ORDER_CACHE_LIMIT: usize = 4096;
/// Reject reasons that are the user's own cancel, not an error.
const QUIET_REJECT_REASONS: [&str; 2] = ["EC_PerCancelRequest", "EC_NoError"];
/// The reject reason of a post-only order Bybit cancelled because it would have taken liquidity.
const POST_ONLY_REJECT_REASON: &str = "EC_PostOnlyWillTakeLiquidity";

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RejectedIdentity {
    #[serde(default)]
    order_id: Option<String>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    category: Option<String>,
}
fn rejected_identity(item: &str) -> Option<RejectedIdentity> {
    serde_json::from_str(item).ok()
}
fn parent_order_id(id: &str) -> &str {
    id.strip_suffix("__stop_loss")
        .or_else(|| id.strip_suffix("__take_profit"))
        .unwrap_or(id)
}

fn admitted_order_numbers(row: &OrderRow<'_>, hyro: bool) -> bool {
    !(hyro && !valid_hyro_order(row))
        && float_of(&row.qty).is_finite()
        && float_of(&row.qty) >= 0.0
        && order_status(&row.order_status).is_some()
        && [
            &row.price,
            &row.cum_exec_qty,
            &row.cum_exec_value,
            &row.leaves_qty,
            &row.avg_price,
            &row.trigger_price,
            &row.stop_loss,
            &row.take_profit,
        ]
        .into_iter()
        .all(optional_numeric)
}
fn admitted_position_numbers(row: &PositionRow<'_>, hyro: bool) -> bool {
    let size = float_of(&row.size);
    !((hyro && !valid_hyro_position(row))
        || !size.is_finite()
        || size < 0.0
        || (size > 0.0 && order_side(row.side.as_deref()).is_none())
        || !valid_position_greeks(row)
        || [
            &row.avg_price,
            &row.entry_price,
            &row.mark_price,
            &row.leverage,
            &row.unrealised_pnl,
            &row.position_value,
            &row.position_im,
            &row.cur_realised_pnl,
            &row.liq_price,
        ]
        .into_iter()
        .any(|value| !optional_numeric(value)))
}

pub enum Request {
    AccountInfo,
    Orders {
        generation: u32,
        coin: &'static str,
        cursor: String,
        rows: Vec<Mapped>,
        unsupported: Vec<(String, String)>,
        invalid: bool,
        rejected: RowAdmission<String>,
    },
    Positions {
        generation: u32,
        coin: &'static str,
        cursor: String,
        rows: Vec<MappedPosition>,
        invalid: bool,
        rejected: RowAdmission<String>,
        unlisted: Vec<String>,
    },
    Wallet {
        session: u32,
        epoch: u32,
    },
    /// Executions for one Demo reduce-only limit order whose stream events may never come.
    FillRepair {
        order_id: String,
        symbol: String,
        placed_at: f64,
        session: u32,
        cursor: Option<String>,
        filled: f64,
        pages: u8,
    },
    /// The parent of an attached leg whose clear Bybit answered "order not modified".
    AttachedLeg {
        command: safe_cex_engine::CommandId,
        parent: String,
        symbol: String,
        stop_loss: bool,
    },
    /// The side a split close was for, once its lots are answered (TEAL-1350).
    ClosePosition {
        command: safe_cex_engine::CommandId,
    },
    /// How an order a cancel found gone ended (`Venue::read_gone_order`).
    GoneOrder {
        token: u64,
        id: String,
    },
}

/// One order row as the store holds it: the order and its attached
/// stop-loss and take-profit, which Bybit keeps on the order itself.
pub struct Mapped {
    pub orders: Vec<Order>,
    /// A position TP/SL (`tpslMode` Full or Partial), rather than an
    /// opening trigger. Full stops have zero amount in the store.
    pub position_bound: bool,
    /// When Bybit created it. The stop and the take profit one fill creates share it.
    pub created: Option<u64>,
    /// A futures trailing take-profit (`TrailingProfit`): shown as a take
    /// profit at its trigger, but Bybit offers no way to edit it in place.
    pub trailing_profit: bool,
    fill_cursor: Option<Cursor>,
    terminal: bool,
    /// A spot TP/SL classified with neither a trigger direction nor a price
    /// to compare against; reclassified once tickers are seeded.
    unpriced_tpsl: bool,
    /// A spot TP/SL typed by its trigger against the stored last price.
    price_typed: bool,
}

pub struct MappedPosition {
    pub position: Position,
    /// The mark its unrealized PnL was valued at, when the row says.
    mark: Option<f64>,
    /// Valued at the store's ticker when mapped (USDC rows), not at the read's send.
    marked_on_arrival: bool,
    greeks: Option<OptionGreeks>,
    /// Placeholder rows repeat a symbol; the most informative one wins.
    score: u32,
    updated: f64,
}

struct PositionsJoin {
    /// One Background owner for every page and settle coin of this read.
    root: Option<safe_cex_engine::request_context::Context>,
    /// Its issued page legs, finished with the root so none outlives it.
    legs: Vec<safe_cex_engine::request_context::Context>,
    generation: u32,
    /// Position-event count when the reads were issued; a newer stream event
    /// makes the snapshot stale.
    version: u32,
    issued_at: f64,
    pending: usize,
    rows: Vec<MappedPosition>,
    failed: bool,
    rejected: RowAdmission<String>,
    cursors: HashSet<String>,
    /// Owned rows this product does not trade, on no catalogued market.
    unlisted: Vec<String>,
}

struct OrdersJoin {
    /// One Background owner for every page and settle coin of this read.
    root: Option<safe_cex_engine::request_context::Context>,
    /// Its issued page legs, finished with the root so none outlives it.
    legs: Vec<safe_cex_engine::request_context::Context>,
    generation: u32,
    revision: u32,
    issued_at: f64,
    pending: usize,
    rows: Vec<Mapped>,
    unsupported: Vec<(String, String)>,
    failed: bool,
    rejected: RowAdmission<String>,
    cursors: HashSet<String>,
}

/// The unified wallet's account-wide figures, kept so the balance can be
/// recomputed when positions change.
#[derive(Clone, Copy, Default)]
pub struct Wallet {
    equity: Option<f64>,
    wallet_balance: Option<f64>,
    margin_balance: Option<f64>,
    available: Option<f64>,
    initial_margin: Option<f64>,
    maintenance_margin: Option<f64>,
    used_from_coins: Option<f64>,
    available_from_coins: Option<f64>,
}

/// What the wallet says of one coin a Spot order can spend. `None` is what Bybit did not send.
struct SpotCoin {
    currency: String,
    total: Option<f64>,
    /// The wallet less what resting Spot orders lock.
    unlocked: Option<f64>,
    /// `unlocked` less the margin in use and the bonus: Bybit's rule for isolated margin.
    isolated: Option<f64>,
    usd_price: Option<f64>,
    backs_margin: bool,
}

impl SpotCoin {
    fn all(account: &WalletAccount<'_>) -> Vec<Self> {
        account
            .coin
            .iter()
            .filter_map(|coin| {
                let total = finite(float_of(&coin.wallet_balance));
                let unlocked = finite(float_of(&coin.wallet_balance) - float_of(&coin.locked));
                let margin = float_of(&coin.total_position_im) + float_of(&coin.total_order_im);
                Some(Self {
                    currency: present(&coin.coin)?.to_owned(),
                    total,
                    unlocked,
                    isolated: unlocked
                        .and_then(|free| finite(free - margin - float_of(&coin.bonus))),
                    usd_price: finite(float_of(&coin.usd_value) / float_of(&coin.equity)),
                    backs_margin: coin.margin_collateral != Some(false)
                        && coin.collateral_switch != Some(false),
                })
            })
            .collect()
    }

    /// Cross margin in use can also hold a coin back: the lower of what is unlocked and the
    /// account's available balance in this coin, as Bybit's wallet docs say.
    fn free(&self, wallet: &Wallet, margin: MarginType) -> Option<f64> {
        let unlocked = self.unlocked?;
        let free = if unlocked <= 0.0 {
            0.0
        } else if margin == MarginType::Isolated {
            self.isolated?
        } else if wallet.initial_margin == Some(0.0) || !self.backs_margin {
            unlocked
        } else {
            let price = self.usd_price.filter(|price| *price > 0.0)?;
            unlocked.min(wallet.available? / price)
        };
        Some(free.max(0.0))
    }

    /// NaN is a figure Bybit did not send; hosts read it as unknown, never as nothing held.
    fn balance(&self, wallet: &Wallet, margin: MarginType) -> CurrencyBalance {
        let total = self.total.unwrap_or(f64::NAN);
        let free = self.free(wallet, margin).unwrap_or(f64::NAN);
        CurrencyBalance {
            currency: self.currency.clone(),
            balance: Balance {
                total,
                free,
                used: total - free,
                upnl: 0.0,
            },
        }
    }
}

struct HyroSnapshot {
    revision: u32,
    /// The positions read of this snapshot.
    generation: u32,
    unlisted: Vec<String>,
    orders: Option<Vec<Mapped>>,
    positions: Option<Vec<MappedPosition>>,
    wallet: Option<Wallet>,
    coins: Vec<CoinBalance>,
}

/// Bybit's private auth refusals carry no code, only these words (probed on
/// live and Demo, 2026-12-16).
enum AuthRefusal {
    /// "Params Error": the `expires` lapsed, checked before the key is read.
    Lapsed,
    /// "API key is invalid.", REST's 10003 in the same words.
    KeyInvalid,
    Unrecognised,
}

impl AuthRefusal {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Lapsed => "lapsed",
            Self::KeyInvalid => "keyInvalid",
            Self::Unrecognised => "unrecognised",
        }
    }

    fn of(message: &str) -> Self {
        let words = message.trim().trim_end_matches('.');
        if words.eq_ignore_ascii_case("Params Error") {
            Self::Lapsed
        } else if words.eq_ignore_ascii_case("API key is invalid") {
            Self::KeyInvalid
        } else {
            Self::Unrecognised
        }
    }
}

#[derive(Default)]
pub struct AccountState {
    started: bool,
    unpriced_tpsl: HashSet<String>,
    unsupported_logged: RowReports<String>,
    /// Demo reduce-only repair reads due: order id, symbol, placement time.
    fill_repairs: HashMap<TimerId, (String, String, f64)>,
    /// A Hyro reconciliation read failed in transport or at the venue, not on content.
    hyro_transient: bool,
    hyro_transient_streak: u8,
    /// This snapshot had a read refused locally (engine admission or queue);
    /// it never reached Hyro, so it is no evidence against the session.
    hyro_local_refusal: bool,
    /// Bumped to orphan an in-flight wallet read without ending the session.
    wallet_epoch: u32,
    /// Per-coin holdings; `None` until a wallet read or push is accepted.
    coins: Option<Vec<CoinBalance>>,
    /// Spot only: `None` until a whole wallet read lands, since a push may omit coins.
    spot_coins: Option<Vec<SpotCoin>>,
    pub authed: bool,
    /// Code-less private auth refusals since the last accepted auth.
    auth_refusals: u8,
    /// The clock read after the latest auth refusal answered with Bybit's time.
    pub(crate) auth_clock_verified: bool,
    pub session_version: u32,
    pub orders_snapshot_version: u32,
    fill_cursors: HashMap<String, Cursor>,
    terminal_fills: VecDeque<String>,
    executions: HashSet<(String, String)>,
    recent_executions: VecDeque<(String, String)>,
    terminal_orders: HashSet<String>,
    recent_terminal_orders: VecDeque<String>,
    recent_fill_cursors: VecDeque<String>,
    ready: bool,
    revision: u32,
    handshake: Option<&'static str>,
    handshake_timer: Option<TimerId>,
    /// Admits the third read in a row that the private stream overtook.
    snapshot_guard: safe_cex_engine::fence::StaleGuard,
    snapshot: Option<HyroSnapshot>,
    snapshot_started_at: Option<f64>,
    /// A refresh ask no snapshot started since has answered, and its spaced start.
    hyro_refresh_owed: bool,
    hyro_refresh_timer: Option<TimerId>,
    pub margin_type: Option<MarginType>,
    /// `unifiedMarginStatus` 1 is a classic account: USDT only, CONTRACT wallet.
    classic: bool,
    /// The wait before reading account info again after it got no answer; 0 when answered.
    info_retry_ms: f64,
    info_retry_timer: Option<TimerId>,
    /// Whether the trader was told that the account can't be read, until it is answered.
    info_told: bool,
    tick_timer: Option<TimerId>,
    partial_stop_refresh: Option<TimerId>,
    /// The order census an amend ack owes, once a replica has caught up (TEAL-226).
    amend_census: Option<TimerId>,
    /// The one confirming census after an amend burst, for a replica that lagged
    /// past the first (TEAL-226).
    amend_confirm: Option<TimerId>,
    position_version: u32,
    /// When each symbol's latest position frame landed.
    position_frames_at: HashMap<String, f64>,
    last_open_position_at: f64,
    /// Bumped by acknowledged leverage and mode writes only, unlike `position_version`.
    pub(crate) settings_version: u32,
    positions_generation: u32,
    positions: Option<PositionsJoin>,
    positions_follow_up: bool,
    /// The venue's error for the private read that just failed.
    read_error: Option<VenueError>,
    orders_generation: u32,
    orders: Option<OrdersJoin>,
    orders_follow_up: bool,
    orders_stale: bool,
    /// Stale only because the last read rejected rows, on these markets: it is
    /// retried, but it still proves absence everywhere else.
    orders_stale_unproven: Option<Vec<String>>,
    /// Markets the last read left out because they changed meanwhile (`""`: all of them).
    /// Retried like a stale read, and their fences stay up; what the read did admit stands.
    orders_refused: Vec<String>,
    last_orders_retry_at: f64,
    wallet_in_flight: bool,
    wallet_follow_up: bool,
    wallet: Option<Wallet>,
    /// The private topics are subscribed on an authenticated socket.
    topics_live: bool,
    /// When positions and the wallet were last read over REST.
    last_account_read_at: f64,
    /// Bybit permits different position modes on different symbols.
    pub position_modes: HashMap<String, bool>,
    pub position_bound: HashSet<String>,
    /// Creation times of position TP/SL rows, by ID (`trading/pair.rs`).
    pub created: HashMap<String, u64>,
    /// Ids of futures trailing take-profits, which amends refuse.
    pub trailing_profit: HashSet<String>,
    /// Frame-fed: the mode this engine switched to, held over the data source
    /// until its VENUE_STATE agrees (`SettingKey::Venue(MODE_HOLD, category)`).
    pub held_mode: Option<HeldMode>,
}

/// A confirmed switch and the symbols it moved; a partial one leaves out
/// those Bybit kept on their old mode.
#[derive(Clone)]
pub struct HeldMode {
    pub hedged: bool,
    pub symbols: HashSet<String>,
}

impl Request {
    fn is_startup_snapshot_read(&self) -> bool {
        matches!(
            self,
            Self::Orders { .. } | Self::Positions { .. } | Self::Wallet { .. }
        )
    }

    /// A full private snapshot read, where no rows means no rows.
    pub(crate) fn is_snapshot_read(&self) -> bool {
        matches!(self, Self::Orders { .. } | Self::Positions { .. })
    }
}

impl AccountState {
    /// When this symbol's last position frame arrived, while it still outranks a read.
    pub(crate) fn position_frame_at(&self, symbol: &str) -> Option<f64> {
        self.position_frames_at.get(symbol).copied()
    }

    fn mark_orders_stale(&mut self) {
        self.orders_stale = true;
        self.orders_stale_unproven = None;
    }

    /// Whether the last order read may release an uncertain-write fence.
    fn orders_read_proves(&self) -> bool {
        !self.orders_stale || self.orders_stale_unproven.is_some()
    }

    pub(crate) fn new() -> Self {
        Self {
            unsupported_logged: RowReports::unbounded(RowRepeat::Once),
            ..Self::default()
        }
    }

    pub(crate) fn has_hedged(&self) -> bool {
        self.position_modes.values().any(|hedged| *hedged)
    }
}

/// The engine reports a valid envelope missing its list through the failure path;
/// a Bybit error envelope there is a venue refusal, not bad content.
fn malformed_stream(message: &str) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Refusal {
        ret_code: i64,
    }
    message
        .strip_prefix("response did not contain the expected list: ")
        .is_some_and(|body| {
            serde_json::from_str::<Refusal>(body).map_or(true, |refusal| refusal.ret_code == 0)
        })
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

fn valid_order(order: &Order) -> bool {
    [order.price, order.amount, order.filled, order.remaining]
        .into_iter()
        .all(|v| v.is_finite() && v >= 0.0)
}

/// A live Hyro trigger order priced at zero would be restored as
/// `stopLoss:"0"` by a refused protective edit, clearing the position's
/// protection (TEAL-21). Terminal rows are never edited, so they keep the
/// plain numeric check: refusing one would freeze the account instead.
pub(crate) fn valid_hyro_mapped(order: &Order) -> bool {
    valid_order(order)
        && !(!matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
            && matches!(
                order.kind,
                OrderType::StopLoss | OrderType::TakeProfit | OrderType::Conditional
            )
            && order.price <= 0.0)
}

fn optional_numeric(value: &Option<Str<'_>>) -> bool {
    present(value).is_none_or(|value| float(value).is_finite())
}

fn valid_position_greeks(row: &PositionRow<'_>) -> bool {
    [&row.delta, &row.gamma, &row.vega, &row.theta]
        .into_iter()
        .all(optional_numeric)
}

pub(crate) fn valid_hyro_order(row: &OrderRow<'_>) -> bool {
    row.symbol.ends_with("USDT")
        && present(&row.category).is_none_or(|category| category == "linear")
        && !row.order_id.is_empty()
        && order_status(&row.order_status).is_some()
        && float_of(&row.qty).is_finite()
        // Hyro reports `"price":""` on untriggered stops and position stops,
        // where Bybit sends "0"; a live one is then priced by a positive
        // trigger (TEAL-21), unless it is a stop-limit, which needs its own
        // price. Terminal rows are never edited, so need neither.
        && optional_numeric(&row.price)
        && (present(&row.price).is_some()
            || (float_of(&row.trigger_price) > 0.0 && present(&row.order_type) != Some("Limit"))
            || order_status(&row.order_status) != Some(OrderStatus::Open))
        && [
            &row.cum_exec_qty,
            &row.cum_exec_value,
            &row.leaves_qty,
            &row.avg_price,
            &row.trigger_price,
            &row.stop_loss,
            &row.take_profit,
        ]
        .into_iter()
        .all(optional_numeric)
}

/// A hedged position speaks for its own side's rail; a one-way one for both.
fn position_leverage(setting: &mut MarketSetting, position: &Position) {
    setting.leverage = position.leverage;
    if position.position_mode != Some(PositionMode::Hedged) {
        setting.buy_leverage = None;
        setting.sell_leverage = None;
    } else if position.side == PositionSide::Long {
        setting.buy_leverage = Some(position.leverage);
    } else {
        setting.sell_leverage = Some(position.leverage);
    }
}

fn valid_hyro_position(row: &PositionRow<'_>) -> bool {
    let size = float_of(&row.size);
    row.symbol.ends_with("USDT")
        && present(&row.category).is_none_or(|category| category == "linear")
        && size.is_finite()
        && size >= 0.0
        && row.position_idx.unwrap_or(0) == 0
        && (size == 0.0 || (float_of(&row.leverage) > 0.0 && float_of(&row.leverage).is_finite()))
        && [
            &row.avg_price,
            &row.entry_price,
            &row.mark_price,
            &row.leverage,
            &row.unrealised_pnl,
            &row.position_value,
            &row.position_im,
            &row.cur_realised_pnl,
            &row.liq_price,
        ]
        .into_iter()
        .all(optional_numeric)
        && (size == 0.0
            || (order_side(row.side.as_deref()).is_some()
                && present(&row.avg_price)
                    .or(present(&row.entry_price))
                    .is_some_and(|value| float(value).is_finite())
                && [&row.mark_price, &row.unrealised_pnl]
                    .into_iter()
                    .all(|value| float_of(value).is_finite())))
}

/// The first row of a body's `result.list`, verbatim.
pub(crate) fn raw_first_row(body: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        result: Option<Result<'a>>,
    }
    #[derive(serde::Deserialize)]
    struct Result<'a> {
        #[serde(borrow)]
        list: Vec<&'a serde_json::value::RawValue>,
    }
    let envelope: Envelope<'_> = serde_json::from_str(body).ok()?;
    Some(envelope.result?.list.first()?.get().to_owned())
}

fn valid_hyro_wallet(row: &WalletAccount<'_>) -> bool {
    row.account_type.as_deref() == Some("UNIFIED")
        && (float_of(&row.total_equity).is_finite()
            || float_of(&row.total_wallet_balance).is_finite())
        && [
            &row.total_equity,
            &row.total_wallet_balance,
            &row.total_margin_balance,
            &row.total_available_balance,
            &row.total_initial_margin,
            &row.total_maintenance_margin,
        ]
        .into_iter()
        .all(optional_numeric)
        && row.coin.iter().all(|coin| {
            present(&coin.coin).is_some()
                && [
                    &coin.equity,
                    &coin.wallet_balance,
                    &coin.usd_value,
                    &coin.total_position_im,
                    &coin.total_order_im,
                    &coin.locked,
                    &coin.bonus,
                ]
                .into_iter()
                .all(optional_numeric)
        })
}

/// retCode 0 with `result.list` explicitly null: an empty page, on this read only.
pub(crate) fn success_with_null_list(body: &str) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Envelope<'a> {
        ret_code: i64,
        #[serde(borrow)]
        result: Result<'a>,
    }
    #[derive(serde::Deserialize)]
    struct Result<'a> {
        #[serde(borrow)]
        list: &'a serde_json::value::RawValue,
    }
    serde_json::from_str::<Envelope<'_>>(body)
        .is_ok_and(|envelope| envelope.ret_code == 0 && envelope.result.list.get() == "null")
}

#[derive(serde::Deserialize)]
struct DeclaredCategory<'a> {
    #[serde(borrow, default, deserialize_with = "present_category")]
    category: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow)]
    symbol: Option<&'a serde_json::value::RawValue>,
}

fn present_category<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de serde_json::value::RawValue>, D::Error> {
    serde::Deserialize::deserialize(deserializer).map(Some)
}

fn decode_identity_text(raw: &serde_json::value::RawValue) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    serde_json::from_str::<&str>(raw.get())
        .map(Cow::Borrowed)
        .or_else(|_| serde_json::from_str::<String>(raw.get()).map(Cow::Owned))
        .ok()
}

impl DeclaredCategory<'_> {
    fn matches(&self, expected: Category) -> bool {
        self.category.is_none_or(|category| {
            decode_identity_text(category).is_some_and(|value| value == expected.as_str())
        })
    }
}

pub(crate) fn valid_snapshot_list(body: &str, cursor: &str, category: Option<Category>) -> bool {
    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        result: List<'a>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct List<'a> {
        list: Option<Vec<serde::de::IgnoredAny>>,
        #[serde(borrow, default, deserialize_with = "present_category")]
        category: Option<&'a serde_json::value::RawValue>,
        next_page_cursor: Option<String>,
    }
    serde_json::from_str::<Envelope<'_>>(body).is_ok_and(|envelope| {
        let _ = envelope.result.list;
        category.is_none_or(|expected| {
            DeclaredCategory {
                category: envelope.result.category,
                symbol: None,
            }
            .matches(expected)
        }) && envelope
            .result
            .next_page_cursor
            .is_none_or(|next| next.is_empty() || next != cursor)
    })
}

/// `a - b` rounded to the larger decimal count of the two, as the TS
/// `safe-math` subtract does, so float noise never reaches the store.
pub fn subtract(a: f64, b: f64) -> f64 {
    num::decimal_subtract(a, b)
}

pub fn order_side(text: Option<&str>) -> Option<OrderSide> {
    match text? {
        "Buy" => Some(OrderSide::Buy),
        "Sell" => Some(OrderSide::Sell),
        _ => None,
    }
}

fn note_unknown_order_trigger(cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>) {
    if [
        (&row.trigger_by, &row.trigger_price),
        (&row.tp_trigger_by, &row.take_profit),
        (&row.sl_trigger_by, &row.stop_loss),
    ]
    .iter()
    .any(|(reference, level)| {
        float_of(level) > 0.0
            && present(reference).is_some_and(|name| trigger(Some(name)).is_none())
    }) {
        cx.notice(Level::Warn, "order.trigger_unknown", "Bybit order has an unrecognized trigger reference; a TP write will use LastPrice when no reference is known");
    }
}

fn trigger(text: Option<&str>) -> Option<StopTriggerType> {
    match text? {
        "MarkPrice" => Some(StopTriggerType::MarkPrice),
        "LastPrice" => Some(StopTriggerType::LastPrice),
        "IndexPrice" => Some(StopTriggerType::IndexPrice),
        _ => None,
    }
}

pub fn order_type(text: &str) -> Option<OrderType> {
    Some(match text {
        "Limit" => OrderType::Limit,
        "Market" => OrderType::Market,
        // MmRateClose closes the position when margin use reaches a set rate.
        "Stop" | "StopLoss" | "PartialStopLoss" | "MmRateClose" => OrderType::StopLoss,
        "TakeProfit" | "PartialTakeProfit" => OrderType::TakeProfit,
        "TrailingStop" => OrderType::TrailingStopLoss,
        // A futures trailing take-profit: a take profit at its current trigger.
        "TrailingProfit" => OrderType::TakeProfit,
        _ => return None,
    })
}

pub fn order_status(text: &str) -> Option<OrderStatus> {
    Some(match text {
        "Created" | "New" | "Active" | "Untriggered" | "PartiallyFilled" => OrderStatus::Open,
        "Rejected" | "Filled" | "Deactivated" | "Triggered" => OrderStatus::Closed,
        "PendingCancel" | "Cancelled" | "PartiallyFilledCanceled" => OrderStatus::Canceled,
        _ => return None,
    })
}

fn time_in_force(text: Option<&str>) -> Option<TimeInForce> {
    Some(match text? {
        "GTC" => TimeInForce::GoodTillCancel,
        "IOC" => TimeInForce::ImmediateOrCancel,
        "FOK" => TimeInForce::FillOrKill,
        // RPI is maker-only; Tealstreet never places it.
        "PostOnly" | "RPI" => TimeInForce::PostOnly,
        _ => return None,
    })
}

/// `BTCUSD`, `ETHUSDZ26`: coin-settled contracts this connection does not trade.
pub(crate) fn is_inverse_symbol(symbol: &str) -> bool {
    let Some(at) = symbol.find("USD") else {
        return false;
    };
    let (base, rest) = (&symbol[..at], &symbol[at + 3..]);
    let suffix = rest.as_bytes();
    let expiry = suffix.len() == 3
        && b"FGHJKMNQUVXZ".contains(&suffix[0])
        && suffix[1..].iter().all(u8::is_ascii_digit);
    !base.is_empty()
        && base
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && (rest.is_empty() || expiry)
}

/// The shared private socket carries every category on the account; this
/// connection keeps linear rows only.
fn is_linear(category: &Option<Str<'_>>, symbol: &str) -> bool {
    match present(category) {
        Some(category) => category == "linear",
        None => !is_inverse_symbol(symbol) && symbol.matches('-').count() < 3,
    }
}

/// The store row id of a position.
pub fn position_id(symbol: &str, side: PositionSide, mode: Option<PositionMode>) -> String {
    match mode {
        Some(PositionMode::Oneway) => symbol.to_owned(),
        _ => format!(
            "{symbol}:{}",
            match side {
                PositionSide::Long => "long",
                PositionSide::Short => "short",
            }
        ),
    }
}

/// Map an order row: the order, plus its attached stop-loss and take-profit
/// as `{id}__stop_loss` / `{id}__take_profit` rows. `None` for a row the
/// store cannot hold (an unknown type or no side).
/// The spot TP/SL kind from its trigger against the current last price, or
/// `None` while there is no price or the order is not a TP/SL.
fn priced_tpsl_kind(order: &Order, store: &Store) -> Option<OrderType> {
    let last = store.ticker(&order.symbol).map_or(0.0, |t| t.last);
    if last <= 0.0 || !matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit) {
        return None;
    }
    let below = order.price < last;
    Some(if (order.side == OrderSide::Sell) == below {
        OrderType::StopLoss
    } else {
        OrderType::TakeProfit
    })
}

/// The wire fields `map_order` reads to type an order, for the unsupported-order log.
fn unsupported_detail(o: &OrderRow<'_>) -> String {
    format!(
        "orderType {:?}, stopOrderType {:?}, createType {:?}, tpslMode {:?}, side {:?}, triggerPrice {:?}",
        present(&o.order_type),
        present(&o.stop_order_type),
        present(&o.create_type),
        present(&o.tpsl_mode),
        o.side.as_deref(),
        present(&o.trigger_price),
    )
}

pub fn map_order(o: &OrderRow<'_>, store: &Store, now: f64, hyro: bool) -> Option<Mapped> {
    let stop_order_type = present(&o.stop_order_type);
    // HyroTrader's live push has no `tpslMode`; its stop type still tells a whole-position
    // TP/SL from a sized one (live 2026-12-23, TEAL-972).
    let tpsl_mode = present(&o.tpsl_mode).or(match stop_order_type {
        Some("StopLoss" | "TakeProfit") if hyro => Some("Full"),
        Some("PartialStopLoss" | "PartialTakeProfit") if hyro => Some("Partial"),
        _ => None,
    });
    // A trigger entry carrying its own stop has a `tpslMode` too: there it is the leg's mode, and
    // the row still opens a position (live 2026-12-27, TEAL-1286).
    let trigger_entry =
        !hyro && stop_order_type == Some("Stop") && !o.reduce_only && !o.close_on_trigger;
    let position_bound = !trigger_entry && matches!(tpsl_mode, Some("Full" | "Partial"));
    let create_type = present(&o.create_type);
    let from_create_type = position_bound
        .then(|| match create_type? {
            "CreateByTakeProfit" | "CreateByPartialTakeProfit" => Some("TakeProfit"),
            "CreateByStopLoss" | "CreateByPartialStopLoss" => Some("StopLoss"),
            "CreateByTrailingStop" => Some("TrailingStop"),
            "CreateByTrailingProfit" => Some("TrailingProfit"),
            _ => None,
        })
        .flatten();
    let is_stop = stop_order_type.is_some_and(|t| t != "UNKNOWN") || from_create_type.is_some();
    let trigger_price = present(&o.trigger_price);
    let spot_tpsl = matches!(
        stop_order_type,
        Some("tpslOrder" | "OcoOrder" | "BidirectionalTpslOrder")
    );
    let last = store.ticker(&o.symbol).map_or(0.0, |ticker| ticker.last);
    let price_typed = spot_tpsl && o.trigger_direction.is_none();
    let unpriced_tpsl = price_typed && last <= 0.0;
    let spot_tpsl_kind = spot_tpsl.then(|| {
        let below = match o.trigger_direction {
            Some(1) => false,
            Some(2) => true,
            _ => trigger_price.map_or(0.0, float) < last,
        };
        if (o.side.as_deref() == Some("Sell")) == below {
            "StopLoss"
        } else {
            "TakeProfit"
        }
    });
    let price_text = if is_stop {
        trigger_price.or(present(&o.price))
    } else {
        present(&o.price)
    };
    let terminal = matches!(
        o.order_status.as_ref(),
        "Cancelled" | "Filled" | "Deactivated" | "Rejected" | "PartiallyFilledCanceled"
    );
    let wire_type = from_create_type.or(spot_tpsl_kind).or(if is_stop {
        stop_order_type
    } else {
        present(&o.order_type)
    })?;
    let opening_trigger = is_stop
        && !spot_tpsl
        && !o.reduce_only
        && !o.close_on_trigger
        && !position_bound
        && wire_type != "TrailingProfit"
        && (trigger_price.map_or(0.0, float) > 0.0 || create_type == Some("CreateByStopOrder"));
    let kind = if opening_trigger {
        OrderType::Conditional
    } else {
        order_type(wire_type)?
    };
    let protective = o.reduce_only
        || o.close_on_trigger
        || position_bound
        || matches!(
            kind,
            OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
        );
    let side = order_side(o.side.as_deref())
        .or_else(|| protective.then(|| protective_side(o, store)).flatten())?;
    let qty = or_zero(&o.qty);
    let filled = or_zero(&o.cum_exec_qty);
    let remaining = match present(&o.leaves_qty) {
        Some(leaves) => float(leaves),
        None => subtract(qty, filled),
    };
    let amount = if matches!(wire_type, "StopLoss" | "TakeProfit" | "TrailingProfit")
        && tpsl_mode == Some("Full")
    {
        0.0
    } else {
        qty
    };
    let trigger_type = match kind {
        OrderType::Conditional | OrderType::StopLoss | OrderType::TakeProfit => {
            trigger(o.trigger_by.as_deref())
        }
        _ => None,
    };
    let reject = present(&o.reject_reason);
    let inverse = is_inverse_symbol(&o.symbol);
    // A Limit stop executes at its own price once triggered; an edit must keep it.
    let stop_limit = (is_stop && present(&o.order_type) == Some("Limit"))
        .then(|| o.price.as_deref().map(float))
        .flatten()
        .filter(|price| price.is_finite() && *price > 0.0);
    let leg_scope = if hyro {
        None
    } else {
        match tpsl_mode {
            Some("Full" | "Partial") => Some(StopScope::Position),
            _ => None,
        }
    };
    let stop_scope = if is_stop && protective && !hyro {
        leg_scope.or_else(|| {
            (tpsl_mode.is_none() && matches!(stop_order_type, Some("Stop" | "StopOrder")))
                .then_some(StopScope::Standalone)
        })
    } else {
        None
    };
    // Bybit sends "" or "0" for an order without a stop-loss; an absent field says nothing.
    // HyroTrader's empty fields are not proven to mean the same (TEAL-963).
    let stop_loss_absent = !hyro
        && o.stop_loss
            .as_deref()
            .is_some_and(|text| text.is_empty() || float(text) == 0.0);
    let extra = (inverse
        || reject == Some(POST_ONLY_REJECT_REASON)
        || stop_limit.is_some()
        || stop_scope.is_some()
        || stop_loss_absent)
        .then(|| OrderExtra {
            stop_scope,
            stop_loss_absent,
            remaining_native: inverse.then_some(remaining),
            remaining_notional: inverse.then_some(remaining),
            reject_reason: (reject == Some(POST_ONLY_REJECT_REASON))
                .then_some(RejectReason::PostOnly),
            conditional_order_price: stop_limit,
            ..OrderExtra::default()
        });
    let id = o.order_id.to_string();
    let parent = Order {
        id: id.clone(),
        parent_id: None,
        status: order_status(&o.order_status).unwrap_or(OrderStatus::Canceled),
        symbol: o.symbol.to_string(),
        kind,
        side,
        // Hyro can send a stop that is no longer resting (finished, Triggered or
        // PendingCancel) with price and trigger both empty (#3838 review); it
        // keeps its known price rather than freezing. A live one stays NaN, and
        // Bybit, which sends "0", keeps refusing an empty price.
        price: match price_text {
            Some(text) => float(text),
            None if hyro
                && order_status(&o.order_status).is_some_and(|s| s != OrderStatus::Open) =>
            {
                store.order(&o.order_id).map_or(0.0, |known| known.price)
            }
            None => f64::NAN,
        },
        amount,
        filled,
        remaining: if inverse {
            inverse_remaining(remaining, price_text.map_or(0.0, float))
        } else {
            remaining
        },
        // closeOnTrigger prevents opening exposure; Full mode or zero quantity closes the whole position.
        reduce_only: o.reduce_only || (!hyro && o.close_on_trigger),
        close: Some(o.close_on_trigger && (hyro || tpsl_mode == Some("Full") || amount == 0.0)),
        client_order_id: present(&o.order_link_id).map(str::to_owned),
        time_in_force: time_in_force(present(&o.time_in_force)),
        last_update: now,
        trigger_type,
        take_profit: None,
        stop_loss: None,
        extra,
    };
    let mut orders = Vec::with_capacity(3);
    for (suffix, kind, level, by) in [
        (
            "__stop_loss",
            OrderType::StopLoss,
            &o.stop_loss,
            &o.sl_trigger_by,
        ),
        (
            "__take_profit",
            OrderType::TakeProfit,
            &o.take_profit,
            &o.tp_trigger_by,
        ),
    ] {
        let level = float_of(level);
        if level > 0.0 {
            orders.push(Order {
                id: format!("{id}{suffix}"),
                parent_id: Some(id.clone()),
                kind,
                side: side.opposite(),
                price: level,
                filled: 0.0,
                remaining: if inverse {
                    inverse_remaining(remaining, level)
                } else {
                    amount
                },
                client_order_id: None,
                trigger_type: trigger(present(by)),
                extra: (inverse || leg_scope.is_some()).then(|| OrderExtra {
                    stop_scope: leg_scope,
                    remaining_native: inverse.then_some(remaining),
                    remaining_notional: inverse.then_some(remaining),
                    ..OrderExtra::default()
                }),
                ..parent.clone()
            });
        }
    }
    orders.insert(0, parent);
    Some(Mapped {
        orders,
        position_bound,
        created: present(&o.created_time).and_then(|time| time.parse().ok()),
        trailing_profit: wire_type == "TrailingProfit",
        unpriced_tpsl,
        price_typed,
        terminal,
        fill_cursor: Cursor::seed(filled, finite(float_of(&o.cum_exec_value))).ok(),
    })
}

/// A protective row without a side closes its position: the hedge leg says
/// which, or else the symbol's single open position.
fn protective_side(o: &OrderRow<'_>, store: &Store) -> Option<OrderSide> {
    match o.position_idx {
        Some(1) => return Some(OrderSide::Sell),
        Some(2) => return Some(OrderSide::Buy),
        _ => {}
    }
    let mut open = store
        .positions()
        .iter()
        .filter(|p| p.symbol == o.symbol && p.contracts.abs() > 0.0);
    let only = open.next()?;
    if open.next().is_some() {
        return None;
    }
    Some(match only.side {
        PositionSide::Long => OrderSide::Sell,
        PositionSide::Short => OrderSide::Buy,
    })
}

pub fn map_position(
    p: &PositionRow<'_>,
    store: &Store,
    margin_type: MarginType,
    now: f64,
    ticker_stale: bool,
) -> MappedPosition {
    let entry_price = present(&p.avg_price)
        .or(present(&p.entry_price))
        .map_or(0.0, float);
    let native = or_zero(&p.size);
    let inverse = is_inverse_symbol(&p.symbol);
    let option = Category::for_symbol(&p.symbol) == Category::Option;
    let ticker = store.ticker(&p.symbol);
    let priced = |mark: &f64| mark.is_finite() && *mark > 0.0;
    let stored_mark = ticker.map(|ticker| ticker.mark).filter(priced);
    let mut valued_at = present(&p.mark_price).map(float).filter(priced);
    let mark = if ticker_stale {
        valued_at.or(stored_mark)
    } else {
        stored_mark.or(valued_at)
    };
    let reference = mark
        .or_else(|| {
            ticker
                .map(|ticker| ticker.last)
                .filter(|last| last.is_finite() && *last > 0.0)
        })
        .unwrap_or(entry_price);
    let contracts = if inverse && reference > 0.0 {
        num::round_half_up(native / reference * 1e8) / 1e8
    } else {
        native
    };
    let side = match p.position_idx {
        Some(1) => PositionSide::Long,
        Some(2) => PositionSide::Short,
        _ if p.side.as_deref() == Some("Sell") => PositionSide::Short,
        _ => PositionSide::Long,
    };
    let mode = p.position_idx.map(|idx| {
        if idx == 0 {
            PositionMode::Oneway
        } else {
            PositionMode::Hedged
        }
    });
    let mut unrealized = or_zero(&p.unrealised_pnl);
    let mut marked_on_arrival = false;
    // USDC contracts report PnL settled differently; TS values them at mark.
    if !option
        && valued_at.is_some()
        && !p.symbol.ends_with("USDT")
        && store.market(&p.symbol).is_some_and(|m| m.quote == "USDC")
        && stored_mark.is_some()
        && let Some(mark) = mark
    {
        let direction = if side == PositionSide::Long {
            1.0
        } else {
            -1.0
        };
        unrealized = direction * (mark * contracts - entry_price * contracts);
        valued_at = Some(mark);
        marked_on_arrival = true;
    }
    let margin = or_zero(&p.position_im);
    let updated = or_zero(&p.updated_time);
    let mut score = 0;
    if contracts != 0.0 {
        score += 1000;
    }
    if updated > 0.0 {
        score += 100;
    }
    if p.seq.is_some_and(|seq| seq >= 0) {
        score += 50;
    }
    if present(&p.position_status).is_some() {
        score += 20;
    }
    if present(&p.avg_price).is_some() {
        score += 5;
    }
    MappedPosition {
        greeks: option
            .then(|| {
                crate::options::greeks(
                    [&p.delta, &p.gamma, &p.vega, &p.theta],
                    safe_cex_engine::model::GreekConvention::Unmeasured,
                    crate::options::POSITION_UNITS,
                )
            })
            .flatten(),
        position: Position {
            id: position_id(&p.symbol, side, mode),
            symbol: p.symbol.to_string(),
            side,
            entry_price,
            notional: if inverse {
                native
            } else {
                or_zero(&p.position_value)
            },
            leverage: if option { 1.0 } else { float_of(&p.leverage) },
            margin_type: Some(margin_type),
            position_mode: mode,
            unrealized_pnl: unrealized,
            realized_pnl: Some(or_zero(&p.cur_realised_pnl)),
            contracts,
            liquidation_price: if option { 0.0 } else { or_zero(&p.liq_price) },
            margin_size: (margin > 0.0).then_some(margin),
            last_update: Some(now),
        },
        mark: valued_at,
        marked_on_arrival,
        score,
        updated,
    }
}

/// TS `formatBalance`: amount is equity (else wallet balance), notional its USD value.
fn coin_balances(account: &WalletAccount<'_>) -> Vec<CoinBalance> {
    account
        .coin
        .iter()
        .filter_map(|coin| {
            let base = present(&coin.coin)?;
            let amount =
                finite(float_of(&coin.equity)).or(finite(float_of(&coin.wallet_balance)))?;
            Some(CoinBalance {
                base: base.to_owned(),
                amount,
                notional: finite(float_of(&coin.usd_value)).unwrap_or(amount),
            })
        })
        .collect()
}

impl Wallet {
    fn from_wire(account: &WalletAccount<'_>) -> Self {
        let mut used = None::<f64>;
        let mut available = None::<f64>;
        for coin in &account.coin {
            for value in [&coin.total_position_im, &coin.total_order_im] {
                if let Some(value) = finite(float_of(value)) {
                    used = Some(used.unwrap_or(0.0) + value);
                }
            }
            let value = finite(float_of(&coin.usd_value))
                .or(finite(float_of(&coin.wallet_balance)))
                .or(finite(float_of(&coin.equity)));
            if let Some(value) = value {
                let held = [
                    &coin.total_position_im,
                    &coin.total_order_im,
                    &coin.locked,
                    &coin.bonus,
                ]
                .into_iter()
                .filter_map(|v| finite(float_of(v)))
                .sum::<f64>();
                available = Some(available.unwrap_or(0.0) + (value - held).max(0.0));
            }
        }
        Self {
            equity: finite(float_of(&account.total_equity)),
            wallet_balance: finite(float_of(&account.total_wallet_balance)),
            margin_balance: finite(float_of(&account.total_margin_balance)),
            available: finite(float_of(&account.total_available_balance)),
            initial_margin: finite(float_of(&account.total_initial_margin)),
            maintenance_margin: finite(float_of(&account.total_maintenance_margin)),
            used_from_coins: used,
            available_from_coins: available,
        }
    }

    /// The account balance against `upnl`, the open positions' unrealized
    /// PnL. Demo accounts can leave the aggregate margin fields blank; the
    /// coin rows stand in for them.
    /// `base` is the open positions' PnL as this wallet saw it, so `total` never
    /// subtracts a later figure; `moved` is what marks have moved them since.
    fn balance(&self, upnl: f64, base: Option<f64>, moved: f64) -> Balance {
        let used_top = (self.initial_margin.is_some() || self.maintenance_margin.is_some())
            .then(|| self.maintenance_margin.unwrap_or(0.0) + self.initial_margin.unwrap_or(0.0));
        // The unified margin balance carries unrealized PnL one for one, so the
        // aggregate free figures follow the marks; coin and classic figures do not.
        let available_top = self.margin_balance.map(|margin| match self.initial_margin {
            Some(initial) => (margin + moved - initial).max(0.0),
            None => (margin + moved).max(0.0),
        });
        Balance {
            total: subtract(
                self.equity.or(self.wallet_balance).unwrap_or(0.0),
                base.unwrap_or(upnl),
            ),
            upnl,
            used: used_top.or(self.used_from_coins).unwrap_or(0.0),
            free: self
                .available
                .map(|available| (available + moved).max(0.0))
                .or(available_top)
                .or(self.available_from_coins)
                .or(self.wallet_balance)
                .or(self.equity)
                .unwrap_or(0.0),
        }
    }
}

fn inverse_remaining(native: f64, price: f64) -> f64 {
    if price > 0.0 {
        num::round_half_up(native / price * 1e8) / 1e8
    } else {
        native
    }
}

/// Open positions' unrealized PnL at the current mark: Bybit pushes neither wallet
/// nor position frames on mark moves. A linear row moves from the mark it was
/// valued at to a ticker mark seen since; inverse, option and unanchored rows keep
/// the venue's figure.
fn open_upnl(store: &Store, valued_at: &HashMap<String, (f64, f64)>) -> f64 {
    store
        .positions()
        .iter()
        .map(|p| position_upnl(store, p, valued_at))
        .sum()
}

fn position_upnl(store: &Store, p: &Position, valued_at: &HashMap<String, (f64, f64)>) -> f64 {
    if is_inverse_symbol(&p.symbol) {
        if p.contracts > 0.0 {
            p.unrealized_pnl * p.notional / p.contracts
        } else {
            p.unrealized_pnl
        }
    } else if let Some(&(anchor, _)) = valued_at.get(&p.id)
        && let Some(mark) = latest_mark(store, p, valued_at)
    {
        p.unrealized_pnl + direction(p) * (mark - anchor) * p.contracts
    } else {
        p.unrealized_pnl
    }
}

fn direction(p: &Position) -> f64 {
    if p.side == PositionSide::Long {
        1.0
    } else {
        -1.0
    }
}

/// The newer of an open linear row's own valuation mark and a ticker mark observed
/// strictly after it (hosts can share a millisecond); `None` for other rows.
fn latest_mark(
    store: &Store,
    p: &Position,
    valued_at: &HashMap<String, (f64, f64)>,
) -> Option<f64> {
    if p.contracts <= 0.0
        || is_inverse_symbol(&p.symbol)
        || Category::for_symbol(&p.symbol) == Category::Option
    {
        return None;
    }
    let &(anchor, at) = valued_at.get(&p.id)?;
    let ticker = store
        .ticker(&p.symbol)
        .map(|ticker| ticker.mark)
        .filter(|mark| mark.is_finite() && *mark > 0.0)
        .zip(store.reference_seen_at(&p.symbol, StopTriggerType::MarkPrice));
    match ticker {
        Some((mark, seen)) if seen > at => Some(mark),
        _ => Some(anchor),
    }
}

impl BybitLinear {
    fn remember_hyro_fill_cursor(&mut self, id: &str) {
        self.account.recent_fill_cursors.retain(|known| known != id);
        self.account.recent_fill_cursors.push_back(id.to_owned());
        while self.account.recent_fill_cursors.len() > 500 {
            self.account.recent_fill_cursors.pop_front();
        }
    }

    fn retain_hyro_fill_cursors(&mut self, active: &HashSet<&str>) {
        self.account.fill_cursors.retain(|id, _| {
            active.contains(id.as_str()) || self.account.recent_fill_cursors.contains(id)
        });
        self.account
            .terminal_fills
            .retain(|id| self.account.fill_cursors.contains_key(id));
    }

    fn store_hyro_fill_cursor(&mut self, cx: &Cx<'_, Pending>, id: &str, cursor: Cursor) {
        self.account.fill_cursors.insert(id.to_owned(), cursor);
        self.remember_hyro_fill_cursor(id);
        let active = cx
            .store
            .orders()
            .iter()
            .filter(|order| order.status == OrderStatus::Open)
            .map(|order| order.id.as_str())
            .collect();
        self.retain_hyro_fill_cursors(&active);
    }

    fn on_hyro_fill(&mut self, cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>) -> bool {
        let quantity = or_zero(&row.cum_exec_qty);
        let previous = self
            .account
            .fill_cursors
            .get(row.order_id.as_ref())
            .copied()
            .unwrap_or_default();
        if quantity < previous.quantity()
            || (quantity == previous.quantity()
                && self
                    .account
                    .terminal_fills
                    .iter()
                    .any(|id| id == row.order_id.as_ref())
                && order_status(&row.order_status) == Some(OrderStatus::Open))
        {
            return false;
        }
        if matches!(
            row.order_status.as_ref(),
            "Filled" | "Cancelled" | "Deactivated" | "PartiallyFilledCanceled"
        ) {
            self.account.terminal_fills.retain(|id| id != &row.order_id);
            self.account
                .terminal_fills
                .push_back(row.order_id.to_string());
            while self.account.terminal_fills.len() > 500 {
                self.account.terminal_fills.pop_front();
            }
        }
        let report = Report::Cumulative {
            quantity,
            price: CumulativePrice::Value {
                cumulative: finite(float_of(&row.cum_exec_value)),
                fallback: None,
            },
        };
        // Only a price taken from the average is held to the order's limit: one the values
        // state is exact, also when the limit was changed since.
        let limit = (present(&row.order_type) == Some("Limit")).then(|| or_zero(&row.price));
        let (average, mut limit) = (
            finite(float_of(&row.avg_price)),
            limit.filter(|price| *price > 0.0),
        );
        let prepared = match previous.prepare_unpriced(report, Arithmetic::DecimalRounded) {
            Ok(Some(prepared)) => {
                limit = limit.filter(|_| prepared.price() == 0.0);
                previous.with_average(prepared, Some(quantity), average)
            }
            Ok(None) => {
                // Nothing new filled, but this report may state the value an earlier one left out.
                let stated = Cursor::seed(quantity, finite(float_of(&row.cum_exec_value)));
                let cursor = stated.ok().and_then(|stated| previous.enrich_quote(stated));
                self.store_hyro_fill_cursor(cx, &row.order_id, cursor.unwrap_or(previous));
                return true;
            }
            Err(Rejection::ValueRegressed) => {
                self.fail_hyro(cx, "private fill value regressed while quantity increased");
                return false;
            }
            Err(Rejection::QuantityRegressed) => return false,
            // A valid observation can update native order/protocol state while its
            // execution stays eligible for a corrected report.
            Err(_) => return true,
        };
        let Some(side) = order_side(row.side.as_deref()) else {
            return true;
        };
        // A cumulative order-row delta has no native execution identity.
        let fill = Fill {
            id: None,
            order_id: row.order_id.to_string(),
            symbol: row.symbol.to_string(),
            side,
            price: prepared.price(),
            amount: prepared.amount(),
        };
        cx.fill(cx.within_limit(fill, limit));
        self.store_hyro_fill_cursor(cx, &row.order_id, prepared.next());
        true
    }

    pub(crate) fn note_hyro_write(&mut self) {
        if self.variant.is_hyro() {
            self.account.revision += 1;
        }
    }

    pub(crate) fn schedule_partial_stop_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.variant == crate::Variant::Inverse {
            return;
        }
        if let Some(timer) = self.account.partial_stop_refresh.take() {
            cx.clear_timer(timer);
        }
        self.account.partial_stop_refresh = Some(cx.set_timer(250.0));
    }

    /// The order censuses an amend ack asks for. Its row moves only through a census
    /// or a frame, so the first waits out the replica lag a write can leave, and a
    /// confirming one at 2 s catches a replica that lagged past it (frames never remove
    /// a cleared leg). A burst of acks shares both: two reads (TEAL-226).
    pub(crate) fn schedule_amend_census(&mut self, cx: &mut Cx<'_, Pending>) {
        for timer in [
            self.account.amend_census.take(),
            self.account.amend_confirm.take(),
        ]
        .into_iter()
        .flatten()
        {
            cx.clear_timer(timer);
        }
        self.account.amend_census = Some(cx.set_timer(250.0));
        self.account.amend_confirm = Some(cx.set_timer(2_000.0));
    }

    /// A fresh order read after the venue changed orders no row of ours names.
    pub(crate) fn refresh_order_source(&mut self, cx: &mut Cx<'_, Pending>) {
        // The data source owns the rows: a read made here would be undone by its next frame.
        if cx.frame_fed() {
            cx.ask_source_orders("A Bybit write needs a fresh source orders read");
            return;
        }
        if self.variant.is_hyro() {
            if self.account.authed && self.account.handshake.is_none() {
                if self.account.snapshot.is_some() {
                    self.account.revision = self.account.revision.wrapping_add(1);
                } else {
                    self.start_hyro_snapshot(cx);
                }
            }
        } else {
            self.account.orders_follow_up |= self.account.orders.is_some();
            self.fetch_orders(cx);
        }
    }

    /// Answer an outside refresh ask with a snapshot started after it: a running one
    /// predates the ask, so one successor follows it. Asks waiting together share it.
    pub(crate) fn refresh_hyro_snapshot(&mut self, cx: &mut Cx<'_, Pending>) {
        // Before the subscribe ack, its own snapshot follows and answers.
        if !self.account.authed || self.account.handshake.is_some() {
            return;
        }
        self.account.hyro_refresh_owed = true;
        self.start_owed_hyro_snapshot(cx);
    }

    fn start_owed_hyro_snapshot(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.hyro_refresh_owed
            || self.account.snapshot.is_some()
            || self.account.hyro_refresh_timer.is_some()
        {
            return;
        }
        let wait = self
            .account
            .snapshot_started_at
            .map_or(0.0, |at| at + HYRO_REFRESH_SPACING_MS - cx.now);
        if wait > 0.0 {
            self.account.hyro_refresh_timer = Some(cx.set_timer(wait));
        } else {
            self.start_hyro_snapshot(cx);
        }
    }

    fn clear_hyro_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.hyro_refresh_owed = false;
        if let Some(timer) = self.account.hyro_refresh_timer.take() {
            cx.clear_timer(timer);
        }
    }

    pub(crate) fn note_order_terminal(&mut self, ids: &[String]) {
        // Terminal rows can be removed, or share the snapshot issue timestamp.
        self.account.revision = self.account.revision.wrapping_add(1);
        for id in ids {
            self.remember_terminal_order(id);
        }
    }

    fn remember_terminal_order(&mut self, id: &str) {
        if !(self.variant == crate::Variant::Demo || self.variant.is_hyro() || self.brazil_site) {
            return;
        }
        self.cache_terminal_order(id);
    }

    pub(crate) fn note_partial_stop_canceled(&mut self, id: &str) {
        self.account.revision = self.account.revision.wrapping_add(1);
        // The replacement refresh can read a replica still serving the canceled leg.
        self.cache_terminal_order(id);
    }

    fn cache_terminal_order(&mut self, id: &str) {
        if !self.account.terminal_orders.insert(id.to_owned()) {
            return;
        }
        self.account.recent_terminal_orders.push_back(id.to_owned());
        while self.account.recent_terminal_orders.len() > TERMINAL_ORDER_CACHE_LIMIT {
            if let Some(old) = self.account.recent_terminal_orders.pop_front() {
                self.account.terminal_orders.remove(&old);
            }
        }
    }

    fn stale_terminal_snapshot(&mut self, mapped: &Mapped) -> bool {
        let parent = &mapped.orders[0];
        if mapped.terminal {
            self.remember_terminal_order(&parent.id);
            false
        } else {
            parent.status == OrderStatus::Open && self.account.terminal_orders.contains(&parent.id)
        }
    }

    pub(crate) fn private_ready(&self) -> bool {
        !self.variant.is_hyro() || self.account.ready
    }

    fn trades_row(&self, category: &Option<Str<'_>>, symbol: &str) -> bool {
        if let Some(category) = present(category) {
            return category == self.paths.category
                && (!self.variant.is_hyro() || symbol.ends_with("USDT"));
        }
        if self.variant.is_spot() {
            return false;
        }
        if self.category == Category::Option {
            return Category::for_symbol(symbol) == Category::Option;
        }
        if self.category == Category::Inverse {
            return is_inverse_symbol(symbol);
        }
        is_linear(category, symbol) && (!self.variant.is_hyro() || symbol.ends_with("USDT"))
    }

    fn unlisted_spot_order(&self, category: Option<&str>, symbol: &str) -> bool {
        self.variant.is_spot()
            && category == Some(Category::Spot.as_str())
            && !symbol.is_empty()
            && symbol
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            && Category::for_symbol(symbol) == Category::Linear
            && !self.owns_orders_symbol(symbol)
    }

    /// A REST row answers the category requested: spot rows carry it only at the top level.
    fn read_row_trades(&self, category: &Option<Str<'_>>, symbol: &str) -> bool {
        self.trades_row(category, symbol) || self.variant.is_spot() && present(category).is_none()
    }

    fn map_account_position(
        &self,
        row: &PositionRow<'_>,
        store: &Store,
        now: f64,
    ) -> MappedPosition {
        let mut mapped = map_position(
            row,
            store,
            self.margin_type(),
            now,
            self.ticker_stale(store, &row.symbol, now),
        );
        if self.variant.is_hyro() {
            mapped.position.id = row.symbol.to_string();
            mapped.position.position_mode = Some(PositionMode::Oneway);
            if mapped.position.contracts == 0.0
                && (!mapped.position.leverage.is_finite() || mapped.position.leverage <= 0.0)
            {
                // Legacy Hyro carries leverage across flat rows. REST drops flat
                // positions, so the committed setting retains that same value.
                mapped.position.leverage = store
                    .positions()
                    .iter()
                    .find(|position| position.symbol == row.symbol.as_ref())
                    .map(|position| position.leverage)
                    .filter(|leverage| leverage.is_finite() && *leverage > 0.0)
                    .or_else(|| {
                        store
                            .setting(&row.symbol)
                            .map(|setting| setting.leverage)
                            .filter(|leverage| leverage.is_finite() && *leverage > 0.0)
                    })
                    .unwrap_or(1.0);
            }
        }
        mapped
    }

    pub(crate) fn on_private_closed(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(timer) = self.account.partial_stop_refresh.take() {
            cx.clear_timer(timer);
        }
        self.account.authed = false;
        self.account.topics_live = false;
        if !self.variant.is_hyro() {
            self.account.session_version += 1;
            self.account.orders_generation += 1;
            self.account.positions_generation += 1;
            self.drop_account_reads(cx);
            self.account.orders_follow_up = false;
            self.account.positions_follow_up = false;
            self.account.mark_orders_stale();
            self.account.wallet_in_flight = false;
            self.account.wallet_follow_up = false;
            // The dropped read owed a command; REST does not need the socket.
            if self.fresh_positions.owed(category_code(self.category)) {
                self.fetch_positions(cx);
            }
            return;
        }
        self.account.session_version += 1;
        self.account.ready = false;
        self.account.handshake = None;
        self.account.snapshot = None;
        self.clear_hyro_refresh(cx);
        self.drop_account_reads(cx);
        self.account.wallet_in_flight = false;
        if let Some(timer) = self.account.tick_timer.take() {
            cx.clear_timer(timer);
        }
        self.account.orders_generation += 1;
        self.account.positions_generation += 1;
        if let Some(timer) = self.account.handshake_timer.take() {
            cx.clear_timer(timer);
        }
    }

    /// A periodic read that failed in transport keeps the healthy stream and the
    /// last good state; the next tick retries. Bad content still reconnects.
    fn hyro_read_failed(&mut self, cx: &mut Cx<'_, Pending>, message: &str) {
        // A snapshot is atomic: any failed leg fails the commands it would answer.
        let error = self
            .account
            .read_error
            .take()
            .unwrap_or_else(|| VenueError::new(format!("HyroTrader {message}")));
        let key = category_code(self.category);
        self.fresh_positions.failed(cx, key, u32::MAX, &error);
        let disposition = hyro_failure(
            self.account.ready,
            std::mem::take(&mut self.account.hyro_transient),
            self.account.hyro_local_refusal,
            self.account.hyro_transient_streak,
        );
        if let HyroFailure::Retry { counts } = disposition {
            if counts {
                self.account.hyro_transient_streak += 1;
            }
            cx.notice(
                Level::Warn,
                code::REQUEST_FAILED,
                format!("HyroTrader {message}; retrying"),
            );
            // Orphan this snapshot's other reads so they cannot fill the next one.
            self.account.snapshot = None;
            self.account.snapshot_guard = Default::default();
            self.drop_account_reads(cx);
            self.account.orders_generation += 1;
            self.account.positions_generation += 1;
            self.account.wallet_in_flight = false;
            self.account.wallet_epoch = self.account.wallet_epoch.wrapping_add(1);
            // An ask this failed snapshot kept waiting still gets its own.
            self.start_owed_hyro_snapshot(cx);
            return;
        }
        self.fail_hyro(cx, message);
    }

    /// A read the engine refused before any I/O (admission or queue).
    pub(crate) fn note_local_read_refusal(&mut self) {
        if self.variant.is_hyro() {
            self.account.hyro_local_refusal = true;
        }
    }

    fn fail_hyro(&mut self, cx: &mut Cx<'_, Pending>, message: &str) {
        self.fail_hyro_error(
            cx,
            code::STREAM_UNAVAILABLE,
            VenueError::new(format!("HyroTrader {message}")),
        );
    }

    fn fail_hyro_error(&mut self, cx: &mut Cx<'_, Pending>, code: &'static str, error: VenueError) {
        self.account.hyro_transient = false;
        self.account.hyro_transient_streak = 0;
        if error.kind.is_some() {
            cx.notice_error(Level::Error, code, &error);
        } else {
            cx.notice(Level::Error, code, error.message);
        }
        if let Some(feed) = self.private.feed {
            cx.retire_socket(
                feed,
                safe_cex_engine::socket_lifecycle::RetireReason::Authentication,
            );
        }
    }

    fn on_hyro_op(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        let Ok(frame) = serde_json::from_str::<OpFrame>(text) else {
            return;
        };
        let Some(expected) = self.account.handshake else {
            return;
        };
        let id = format!("hyro-{}-{expected}", self.account.session_version);
        if frame.op.as_deref() != Some(expected) || frame.req_id.as_deref() != Some(&id) {
            return;
        }
        if let Some(timer) = self.account.handshake_timer.take() {
            cx.clear_timer(timer);
        }
        if frame.success != Some(true) {
            // An explicit key denial is HyroTrader refusing the user's key (or its
            // disabled challenge, TEALSTREET-NEXT-EC3): the account's auth failure, as
            // REST 10003 already is. Credentials are kept; Hyro may re-enable them.
            if expected == "auth" && frame.success == Some(false) && hyro_key_refused(&frame, text)
            {
                self.fail_hyro_error(
                    cx,
                    code::AUTH_REJECTED,
                    match frame.venue_code() {
                        Some(code) => VenueError::new(HYRO_KEY_REJECTED).venue_code(code),
                        None => VenueError::new(HYRO_KEY_REJECTED),
                    }
                    .kind(ErrorKind::AuthInvalid),
                );
            } else {
                self.fail_hyro(cx, "private handshake rejected");
            }
            return;
        }
        if expected == "auth" {
            self.account.authed = true;
            self.account.handshake = Some("subscribe");
            self.account.handshake_timer = Some(cx.set_timer(10_000.0));
            if let Some(socket) = self.private.socket {
                cx.send(socket, ControlFrame::subscription(format!(r#"{{"op":"subscribe","req_id":"hyro-{}-subscribe","args":["order","position"]}}"#, self.account.session_version)));
            }
        } else {
            self.account.handshake = None;
            self.account.snapshot_guard = Default::default();
            self.start_hyro_snapshot(cx);
            self.account.tick_timer = Some(cx.set_poll_timer(RECONCILE_INTERVAL_MS));
        }
    }

    /// Reconcile an uncertain Hyro write with a fresh atomic snapshot; reads
    /// already out predate the write, so they are abandoned, not joined.
    pub(crate) fn reconcile_hyro_snapshot(&mut self, cx: &mut Cx<'_, Pending>) {
        // Before the subscribe ack, its own snapshot follows and reconciles.
        if !self.account.authed || self.account.handshake.is_some() {
            return;
        }
        self.drop_account_reads(cx);
        self.account.wallet_in_flight = false;
        self.account.wallet_epoch = self.account.wallet_epoch.wrapping_add(1);
        self.start_hyro_snapshot(cx);
    }

    fn start_hyro_snapshot(&mut self, cx: &mut Cx<'_, Pending>) {
        self.clear_hyro_refresh(cx);
        self.account.snapshot_started_at = Some(cx.now);
        self.account.hyro_local_refusal = false;
        self.account.snapshot = Some(HyroSnapshot {
            revision: self.account.revision,
            generation: 0,
            unlisted: Vec::new(),
            orders: None,
            positions: None,
            wallet: None,
            coins: Vec::new(),
        });
        self.fetch_orders(cx);
        self.fetch_positions(cx);
        if let Some(snapshot) = &mut self.account.snapshot {
            snapshot.generation = self.account.positions_generation;
        }
        self.fetch_wallet(cx);
    }

    fn finish_hyro_snapshot(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(snapshot) = &self.account.snapshot else {
            return;
        };
        if snapshot.orders.is_none() || snapshot.positions.is_none() || snapshot.wallet.is_none() {
            return;
        }
        let snapshot = self.account.snapshot.take().expect("checked above");
        let moved = snapshot.revision != self.account.revision;
        if !self
            .account
            .snapshot_guard
            .admit(!moved, HYRO_OVERTAKEN_READS)
        {
            if self.account.ready {
                // Hyro streams no wallet, so order/position frames cannot make it stale.
                self.account.wallet = snapshot.wallet;
                self.account.coins = Some(snapshot.coins);
                self.account.hyro_transient_streak = 0;
                self.commit_balance(cx);
            }
            self.start_hyro_snapshot(cx);
            return;
        }
        // Steady frames must not turn reconciliation into a reconnect loop: the guard
        // admits the third overtaken read; the next tick (not an immediate re-read,
        // which steady frames would turn into continuous polling) corrects it.
        if moved {
            cx.notice(Level::Warn, code::REQUEST_FAILED,
                "HyroTrader private stream kept moving during reconciliation; using the latest snapshot",
            );
        }
        let mut orders = Vec::new();
        self.account.position_bound.clear();
        self.account.trailing_profit.clear();
        for mapped in snapshot.orders.expect("checked above") {
            if self.stale_terminal_snapshot(&mapped) {
                continue;
            }
            let id = mapped.orders[0].id.clone();
            // Recovery establishes the baseline. Healthy polls cannot consume
            // executions whose order events have not arrived yet.
            if !self.account.ready {
                let previous = self.account.fill_cursors.entry(id.clone()).or_default();
                // Admission rejects an invalid recovery seed before this commit.
                if let Some(seed) = mapped.fill_cursor {
                    *previous = previous.merge_seed(seed);
                }
                if mapped.orders[0].status != OrderStatus::Open {
                    self.account.terminal_fills.retain(|known| known != &id);
                    self.account.terminal_fills.push_back(id.clone());
                    while self.account.terminal_fills.len() > 500 {
                        self.account.terminal_fills.pop_front();
                    }
                }
            }
            self.remember_hyro_fill_cursor(&id);
            if mapped.position_bound {
                self.account
                    .position_bound
                    .insert(mapped.orders[0].id.clone());
            }
            if mapped.trailing_profit {
                self.account
                    .trailing_profit
                    .insert(mapped.orders[0].id.clone());
            }
            orders.extend(mapped.orders);
        }
        let active: HashSet<_> = orders
            .iter()
            .filter(|order| order.status == OrderStatus::Open)
            .map(|order| order.id.as_str())
            .collect();
        self.retain_hyro_fill_cursors(&active);
        let positions = best_positions(snapshot.positions.expect("checked above"));
        let settings: Vec<_> = positions
            .iter()
            .filter_map(|row| {
                Some((
                    cx.store.market_index(&row.position.symbol)?,
                    MarketSetting {
                        leverage: row.position.leverage,
                        margin_type: Some(MarginType::Cross),
                        ..Default::default()
                    },
                ))
            })
            .collect();
        cx.store.set_settings(settings);
        cx.store.set_orders(orders);
        cx.store.set_positions(
            positions
                .into_iter()
                .map(|row| row.position)
                .filter(|position| position.contracts != 0.0 || position.notional != 0.0)
                .collect(),
        );
        // An overtaken snapshot may still publish rows, but never proves absence.
        cx.store
            .reconcile_positions_except(!moved, &snapshot.unlisted);
        cx.store.set_hedged(false);
        self.account.wallet = snapshot.wallet;
        self.account.coins = Some(snapshot.coins);
        self.account.hyro_transient_streak = 0;
        self.commit_balance(cx);
        self.account.orders_snapshot_version += 1;
        self.account.ready = true;
        // A complete committed snapshot is the fresh order read for the fence.
        cx.orders_reconciled(None);
        let key = category_code(self.category);
        self.fresh_positions
            .committed(cx, key, snapshot.generation, &snapshot.unlisted);
        self.start_owed_hyro_snapshot(cx);
    }

    fn settle_coins(&self) -> &'static [&'static str] {
        if self.variant.is_spot() || matches!(self.category, Category::Inverse | Category::Option) {
            &[""]
        } else if self.account.classic || self.variant.is_hyro() {
            &["USDT"]
        } else {
            &["USDT", "USDC"]
        }
    }

    pub(crate) fn margin_type(&self) -> MarginType {
        self.account.margin_type.unwrap_or(MarginType::Cross)
    }

    pub(crate) fn request_account_info(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.variant.is_hyro() {
            self.account.margin_type = Some(MarginType::Cross);
            self.startup.account_info = true;
            return;
        }
        // A read after a failed one leaves it Unread, so nothing starts to wait on it again.
        if self.startup.account_read == AccountRead::Settled {
            self.set_account_read(AccountRead::Reading);
        }
        self.send_read(
            cx,
            Rest::get("/v5/account/info", Query::new()).signed(),
            Then::Account(Request::AccountInfo),
        );
    }

    fn set_account_read(&mut self, read: AccountRead) {
        self.startup.account_read = read;
        for state in &mut self.products {
            state.startup.account_read = read;
        }
    }

    pub(crate) fn try_start_account(&mut self, cx: &mut Cx<'_, Pending>) {
        // A key the venue refused is never used for the private feed or account reads.
        if self.credentials_rejected
            || !self.catalog_ready
            || !self.startup.account_info
            || std::mem::replace(&mut self.account.started, true)
        {
            return;
        }
        if self.category == self.primary_category {
            self.open_feed(cx, Channel::Private);
        }
        if self.variant.is_hyro() {
            return;
        }
        if self.category == self.primary_category {
            self.private_startup_timer = Some(cx.set_timer(PRIVATE_STARTUP_TIMEOUT_MS));
        }
        self.fetch_orders(cx);
        self.fetch_positions(cx);
        self.fetch_wallet(cx);
        self.account.last_account_read_at = cx.now;
        self.account.tick_timer = Some(cx.set_poll_timer(RECONCILE_INTERVAL_MS));
    }

    fn page_query(&self, coin: &str, limit: u32, cursor: &str) -> Query {
        let query = Query::new().str("category", self.paths.category);
        let query = if coin.is_empty() {
            query
        } else {
            query.str("settleCoin", coin)
        };
        query.num("limit", f64::from(limit)).str("cursor", cursor)
    }

    fn request_orders_page(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        generation: u32,
        coin: &'static str,
        cursor: String,
    ) {
        let query = self.page_query(coin, ORDERS_PAGE_LIMIT, &cursor);
        let request = Request::Orders {
            generation,
            coin,
            cursor,
            rows: Vec::new(),
            unsupported: Vec::new(),
            invalid: false,
            rejected: RowAdmission::default(),
        };
        let rest = Rest::get("/v5/order/realtime", query).streamed().signed();
        self.send_page(cx, generation, rest, Then::Account(request));
    }

    fn request_positions_page(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        generation: u32,
        coin: &'static str,
        cursor: String,
    ) {
        let limit = if self.variant.is_hyro() {
            ORDERS_PAGE_LIMIT
        } else {
            POSITIONS_PAGE_LIMIT
        };
        let query = self.page_query(coin, limit, &cursor);
        let request = Request::Positions {
            generation,
            coin,
            cursor,
            rows: Vec::new(),
            invalid: false,
            rejected: RowAdmission::default(),
            unlisted: Vec::new(),
        };
        let rest = Rest::get("/v5/position/list", query).streamed().signed();
        self.send_page(cx, generation, rest, Then::Account(request));
    }

    /// A Background root for one paged read: its legs share one owner, so the
    /// engine counts the read only from its earliest released page.
    fn account_read_root(
        &self,
        cx: &mut Cx<'_, Pending>,
    ) -> Option<safe_cex_engine::request_context::Context> {
        let policy = self.read_policy(true, ACCOUNT_READ_WINDOW_MS)?;
        cx.http_context(safe_cex_engine::request_context::Scope::Background, policy)
            .ok()
    }

    /// One page as a leg of its join's root; a refused leg fails the page.
    fn send_page(&mut self, cx: &mut Cx<'_, Pending>, generation: u32, rest: Rest, then: Then) {
        let root = match &then {
            Then::Account(Request::Orders { .. }) => self
                .account
                .orders
                .as_ref()
                .filter(|join| join.generation == generation)
                .and_then(|join| join.root.clone()),
            _ => self
                .account
                .positions
                .as_ref()
                .filter(|join| join.generation == generation)
                .and_then(|join| join.root.clone()),
        };
        let leg = root
            .zip(self.read_policy(true, crate::policy::read_policy().timeout_ms))
            .and_then(|(root, policy)| cx.http_leg_context(&root, policy).ok());
        match leg {
            Some(leg) => {
                let legs = match &then {
                    Then::Account(Request::Orders { .. }) => {
                        self.account.orders.as_mut().map(|join| &mut join.legs)
                    }
                    _ => self.account.positions.as_mut().map(|join| &mut join.legs),
                };
                if let Some(legs) = legs {
                    legs.push(leg.clone());
                }
                self.queue_read(cx, leg, rest, then)
            }
            None => {
                self.note_local_read_refusal();
                self.on_public_response(cx, then, Err("Bybit account read was not admitted"));
            }
        }
    }

    /// Drop the in-flight snapshots, releasing their read authority.
    fn drop_account_reads(&mut self, cx: &mut Cx<'_, Pending>) {
        self.positions_clean.clear();
        cx.store.invalidate_positions();
        if let Some(join) = self.account.orders.take() {
            Self::finish_read_root(cx, join.root, &join.legs);
        }
        if let Some(join) = self.account.positions.take() {
            Self::finish_read_root(cx, join.root, &join.legs);
        }
    }

    /// Finish a read's page legs, then its root. A leg already retired after
    /// its page was handled is refused harmlessly.
    fn finish_read_root(
        cx: &mut Cx<'_, Pending>,
        root: Option<safe_cex_engine::request_context::Context>,
        legs: &[safe_cex_engine::request_context::Context],
    ) {
        for leg in legs {
            let _ = cx.finish_http_context(leg);
        }
        if let Some(root) = root {
            let _ = cx.finish_http_context(&root);
        }
    }

    /// A source refresh joins an older census and owes one fresh successor;
    /// its epoch/cover still proves only its own cut. Native uncertain writes
    /// without a source ask keep abandoning their older read.
    pub(crate) fn reconcile_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.orders_refresh_pending() && self.account.orders.is_some() {
            self.account.orders_follow_up = true;
            return;
        }
        if let Some(old) = self.account.orders.take() {
            Self::finish_read_root(cx, old.root, &old.legs);
        }
        self.account.orders_follow_up = false;
        self.fetch_orders(cx);
    }

    pub(crate) fn fetch_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.orders.is_some() {
            return;
        }
        // An earlier read that was dropped leaves labels to correct on rows never stored.
        // One still to commit queues its own again.
        let store = &cx.store;
        self.account
            .unpriced_tpsl
            .retain(|id| store.order(id).is_some());
        self.account.orders_generation += 1;
        let generation = self.account.orders_generation;
        let coins = self.settle_coins();
        let root = self.account_read_root(cx);
        self.account.orders = Some(OrdersJoin {
            root,
            legs: Vec::new(),
            generation,
            revision: self.account.revision,
            issued_at: cx.now,
            pending: coins.len(),
            rows: Vec::new(),
            unsupported: Vec::new(),
            failed: false,
            rejected: RowAdmission::default(),
            cursors: HashSet::new(),
        });
        for coin in coins {
            self.request_orders_page(cx, generation, coin, String::new());
        }
    }

    pub(crate) fn fetch_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        // Frame-fed: positions arrive in the data source's frames, never read here.
        if cx.frame_fed() {
            return;
        }
        if self.variant.is_spot() {
            cx.store.set_no_positions();
            return;
        }
        if self.account.positions.is_some() {
            return;
        }
        self.account.positions_generation += 1;
        let generation = self.account.positions_generation;
        if !self.variant.is_hyro() {
            self.account.read_error = None;
        }
        let coins = self.settle_coins();
        let root = self.account_read_root(cx);
        self.account.positions = Some(PositionsJoin {
            root,
            legs: Vec::new(),
            generation,
            version: self.account.position_version,
            issued_at: cx.now,
            pending: coins.len(),
            rows: Vec::new(),
            failed: false,
            rejected: RowAdmission::default(),
            cursors: HashSet::new(),
            unlisted: Vec::new(),
        });
        for coin in coins {
            self.request_positions_page(cx, generation, coin, String::new());
        }
    }

    fn fetch_wallet(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.category != self.primary_category {
            return;
        }
        if std::mem::replace(&mut self.account.wallet_in_flight, true) {
            return;
        }
        let account_type = if self.account.classic {
            "CONTRACT"
        } else {
            "UNIFIED"
        };
        let query = Query::new().str("accountType", account_type);
        self.send_read(
            cx,
            Rest::get("/v5/account/wallet-balance", query).signed(),
            Then::Account(Request::Wallet {
                session: self.account.session_version,
                epoch: self.account.wallet_epoch,
            }),
        );
        self.wallet_read_sent_at = cx.now;
    }

    /// TS repairs Demo's dropped order frames for reduce-only limits by asking for
    /// that order's executions at 1s, 3s and just after the 8s placement grace.
    pub(crate) fn schedule_fill_repair(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        symbol: &str,
    ) {
        if self.variant != crate::Variant::Demo && !self.brazil_site {
            return;
        }
        for delay in [1_000.0, 3_000.0, FILL_REPAIR_GRACE_MS + 250.0] {
            let timer = cx.set_timer(delay);
            self.account
                .fill_repairs
                .insert(timer, (id.to_owned(), symbol.to_owned(), cx.now));
        }
    }

    fn request_fill_repair(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: String,
        symbol: String,
        placed_at: f64,
    ) {
        if cx.store.order(&id).is_none() {
            return;
        }
        self.request_fill_page(cx, id, symbol, placed_at, None, 0.0, 0);
    }

    #[allow(clippy::too_many_arguments)]
    fn request_fill_page(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: String,
        symbol: String,
        placed_at: f64,
        cursor: Option<String>,
        filled: f64,
        pages: u8,
    ) {
        let query = Query::new()
            .str("category", self.paths.category)
            .str("symbol", &symbol)
            .str("orderId", &id)
            .num("limit", 100.0)
            .opt_str("cursor", cursor.as_deref());
        self.send_read(
            cx,
            Rest::get("/v5/execution/list", query).signed(),
            Then::Account(Request::FillRepair {
                order_id: id,
                symbol,
                placed_at,
                session: self.account.session_version,
                cursor,
                filled,
                pages,
            }),
        );
    }

    /// Bybit returns a cursor even on a short page; walk it as TS does (20 pages).
    #[allow(clippy::too_many_arguments)]
    fn on_fill_repair(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: String,
        symbol: String,
        placed_at: f64,
        cursor: Option<String>,
        mut filled: f64,
        pages: u8,
        body: &str,
    ) {
        let Some(order) = cx.store.order(&id).cloned() else {
            return;
        };
        let page = serde_json::from_str::<Listed<ExecutionRow>>(body)
            .ok()
            .and_then(|l| l.result);
        let mut complete = false;
        if let Some(page) = page {
            filled += page
                .list
                .iter()
                .filter(|e| e.order_id.as_ref() == id)
                .map(|e| float_of(&e.exec_qty))
                .filter(|q| q.is_finite() && *q > 0.0)
                .sum::<f64>();
            let next = page.next_page_cursor.filter(|c| !c.is_empty());
            match next {
                Some(next) if !page.list.is_empty() && cursor.as_ref() != Some(&next) => {
                    if pages + 1 < 20 {
                        self.request_fill_page(
                            cx,
                            id,
                            symbol,
                            placed_at,
                            Some(next),
                            filled,
                            pages + 1,
                        );
                        return;
                    }
                }
                _ => complete = true,
            }
        }
        let target = order.amount.max(order.remaining + order.filled);
        // Only a complete, readable walk can prove a full fill.
        if complete && target > 0.0 && filled >= target - (target * 1e-8).max(1e-12) {
            self.remember_terminal_order(&id);
            let children = [format!("{id}__stop_loss"), format!("{id}__take_profit")];
            cx.store.remove_orders(&[&id, &children[0], &children[1]]);
            return;
        }
        if cx.now - placed_at >= FILL_REPAIR_GRACE_MS {
            self.account.orders_follow_up |= self.account.orders.is_some();
            self.fetch_orders(cx);
        }
    }

    pub(crate) fn on_account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if self.private_startup_timer == Some(timer) {
            self.private_startup_timer = None;
            let loaded = cx.store.loaded();
            let missing: Vec<_> = [
                ("balance", loaded.balance),
                ("orders", loaded.orders),
                ("positions", loaded.positions),
            ]
            .into_iter()
            .filter_map(|(name, ready)| (!ready).then_some(name))
            .collect();
            if !missing.is_empty() && !self.private_startup_failed && !self.credentials_rejected {
                self.private_startup_failed = true;
                let mut error = self.private_startup_error.take().unwrap_or_else(|| {
                    VenueError::new("No successful private account snapshot was received")
                });
                error.message = format!(
                    "Bybit private startup timed out waiting for {}. Last failure: {}",
                    missing.join_with(", "),
                    error.message
                );
                cx.startup_failed(error.kind(ErrorKind::Timeout));
            }
            return;
        }
        if let Some((id, symbol, placed_at)) = self.account.fill_repairs.remove(&timer) {
            self.request_fill_repair(cx, id, symbol, placed_at);
            return;
        }
        if self.account.partial_stop_refresh == Some(timer) {
            self.account.partial_stop_refresh = None;
            self.refresh_order_source(cx);
            return;
        }
        if self.account.amend_census == Some(timer) {
            self.account.amend_census = None;
            self.refresh_order_source(cx);
            return;
        }
        if self.account.amend_confirm == Some(timer) {
            self.account.amend_confirm = None;
            self.refresh_order_source(cx);
            return;
        }
        if self.account.hyro_refresh_timer == Some(timer) {
            self.account.hyro_refresh_timer = None;
            self.start_owed_hyro_snapshot(cx);
            return;
        }
        if self.account.handshake_timer == Some(timer) {
            self.account.handshake_timer = None;
            self.fail_hyro(cx, "private handshake acknowledgement timed out");
            return;
        }
        if self.expire_held_leverage(cx, timer) {
            return;
        }
        if self.account.info_retry_timer == Some(timer) {
            self.account.info_retry_timer = None;
            if !self.credentials_rejected {
                self.request_account_info(cx);
            }
            return;
        }
        if self.account.tick_timer != Some(timer) {
            return;
        }
        let now = cx.now;
        self.account.tick_timer = Some(cx.set_poll_timer(RECONCILE_INTERVAL_MS));
        if self.variant.is_hyro() {
            if self.account.authed
                && self.account.handshake.is_none()
                && self.account.snapshot.is_none()
            {
                self.start_hyro_snapshot(cx);
            }
            return;
        }
        if (self.account.orders_stale || !self.account.orders_refused.is_empty())
            && now - self.account.last_orders_retry_at >= ORDERS_RETRY_MS
        {
            self.account.last_orders_retry_at = now;
            self.fetch_orders(cx);
        }
        let reconcile = self.account_reads_due(now);
        // Position unrealized PnL is venue-reported and neither the position nor the
        // wallet topic pushes on mark moves, so an open position keeps both per-tick reads.
        if cx
            .store
            .positions()
            .iter()
            .any(|position| position.contracts > 0.0)
        {
            self.account.last_open_position_at = now;
        }
        let recently_open = self.account.last_open_position_at > 0.0
            && now - self.account.last_open_position_at < POSITION_READ_TAIL_MS;
        if reconcile || recently_open || cx.store.loaded().positions_stale {
            self.fetch_positions(cx);
        }
        if reconcile {
            self.account.last_account_read_at = now;
        }
        if reconcile || recently_open {
            self.fetch_wallet(cx);
        }
    }

    /// Positions and the wallet stream on the private topics; REST re-reads them
    /// every tick only while those topics are down, else as the safety reconcile.
    pub(crate) fn account_reads_due(&self, now: f64) -> bool {
        !self.account.topics_live || now - self.account.last_account_read_at >= SAFETY_RECONCILE_MS
    }

    pub(crate) fn on_private_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        if self.variant.is_hyro() {
            self.account.session_version += 1;
            self.account.handshake = Some("auth");
            self.account.handshake_timer = Some(cx.set_timer(10_000.0));
        }
        // Hyro never reads the clock, so its handshake bookkeeping above never waits.
        if self.auth_waits_for_clock(socket) {
            return;
        }
        if let Some(credentials) = &self.credentials {
            let request_id = self
                .variant
                .is_hyro()
                .then(|| format!("hyro-{}-auth", self.account.session_version));
            cx.send_signed(
                socket,
                ControlFrame::authentication(String::new()),
                Box::new(crate::sign::WsAuth::new(
                    credentials.clone(),
                    request_id,
                    self.paths.private_ws.clone(),
                )),
            );
        }
    }

    pub(crate) fn on_private_frame(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        let wire_topic = topic(text);
        if self.variant.is_hyro() && wire_topic == Some("execution") {
            return;
        }
        if self.variant.is_hyro() && wire_topic.is_some() {
            self.account.revision += 1;
            if !self.account.ready {
                return;
            }
        }
        match wire_topic.map(|topic| topic.split('.').next().unwrap_or(topic)) {
            Some("order") if !self.variant.is_hyro() => {
                let Ok(frame) =
                    serde_json::from_str::<TopicFrame<&serde_json::value::RawValue>>(text)
                else {
                    self.account.mark_orders_stale();
                    if let Some(join) = &mut self.account.orders {
                        join.rejected.reject(None);
                    }
                    self.account.orders_follow_up |= self.account.orders.is_some();
                    row_skipped(
                        cx,
                        Level::Warn,
                        "Bybit malformed order frame; reconciliation scheduled",
                    );
                    return;
                };
                let mut rejected = RowAdmission::default();
                let mut admitted = Vec::new();
                for raw in &frame.data {
                    let Ok(row) = serde_json::from_str::<OrderRow>(raw.get()) else {
                        self.reject_order_item(cx, &mut rejected, raw.get());
                        continue;
                    };
                    if row.symbol.is_empty() || row.order_id.is_empty() {
                        self.reject_order_item(cx, &mut rejected, raw.get());
                        continue;
                    }
                    if !self.trades_row(&row.category, &row.symbol) {
                        continue;
                    }
                    // Existing replacement placeholders carry no financial update.
                    if row.order_status.as_ref() == "PartiallyFilled"
                        && or_zero(&row.price) <= 0.0
                        && or_zero(&row.qty) <= 0.0
                    {
                        continue;
                    }
                    let mapped = map_order(&row, cx.store, cx.now, self.variant.is_hyro());
                    if !admitted_order_numbers(&row, false)
                        || mapped
                            .as_ref()
                            .is_none_or(|m| m.orders.iter().any(|o| !valid_order(o)))
                    {
                        self.reject_order_item(cx, &mut rejected, raw.get());
                        continue;
                    }
                    admitted.push((row, mapped.expect("validated mapping")));
                }
                if rejected.any() {
                    if let Some(join) = &mut self.account.orders {
                        join.rejected.extend(rejected.clone());
                    }
                    self.account.orders_follow_up |= self.account.orders.is_some();
                }
                for (row, mapped) in admitted {
                    if !rejected.conflicts(row.order_id.as_ref()) {
                        self.apply_order_row(cx, &row, mapped);
                    }
                }
            }

            Some("order") => {
                if let Ok(frame) = serde_json::from_str::<TopicFrame<OrderRow>>(text) {
                    if self.variant.is_hyro()
                        && frame.data.iter().any(|row| {
                            !valid_hyro_order(row)
                                || map_order(row, cx.store, cx.now, self.variant.is_hyro())
                                    .is_none_or(|mapped| {
                                        mapped.orders.iter().any(|order| !valid_hyro_mapped(order))
                                    })
                        })
                    {
                        self.fail_hyro(cx, "malformed private order event");
                        return;
                    }
                    let rows: Vec<_> = frame
                        .data
                        .iter()
                        .filter(|r| self.trades_row(&r.category, &r.symbol))
                        .collect();
                    for row in rows {
                        self.on_order_row(cx, row);
                    }
                } else if self.variant.is_hyro() {
                    self.fail_hyro(cx, "malformed private order event");
                }
            }
            Some("execution") => {
                if self.variant.is_hyro() {
                    return;
                }
                // One bad row must not cost the frame's other fills.
                if let Ok(frame) =
                    serde_json::from_str::<TopicFrame<&serde_json::value::RawValue>>(text)
                {
                    for item in &frame.data {
                        match serde_json::from_str::<ExecutionRow>(item.get()) {
                            Ok(row) => {
                                if self.trades_row(&row.category, &row.symbol) {
                                    on_execution(cx, &row, &mut self.account);
                                }
                            }
                            Err(_) => {
                                self.account.mark_orders_stale();
                                row_skipped(
                                    cx,
                                    Level::Warn,
                                    "Bybit malformed execution row; its order is re-read",
                                );
                            }
                        }
                    }
                }
            }
            Some("position") if !self.variant.is_hyro() => {
                let Ok(frame) =
                    serde_json::from_str::<TopicFrame<&serde_json::value::RawValue>>(text)
                else {
                    if let Some(join) = &mut self.account.positions {
                        join.rejected.reject(None);
                    }
                    row_skipped(
                        cx,
                        Level::Warn,
                        "Bybit malformed position frame; awaiting reconciliation",
                    );
                    self.positions_clean.clear();
                    cx.store.invalidate_positions();
                    return;
                };
                let mut rejected = RowAdmission::default();
                let mut admitted = Vec::new();
                for raw in &frame.data {
                    let Ok(row) = serde_json::from_str::<PositionRow>(raw.get()) else {
                        self.reject_position_item(cx, &mut rejected, raw.get());
                        continue;
                    };
                    if row.symbol.is_empty() {
                        self.reject_position_item(cx, &mut rejected, raw.get());
                        continue;
                    }
                    if !self.trades_row(&row.category, &row.symbol) {
                        continue;
                    }
                    if !admitted_position_numbers(&row, false) {
                        self.reject_position_item(cx, &mut rejected, raw.get());
                        continue;
                    }
                    admitted.push(row);
                }
                if rejected.any()
                    && let Some(join) = &mut self.account.positions
                {
                    join.rejected.extend(rejected.clone());
                }
                admitted.retain(|row| {
                    !rejected.conflicts(row.symbol.as_ref())
                        && (!rejected.unidentified()
                            || !cx.store.positions().iter().any(|old| {
                                let mode = row.position_idx.map(|idx| {
                                    if idx == 0 {
                                        PositionMode::Oneway
                                    } else {
                                        PositionMode::Hedged
                                    }
                                });
                                old.symbol == row.symbol.as_ref() && old.position_mode != mode
                            }))
                });
                self.on_position_rows(cx, &admitted);
            }

            Some("position") => {
                self.positions_clean.remove(&self.category);
                cx.store.invalidate_positions();
                if let Ok(frame) = serde_json::from_str::<TopicFrame<PositionRow>>(text) {
                    if self.variant.is_hyro()
                        && frame.data.iter().any(|row| !valid_hyro_position(row))
                    {
                        self.fail_hyro(cx, "malformed private position event");
                        return;
                    }
                    self.on_position_rows(cx, &frame.data);
                } else if self.variant.is_hyro() {
                    self.fail_hyro(cx, "malformed private position event");
                }
            }
            Some("wallet") => {
                if let Ok(frame) = serde_json::from_str::<TopicFrame<WalletAccount>>(text)
                    && let Some(account) = frame.data.first()
                {
                    if self.variant.is_hyro() && !valid_hyro_wallet(account) {
                        self.fail_hyro(cx, "malformed private wallet event");
                        return;
                    }
                    // A read sent before this push may land after it: drop it, the next tick reads again.
                    let dropped_read = !self.variant.is_hyro() && self.account.wallet_in_flight;
                    if dropped_read {
                        self.account.wallet_in_flight = false;
                        self.account.wallet_epoch = self.account.wallet_epoch.wrapping_add(1);
                    }
                    self.account.wallet = Some(Wallet::from_wire(account));
                    self.mark_wallet(cx, None);
                    // A push may list only changed coins; merge, keeping explicit zeros.
                    let mut coins = self.account.coins.take().unwrap_or_default();
                    for coin in coin_balances(account) {
                        match coins.iter_mut().find(|c| c.base == coin.base) {
                            Some(known) => *known = coin,
                            None => coins.push(coin),
                        }
                    }
                    self.account.coins = Some(coins);
                    if self.variant.is_spot() {
                        if let Some(held) = &mut self.account.spot_coins {
                            for coin in SpotCoin::all(account) {
                                match held.iter_mut().find(|c| c.currency == coin.currency) {
                                    Some(known) => *known = coin,
                                    None => held.push(coin),
                                }
                            }
                        } else if dropped_read {
                            // Only a whole read says which coins are not held.
                            self.fetch_wallet(cx);
                        }
                    }
                    self.commit_balance(cx);
                } else if self.variant.is_hyro() {
                    self.fail_hyro(cx, "malformed private wallet event");
                }
            }
            Some(_) => {}
            None => self.on_private_op(cx, text),
        }
    }

    fn on_private_op(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        if self.variant.is_hyro() {
            self.on_hyro_op(cx, text);
            return;
        }
        let Ok(frame) = serde_json::from_str::<OpFrame>(text) else {
            return;
        };
        let op = frame.op.as_deref().unwrap_or_default();
        match (op, frame.success) {
            ("auth", Some(true)) => {
                self.account.authed = true;
                self.account.auth_refusals = 0;
                self.account.auth_clock_verified = false;
                if let Some(socket) = self.private.socket {
                    cx.send(
                        socket,
                        ControlFrame::subscription(if self.variant.is_spot() { r#"{"op":"subscribe","args":["order.spot","execution.spot","wallet"]}"# } else if self.category == Category::Inverse { r#"{"op":"subscribe","args":["order.inverse","execution.inverse","position.inverse","wallet"]}"# } else { r#"{"op":"subscribe","args":["order","execution","position","wallet"]}"# }),
                    );
                }
            }
            ("subscribe", Some(true)) if self.account.authed => {
                self.account.topics_live = true;
                self.account.last_account_read_at = cx.now;
                // Cover the gap before topics became live, including the first connection.
                self.account.orders_follow_up = self.account.orders.is_some();
                self.account.positions_follow_up = self.account.positions.is_some();
                self.account.wallet_follow_up = self.account.wallet_in_flight;
                self.fetch_orders(cx);
                self.fetch_positions(cx);
                self.fetch_wallet(cx);
                let category = self.category;
                for other in self
                    .categories()
                    .into_iter()
                    .filter(|other| *other != category)
                    .collect::<Vec<_>>()
                {
                    self.select_category(other);
                    self.account.authed = true;
                    self.account.orders_follow_up = self.account.orders.is_some();
                    self.account.positions_follow_up = self.account.positions.is_some();
                    self.fetch_orders(cx);
                    self.fetch_positions(cx);
                }
                self.select_category(category);
            }
            (_, Some(false)) => {
                let message = frame.ret_msg.as_deref().unwrap_or_default();
                let mut error = VenueError::new(format!("[WS]{op}:{message}"));
                if op == "auth" {
                    // Each refusal's own clock read decides the next one.
                    let verified = std::mem::take(&mut self.account.auth_clock_verified);
                    let venue_code = frame.venue_code();
                    // Tealstreet's demo exchange gives the lapse its REST code (TEALSTREET-NEXT-FR9).
                    let lapsed = venue_code.as_deref() == Some(LAPSED_CODE);
                    let refusal = if lapsed {
                        AuthRefusal::Lapsed
                    } else {
                        AuthRefusal::of(message)
                    };
                    if let Some(code) = venue_code.clone().filter(|_| !lapsed) {
                        error = error.venue_code(code);
                        cx.notice_error(Level::Error, code::AUTH_REJECTED, &error);
                    } else {
                        let refusals = &mut self.account.auth_refusals;
                        *refusals = refusals.saturating_add(1);
                        let refusals = *refusals;
                        let (level, code) = match refusal {
                            AuthRefusal::KeyInvalid => (Level::Error, code::AUTH_REJECTED),
                            // A lapsed auth says nothing of the key, whatever clock signed it
                            // (TEALSTREET-NEXT-ERT): a stream that stays down is reported once.
                            AuthRefusal::Lapsed if refusals == UNVERIFIED_AUTH_REFUSALS => {
                                (Level::Error, code::STREAM_UNAVAILABLE)
                            }
                            AuthRefusal::Lapsed => (Level::Warn, code::STREAM_UNAVAILABLE),
                            // Unrecognised words: only a refused re-auth on Bybit's read clock
                            // is the key's refusal (TEALSTREET-NEXT-ERM).
                            AuthRefusal::Unrecognised
                                if (refusals > 1 && verified)
                                    || refusals >= UNVERIFIED_AUTH_REFUSALS =>
                            {
                                (Level::Error, code::AUTH_REJECTED)
                            }
                            AuthRefusal::Unrecognised => (Level::Warn, code::STREAM_UNAVAILABLE),
                        };
                        // The closed-set reading reaches telemetry; the venue's words stay
                        // in the message alone.
                        let mut fields = vec![("authRefusal", refusal.as_str().into())];
                        if matches!(refusal, AuthRefusal::KeyInvalid) {
                            fields.push(("kind", ErrorKind::AuthInvalid.as_str().into()));
                        }
                        if let Some(code) = venue_code {
                            fields.push(("venueCode", code.into()));
                        }
                        cx.event(level, code, error.message, fields);
                    }
                } else {
                    cx.notice(Level::Error, code::SUBSCRIPTION_REJECTED, error.message);
                }
                // Bybit's clock, read before the re-auth, corrects a slow host.
                if op == "auth" {
                    self.read_auth_clock(cx);
                }
                // An unauthenticated socket answers pings but carries no topics.
                if op == "auth"
                    && let Some(feed) = self.private.feed
                {
                    cx.retire_socket(
                        feed,
                        safe_cex_engine::socket_lifecycle::RetireReason::Authentication,
                    );
                }
            }
            _ => {}
        }
    }

    fn on_order_row(&mut self, cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>) {
        if self.variant.is_hyro() {
            self.observe_hyro_order(row);
            if !self.on_hyro_fill(cx, row) {
                return;
            }
        }
        let status = row.order_status.as_ref();
        // A replaced order reports a partial fill of nothing at no price.
        if status == "PartiallyFilled" && or_zero(&row.price) <= 0.0 && or_zero(&row.qty) <= 0.0 {
            return;
        }
        let Some(mapped) = map_order(row, cx.store, cx.now, self.variant.is_hyro()) else {
            return;
        };
        self.apply_order_row(cx, row, mapped);
    }

    fn apply_order_row(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        row: &OrderRow<'_>,
        mut mapped: Mapped,
    ) {
        let status = row.order_status.as_ref();
        note_unknown_order_trigger(cx, row);
        self.note_unpriced_tpsl(cx.store, &mapped);
        if self.stale_terminal_snapshot(&mapped) {
            return;
        }
        self.note_position_bound(&mapped);
        if mapped.terminal {
            let ids = mapped
                .orders
                .iter()
                .map(|order| order.id.clone())
                .collect::<Vec<_>>();
            self.note_order_terminal(&ids);
        }
        match status {
            "Cancelled" | "Filled" | "Deactivated" | "Rejected" | "PartiallyFilledCanceled" => {
                if let Some(reason) = present(&row.reject_reason)
                    && status != "Filled"
                    && !QUIET_REJECT_REASONS.contains(&reason)
                {
                    // EC_PostOnlyWillTakeLiquidity: native post-only cancellation.
                    // https://bybit-exchange.github.io/docs/v5/enum#rejectreason
                    let error = if reason == POST_ONLY_REJECT_REASON {
                        VenueError::post_only_refused(reason, reason)
                    } else {
                        VenueError::new(reason)
                    };
                    cx.exchange_cancelled_row(mapped.orders.first(), &error);
                }
                let final_status = if status == "Filled" {
                    OrderStatus::Closed
                } else {
                    OrderStatus::Canceled
                };
                let parent = mapped.orders.first().map(|order| order.id.clone());
                for order in mapped.orders.drain(..) {
                    cx.store.upsert_order(Order {
                        status: final_status,
                        ..order
                    });
                }
                // A terminal row may not repeat its TP/SL; the legs do not outlive it anyway.
                if let Some(parent) = parent {
                    for suffix in ["__stop_loss", "__take_profit"] {
                        let leg = format!("{parent}{suffix}");
                        if cx
                            .store
                            .order(&leg)
                            .is_some_and(|o| o.status == OrderStatus::Open)
                        {
                            cx.store.set_order_status(&leg, OrderStatus::Canceled);
                        }
                    }
                }
            }
            "New" | "Untriggered" | "PartiallyFilled" => {
                for order in mapped.orders.drain(..) {
                    cx.store.upsert_order(order);
                }
            }
            _ => {}
        }
    }

    fn note_unpriced_tpsl(&mut self, store: &Store, mapped: &Mapped) {
        // The spot TP/SL itself is the parent row; legs carry their own kind.
        let Some(order) = mapped.orders.first() else {
            return;
        };
        // An unstreamed ticker's price is up to a refresh old: retype on its first tick.
        if mapped.unpriced_tpsl
            || (mapped.price_typed && self.ticker_unstreamed(store, &order.symbol))
        {
            self.account.unpriced_tpsl.insert(order.id.clone());
        } else {
            self.account.unpriced_tpsl.remove(&order.id);
        }
    }

    /// Spot TP/SL rows read before the ticker seed were labelled against a
    /// zero price; relabel them from their trigger now that one exists. `symbol` limits
    /// it to the one ticker that just arrived.
    pub(crate) fn reclassify_unpriced_tpsl(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: Option<&str>,
    ) {
        for id in std::mem::take(&mut self.account.unpriced_tpsl) {
            match cx.store.order(&id) {
                Some(order) if symbol.is_none_or(|symbol| order.symbol == symbol) => {
                    if let Some(kind) = priced_tpsl_kind(order, cx.store) {
                        cx.store.update_order(&id, |order| order.kind = kind);
                    }
                }
                // Another market's order, or one whose read has not committed yet.
                _ => {
                    self.account.unpriced_tpsl.insert(id);
                }
            }
        }
    }

    fn note_position_bound(&mut self, mapped: &Mapped) {
        let id = &mapped.orders[0].id;
        if mapped.position_bound {
            self.account.position_bound.insert(id.clone());
            if let Some(created) = mapped.created {
                self.account.created.insert(id.clone(), created);
            }
        } else if !self.account.position_bound.is_empty() {
            self.account.position_bound.remove(id);
            self.account.created.remove(id);
        }
        if mapped.trailing_profit {
            self.account.trailing_profit.insert(id.clone());
        } else if !self.account.trailing_profit.is_empty() {
            self.account.trailing_profit.remove(id);
        }
    }

    fn on_position_rows(&mut self, cx: &mut Cx<'_, Pending>, rows: &[PositionRow<'_>]) {
        if self.variant.is_spot() {
            return;
        }
        let margin_type = self.margin_type();
        let mut changed = false;
        let rows: Vec<_> = rows
            .iter()
            .filter(|r| self.trades_row(&r.category, &r.symbol))
            .collect();
        if !rows.is_empty() {
            self.account.position_version = self.account.position_version.wrapping_add(1);
        }
        for row in rows {
            // The legs a mode switch left behind: their mode and leverage are stale.
            if present(&row.position_status) == Some("Inactive") {
                self.positions_clean.remove(&self.category);
                cx.store.invalidate_positions();
                continue;
            }
            // A malformed supplied Greek is not an authoritative zero. Validate
            // before changing either the position or its exact-ID metadata.
            if self.category == Category::Option && !valid_position_greeks(row) {
                self.positions_clean.remove(&self.category);
                cx.store.invalidate_positions();
                continue;
            }
            let mapped = self.map_account_position(row, cx.store, cx.now);
            let position = mapped.position;
            let mut greek_rows = cx.store.position_greeks().unwrap_or_default().to_vec();
            greek_rows.retain(|row| row.position_id != position.id);
            if position.contracts != 0.0
                && let Some(greeks) = mapped.greeks
            {
                greek_rows.push(PositionGreeks {
                    position_id: position.id.clone(),
                    greeks,
                });
            }
            if let Some(mode) = position.position_mode {
                self.account
                    .position_modes
                    .insert(position.symbol.clone(), mode == PositionMode::Hedged);
            }
            if position.leverage > 0.0 {
                cx.store.update_setting(&position.symbol, |s| {
                    position_leverage(s, &position);
                    s.margin_type = Some(margin_type);
                });
            }
            self.account
                .position_frames_at
                .insert(position.symbol.clone(), cx.now);
            if position.contracts > 0.0 {
                self.account.last_open_position_at = cx.now;
            }
            self.resize_wallet_mark(cx.store, &position, mapped.mark);
            self.value_at(&position.id, mapped.mark, cx.now);
            cx.store.upsert_position(position);
            if self.category == Category::Option {
                cx.store.set_position_greeks(greek_rows);
            }
            changed = true;
        }
        if !changed {
            return;
        }
        cx.store.set_hedged(self.any_hedged());
        self.admit_new_rows(cx.store);
        // A wallet with its own PnL base keeps its total; otherwise only the PnL follows.
        if let Some(wallet) = self.wallet
            && self.wallet_values.is_some()
        {
            self.publish_balance(cx, wallet);
        } else if cx.store.loaded().balance {
            let balance = Balance {
                upnl: open_upnl(cx.store, &self.valued_at),
                ..cx.store.balance().clone()
            };
            cx.store.set_balance(balance);
        }
    }

    /// New contracts start at their row's mark; a reduction retains only the
    /// remaining contracts' share. Neither carries realized PnL ahead of its wallet.
    fn resize_wallet_mark(&mut self, store: &Store, position: &Position, mark: Option<f64>) {
        let mark = mark.filter(|_| {
            self.wallet_values.is_some()
                && !self.variant.is_hyro()
                && position.contracts > 0.0
                && !is_inverse_symbol(&position.symbol)
                && Category::for_symbol(&position.symbol) != Category::Option
        });
        let Some(mark) = mark else {
            self.wallet_marks.remove(&position.id);
            return;
        };
        let base = self.wallet_marks.entry(position.id.clone()).or_insert(mark);
        match store
            .position(&position.id)
            .filter(|old| old.contracts > 0.0 && old.side == position.side)
        {
            Some(old) if position.contracts > old.contracts => {
                *base = mark - (mark - *base) * old.contracts / position.contracts;
            }
            None => *base = mark,
            _ => {}
        }
    }

    fn value_at(&mut self, id: &str, mark: Option<f64>, now: f64) {
        // HyroTrader snapshots replace rows without anchors: it keeps the venue's PnL.
        match mark.filter(|_| !self.variant.is_hyro()) {
            Some(mark) => {
                self.valued_at.insert(id.to_owned(), (mark, now));
            }
            None => {
                self.valued_at.remove(id);
            }
        }
    }

    /// A wallet just arrived, from a REST read sent at `sent_at` (a push: `None`).
    fn mark_wallet(&mut self, cx: &mut Cx<'_, Pending>, sent_at: Option<f64>) {
        self.wallet_arrived_at = cx.now;
        self.wallet_sent_at = sent_at.unwrap_or(f64::INFINITY);
        self.capture_wallet_base(cx.store);
    }

    /// Each open position's mark and PnL as the current wallet saw them. Without
    /// loaded positions there is no base yet: `total` keeps `equity − PnL`.
    fn capture_wallet_base(&mut self, store: &Store) {
        self.wallet_marks.clear();
        self.wallet_values = None;
        if self.variant.is_hyro() || !store.loaded().positions {
            return;
        }
        let mut values = HashMap::new();
        for position in store.positions() {
            if let Some(mark) = latest_mark(store, position, &self.valued_at) {
                self.wallet_marks.insert(position.id.clone(), mark);
            }
            values.insert(
                position.id.clone(),
                position_upnl(store, position, &self.valued_at),
            );
        }
        self.wallet_values = Some(values);
    }

    fn recapture_from_read(&mut self, store: &Store, sent_at: f64, category: Category, spot: bool) {
        if self.variant.is_hyro() || !store.loaded().positions {
            return;
        }
        let unrevalued = HashMap::new();
        let values = self.wallet_values.get_or_insert_with(HashMap::new);
        // A row a flat snapshot removed carries no PnL into the base.
        values.retain(|id, _| store.position(id).is_some());
        self.wallet_marks
            .retain(|id, _| store.position(id).is_some());
        for position in store.positions() {
            let valued = self.valued_at.get(&position.id).copied();
            let from_read = valued.is_some_and(|(_, at)| at == sent_at)
                || (position.contracts <= 0.0
                    && (spot || Category::for_symbol(&position.symbol) == category));
            if !from_read {
                continue;
            }
            values.insert(
                position.id.clone(),
                position_upnl(store, position, &unrevalued),
            );
            match valued.filter(|_| position.contracts > 0.0) {
                Some((mark, _)) => {
                    self.wallet_marks.insert(position.id.clone(), mark);
                }
                None => {
                    self.wallet_marks.remove(&position.id);
                }
            }
        }
    }

    /// A position the current wallet never saw (opened after its push) joins the
    /// base at its first mark and PnL, so later refreshes cannot move that base.
    fn admit_new_rows(&mut self, store: &Store) {
        let Some(values) = &mut self.wallet_values else {
            return;
        };
        for position in store.positions() {
            if position.contracts <= 0.0 || values.contains_key(&position.id) {
                continue;
            }
            values.insert(
                position.id.clone(),
                position_upnl(store, position, &self.valued_at),
            );
            if let Some(mark) = latest_mark(store, position, &self.valued_at) {
                self.wallet_marks.insert(position.id.clone(), mark);
            }
        }
    }

    /// What marks have moved the open linear positions since the wallet arrived.
    /// Size increases have already rebased their new contracts at the row's mark.
    fn wallet_moved(&self, store: &Store) -> f64 {
        if self.variant.is_hyro() {
            return 0.0;
        }
        store
            .positions()
            .iter()
            .filter_map(|p| {
                let now = latest_mark(store, p, &self.valued_at)?;
                let then = self.wallet_marks.get(&p.id)?;
                Some(direction(p) * (now - then) * p.contracts)
            })
            .sum()
    }

    fn publish_balance(&self, cx: &mut Cx<'_, Pending>, wallet: Wallet) {
        let upnl = open_upnl(cx.store, &self.valued_at);
        let base = self
            .wallet_values
            .as_ref()
            .map(|values| values.values().sum());
        let moved = self.wallet_moved(cx.store);
        cx.store.set_balance(wallet.balance(upnl, base, moved));
    }

    /// A mark move on an open position revalues the balance between wallet reads.
    pub(crate) fn on_mark(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        if let Some(wallet) = self.wallet
            && !self.variant.is_hyro()
            && cx
                .store
                .positions()
                .iter()
                .any(|position| position.contracts > 0.0 && position.symbol == symbol)
        {
            self.publish_balance(cx, wallet);
        }
    }

    fn commit_balance(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.category == self.primary_category {
            self.wallet = self.account.wallet;
            if let Some(coins) = &self.account.coins {
                cx.store.set_coin_balances(coins.clone());
            }
            if let (Some(coins), Some(wallet)) = (&self.account.spot_coins, &self.wallet) {
                let margin = self.margin_type();
                let rows = coins.iter().map(|coin| coin.balance(wallet, margin));
                cx.store.set_currency_balances(rows.collect());
            }
        }
        if let Some(wallet) = self.wallet {
            self.publish_balance(cx, wallet);
        }
    }

    fn reject_order_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rejected: &mut RowAdmission<String>,
        item: &str,
    ) {
        let identity = rejected_identity(item);
        if let Some(identity) = &identity
            && let Some(symbol) = identity.symbol.as_deref().filter(|v| !v.is_empty())
            && !self.read_row_trades(&identity.category.as_deref().map(Into::into), symbol)
        {
            return;
        }
        let symbol = identity
            .as_ref()
            .and_then(|r| r.symbol.clone())
            .unwrap_or_default();
        let key = identity.and_then(|r| {
            r.symbol
                .filter(|v| !v.is_empty())
                .and(r.order_id.filter(|v| !v.is_empty()))
        });
        rejected.skip_in(cx, key, &symbol, Level::Warn, "Bybit malformed order row; cached identity/protection retained and reconciliation scheduled");
        self.account.mark_orders_stale();
    }
    fn reject_position_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rejected: &mut RowAdmission<String>,
        item: &str,
    ) {
        self.positions_clean.remove(&self.category);
        cx.store.invalidate_positions();
        let identity = rejected_identity(item);
        if let Some(identity) = &identity
            && let Some(symbol) = identity.symbol.as_deref().filter(|v| !v.is_empty())
            && !self.trades_row(&identity.category.as_deref().map(Into::into), symbol)
        {
            return;
        }
        rejected.skip(
            cx,
            identity.and_then(|r| r.symbol.filter(|v| !v.is_empty())),
            Level::Warn,
            "Bybit malformed position row; cached symbol exposure retained until reconciliation",
        );
    }

    pub(crate) fn on_account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        match request {
            Request::Orders {
                rows,
                unsupported,
                invalid,
                rejected,
                ..
            } => {
                if serde_json::from_str::<DeclaredCategory<'_>>(item).is_ok_and(|declared| {
                    !declared.matches(self.category)
                        || declared
                            .symbol
                            .and_then(decode_identity_text)
                            .is_some_and(|symbol| {
                                !symbol.is_empty()
                                    && !self.owns_orders_symbol(&symbol)
                                    && !self.unlisted_spot_order(
                                        declared.category.and_then(decode_identity_text).as_deref(),
                                        &symbol,
                                    )
                            })
                }) {
                    *invalid = true;
                    return;
                }
                let Ok(row) = serde_json::from_str::<OrderRow>(item) else {
                    if self.variant.is_hyro() {
                        *invalid = true;
                    } else {
                        self.reject_order_item(cx, rejected, item);
                    }
                    return;
                };
                if row.symbol.is_empty() || row.order_id.is_empty() {
                    if self.variant.is_hyro() {
                        *invalid = true;
                    } else {
                        self.reject_order_item(cx, rejected, item);
                    }
                    return;
                }
                if self.unlisted_spot_order(row.category.as_deref(), &row.symbol) {
                    rejected.reject_in(Some(row.order_id.to_string()), &row.symbol);
                    return;
                }
                if !self.owns_orders_symbol(&row.symbol)
                    || !self.read_row_trades(&row.category, &row.symbol)
                {
                    *invalid = true;
                    return;
                }
                let mapped = map_order(&row, cx.store, cx.now, self.variant.is_hyro());
                let well_formed = admitted_order_numbers(&row, self.variant.is_hyro());
                // A sound row of a type the store cannot hold must not block every
                // other order; finish_orders keeps its last known state and says so.
                if well_formed && mapped.is_none() && !self.variant.is_hyro() {
                    rejected.reject_in(Some(row.order_id.to_string()), &row.symbol);
                    unsupported.push((row.order_id.to_string(), unsupported_detail(&row)));
                } else if !well_formed
                    || mapped.as_ref().is_none_or(|mapped| {
                        mapped.orders.iter().any(|order| {
                            if self.variant.is_hyro() {
                                !valid_hyro_mapped(order)
                            } else {
                                !valid_order(order)
                            }
                        }) || (self.variant.is_hyro() && mapped.fill_cursor.is_none())
                    })
                {
                    if self.variant.is_hyro() {
                        *invalid = true;
                    } else {
                        self.reject_order_item(cx, rejected, item);
                    }
                } else if let Some(mapped) = mapped {
                    note_unknown_order_trigger(cx, &row);
                    self.note_unpriced_tpsl(cx.store, &mapped);
                    rows.push(mapped);
                }
            }
            Request::Positions {
                rows,
                invalid,
                rejected,
                unlisted,
                ..
            } => {
                let Ok(row) = serde_json::from_str::<PositionRow>(item) else {
                    if self.variant.is_hyro() {
                        *invalid = true;
                    } else {
                        // Its size is unreadable, so an uncatalogued row is listed.
                        if let Some(identity) = rejected_identity(item)
                            && let Some(symbol) = identity.symbol.filter(|s| !s.is_empty())
                            && !self.trades_row(&identity.category.map(Into::into), &symbol)
                            && cx.store.market(&symbol).is_none()
                        {
                            unlisted.push(symbol);
                        }
                        self.reject_position_item(cx, rejected, item);
                    }
                    return;
                };
                if row.symbol.is_empty() {
                    if self.variant.is_hyro() {
                        *invalid = true;
                    } else {
                        self.reject_position_item(cx, rejected, item);
                    }
                    return;
                }
                if !self.trades_row(&row.category, &row.symbol) {
                    // A supplied nonzero or unreadable value beside zero size is not flat.
                    let flat = present(&row.size).is_some_and(|s| s.parse() == Ok(0.0))
                        && present(&row.position_value).is_some_and(|v| v.parse() == Ok(0.0));
                    if !flat && cx.store.market(&row.symbol).is_none() {
                        unlisted.push(row.symbol.to_string());
                    }
                    return;
                }
                if !admitted_position_numbers(&row, self.variant.is_hyro()) {
                    if self.variant.is_hyro() {
                        *invalid = true;
                    } else {
                        self.reject_position_item(cx, rejected, item);
                    }
                } else {
                    rows.push(self.map_account_position(&row, cx.store, cx.now));
                }
            }
            _ => {}
        }
    }

    pub(crate) fn on_account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Result<Response<'_>, &str>,
    ) {
        let outcome = match &response {
            Ok(response) => match venue_error(response) {
                None => Ok(response.body),
                Some((_, message)) => Err(message),
            },
            Err(error) => Err((*error).to_owned()),
        };
        // The table's classification of a venue or transport failure; a reply
        // the codec rejects later carries none. Each notice keeps its own text.
        let classified = match &response {
            Ok(response) => crate::read_refusal(response, ""),
            Err(error) => Some(VenueError::new(*error).kind(ErrorKind::Network)),
        };
        let failed = |message: String| {
            let mut error = classified.clone().unwrap_or_else(|| VenueError::new(""));
            error.message = message;
            error
        };
        if self.private_startup_timer.is_some()
            && !self.private_startup_failed
            && request.is_startup_snapshot_read()
            && let Some(error) = &classified
            && matches!(
                error.kind,
                Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission)
            )
        {
            self.private_startup_failed = true;
            cx.clear_timer(self.private_startup_timer.take().expect("checked above"));
            if let Some((native, message)) = response.as_ref().ok().and_then(venue_error)
                && crate::CREDENTIAL_REJECTIONS.contains(&native)
            {
                self.reject_credentials(cx, native, &message);
            } else {
                // Missing read permissions do not prove the trading key invalid.
                cx.startup_failed(error.clone());
            }
        }
        match request {
            Request::GoneOrder { token, id } => {
                let end = outcome
                    .ok()
                    .and_then(|body| crate::trading::order_end(body, &id));
                cx.gone_order_read(token, end);
            }
            Request::AttachedLeg {
                command,
                parent,
                symbol,
                stop_loss,
            } => {
                use crate::trading::ordinary::{LegState, attached_leg_state};
                let state = outcome.map_or(LegState::Unproven, |body| {
                    attached_leg_state(body, &parent, &symbol, stop_loss)
                });
                self.attached_leg_read(cx, command, &parent, stop_loss, state);
            }
            Request::ClosePosition { command } => {
                self.close_position_read(cx, command, outcome.ok());
            }
            Request::FillRepair {
                order_id,
                symbol,
                placed_at,
                session,
                cursor,
                filled,
                pages,
            } => {
                if session != self.account.session_version {
                    return;
                }
                match outcome {
                    Ok(body) => self.on_fill_repair(
                        cx, order_id, symbol, placed_at, cursor, filled, pages, body,
                    ),
                    Err(message) => {
                        cx.notice_error(
                            Level::Warn,
                            code::REQUEST_FAILED,
                            &failed(format!(
                                "Bybit fill check for order {order_id} failed: {message}"
                            )),
                        );
                        // After the grace a failed check still lets open orders correct the row.
                        if cx.now - placed_at >= FILL_REPAIR_GRACE_MS {
                            self.account.orders_follow_up |= self.account.orders.is_some();
                            self.fetch_orders(cx);
                        }
                    }
                }
            }
            Request::AccountInfo => {
                match outcome {
                    Ok(body) => {
                        if let Ok(info) = serde_json::from_str::<AccountInfoEnvelope>(body)
                            && let Some(info) = info.result
                        {
                            self.account.margin_type =
                                Some(if info.margin_mode.as_deref() == Some("ISOLATED_MARGIN") {
                                    MarginType::Isolated
                                } else {
                                    MarginType::Cross
                                });
                            self.account.classic = info.unified_margin_status == Some(1);
                        }
                    }
                    Err(message) => {
                        let refused = response
                            .as_ref()
                            .ok()
                            .and_then(venue_error)
                            .filter(|(code, _)| crate::CREDENTIAL_REJECTIONS.contains(code));
                        match refused {
                            // The key itself was refused (an IP allowlist, bad key or
                            // expiry): fail visibly instead of loading empty account data.
                            Some((code, venue_message)) => {
                                self.reject_credentials(cx, code, &venue_message);
                                self.release_leverage(cx, &Err(failed(venue_message)));
                            }
                            // Public data still loads; the private failure is an Error.
                            // No answer is not a refusal, and markets may still be loading.
                            None => {
                                let pause = match &response {
                                    Ok(response) => {
                                        unanswered_pause_ms(response, cx.protocol_now())
                                    }
                                    Err(_) => Some(0.0),
                                };
                                if let Some(pause) = pause {
                                    // Nothing of the account loads until its margin mode and
                                    // type are read: an assumed one names the wrong wallet.
                                    let backoff = (self.account.info_retry_ms * 2.0).clamp(
                                        ACCOUNT_INFO_RETRY_MIN_MS,
                                        ACCOUNT_INFO_RETRY_MAX_MS,
                                    );
                                    self.account.info_retry_ms = backoff;
                                    // Asking during Bybit's IP ban can prolong it.
                                    self.account.info_retry_timer =
                                        Some(cx.set_timer(backoff.max(pause)));
                                    self.set_account_read(AccountRead::Unread);
                                    self.release_leverage(cx, &Err(leverage::unread()));
                                    // Once per outage, whatever fails during it. An answer ends it.
                                    if !std::mem::replace(&mut self.account.info_told, true) {
                                        let reason = message.trim_end_matches(['.', '!']);
                                        let text = format!(
                                            "Bybit could not read this account: {reason}. {ROWS_MAY_BE_MISSING}"
                                        );
                                        cx.notice_error(
                                            Level::Error,
                                            code::REQUEST_FAILED,
                                            &failed(text),
                                        );
                                    }
                                    return;
                                }
                                let text = if cx.store.loaded().markets {
                                    format!(
                                        "Bybit market data is ready, but the private API was rejected ({message}) — trading is unavailable"
                                    )
                                } else {
                                    format!(
                                        "Bybit: the private API was rejected ({message}) — trading is unavailable"
                                    )
                                };
                                cx.notice_error(Level::Error, code::REQUEST_FAILED, &failed(text));
                            }
                        }
                    }
                }
                self.account.info_retry_ms = 0.0;
                self.account.info_told = false;
                self.set_account_read(AccountRead::Settled);
                self.startup.account_info = true;
                let classic = self.account.classic;
                let margin_type = self.account.margin_type;
                for state in &mut self.products {
                    state.account.classic = classic;
                    state.account.margin_type = margin_type;
                    state.startup.account_info = true;
                }
                let category = self.category;
                for other in self.categories() {
                    self.select_category(other);
                    self.try_start_account(cx);
                }
                self.select_category(category);
                self.release_leverage(cx, &Ok(()));
            }
            Request::Orders {
                generation,
                coin,
                cursor,
                rows,
                unsupported,
                invalid,
                rejected,
            } => {
                let malformed = invalid
                    || outcome
                        .as_ref()
                        .is_ok_and(|body| !valid_snapshot_list(body, &cursor, Some(self.category)));
                let outcome = if malformed {
                    Err("Malformed Bybit private snapshot".to_owned())
                } else {
                    outcome
                };
                let next = outcome
                    .as_ref()
                    .ok()
                    .and_then(|body| next_cursor(body, &cursor, false));
                let Some(join) = self
                    .account
                    .orders
                    .as_mut()
                    .filter(|j| j.generation == generation)
                else {
                    return;
                };
                match outcome {
                    Ok(_) => {
                        join.rows.extend(rows);
                        join.rejected.extend(rejected);
                        join.unsupported.extend(unsupported);
                        if let Some(next) = next {
                            if !join.cursors.insert(next.clone()) || join.cursors.len() > 100 {
                                join.failed = true;
                            } else {
                                self.request_orders_page(cx, generation, coin, next);
                                return;
                            }
                        }
                        join.pending -= 1;
                    }
                    Err(message) => {
                        let error = failed(format!("Bybit orders: {message}"));
                        self.private_startup_error = Some(error.clone());
                        cx.retried_failure_error("bybit.account:2216", &error);
                        join.failed = true;
                        if self.variant.is_hyro() {
                            let typed = self.account.read_error.take();
                            self.account.read_error = Some(typed.unwrap_or(error));
                        }
                        self.account.hyro_transient |= !malformed && !malformed_stream(&message);
                    }
                }
                self.finish_orders(cx);
                if self.account.orders.is_none() {
                    self.unlisted_read_landed(cx, !self.account.orders_stale);
                }
            }
            Request::Positions {
                generation,
                coin,
                cursor,
                rows,
                invalid,
                rejected,
                unlisted,
            } => {
                let malformed = invalid
                    || outcome
                        .as_ref()
                        .is_ok_and(|body| !valid_snapshot_list(body, &cursor, None));
                let outcome = if malformed {
                    Err("Malformed Bybit private snapshot".to_owned())
                } else {
                    outcome
                };
                let next = outcome
                    .as_ref()
                    .ok()
                    .and_then(|body| next_cursor(body, &cursor, false));
                let Some(join) = self
                    .account
                    .positions
                    .as_mut()
                    .filter(|j| j.generation == generation)
                else {
                    return;
                };
                match outcome {
                    Ok(_) => {
                        join.rows.extend(rows);
                        join.rejected.extend(rejected);
                        join.unlisted.extend(unlisted);
                        if let Some(next) = next {
                            if !join.cursors.insert(next.clone()) || join.cursors.len() > 100 {
                                join.failed = true;
                            } else {
                                self.request_positions_page(cx, generation, coin, next);
                                return;
                            }
                        }
                        join.pending -= 1;
                    }
                    Err(message) => {
                        let error = failed(format!("Bybit positions: {message}"));
                        self.private_startup_error = Some(error.clone());
                        cx.retried_failure_error("bybit.account:2269", &error);
                        join.failed = true;
                        let typed = self.account.read_error.take();
                        self.account.read_error = Some(typed.unwrap_or(error));
                        self.account.hyro_transient |= !malformed && !malformed_stream(&message);
                    }
                }
                self.finish_positions(cx);
            }
            Request::Wallet { session, epoch } => {
                if session != self.account.session_version || epoch != self.account.wallet_epoch {
                    return;
                }
                self.account.wallet_in_flight = false;
                // A follow-up read below re-dates the in-flight send; this reply keeps its own.
                let sent_at = self.wallet_read_sent_at;
                // Stale account info can call a migrated account classic; TS retries UNIFIED once.
                let retired = self.account.classic
                    && outcome
                        .as_ref()
                        .is_err_and(|m| m.contains("accountType only support UNIFIED"));
                if retired {
                    cx.notice(
                        Level::Warn,
                        code::REQUEST_FAILED,
                        "Bybit wallet refused CONTRACT; reading the UNIFIED wallet",
                    );
                    self.account.classic = false;
                    for state in &mut self.products {
                        state.account.classic = false;
                    }
                }
                if std::mem::take(&mut self.account.wallet_follow_up) || retired {
                    self.fetch_wallet(cx);
                }
                if retired {
                    // USDC-settled rows were never read under the classic settle coins.
                    self.account.orders_follow_up |= self.account.orders.is_some();
                    self.account.positions_follow_up |= self.account.positions.is_some();
                    self.fetch_orders(cx);
                    self.fetch_positions(cx);
                    return;
                }
                self.account.hyro_transient |= outcome.is_err();
                let outcome_body = outcome.as_ref().ok().copied();
                let account = outcome.and_then(|body| {
                    serde_json::from_str::<WalletEnvelope>(body)
                        .ok()
                        .and_then(|w| w.result)
                        .and_then(|r| r.list.into_iter().next())
                        .filter(|account| !self.variant.is_hyro() || valid_hyro_wallet(account))
                        .map(|account| {
                            // A classic account's contract wallet holds no Spot coins.
                            let spot = (self.variant.is_spot() && !self.account.classic)
                                .then(|| SpotCoin::all(&account));
                            (Wallet::from_wire(&account), coin_balances(&account), spot)
                        })
                        .ok_or_else(|| "Invalid or empty balance data received".to_owned())
                });
                match account {
                    Ok((wallet, coins, spot)) => {
                        // TS keeps the venue's first account verbatim as `balance.info`.
                        self.balance_info = outcome_body
                            .and_then(raw_first_row)
                            .or(self.balance_info.take());
                        if self.variant.is_hyro() {
                            if let Some(snapshot) = &mut self.account.snapshot {
                                snapshot.wallet = Some(wallet);
                                snapshot.coins = coins;
                            }
                            self.finish_hyro_snapshot(cx);
                        } else {
                            self.account.wallet = Some(wallet);
                            self.mark_wallet(cx, Some(sent_at));
                            self.account.coins = Some(coins);
                            self.account.spot_coins = spot;
                            self.commit_balance(cx);
                            if self.account.spot_coins.is_some()
                                && self.category == self.primary_category
                            {
                                cx.store.currency_balances_read();
                            }
                        }
                    }
                    Err(message) => {
                        let error = failed(format!("Bybit balance: {message}"));
                        self.private_startup_error = Some(error.clone());
                        cx.retried_failure_error("bybit.account:2342", &error);
                        if self.variant.is_hyro() {
                            self.account.read_error = Some(error);
                            self.hyro_read_failed(cx, "wallet reconciliation failed");
                        }
                    }
                }
            }
        }
        let loaded = cx.store.loaded();
        if loaded.balance && loaded.orders && loaded.positions {
            if let Some(timer) = self.private_startup_timer.take() {
                cx.clear_timer(timer);
            }
            self.private_startup_error = None;
        }
    }

    /// Commit the order snapshot once every settle coin is in. A failed read
    /// is not authoritative: the store keeps its orders and the tick retries.
    fn finish_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(join) = &self.account.orders else {
            return;
        };
        if !join.failed && join.pending > 0 {
            return;
        }
        let mut join = self.account.orders.take().expect("checked above");
        Self::finish_read_root(cx, join.root.take(), &join.legs);
        if std::mem::take(&mut self.account.orders_follow_up) {
            self.fetch_orders(cx);
        }
        if join.failed {
            self.account.mark_orders_stale();
            if self.variant.is_hyro() {
                self.hyro_read_failed(cx, "orders reconciliation failed");
            }
            return;
        }
        self.account.orders_stale = join.rejected.any();
        self.account.orders_stale_unproven = join
            .rejected
            .any()
            .then(|| join.rejected.unproven().to_vec());
        if self.variant.is_hyro() {
            if let Some(snapshot) = &mut self.account.snapshot {
                snapshot.orders = Some(join.rows);
            }
            self.finish_hyro_snapshot(cx);
            return;
        }
        if join.revision != self.account.revision {
            self.fetch_orders(cx);
            return;
        }
        self.account.orders_snapshot_version += 1;
        let admitted_parents: HashSet<String> = join
            .rows
            .iter()
            .map(|r| parent_order_id(&r.orders[0].id))
            .filter(|id| !join.rejected.conflicts(*id))
            .map(str::to_owned)
            .collect();
        let kept = |id: &String| {
            join.rejected.holds(parent_order_id(id))
                && !admitted_parents.contains(parent_order_id(id))
        };
        // Route metadata changes with its rows, after the commit says which
        // symbols this read may replace (a refused symbol keeps both).
        let route_symbols: HashMap<String, String> = cx
            .store
            .orders()
            .iter()
            .map(|o| (o.id.clone(), o.symbol.clone()))
            .collect();
        let mut bound_new: Vec<(String, String)> = Vec::new();
        let mut created_new: Vec<(String, u64)> = Vec::new();
        let mut trailing_new: Vec<(String, String)> = Vec::new();
        let mut priced: Vec<(String, String)> = Vec::new();
        let mut orders = Vec::new();
        for mut mapped in join.rows {
            if join
                .rejected
                .conflicts(parent_order_id(&mapped.orders[0].id))
            {
                continue;
            }
            if self.stale_terminal_snapshot(&mapped) {
                continue;
            }
            // Rows parsed before a seed or tick that has since landed are relabelled here.
            if mapped.unpriced_tpsl || (mapped.price_typed && self.tickers_narrowed(cx.store)) {
                let kind = priced_tpsl_kind(&mapped.orders[0], cx.store);
                let order = &mut mapped.orders[0];
                order.kind = kind.unwrap_or(order.kind);
                if kind.is_some() && !self.ticker_unstreamed(cx.store, &order.symbol) {
                    priced.push((order.id.clone(), order.symbol.clone()));
                } else {
                    // Queued here, for its first tick: another read may have cleared it.
                    self.account.unpriced_tpsl.insert(order.id.clone());
                }
            }
            let identity = || (mapped.orders[0].id.clone(), mapped.orders[0].symbol.clone());
            if mapped.position_bound {
                if let Some(created) = mapped.created {
                    created_new.push((mapped.orders[0].id.clone(), created));
                }
                bound_new.push(identity());
            }
            if mapped.trailing_profit {
                trailing_new.push(identity());
            }
            orders.extend(mapped.orders);
        }
        // Rows the stream or a command touched after the reads went out are
        // newer than the snapshot.
        let fresh: HashMap<&str, &Order> = cx
            .store
            .orders()
            .iter()
            .filter(|o| self.owns_symbol(&o.symbol) && o.last_update > join.issued_at)
            .map(|o| (o.id.as_str(), o))
            .collect();
        let mut merged: Vec<Order> = orders
            .into_iter()
            .map(|o| match fresh.get(o.id.as_str()) {
                Some(newer) => (*newer).clone(),
                None => o,
            })
            .collect();
        for (id, order) in &fresh {
            if !merged.iter().any(|o| o.id == *id) {
                merged.push((*order).clone());
            }
        }
        for order in cx.store.orders().iter().filter(|o| {
            self.owns_symbol(&o.symbol)
                && join.rejected.holds(parent_order_id(&o.id))
                && !admitted_parents.contains(parent_order_id(&o.id))
        }) {
            if !merged.iter().any(|o| o.id == order.id) {
                merged.push(order.clone());
            }
        }
        for (id, detail) in &join.unsupported {
            let known = cx.store.order(id).filter(|o| self.owns_symbol(&o.symbol));
            if let Some(order) = known
                && !merged.iter().any(|o| o.id == *id)
            {
                merged.push(order.clone());
            }
            self.account.unsupported_logged.report(
                cx,
                id.clone(),
                Level::Error,
                if known.is_some() {
                    format!(
                        "Bybit order {id} has an unsupported type ({detail}); its last known state is kept"
                    )
                } else {
                    format!("Bybit order {id} has an unsupported type ({detail}) and is not shown")
                },
            );
        }
        // This category's rows and the cover its read proves, together: a symbol
        // whose rows changed after the read went out keeps them, and a newer
        // committed read of this category refuses this one whole.
        // Public startup can degrade options, but an account order cover
        // must still wait for every enabled product's order census.
        let account: Vec<&str> = self
            .categories()
            .into_iter()
            .map(Category::as_str)
            .collect();
        // Rows the read could not map commit nothing new and prove no cover:
        // a rejected row's market, or any account-wide when it names none.
        let mut unproven = join.rejected.unproven().to_vec();
        if !join.unsupported.is_empty() {
            unproven.push(String::new());
        }
        let committed = cx.commit_orders_read(
            safe_cex_engine::order_read_cover::OrderReadScope::Account {
                key: self.category.as_str(),
                account: &account,
            },
            |symbol| self.owns_symbol(symbol),
            merged,
            &unproven,
        );
        // Nothing else would list the dropped rows again.
        self.account.orders_refused = committed.clone().unwrap_or_else(|| vec![String::new()]);
        if let Some(refused) = committed {
            let refused_id = |id: &String| {
                route_symbols
                    .get(id)
                    .is_some_and(|symbol| refused.contains(symbol))
            };
            let replace = |held: &mut HashSet<String>, new: Vec<(String, String)>| {
                held.retain(|id| refused_id(id) || kept(id));
                held.extend(
                    new.into_iter()
                        .filter(|(_, symbol)| !refused.contains(symbol))
                        .map(|(id, _)| id),
                );
            };
            replace(&mut self.account.position_bound, bound_new);
            self.account.created.extend(created_new);
            let bound = &self.account.position_bound;
            self.account.created.retain(|id, _| bound.contains(id));
            replace(&mut self.account.trailing_profit, trailing_new);
            for (id, symbol) in priced {
                if !refused.contains(&symbol) {
                    self.account.unpriced_tpsl.remove(&id);
                }
            }
        }
        self.orders_loaded.insert(self.category);
        if self
            .required_categories()
            .iter()
            .all(|c| self.orders_loaded.contains(c))
        {
            cx.store.set_orders_loaded();
        }
        // A committed, wholly admitted fresh read clears the engine's
        // uncertain-write fence once no product's order read is still out.
        if self.account.orders.is_none()
            && self.account.orders_read_proves()
            && self
                .products
                .iter()
                .all(|state| state.account.orders.is_none() && state.account.orders_read_proves())
        {
            // Only the markets of rejected rows, and those a read left out, stay fenced.
            let mut unproven = join.rejected.unproven().to_vec();
            unproven.extend(self.account.orders_refused.iter().cloned());
            for state in &self.products {
                unproven.extend(
                    state
                        .account
                        .orders_stale_unproven
                        .iter()
                        .flatten()
                        .chain(&state.account.orders_refused)
                        .cloned(),
                );
            }
            cx.orders_reconciled_except(&unproven, u64::MAX);
        }
    }

    /// A read issued before an acknowledged setting cannot publish old rails.
    pub(crate) fn note_leverage_ack(&mut self) {
        self.account.settings_version = self.account.settings_version.wrapping_add(1);
        // Hyro owns an atomic snapshot guarded by note_hyro_write/revision.
        if self.variant.is_hyro() {
            return;
        }
        self.account.position_version = self.account.position_version.wrapping_add(1);
        self.account.positions_follow_up |= self.account.positions.is_some();
    }

    pub(crate) fn refresh_after_mode_change(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.settings_version = self.account.settings_version.wrapping_add(1);
        // A response issued before the switch cannot restore the old mode.
        self.account.position_version += 1;
        if self.category == Category::Inverse {
            self.account.position_modes.clear();
        }
        self.account.positions_follow_up |= self.account.positions.is_some();
        self.account.position_modes.retain(|symbol, _| {
            cx.store
                .market(symbol)
                .is_some_and(|market| market.quote != "USDT")
        });
        self.fetch_positions(cx);
    }

    /// Commit the positions snapshot once every settle coin is in.
    fn finish_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(join) = &self.account.positions else {
            return;
        };
        if !join.failed && join.pending > 0 {
            return;
        }
        let mut join = self.account.positions.take().expect("checked above");
        Self::finish_read_root(cx, join.root.take(), &join.legs);
        if std::mem::take(&mut self.account.positions_follow_up) {
            self.fetch_positions(cx);
        }
        if join.failed {
            if self.variant.is_hyro() {
                self.hyro_read_failed(cx, "positions reconciliation failed");
                return;
            }
            self.positions_clean.remove(&self.category);
            cx.store.invalidate_positions();
            let error = self
                .account
                .read_error
                .take()
                .unwrap_or_else(|| VenueError::new("Bybit positions: unusable page cursor"));
            let key = category_code(self.category);
            self.fresh_positions
                .failed(cx, key, join.generation, &error);
            self.read_fresh_positions_again(cx, join.generation);
            return;
        }
        if self.variant.is_hyro() {
            if let Some(snapshot) = &mut self.account.snapshot {
                snapshot.positions = Some(join.rows);
                snapshot.unlisted = join.unlisted;
            }
            self.finish_hyro_snapshot(cx);
            return;
        }
        if join.version != self.account.position_version {
            // A stream event landed after these reads went out; it is newer.
            self.read_fresh_positions_again(cx, join.generation);
            return;
        }
        // Issued too soon after a symbol's frame: this read cannot speak for it.
        // The times stay: a close's own read may have gone out before the frame.
        let frames = self.account.position_frames_at.iter();
        let frame_guarded: HashSet<String> = frames
            .filter(|(_, at)| join.issued_at - **at < POSITION_FRAME_GUARD_MS)
            .map(|(symbol, _)| symbol.clone())
            .collect();
        let frame_held = !frame_guarded.is_empty();
        let frame_guarded = |symbol: &str| frame_guarded.contains(symbol);
        let mut best = best_positions(
            join.rows
                .into_iter()
                .filter(|r| {
                    !join.rejected.conflicts(&r.position.symbol)
                        && !frame_guarded(&r.position.symbol)
                })
                .collect(),
        );
        // Unknown neighbors cannot prove a same-symbol mode transition. Keep
        // that symbol coherent while unrelated authoritative symbols progress.
        if join.rejected.unidentified() {
            best.retain(|r| {
                !cx.store.positions().iter().any(|old| {
                    old.symbol == r.position.symbol && old.position_mode != r.position.position_mode
                })
            });
        }
        if !best.is_empty() {
            for row in &best {
                if let Some(mode) = row.position.position_mode {
                    self.account
                        .position_modes
                        .insert(row.position.symbol.clone(), mode == PositionMode::Hedged);
                }
            }
            cx.store.set_hedged(self.any_hedged());
        }
        for row in &best {
            if row.position.leverage > 0.0 {
                cx.store.update_setting(&row.position.symbol, |setting| {
                    position_leverage(setting, &row.position);
                    setting.margin_type = row.position.margin_type;
                });
            }
        }
        let mut greek_rows = cx
            .store
            .position_greeks()
            .unwrap_or_default()
            .iter()
            .filter(|row| {
                cx.store.position(&row.position_id).is_some_and(|position| {
                    !self.owns_symbol(&position.symbol)
                        || frame_guarded(&position.symbol)
                        || (join.rejected.holds(&position.symbol)
                            && !best.iter().any(|r| r.position.id == position.id))
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        for row in &best {
            if row.position.contracts != 0.0
                && let Some(greeks) = &row.greeks
            {
                greek_rows.push(PositionGreeks {
                    position_id: row.position.id.clone(),
                    greeks: greeks.clone(),
                });
            }
        }
        let category = self.category;
        let spot = self.variant.is_spot();
        for row in &best {
            self.resize_wallet_mark(cx.store, &row.position, row.mark);
        }
        cx.store.update_positions(|position| {
            if (spot || Category::for_symbol(&position.symbol) == category)
                && !join.rejected.holds(&position.symbol)
                && !frame_guarded(&position.symbol)
            {
                position.contracts = 0.0;
                position.notional = 0.0;
            }
        });
        // A read's rows were valued when it was sent: a ticker seen since is newer.
        for row in best {
            let at = if row.marked_on_arrival {
                cx.now
            } else {
                join.issued_at
            };
            self.value_at(&row.position.id, row.mark, at);
            cx.store.upsert_position(row.position);
        }
        if self.category_enabled(Category::Option) {
            cx.store.set_position_greeks(greek_rows);
        }
        self.positions_loaded.insert(self.category);
        if !join.rejected.any() && !frame_held {
            self.positions_clean
                .insert(self.category, join.unlisted.clone());
        } else {
            self.positions_clean.remove(&self.category);
        }
        if self
            .required_categories()
            .iter()
            .all(|c| self.positions_loaded.contains(c))
        {
            cx.store.set_positions(cx.store.positions().to_vec());
            let account: Vec<_> = self
                .required_categories()
                .into_iter()
                .map(Category::as_str)
                .collect();
            let categories = self.categories();
            let missing: Vec<String> = categories
                .iter()
                .filter_map(|c| self.positions_clean.get(c))
                .flatten()
                .cloned()
                .collect();
            cx.store.reconcile_positions_part(
                !self.option_degraded
                    && categories
                        .iter()
                        .all(|c| self.positions_clean.contains_key(c)),
                &missing,
                self.category.as_str(),
                &account,
            );
        }
        // A REST wallet read sent with this read and landing while it was out saw
        // these rows as the read did: they are its base, at the read's own marks and
        // PnL, never a later tick. A push is newer than both and keeps its own.
        // A wallet without a base yet (one pushed before positions loaded) takes it here.
        if self.wallet_values.is_none()
            || self.wallet_arrived_at >= join.issued_at
                && (self.wallet_sent_at - join.issued_at).abs() <= CONCURRENT_READ_MS
        {
            self.recapture_from_read(cx.store, join.issued_at, category, spot);
        }
        self.admit_new_rows(cx.store);
        self.commit_balance(cx);
        let key = category_code(self.category);
        if join.rejected.any() {
            let error = VenueError::new("Bybit positions: a row could not be mapped");
            self.fresh_positions
                .failed(cx, key, join.generation, &error);
        } else if !frame_held {
            self.fresh_positions
                .committed(cx, key, join.generation, &join.unlisted);
        }
        self.read_fresh_positions_again(cx, join.generation);
    }

    /// The engine's typed cause of a failed read, for the command it answers.
    pub(crate) fn keep_read_error(&mut self, then: &Then, error: &VenueError) {
        if self.variant.is_hyro() || matches!(then, Then::Account(Request::Positions { .. })) {
            self.account.read_error = Some(error.clone());
        }
    }

    /// `readPositions`: wait on every product's next read. A read already out
    /// may predate the close, so it is followed by a new one, never joined.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        let selected = self.category;
        let mut legs = Vec::new();
        let mut started = !self.credentials_rejected;
        for category in self.required_categories() {
            self.select_category(category);
            started &= self.account.started;
            legs.push((
                category_code(category),
                self.account.positions_generation + 1,
            ));
        }
        self.select_category(selected);
        if !started {
            let error =
                VenueError::new("Bybit account is not loaded").kind(ErrorKind::InvalidInput);
            safe_cex_engine::fresh_positions::refuse(cx, error);
            return;
        }
        if !self.fresh_positions.admit(cx, legs) {
            return;
        }
        for category in self.required_categories() {
            self.select_category(category);
            if self.variant.is_hyro() {
                self.reconcile_hyro_snapshot(cx);
            } else {
                self.account.positions_follow_up = self.account.positions.is_some();
                self.fetch_positions(cx);
            }
        }
        self.select_category(selected);
    }

    /// A read that left a waiter on this product is followed: at once when it
    /// predates the waiter, else once a stream frame's guard can have passed.
    fn read_fresh_positions_again(&mut self, cx: &mut Cx<'_, Pending>, generation: u32) {
        let key = category_code(self.category);
        if self.fresh_positions.predates(key, generation) {
            self.fetch_positions(cx);
        } else if self.fresh_positions.owed(key) && self.fresh_positions_timer.is_none() {
            self.fresh_positions_timer = Some(cx.set_timer(FRESH_POSITIONS_RETRY_MS));
        }
    }

    pub(crate) fn retry_fresh_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        let selected = self.category;
        for category in self.required_categories() {
            self.select_category(category);
            if self.fresh_positions.owed(category_code(category)) {
                self.fetch_positions(cx);
            }
        }
        self.select_category(selected);
    }
}

fn best_positions(rows: Vec<MappedPosition>) -> Vec<MappedPosition> {
    let mut best: Vec<MappedPosition> = Vec::new();
    for row in rows {
        match best
            .iter_mut()
            .find(|existing| existing.position.id == row.position.id)
        {
            Some(existing) => {
                if row.score > existing.score
                    || (row.score == existing.score && row.updated > existing.updated)
                {
                    *existing = row;
                }
            }
            None => best.push(row),
        }
    }
    best
}

/// The next page's cursor, if the venue named one and this page was not empty.
fn next_cursor(body: &str, current: &str, empty_page: bool) -> Option<String> {
    if empty_page {
        return None;
    }
    serde_json::from_str::<PageEnvelope>(body)
        .ok()?
        .result?
        .next_page_cursor
        .map(|c| c.into_owned())
        .filter(|c| !c.is_empty() && c != current)
}

/// One execution is one fill: its own quantity at its own price.
fn on_execution(cx: &mut Cx<'_, Pending>, row: &ExecutionRow<'_>, account: &mut AccountState) {
    if !matches!(
        row.exec_type.as_deref(),
        Some("Trade" | "AdlTrade" | "BustTrade")
    ) {
        return;
    }
    let amount = or_zero(&row.exec_qty);
    let price = or_zero(&row.exec_price);
    let Some(side) = order_side(row.side.as_deref())
        .filter(|_| amount.is_finite() && amount > 0.0 && price.is_finite() && price > 0.0)
    else {
        return;
    };
    // Legacy frames without an execution ID cannot be deduplicated safely.
    let execution = present(&row.exec_id);
    if let Some(id) = execution {
        let key = (row.symbol.to_string(), id.to_owned());
        if !account.executions.insert(key.clone()) {
            return;
        }
        account.recent_executions.push_back(key);
        while account.recent_executions.len() > EXECUTION_CACHE_LIMIT {
            if let Some(old) = account.recent_executions.pop_front() {
                account.executions.remove(&old);
            }
        }
    }
    cx.fill(Fill {
        id: execution.map(str::to_owned),
        order_id: row.order_id.to_string(),
        symbol: row.symbol.to_string(),
        side,
        price,
        amount,
    });
}

/// What one failed Hyro reconciliation read does to the private session.
#[derive(Debug, PartialEq, Eq)]
enum HyroFailure {
    /// Keep the stream; the next tick re-reads. `counts` spends the streak.
    Retry {
        counts: bool,
    },
    Reconnect,
}

/// `transient`: this failure was transport or venue, not content (a local
/// refusal's own failure is transient). `local`: this snapshot had a read the
/// engine refused before any I/O; it waives the streak, never content.
fn hyro_failure(ready: bool, transient: bool, local: bool, streak: u8) -> HyroFailure {
    if ready && transient && (local || streak < 3) {
        HyroFailure::Retry { counts: !local }
    } else {
        HyroFailure::Reconnect
    }
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self {
            Self::Wallet { .. } => S::BALANCE,
            Self::Positions { .. } => S::POSITIONS,
            Self::Orders { .. } => S::ORDERS,
            Self::AccountInfo => S::ACCOUNT,
            _ => S::NONE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wallet_without_unified_aggregates_keeps_coin_free_until_the_next_wallet() {
        // Classic (CONTRACT) wallets carry coin rows only; their free excludes PnL.
        let account: WalletAccount<'_> = serde_json::from_str(
            r#"{"accountType":"CONTRACT","coin":[{"coin":"USDT","equity":"1010","walletBalance":"1000","totalPositionIM":"95","totalOrderIM":"0","locked":"0","bonus":"0"}]}"#,
        )
        .unwrap();
        let wallet = Wallet::from_wire(&account);
        let (read, moved) = (
            wallet.balance(10.0, Some(10.0), 0.0),
            wallet.balance(30.0, Some(10.0), 20.0),
        );
        assert_eq!((moved.free, moved.used), (read.free, read.used));
        assert_eq!((read.free, moved.upnl), (905.0, 30.0));
    }

    /// TEAL-1293, read live 2026-12-27 with the figures replaced: Bybit sends no `free` and leaves
    /// `availableToWithdraw` empty, so what a Spot sell can spend is the wallet less what is locked.
    #[test]
    fn a_bought_spot_coin_is_free_less_what_is_locked() {
        for (locked, free) in [("0", 0.999), ("0.5", 0.499), ("0.999", 0.0)] {
            let json = serde_json::json!({"accountType":"UNIFIED", "totalInitialMargin":"0", "totalAvailableBalance":"500",
                "coin":[{"coin":"LTC", "equity":"0.999", "walletBalance":"0.999", "usdValue":"99.9", "locked":locked,
                    "bonus":"0", "availableToWithdraw":"", "availableToBorrow":"", "totalOrderIM":"0",
                    "totalPositionIM":"0", "borrowAmount":"0.000000000000000000", "spotBorrow":"0",
                    "marginCollateral":true, "collateralSwitch":true}]})
            .to_string();
            let account: WalletAccount<'_> = serde_json::from_str(&json).unwrap();
            let wallet = Wallet::from_wire(&account);
            let coins = SpotCoin::all(&account);
            let read = coins[0].free(&wallet, MarginType::Cross).unwrap();
            assert!((read - free).abs() < 1e-12, "locked {locked}: {read}");
        }
    }

    #[test]
    fn hyro_failure_retries_transients_until_the_streak_and_never_counts_local_refusals() {
        use HyroFailure::{Reconnect, Retry};
        // (ready, transient, local, streak)
        assert_eq!(hyro_failure(true, true, false, 0), Retry { counts: true });
        assert_eq!(hyro_failure(true, true, false, 3), Reconnect);
        assert_eq!(hyro_failure(true, true, true, 3), Retry { counts: false });
        assert_eq!(
            hyro_failure(true, false, false, 0),
            Reconnect,
            "content reconnects"
        );
        assert_eq!(
            hyro_failure(false, true, false, 0),
            Reconnect,
            "not ready yet"
        );
        assert_eq!(
            hyro_failure(false, true, true, 0),
            Reconnect,
            "not ready yet"
        );
    }

    /// dazzy3 on #2106: a local refusal earlier in the snapshot never turns
    /// this read's content failure into a retry; bad content reconnects now.
    #[test]
    fn hyro_content_failure_reconnects_even_after_a_local_refusal() {
        assert_eq!(hyro_failure(true, false, true, 0), HyroFailure::Reconnect);
    }

    #[test]
    fn recognizes_inverse_symbols() {
        assert!(is_inverse_symbol("BTCUSD"));
        assert!(is_inverse_symbol("ETHUSDZ26"));
        assert!(!is_inverse_symbol("BTCUSDT"));
        assert!(!is_inverse_symbol("ETHUSDC"));
        assert!(!is_inverse_symbol("BTC-26DEC25"));
        assert!(!is_inverse_symbol("BTCUSD中"));
        assert_eq!(subtract(1000.1, 0.2), 999.9);
    }
    #[test]
    fn usdc_without_a_positive_public_mark_retains_native_unrealised_pnl() {
        use safe_cex_engine::model::{Limits, Market, MinMax, Precision, Ticker};
        let market = Market {
            id: "ETHUSDC".into(),
            symbol: "ETHUSDC".into(),
            pretty_symbol: None,
            base: "ETH".into(),
            quote: "USDC".into(),
            active: true,
            precision: Precision {
                amount: 0.01,
                price: 0.01,
            },
            limits: Limits {
                amount: MinMax {
                    min: 0.01,
                    max: 1000.0,
                },
                leverage: MinMax {
                    min: 1.0,
                    max: 100.0,
                },
                price: None,
            },
            contract_size: Some(1.0),
            is_expiring: Some(false),
            is_inverse: Some(false),
            is_spot: Some(false),
            is_perpetual: Some(true),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        };
        let native: PositionRow<'_> = serde_json::from_str(r#"{"symbol":"ETHUSDC","size":"2","avgPrice":"100","markPrice":"110","positionValue":"220","unrealisedPnl":"7","positionIdx":0,"side":"Buy","leverage":"10"}"#).unwrap();
        for mark in [None, Some(0.0), Some(115.0)] {
            let mut store = Store::default();
            store.set_markets(vec![market.clone()]);
            if let Some(mark) = mark {
                store.set_tickers(vec![Ticker {
                    id: "ETHUSDC".into(),
                    symbol: "ETHUSDC".into(),
                    mark,
                    ..Default::default()
                }]);
            }
            let mapped = map_position(&native, &store, MarginType::Cross, 1000.0, false).position;
            assert_eq!(mapped.contracts, 2.0);
            assert_eq!(
                mapped.unrealized_pnl,
                if mark == Some(115.0) { 30.0 } else { 7.0 }
            );
            assert!(mapped.notional > 0.0);
        }
    }
}

#[cfg(test)]
mod row_class_tests {
    use super::*;

    #[test]
    fn normalized_stops_retain_native_scope() {
        for symbol in ["BTCUSDT", "BTCUSD"] {
            for (mode, scope) in [
                (Some("Full"), Some(StopScope::Position)),
                (Some("Partial"), Some(StopScope::Position)),
                (None, None),
                (Some("Future"), None),
            ] {
                let mut value = serde_json::json!({"orderId":"stop", "symbol":symbol,
                    "side":"Sell", "orderType":"Market", "orderStatus":"Untriggered",
                    "stopOrderType":"StopLoss", "qty":"2", "leavesQty":"2",
                    "triggerPrice":"80", "reduceOnly":true, "closeOnTrigger":true});
                if let Some(mode) = mode {
                    value["tpslMode"] = mode.into();
                }
                let json = value.to_string();
                let row: OrderRow<'_> = serde_json::from_str(&json).unwrap();
                let mapped = map_order(&row, &Store::default(), 1., false).unwrap();
                assert_eq!(
                    mapped.orders[0]
                        .extra
                        .as_ref()
                        .and_then(|extra| extra.stop_scope),
                    scope
                );
                assert_eq!(
                    mapped.orders[0].amount,
                    if mode == Some("Full") { 0. } else { 2. }
                );
                assert_eq!(mapped.orders[0].close, Some(mode == Some("Full")));
                let hyro = map_order(&row, &Store::default(), 1., true).unwrap();
                // Its live push has no mode, and `StopLoss` alone names the whole position.
                let whole = mode.is_none() || mode == Some("Full");
                assert_eq!(hyro.orders[0].amount, if whole { 0. } else { 2. });
                assert_eq!(hyro.orders[0].close, Some(true));
                assert_eq!(
                    hyro.orders[0]
                        .extra
                        .as_ref()
                        .and_then(|extra| extra.stop_scope),
                    None
                );
            }
        }
    }

    /// TEAL-963: Bybit's empty or `0` stopLoss says the entry has no stop; an absent
    /// field, a priced stop or a HyroTrader row says nothing more.
    #[test]
    fn empty_or_zero_stop_loss_marks_the_entry_as_having_no_stop() {
        for (stop_loss, absent) in [
            (Some(""), true),
            (Some("0"), true),
            (Some("0.00"), true),
            (None, false),
            (Some("95"), false),
        ] {
            let mut value = serde_json::json!({"orderId":"entry", "symbol":"BTCUSDT",
                "side":"Buy", "orderType":"Limit", "orderStatus":"New", "qty":"1",
                "leavesQty":"1", "price":"100", "stopOrderType":"", "reduceOnly":false,
                "closeOnTrigger":false});
            if let Some(stop_loss) = stop_loss {
                value["stopLoss"] = stop_loss.into();
            }
            let json = value.to_string();
            let row: OrderRow<'_> = serde_json::from_str(&json).unwrap();
            let flag = |mapped: &Mapped| {
                mapped.orders[0]
                    .extra
                    .as_ref()
                    .is_some_and(|extra| extra.stop_loss_absent)
            };
            let mapped = map_order(&row, &Store::default(), 1., false).unwrap();
            assert_eq!(flag(&mapped), absent, "{stop_loss:?}");
            assert_eq!(mapped.orders[0].stop_loss, None);
            assert_eq!(
                mapped.orders.len(),
                if stop_loss == Some("95") { 2 } else { 1 }
            );
            assert!(mapped.orders[1..].iter().all(|leg| {
                !leg.extra
                    .as_ref()
                    .is_some_and(|extra| extra.stop_loss_absent)
            }));
            assert!(!flag(
                &map_order(&row, &Store::default(), 1., true).unwrap()
            ));
        }
    }

    #[test]
    fn close_on_trigger_stop_is_sized_reduce_only_and_standalone() {
        let json = r#"{"orderId":"stop", "symbol":"BTCUSDT", "side":"Sell",
            "orderType":"Market", "orderStatus":"Untriggered", "stopOrderType":"Stop",
            "qty":"2", "leavesQty":"2", "triggerPrice":"80", "reduceOnly":false,
            "closeOnTrigger":true}"#;
        let row: OrderRow<'_> = serde_json::from_str(json).unwrap();
        let mapped = map_order(&row, &Store::default(), 1., false).unwrap();
        assert!(mapped.orders[0].reduce_only);
        assert_eq!(mapped.orders[0].close, Some(false));
        assert_eq!(mapped.orders[0].amount, 2.);
        assert_eq!(
            mapped.orders[0]
                .extra
                .as_ref()
                .and_then(|extra| extra.stop_scope),
            Some(StopScope::Standalone)
        );
    }

    #[test]
    fn virtual_attached_legs_retain_scope_without_marking_the_entry() {
        for (symbol, mode, scope) in [
            ("BTCUSDT", "Full", StopScope::Position),
            ("BTCUSDT", "Partial", StopScope::Position),
            ("BTCUSD", "Full", StopScope::Position),
            ("BTCUSD", "Partial", StopScope::Position),
        ] {
            let inverse = symbol == "BTCUSD";
            let json = serde_json::json!({"orderId":"entry", "symbol":symbol,
                "side":"Buy", "orderType":"Limit", "orderStatus":"New",
                "qty":"2", "leavesQty":"2", "price":"100", "stopLoss":"80",
                "takeProfit":"120", "tpslMode":mode})
            .to_string();
            let row: OrderRow<'_> = serde_json::from_str(&json).unwrap();
            let mapped = map_order(&row, &Store::default(), 1., false).unwrap();
            assert_eq!(mapped.orders.len(), 3);
            assert_eq!(
                mapped.orders[0]
                    .extra
                    .as_ref()
                    .and_then(|extra| extra.stop_scope),
                None
            );
            for leg in &mapped.orders[1..] {
                let native = inverse.then_some(2.);
                assert_eq!(leg.extra.as_ref().unwrap().remaining_native, native);
                assert_eq!(leg.extra.as_ref().unwrap().remaining_notional, native);
                assert_eq!(
                    leg.extra.as_ref().and_then(|extra| extra.stop_scope),
                    Some(scope)
                );
            }
        }
    }

    /// TEAL-1286: a trigger entry with its own stop carries the stop's `tpslMode`. It stays an opening order, never a
    /// position's stop, and its stop is read as its leg.
    #[test]
    fn a_trigger_entry_with_its_own_stop_opens_and_its_stop_is_its_leg() {
        let rows = include_str!("wire_rows/live-entry-stops.jsonl");
        let live = rows.lines().next().unwrap();
        let mapped = |json: &str, hyro| {
            let row: OrderRow<'_> = serde_json::from_str(json).unwrap();
            map_order(&row, &Store::default(), 1., hyro).unwrap()
        };
        for (symbol, mode) in [
            ("BTCUSDT", "Partial"),
            ("BTCUSDT", "Full"),
            ("BTCUSD", "Partial"),
        ] {
            let json = live.replace("BTCUSDT", symbol).replace("Partial", mode);
            let row = mapped(&json, false);
            assert!(!row.position_bound, "{symbol} {mode}");
            let [entry, stop] = &row.orders[..] else {
                panic!("the entry and its stop: {:?}", row.orders);
            };
            assert_eq!(
                (entry.kind, entry.side, entry.price, entry.amount),
                (OrderType::Conditional, OrderSide::Buy, 110., 1.)
            );
            assert!(!entry.reduce_only);
            assert_eq!(entry.close, Some(false));
            let scope = |order: &Order| order.extra.as_ref().and_then(|extra| extra.stop_scope);
            assert_eq!(scope(entry), None);
            assert_eq!(
                (stop.kind, stop.side, stop.price),
                (OrderType::StopLoss, OrderSide::Sell, 104.)
            );
            assert_eq!(stop.parent_id.as_deref(), Some("trigger-entry"));
            assert_eq!(scope(stop), Some(StopScope::Position));
        }
        // A closing `Stop` row keeps its reading, and HyroTrader's rows were not measured.
        let closing = live.replace("\"reduceOnly\":false", "\"reduceOnly\":true");
        for (json, hyro) in [(closing.as_str(), false), (live, true)] {
            assert_eq!(mapped(json, hyro).orders[0].kind, OrderType::StopLoss);
        }
    }

    #[test]
    fn documented_stop_order_types_map() {
        assert_eq!(order_type("MmRateClose"), Some(OrderType::StopLoss));
    }

    #[test]
    fn a_null_list_counts_only_on_success() {
        let null = r#"{"retCode":0,"result":{"list":null}}"#;
        assert!(success_with_null_list(null));
        assert!(valid_snapshot_list(null, "", None));
        assert!(!success_with_null_list(
            r#"{"retCode":10001,"result":{"list":null}}"#
        ));
        assert!(!success_with_null_list(
            r#"{"retCode":0,"result":{"list":[]}}"#
        ));
    }

    #[test]
    fn a_wallet_with_null_coins_still_decodes() {
        let row: crate::wire::WalletAccount<'_> =
            serde_json::from_str(r#"{"accountType":"UNIFIED","coin":null}"#).unwrap();
        assert!(row.coin.is_empty());
    }
}

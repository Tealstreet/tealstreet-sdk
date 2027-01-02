//! TS: `packages/cli-core/src/order/enforcedRisk/` (`gate.ts` `admitGated` and `gateCliAlgoStart`,
//! the book `book.ts` builds and `ledger.ts`' reads of it). The host (settings read, account,
//! report), the trade (a [`TradeRead`] and the running algos) and the account's ledger are plain
//! inputs; the line the host reports and the ledger the decision wrote come back with the answer.

use std::rc::Rc;

use safe_cex_algos::AlgoStore;
use safe_cex_num::{math_max, math_min};
use serde::{Deserialize, Serialize};

use crate::attached_legs::fold_attached_legs;
use crate::core::budget::read_enforced_risk_budget;
use crate::core::decide::{enforce_opening_risk, executes_at_once};
use crate::currency::{RiskCurrencyContext, native_position_size, risk_currency_of};
use crate::host::maintainer::CorePricing;
use crate::host::messages as host_messages;
use crate::host::opening::{
    OpeningDecision, OpeningOptions, auto_stop_worded, decide_enforced_risk_opening,
};
use crate::host::saved_max_loss::SavedMaxLoss;
use crate::host::state::{
    AutoStopState, HostPosition, is_full_stop, keeps_full_stop_on, stop_trigger_of,
};
use crate::landed_fills::LandedFills;
use crate::port::{StoreExtras, TradeRead, read_trade};
use crate::reservations::{
    NewReservation, ReservationBaseline, ReservationLeg, ReservationLegPositions, Reservations,
    RestingOptions, absorb_fills, confirm_landed, no_reservations, on_trade, open_fill_journal,
    reserve_resting_entries, reserve_send, with_reservations, without_sends,
};
use crate::settings::{
    AccountPolicy, EnforcedPolicy, MaxLoss, ModeSettings, PlannedStops, planned_stop_for,
    resolve_enforced_risk_account,
};
use crate::types::{
    Book, Candidate, Decision, GateMode, Leg, Market, NotSentOutcome, Order, OrderSide,
    OrderStatus, OrderType, Outcome, PerSide, Position, PositionMode, PositionSide, Refusal,
    Send as SendPart, SendReserve, SentOutcome, StopState, WorkingEntry,
};
use crate::venues::{entry_stop_refused_on, market_entry_stop_limit, partial_stop_minimum};

/// TS: CliEnforcedRiskSettingsRead. `known`: the signed-in user's synced setting as last read;
/// `off`: not signed in, or never read for this user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum SettingsRead {
    #[serde(rename_all = "camelCase")]
    Known {
        settings: ModeSettings,
        planned_stops: PlannedStops,
    },
    Off,
}

/// TS: CliEnforcedRiskHost, as the facts the gate reads from it. `report` is the gate's answer.
#[derive(Clone, Debug, PartialEq)]
pub struct CliHost {
    pub settings: SettingsRead,
    /// `accountOf(exchange)`: the saved account name the exchange runs.
    pub account: Option<String>,
}

/// A chase the CLI's chaser manager runs on this exchange.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningChase {
    pub id: String,
    pub symbol: String,
    pub side: OrderSide,
    #[serde(default)]
    pub reduce_only: bool,
    /// Set on a TWAP's own chase children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub twap_id: Option<String>,
    #[serde(default)]
    pub is_stopped: bool,
    pub remaining_size: f64,
}

/// A TWAP the CLI's TWAP manager runs on this exchange.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningTwap {
    pub id: String,
    pub symbol: String,
    pub side: OrderSide,
    #[serde(default)]
    pub reduce_only: bool,
    /// `state.status === TwapStatus.Completed`.
    #[serde(default)]
    pub completed: bool,
    /// `state.ordersSizes`: the slices still to send.
    #[serde(default)]
    pub orders_sizes: Vec<f64>,
    /// `state.inFlight?.size`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight: Option<f64>,
}

/// The CLI exchange the gate reads (TS `ExchangeLike`): `store.venue` is its name.
#[derive(Clone, Copy, Debug)]
pub struct CliExchange<'a> {
    pub store: &'a AlgoStore,
    pub extras: &'a StoreExtras,
    /// TS: hasFreshPositionsRead. The venue can prove its positions with a read issued now.
    pub fresh_positions_read: bool,
    /// This exchange's running chases and TWAPs, in their managers' order.
    pub chases: &'a [RunningChase],
    pub twaps: &'a [RunningTwap],
}

/// `CliAlgoStartInput.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlgoKind {
    #[serde(rename = "chase")]
    Chase,
    #[serde(rename = "TWAP")]
    Twap,
}

impl AlgoKind {
    fn text(self) -> &'static str {
        match self {
            AlgoKind::Chase => "chase",
            AlgoKind::Twap => "TWAP",
        }
    }
}

/// TS: CliAlgoStartInput. `native_size` is the whole algo's size.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliAlgoStartInput {
    pub symbol: String,
    pub side: OrderSide,
    pub native_size: f64,
    pub reduce_only: bool,
    pub kind: AlgoKind,
}

/// What `gateCliAlgoStart` decides.
#[derive(Clone, Debug, PartialEq)]
pub enum AlgoStart {
    /// Start this size; `report` is the line the host prints first (`host.report`), when sized down.
    Start {
        native_size: f64,
        report: Option<String>,
    },
    /// TS: EnforcedRiskRefusalError. Nothing starts.
    Refused(String),
}

/// TS: fillEventUnits' table. The unit of a venue's verified one-execution fill event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillEventUnits {
    Native,
    Base,
}

/// TS: fillEventUnits. `None` for a venue whose fill event is unverified.
pub fn fill_event_units(exchange_name: &str) -> Option<FillEventUnits> {
    match exchange_name {
        "bybit" | "bybitdemo" | "bybitinverse" | "bybitspot" | "hyrotrader" | "paper"
        | "bitrue" | "binance" | "binancepm" | "binancespot" | "hyperliquid"
        | "hyperliquidspot" | "grvt" | "asterdex" | "weex" | "backpack" | "paradex" => {
            Some(FillEventUnits::Native)
        }
        "okx" | "okxeu" | "okxdemo" | "okxeudemo" | "okxspot" | "okxdemospot" | "kucoin"
        | "blofin" | "mexc" => Some(FillEventUnits::Base),
        _ => None,
    }
}

/// TS: cliRiskMessages and its display helpers. Where web says the same thing the text matches it.
pub mod messages {
    use safe_cex_num::{js_number_string, js_to_precision, number_from_string};

    use super::AlgoKind;

    /// TS: displayLoss. Whole amounts in the risk currency, trimmed of float noise.
    pub fn display_loss(amount: f64) -> String {
        js_number_string(number_from_string(
            &js_to_precision(amount, 6.0).expect("precision is in 1..=100"),
        ))
    }

    /// TS: displaySize.
    pub fn display_size(size: f64) -> String {
        js_number_string(number_from_string(
            &js_to_precision(size, 12.0).expect("precision is in 1..=100"),
        ))
    }

    pub fn sized_down(from: f64, to: f64, max_loss: f64, currency: &str) -> String {
        format!(
            "Sized down from {} to {} to fit the max loss of {} {currency}.",
            display_size(from),
            display_size(to),
            display_loss(max_loss)
        )
    }

    pub fn sized_down_mode(from: f64, to: f64) -> String {
        format!(
            "Sized down from {} to {} to fit enforced risk mode.",
            display_size(from),
            display_size(to)
        )
    }

    pub fn close_only(reducing: f64, requested: f64, reason: &str) -> String {
        format!(
            "Sent only the closing {}. The new {} was not sent.{reason}",
            display_size(reducing),
            display_size(requested)
        )
    }

    pub fn below_minimum(max_loss: &str, sent: f64, minimum: f64) -> String {
        format!(
            "Not sent. Sized down to fit {max_loss}, this order would be {}, below the market's minimum of {}.",
            display_size(sent),
            display_size(minimum)
        )
    }

    pub fn max_loss_description(max_loss: f64, currency: &str) -> String {
        format!("the max loss of {} {currency}", display_loss(max_loss))
    }

    pub fn mode() -> String {
        "enforced risk mode".into()
    }

    pub fn flip_refused() -> String {
        "Not sent. Enforced risk mode would send this as a close and a new order in the other direction. Close the position first, then place the new order.".into()
    }

    pub fn stop_slot() -> String {
        "Not sent. Enforced risk mode sends this order with the stop loss it was checked against, and the order carries a different one. Remove the order’s own stop loss, or set the planned stop to it.".into()
    }

    /// A one-shot command's order that fits only once Auto SL has moved the position's stop.
    pub fn stops_must_move(max_loss: Option<f64>, currency: &str) -> String {
        let max_loss = match max_loss {
            Some(max_loss) => format!("the max loss of {} {currency}", display_loss(max_loss)),
            None => "the max loss".into(),
        };
        format!(
            "Not sent. With the stops in place now, this order could take the position past {max_loss}. Auto SL can move the stop only while the interactive CLI is running: start it and send the order there."
        )
    }

    /// Follows a refusal or a sizing that a held order (`cli_ledger::hold_unlisted`) caused.
    pub fn counts_held(symbol: &str) -> String {
        format!(
            " This counts a {symbol} order that disappeared while the connection was down and may have filled, until the exchange shows your {symbol} position or confirms there is none."
        )
    }

    pub fn not_sent(message: &str) -> String {
        format!("Not sent. {message}")
    }

    pub fn account_not_loaded() -> String {
        "Not sent. The account’s data is not loaded yet.".into()
    }

    pub fn account_unknown() -> String {
        "Not sent. Enforced risk mode cannot tell which saved account this order is for.".into()
    }

    pub fn cannot_confirm_fills(venue: &str, algo: Option<AlgoKind>) -> String {
        match algo {
            Some(kind) => {
                let algo = kind.text();
                format!(
                    "Not started. Enforced risk mode can't confirm fills on {venue} from the CLI yet, so it can't count this {algo} toward your max loss. A reduce-only {algo} still starts."
                )
            }
            None => format!(
                "Not sent. Enforced risk mode can't confirm fills on {venue} from the CLI yet, so it can't count this order toward your max loss. Place the order from the web app."
            ),
        }
    }

    pub fn resting_needs_stop() -> String {
        "The CLI can't attach a stop loss to a resting order yet.".into()
    }

    pub fn market_stop_unsupported() -> String {
        "Not sent. This venue can't place a stop loss with a market order, and enforced risk mode needs one to open this position.".into()
    }

    pub fn market_stop_oversized(max: f64) -> String {
        format!(
            "Not sent. This venue can't place a stop loss with a market order larger than {}, and enforced risk mode needs one to open this position.",
            display_size(max)
        )
    }

    pub fn algo_needs_stop(kind: AlgoKind) -> String {
        let kind = kind.text();
        format!(
            "Not started. A {kind} can't carry a stop loss, so under enforced risk mode an opening {kind} starts only beside a position whose stops already cover it. A reduce-only {kind} still starts."
        )
    }

    pub fn algo_sized_down(kind: AlgoKind, reason: &str) -> String {
        format!("{}: {reason}", kind.text())
    }
}

// the core's wording where the CLI, not the venue, is what cannot attach the stop
const CORE_RESTING_NEEDS_STOP: &str =
    "This venue can't attach a stop loss to a resting order of this type.";
const FLIP_REFUSED_PREFIX: &str =
    "Not sent: this order would flip the position, and its opening part is refused. ";
const FLIP_REFUSED_SUFFIX: &str = " A reduce-only close of the existing position goes through.";

/// TS: refusalText. The core's refusal as the CLI says it (`String.replace`: the first only). The venue's own limit
/// (`entry_stop_refused`) is left as the core words it.
pub fn refusal_text(message: &str, book: &Book) -> String {
    if book
        .entry_stop_refused
        .is_some_and(|refused| refused.resting)
    {
        return message.to_owned();
    }
    message.replacen(CORE_RESTING_NEEDS_STOP, &messages::resting_needs_stop(), 1)
}

/// TS: flipRefusalReason. Only the reason a flip's opening part was refused.
pub fn flip_refusal_reason(message: &str) -> String {
    if !(message.starts_with(FLIP_REFUSED_PREFIX) && message.ends_with(FLIP_REFUSED_SUFFIX)) {
        return message.to_string();
    }
    // `slice` past its own end is empty: prefix and suffix may share the space between them
    let end = message.len() - FLIP_REFUSED_SUFFIX.len();
    message
        .get(FLIP_REFUSED_PREFIX.len()..end)
        .unwrap_or_default()
        .to_string()
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

/// One trade on a CLI exchange, as the gate reads it: what the TS `ExchangeLike` and its algo
/// managers show for the symbol.
#[derive(Clone, Copy)]
pub struct CliScene<'a> {
    pub exchange_name: &'a str,
    pub trade: &'a TradeRead,
    /// TS: hasFreshPositionsRead. The venue can prove its positions with a read issued now.
    pub fresh_positions_read: bool,
    /// This exchange's running chases and TWAPs, in their managers' order.
    pub chases: &'a [RunningChase],
    pub twaps: &'a [RunningTwap],
}

impl<'a> CliScene<'a> {
    /// The scene of `trade` on `exchange` (its store's venue, flag and algos).
    pub fn of(exchange: &CliExchange<'a>, trade: &'a TradeRead) -> Self {
        CliScene {
            exchange_name: exchange.store.venue.as_str(),
            trade,
            fresh_positions_read: exchange.fresh_positions_read,
            chases: exchange.chases,
            twaps: exchange.twaps,
        }
    }
}

/// The account's ledger as the host holds it (cli-core `ledger.ts`): `state` is `None` before its
/// first gate (`ledgers.get(account)`), `sent_brackets` the trade's `sentBracketsOf`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CliLedger<'a> {
    pub state: Option<&'a Reservations>,
    pub sent_brackets: PerSide,
    /// The send ids `cli_ledger::hold_unlisted` keeps counted: an answer they caused says so.
    pub held: &'a [String],
}

impl CliLedger<'_> {
    /// The ledger without what is held on the trade; `None` when nothing is.
    fn unheld(&self, account: &str, symbol: &str) -> Option<Reservations> {
        let state = self.state?;
        let held: Vec<String> = state
            .sends
            .iter()
            .filter(|r| on_trade(account, symbol, *r) && self.held.contains(&r.send_id))
            .map(|r| r.send_id.clone())
            .collect();
        (!held.is_empty()).then(|| without_sends(state, &held, false))
    }
}

/// A governed order's account, policy and the planned stops its settings read carries.
struct Governed<'a> {
    account: &'a str,
    policy: EnforcedPolicy,
    planned_stops: &'a PlannedStops,
}

/// TS: governedPolicy. `Ok(None)` when the mode does not govern the order (no host, spot, options,
/// mode off or exempt); a refusal when it governs but the account cannot be named or counted.
fn governed_policy<'a>(
    scene: &CliScene,
    host: Option<&'a CliHost>,
    algo: Option<AlgoKind>,
) -> Result<Option<Governed<'a>>, String> {
    let Some(host) = host else { return Ok(None) };
    let market = &scene.trade.market;
    if market.is_spot == Some(true) || market.option.is_some() {
        return Ok(None);
    }
    let SettingsRead::Known {
        settings,
        planned_stops,
    } = &host.settings
    else {
        return Ok(None);
    };
    if !settings.enabled {
        return Ok(None);
    }
    let Some(account) = host
        .account
        .as_deref()
        .filter(|account| !account.is_empty())
    else {
        return Err(messages::account_unknown());
    };
    let AccountPolicy::Enforced(policy) = resolve_enforced_risk_account(settings, account) else {
        return Ok(None);
    };
    // no fresh positions read and no countable fills: a send could never be released
    let venue = scene.exchange_name;
    if !scene.fresh_positions_read && fill_event_units(venue).is_none() {
        return Err(messages::cannot_confirm_fills(venue, algo));
    }
    Ok(Some(Governed {
        account,
        policy,
        planned_stops,
    }))
}

/// TS: governedPolicy as `noteCliEnforcedRiskFill` reads it: the account a fill on this trade
/// journals into, or why there is none (`Err` is the refusal an order would get).
pub fn cli_governed_account(
    scene: &CliScene,
    host: Option<&CliHost>,
) -> Result<Option<String>, String> {
    Ok(governed_policy(scene, host, None)?.map(|governed| governed.account.to_owned()))
}

/// TS (web): isHedgedTrade. Whether the symbol trades in hedge mode: the one rule for the leg an order is held on and
/// the leg its fill is booked on, which must agree or the order counts again beside itself (TEAL-1266). A flat account
/// may list no row, so what the ledger holds answers next, then the account-wide report, which a one-way row outranks.
pub fn is_hedged_trade(
    positions: &[Position],
    symbol: &str,
    state: &Reservations,
    account_hedged: bool,
) -> bool {
    let mut rows = positions.iter().filter(|p| p.symbol == symbol).peekable();
    let listed = rows.peek().is_some();
    if rows.any(|p| p.position_mode == Some(PositionMode::Hedged)) {
        return true;
    }
    let sends = state.sends.iter().map(|r| (&r.symbol, r.leg));
    let journals = state.journals.iter().map(|j| (&j.symbol, j.leg));
    match sends.chain(journals).find(|(held, _)| *held == symbol) {
        Some((_, leg)) => leg != ReservationLeg::Net,
        None => !listed && account_hedged,
    }
}

fn algo_entry(side: OrderSide, id: &str, price: f64, native_size: f64) -> WorkingEntry {
    WorkingEntry {
        price,
        native_size,
        market_filled: true,
        trigger: None,
        side,
        id: Some(id.to_string()),
        stop: None,
        known_stops: None,
        bracket_unread: false,
        close_only: false,
        filled: false,
        worst_fill: None,
        latest_rest: None,
        alternate_terms: false,
    }
}

/// TS: runningCliAlgoEntries. Running opening chases and TWAPs on the trade at their unsent size:
/// rows the order list cannot show. A TWAP's own chase children are part of the TWAP.
pub fn running_cli_algo_entries(
    chases: &[RunningChase],
    twaps: &[RunningTwap],
    symbol: &str,
    reference: Option<f64>,
) -> Vec<Rc<WorkingEntry>> {
    let price = reference.unwrap_or(f64::NAN);
    let mut entries = Vec::new();
    for chase in chases {
        let child = chase.twap_id.as_deref().is_some_and(|id| !id.is_empty());
        if chase.symbol != symbol || chase.reduce_only || child || chase.is_stopped {
            continue;
        }
        if positive(chase.remaining_size) {
            entries.push(Rc::new(algo_entry(
                chase.side,
                &chase.id,
                price,
                chase.remaining_size,
            )));
        }
    }
    for twap in twaps {
        if twap.symbol != symbol || twap.reduce_only || twap.completed {
            continue;
        }
        let unsent = twap
            .orders_sizes
            .iter()
            .fold(0.0, |total, size| total + size)
            + twap.in_flight.unwrap_or(0.0);
        if positive(unsent) {
            entries.push(Rc::new(algo_entry(twap.side, &twap.id, price, unsent)));
        }
    }
    entries
}

fn farther_long(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some(a), Some(b)) => Some(math_min(a, b)),
    }
}

fn farther_short(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some(a), Some(b)) => Some(math_max(a, b)),
    }
}

/// TS: noteSentBracket. The farthest bracket sent on each side, this one included.
pub fn note_sent_bracket(sent: PerSide, side: OrderSide, stop: f64) -> PerSide {
    match side {
        OrderSide::Buy => PerSide {
            long: farther_long(sent.long, Some(stop)),
            ..sent
        },
        OrderSide::Sell => PerSide {
            short: farther_short(sent.short, Some(stop)),
            ..sent
        },
    }
}

/// TS: buildCliEnforcedRiskBook. `sent_brackets` are the brackets this process sent with opening
/// orders on the trade; `extra_entries` are its running algos (`runningCliAlgoEntries`). The CLI
/// attaches no stop to a resting opening order, so `attachedStopOnResting` is false.
pub fn build_cli_enforced_risk_book(
    trade: &TradeRead,
    account: &str,
    policy: AccountPolicy,
    planned_stops: Option<&PlannedStops>,
    sent_brackets: PerSide,
    extra_entries: Vec<Rc<WorkingEntry>>,
) -> Book {
    let symbol = trade.market.symbol.as_str();
    let long = planned_stop_for(planned_stops, account, symbol, PositionSide::Long);
    let short = planned_stop_for(planned_stops, account, symbol, PositionSide::Short);
    let quanto = trade
        .market
        .info
        .as_ref()
        .is_some_and(|info| info.is_quanto == Some(true));
    Book {
        ctx: RiskCurrencyContext {
            market: trade.market.clone(),
            balance_in_quote: trade.balance_in_quote,
            btc_price: if quanto { trade.btc_price } else { None },
        },
        policy,
        adjusted_balance: trade.adjusted_balance,
        positions: trade.positions.clone(),
        positions_loaded: trade.positions_loaded,
        orders: fold_attached_legs(&trade.orders),
        native_remaining: Rc::clone(&trade.native_remaining),
        reference_price: trade.reference_price,
        lot_step: trade.lot_step,
        planned_stops: Some(PerSide { long, short }),
        farthest_brackets: PerSide {
            long: farther_long(long, sent_brackets.long),
            short: farther_short(short, sent_brackets.short),
        },
        reduce_only_market: trade.reduce_only_market,
        attached_stop_on_resting: false,
        entry_stop_refused: None,
        partial_stop_minimum: None,
        entry_stop_replacement_of: None,
        bracket_stop_of: None,
        known_stops_of: None,
        bracket_unread_of: None,
        leg_of: None,
        worst_fill_of: None,
        extra_entries: Some(extra_entries),
        reservation_of: None,
        frozen_max_loss: None,
        auto_stop_max_adverse_move_bps: None,
        auto_stop_loss: false,
    }
}

/// TS: legPositions. The trade's native size per leg; `None` where a row's size cannot be read.
pub fn leg_positions(
    positions: &[Position],
    symbol: &str,
    market: &Market,
) -> ReservationLegPositions {
    let rows: Vec<&Position> = positions.iter().filter(|p| p.symbol == symbol).collect();
    let size_of = |side: PositionSide| {
        let mut total = 0.0;
        for row in rows.iter().filter(|p| p.side == side) {
            total += native_position_size(row, market)?;
        }
        Some(total)
    };
    let long = size_of(PositionSide::Long);
    let short = size_of(PositionSide::Short);
    ReservationLegPositions {
        long,
        short,
        net: long.zip(short).map(|(long, short)| long - short),
    }
}

/// TS: provenLegs. The legs the store proves: `None` before a table, on one a stream gap may have
/// outdated (TEAL-1180), and for a leg missing from a list that may be incomplete.
pub(crate) fn proven_legs(trade: &TradeRead) -> ReservationLegPositions {
    let legs = leg_positions(&trade.positions, &trade.market.symbol, &trade.market);
    let listed = trade.positions_loaded && !trade.positions_stale;
    let proven = |size: Option<f64>| {
        size.filter(|size| listed && (*size != 0.0 || trade.positions_complete))
    };
    ReservationLegPositions {
        long: proven(legs.long),
        short: proven(legs.short),
        net: proven(legs.net),
    }
}

/// TS: reserveCliSends. Reserves the send and starts its leg's journal from the position before it:
/// a position frame can beat the fill event (TEAL-1150).
fn reserve_from_proven(
    state: &Reservations,
    trade: &TradeRead,
    row: &NewReservation,
    at: f64,
) -> Result<Reservations, String> {
    let reserved = reserve_send(state, row).map_err(|error| messages::not_sent(&error.message))?;
    let start = ReservationBaseline {
        account: row.account.clone(),
        symbol: row.symbol.clone(),
        leg: row.leg,
        position: proven_legs(trade).get(row.leg),
        at,
    };
    Ok(open_fill_journal(&reserved, &start))
}

/// A book with this process's reservations, and the ledger reading it wrote.
struct ReadBook {
    book: Book,
    ledger: Reservations,
    hedged: bool,
}

/// TS: readBook. Fills the store position now holds are absorbed first (`noteCliPositions`), every
/// resting opening order is reserved (as web does), then the book reads the ledger. `at` stamps
/// those reservations (`Date.now()`).
fn read_book(scene: &CliScene, governed: &Governed, ledger: &CliLedger, at: f64) -> ReadBook {
    let trade = scene.trade;
    let symbol = trade.market.symbol.as_str();
    let account = governed.account;
    let state = match ledger.state {
        Some(state) => absorb_fills(state, account, symbol, &proven_legs(trade)),
        None => no_reservations(),
    };
    reserved_book(
        trade,
        account,
        AccountPolicy::Enforced(governed.policy.clone()),
        Some(governed.planned_stops),
        ledger.sent_brackets,
        running_cli_algo_entries(scene.chases, scene.twaps, symbol, trade.reference_price),
        &state,
        None,
        at,
    )
}

/// The book with rows the store no longer lists, their sizes native: reserved from it, each counts on its own terms.
fn with_unlisted(book: &Book, rows: Vec<Rc<Order>>) -> Book {
    let mut listed = book.clone();
    if rows.is_empty() {
        return listed;
    }
    listed.orders.extend(rows.iter().cloned());
    let native_remaining = Rc::clone(&book.native_remaining);
    listed.native_remaining = Rc::new(move |order: &Rc<Order>| {
        if rows.iter().any(|row| Rc::ptr_eq(row, order)) {
            order.remaining
        } else {
            native_remaining(order)
        }
    });
    listed
}

/// The book of a host that knows only the account's store and its running algos: the
/// resident's Auto SL maintainer's (TEAL-835). Every resting opening order is reserved on a fresh
/// ledger stamped `at`. What a row shows filled counts beside the position but for the part
/// `landed` proves the position holds; without it all of it does (TEAL-1150).
pub fn read_store_book(
    trade: &TradeRead,
    account: &str,
    policy: AccountPolicy,
    planned_stops: Option<&PlannedStops>,
    mut extra_entries: Vec<Rc<WorkingEntry>>,
    landed: Option<&LandedFills>,
    at: f64,
) -> Book {
    let symbol = trade.market.symbol.as_str();
    extra_entries.extend(landed.into_iter().flat_map(|landed| {
        landed.heard_lots(symbol).into_iter().map(|lot| {
            Rc::new(WorkingEntry {
                filled: true,
                id: None,
                ..algo_entry(lot.side, "", lot.price, lot.native_size)
            })
        })
    }));
    let fresh = no_reservations();
    reserved_book(
        trade,
        account,
        policy,
        planned_stops,
        PerSide::default(),
        extra_entries,
        &fresh,
        landed,
        at,
    )
    .book
}

/// `base` with every resting opening order `ledger` does not hold reserved on it, stamped `at`,
/// and the ledger after that.
pub fn reserve_store_book(
    base: &Book,
    ledger: &Reservations,
    account: &str,
    at: f64,
) -> (Book, Reservations) {
    let symbol = base.ctx.market.symbol.as_str();
    let options = RestingOptions {
        at,
        hedged: is_hedged(base),
    };
    let ledger = reserve_resting_entries(ledger, base, account, symbol, &options);
    (with_reservations(base, &ledger, account, symbol), ledger)
}

/// The store's book with every resting opening order reserved on `state`, then read through it.
#[allow(clippy::too_many_arguments)]
fn reserved_book(
    trade: &TradeRead,
    account: &str,
    policy: AccountPolicy,
    planned_stops: Option<&PlannedStops>,
    sent_brackets: PerSide,
    extra_entries: Vec<Rc<WorkingEntry>>,
    state: &Reservations,
    landed: Option<&LandedFills>,
    at: f64,
) -> ReadBook {
    let symbol = trade.market.symbol.as_str();
    let base = build_cli_enforced_risk_book(
        trade,
        account,
        policy,
        planned_stops,
        sent_brackets,
        extra_entries,
    );
    let hedged = is_hedged_trade(&trade.positions, symbol, state, trade.account_hedged);
    let options = RestingOptions { at, hedged };
    let listed = with_unlisted(&base, landed.map_or_else(Vec::new, |l| l.unlisted(symbol)));
    let mut state = reserve_resting_entries(state, &listed, account, symbol, &options);
    if let Some(landed) = landed {
        for send in &mut state.sends {
            let held: f64 = send
                .venue_order_ids
                .iter()
                .map(|id| landed.landed(id))
                .sum();
            confirm_landed(send, held);
        }
    }
    ReadBook {
        book: with_reservations(&base, &state, account, symbol),
        ledger: state,
        hedged,
    }
}

/// TS: Sizing. What a capped outcome reports.
#[derive(Clone, Debug, PartialEq)]
pub struct Sizing {
    pub requested: f64,
    pub sent: f64,
    pub reason: String,
    pub max_loss: Option<f64>,
    pub currency: String,
}

/// TS: sizingOf. Requested and sent opening size and why; `None` when nothing was sized down.
pub fn sizing_of(book: &Book, candidate: &Candidate, outcome: &SentOutcome) -> Option<Sizing> {
    if !outcome.capped {
        return None;
    }
    let (requested, reducing, max_loss) = decision_sizes(&outcome.decision)?;
    let currency = risk_currency_of(&book.ctx);
    let sent = opening_sent(outcome);
    let reason = match max_loss {
        Some(max_loss) if sent > 0.0 => messages::sized_down(requested, sent, max_loss, &currency),
        _ if sent > 0.0 => messages::sized_down_mode(requested, sent),
        // a capped flip whose new size fits not at all still sends its closing part (R3), and says why
        _ => {
            let reason = match enforce_opening_risk(book, candidate, GateMode::Refuse) {
                Outcome::Sent(_) => String::new(),
                Outcome::NotSent(refused) => {
                    format!(
                        " {}",
                        refusal_text(&flip_refusal_reason(&refused.message), book)
                    )
                }
            };
            messages::close_only(reducing, requested, &reason)
        }
    };
    Some(Sizing {
        requested,
        sent,
        reason,
        max_loss,
        currency,
    })
}

/// A sized decision's opening size, reducing size and max loss; `None` for `allow`.
fn decision_sizes(decision: &Decision) -> Option<(f64, f64, Option<f64>)> {
    match decision {
        Decision::Allow { .. } => None,
        Decision::Fits(d) => Some((d.opening_size, d.reducing_size, Some(d.max_loss))),
        Decision::Cap(d) => Some((d.opening_size, d.reducing_size, Some(d.max_loss))),
        Decision::Refuse(d) => Some((d.opening_size, d.reducing_size, d.max_loss)),
    }
}

fn opening_sent(outcome: &SentOutcome) -> f64 {
    outcome
        .sends
        .iter()
        .filter(|part| !part.reduce_only)
        .fold(0.0, |total, part| total + part.native_size)
}

/// TS: assertAboveMinimum.
fn assert_above_minimum(sizing: Option<&Sizing>, trade: &TradeRead) -> Result<(), String> {
    let Some(sizing) = sizing.filter(|sizing| sizing.sent > 0.0) else {
        return Ok(());
    };
    let minimum = trade.minimum_amount;
    if sizing.sent < minimum * (1.0 - 1e-9) {
        let description = match sizing.max_loss {
            None => messages::mode(),
            Some(max_loss) => messages::max_loss_description(max_loss, &sizing.currency),
        };
        return Err(messages::below_minimum(&description, sizing.sent, minimum));
    }
    Ok(())
}

fn leg_side(hedged: bool, side: OrderSide) -> ReservationLeg {
    match (hedged, side) {
        (false, _) => ReservationLeg::Net,
        (true, OrderSide::Buy) => ReservationLeg::Long,
        (true, OrderSide::Sell) => ReservationLeg::Short,
    }
}

fn position_side(side: OrderSide) -> PositionSide {
    match side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
    }
}

/// Whether the side's max loss is a share of a balance still to be read (web's `openingWaitsForData`).
/// A fixed max loss, or one frozen for the open trade, never waits.
fn needs_unread_balance(book: &Book, side: PositionSide) -> bool {
    let frozen = book.frozen_max_loss.and_then(|frozen| match side {
        PositionSide::Long => frozen.long,
        PositionSide::Short => frozen.short,
    });
    !book.adjusted_balance.is_finite()
        && !frozen.is_some_and(positive)
        && matches!(
            &book.policy,
            AccountPolicy::Enforced(EnforcedPolicy {
                max_loss: MaxLoss::PercentOfAdjustedBalance { .. },
                ..
            })
        )
}

/// TS: waitsForBalance. Whether an outcome rests on that unread balance: all but an order that only closes.
fn waits_for_balance(book: &Book, side: PositionSide, outcome: &Outcome) -> bool {
    needs_unread_balance(book, side)
        && match outcome {
            Outcome::NotSent(_) => true,
            Outcome::Sent(sent) => sent.capped || sent.sends.iter().any(|part| !part.reduce_only),
        }
}

/// What a gate decided, with the ledger as its read left it (`None` where it never read the book).
#[derive(Clone, Debug, PartialEq)]
pub struct Gated<T> {
    pub outcome: T,
    pub ledger: Option<Reservations>,
}

impl<T> Gated<T> {
    fn unread(outcome: T) -> Self {
        Gated {
            outcome,
            ledger: None,
        }
    }
}

/// TS: gateCliAlgoStart over the exchange's store, on a fresh ledger: the existing parity family.
/// The TWAP's start reservation is ledger state and is left to the host.
pub fn gate_cli_algo_start(
    exchange: &CliExchange,
    host: Option<&CliHost>,
    input: &CliAlgoStartInput,
    at: f64,
) -> AlgoStart {
    if input.reduce_only {
        return AlgoStart::Start {
            native_size: input.native_size,
            report: None,
        };
    }
    let trade = read_trade(exchange.store, exchange.extras, &input.symbol);
    let scene = trade.as_ref().map(|trade| CliScene::of(exchange, trade));
    cli_algo_start(
        scene.as_ref(),
        host,
        &CliLedger::default(),
        input,
        None,
        None,
        at,
    )
    .outcome
    .start
}

/// What an algo start the host lets run holds on the ledger.
#[derive(Clone, Debug, PartialEq)]
pub struct AlgoStarted {
    pub start: AlgoStart,
    /// A TWAP's start reservation was written under the host's send id (TS `cli-algo:N`).
    pub reserved: bool,
}

/// TS: gateCliAlgoStart. An opening chase or TWAP never blocks for being an algo: the WHOLE algo is
/// gated at start as one opening at its assumed fill, capped to fit, and refused only where an
/// ordinary order would be. No stop can ride an algo's children, so a planned stop does not count.
/// `scene` is `None` while the market is not listed. With `twap_send_id`, an admitted TWAP holds a
/// reservation under it until its manager shows it; `at` is the host clock. With `auto_stop` (the
/// maintainer's state, and the symbol's rows) a side Auto SL runs is priced at its frozen max loss, as a direct order is.
///
/// Where orders held through a lost connection are why it is refused or smaller, the answer says so.
pub fn cli_algo_start(
    scene: Option<&CliScene>,
    host: Option<&CliHost>,
    ledger: &CliLedger,
    input: &CliAlgoStartInput,
    twap_send_id: Option<&str>,
    auto_stop: Option<(&AutoStopState, &[HostPosition])>,
    at: f64,
) -> Gated<AlgoStarted> {
    let decide = |ledger: &CliLedger| {
        decide_algo_start(scene, host, ledger, input, twap_send_id, auto_stop, at)
    };
    let mut gated = decide(ledger);
    let (sent, text) = match &mut gated.outcome.start {
        AlgoStart::Refused(message) => (0.0, message),
        AlgoStart::Start {
            native_size,
            report: Some(report),
        } => (*native_size, report),
        AlgoStart::Start { report: None, .. } => return gated,
    };
    let unheld = host
        .and_then(|host| host.account.as_deref())
        .and_then(|account| ledger.unheld(account, &input.symbol));
    if let Some(state) = unheld {
        let without = decide(&CliLedger {
            state: Some(&state),
            ..*ledger
        });
        if matches!(without.outcome.start, AlgoStart::Start { native_size, .. } if native_size > sent)
        {
            text.push_str(&messages::counts_held(&input.symbol));
        }
    }
    gated
}

fn decide_algo_start(
    scene: Option<&CliScene>,
    host: Option<&CliHost>,
    ledger: &CliLedger,
    input: &CliAlgoStartInput,
    twap_send_id: Option<&str>,
    auto_stop: Option<(&AutoStopState, &[HostPosition])>,
    at: f64,
) -> Gated<AlgoStarted> {
    let started = |start: AlgoStart| AlgoStarted {
        start,
        reserved: false,
    };
    let unchanged = || {
        Gated::unread(started(AlgoStart::Start {
            native_size: input.native_size,
            report: None,
        }))
    };
    if input.reduce_only {
        return unchanged();
    }
    let Some(scene) = scene else {
        return unchanged();
    };
    let governed = match governed_policy(scene, host, Some(input.kind)) {
        Ok(Some(governed)) => governed,
        Ok(None) => return unchanged(),
        Err(message) => return Gated::unread(started(AlgoStart::Refused(message))),
    };
    let mut read = read_book(scene, &governed, ledger, at);
    let market = &scene.trade.market;
    if let Some((state, positions)) = auto_stop.filter(|(state, _)| {
        state.auto_stop_active_for_side(
            governed.account,
            Some(market),
            scene.exchange_name,
            position_side(input.side),
        )
    }) {
        let saved = SavedMaxLoss {
            pricing: &CorePricing,
            account: governed.account,
            symbol: &market.symbol,
            positions,
            now: at,
        };
        read.book = state.with_frozen_max_loss(&read.book, saved, false);
    } else {
        read.book.partial_stop_minimum = partial_stop_minimum(scene.exchange_name);
    }
    let decided = algo_decision(scene, &read.book, input);
    let start = |outcome: AlgoStarted, ledger: Reservations| Gated {
        outcome,
        ledger: Some(ledger),
    };
    let (native_size, report, price) = match decided {
        Ok(AlgoDecision::Unchanged) => {
            return start(
                started(AlgoStart::Start {
                    native_size: input.native_size,
                    report: None,
                }),
                read.ledger,
            );
        }
        Ok(AlgoDecision::Start {
            native_size,
            report,
            price,
        }) => (native_size, report, price),
        Err(message) => return start(started(AlgoStart::Refused(message)), read.ledger),
    };
    let mut ledger = read.ledger;
    let mut reserved = false;
    // a TWAP starts after the command returns; its reservation stands in for it until its manager shows it
    if let (AlgoKind::Twap, Some(send_id)) = (input.kind, twap_send_id) {
        let row = NewReservation {
            price,
            native_size,
            market_filled: true,
            trigger: None,
            send_id: send_id.to_owned(),
            venue_order_ids: None,
            client_ids: Vec::new(),
            account: governed.account.to_owned(),
            symbol: input.symbol.clone(),
            side: input.side,
            leg: leg_side(read.hedged, input.side),
            bracket_stop: Some(None),
            known_brackets: None,
            bracket_unread: false,
            confirmed_bracket: None,
            close_only: false,
        };
        match reserve_from_proven(&ledger, scene.trade, &row, at) {
            Ok(next) => {
                ledger = next;
                reserved = true;
            }
            Err(message) => return start(started(AlgoStart::Refused(message)), ledger),
        }
    }
    start(
        AlgoStarted {
            start: AlgoStart::Start {
                native_size,
                report,
            },
            reserved,
        },
        ledger,
    )
}

enum AlgoDecision {
    Unchanged,
    Start {
        native_size: f64,
        report: Option<String>,
        price: f64,
    },
}

fn algo_decision(
    scene: &CliScene,
    book: &Book,
    input: &CliAlgoStartInput,
) -> Result<AlgoDecision, String> {
    let trade = scene.trade;
    let side = position_side(input.side);
    let planned_on_side = |book: &Book| {
        book.planned_stops.and_then(|stops| match side {
            PositionSide::Long => stops.long,
            PositionSide::Short => stops.short,
        })
    };
    let mut algo_book = book.clone();
    let mut set_aside = book.planned_stops.unwrap_or_default();
    match side {
        PositionSide::Long => set_aside.long = None,
        PositionSide::Short => set_aside.short = None,
    }
    algo_book.planned_stops = Some(set_aside);
    let best = match input.side {
        OrderSide::Buy => trade.bid,
        OrderSide::Sell => trade.ask,
    };
    let price = match (input.kind, best) {
        (AlgoKind::Chase, Some(best)) if positive(best) => best,
        _ => book
            .reference_price
            .filter(|p| positive(*p))
            .unwrap_or(f64::NAN),
    };
    let candidate = Candidate {
        side: input.side,
        legs: vec![Leg {
            price,
            native_size: input.native_size,
            market_filled: true,
            trigger: None,
        }],
        own_stop: false,
        reduce_only: None,
        closes_position: None,
        position_side: None,
        attached_stop: None,
    };
    // from flat the core finds no stop: the planned one was set aside because no stop can ride an algo's children
    let refuse_algo = |refused: &NotSentOutcome| -> String {
        match &refused.decision {
            Decision::Refuse(d)
                if d.reason == Refusal::NoStop && planned_on_side(book).is_some() =>
            {
                messages::algo_needs_stop(input.kind)
            }
            _ => refusal_text(&refused.message, book),
        }
    };
    let mut decision_book = algo_book.clone();
    let first = enforce_opening_risk(&decision_book, &candidate, GateMode::Cap);
    if waits_for_balance(book, side, &first) {
        return Err(messages::account_not_loaded());
    }
    let mut outcome = match first {
        Outcome::Sent(sent) => sent,
        Outcome::NotSent(refused) => return Err(refuse_algo(&refused)),
    };
    // an algo that wholly closes a one-way position carries no risk and starts as it is
    let closing = outcome.sends.iter().fold(0.0, |total, part| {
        total
            + if part.reduce_only {
                part.native_size
            } else {
                0.0
            }
    });
    if outcome.sends.iter().all(|part| part.reduce_only)
        && closing >= input.native_size * (1.0 - 1e-9)
    {
        return Ok(AlgoDecision::Unchanged);
    }
    let split = |outcome: &SentOutcome| outcome.sends.len() != 1 || outcome.sends[0].reduce_only;
    // an algo cannot be split into a close and a new order the other way: price all of it as an opening
    if split(&outcome) {
        decision_book = algo_book.clone();
        decision_book.reduce_only_market = false;
        outcome = match enforce_opening_risk(&decision_book, &candidate, GateMode::Cap) {
            Outcome::Sent(sent) => sent,
            Outcome::NotSent(refused) => return Err(refuse_algo(&refused)),
        };
    }
    if split(&outcome) {
        return Err(messages::flip_refused());
    }
    let part = &outcome.sends[0];
    if matches!(part.bracket_stop, Some(Some(_))) {
        return Err(messages::algo_needs_stop(input.kind));
    }
    let sizing = sizing_of(&decision_book, &candidate, &outcome);
    assert_above_minimum(sizing.as_ref(), trade)?;
    Ok(AlgoDecision::Start {
        native_size: part.native_size,
        report: sizing.map(|sizing| messages::algo_sized_down(input.kind, &sizing.reason)),
        price,
    })
}

/// TS: PlaceOrderOpts, the fields the gate reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliOrder {
    pub symbol: String,
    pub side: OrderSide,
    #[serde(rename = "type")]
    pub order_type: OrderType,
    pub amount: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<bool>,
    /// safe-cex `OrderTimeInForce`: an IOC/FOK limit cannot rest (`cannotRest`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<String>,
    /// TS gate input `opening`: the caller already sent this order's closing part, so all of it is
    /// priced as an opening, never closing credit against a position that may still show that part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<bool>,
}

/// TS: cannotRest. Only a market order, or an IOC/FOK limit, with no trigger fills while the side's
/// Full stop is there to cover it; any other entry can fill after that stop is gone.
fn cannot_rest(order: &CliOrder) -> bool {
    !order.trigger_price.is_some_and(|trigger| trigger > 0.0)
        && (order.order_type == OrderType::Market
            || (order.order_type == OrderType::Limit
                && matches!(
                    order.time_in_force.as_deref(),
                    Some("ImmediateOrCancel" | "FillOrKill")
                )))
}

/// TS: FullStopCovering. The side's Full stop on a Full-stop venue: at the bracket or nearer
/// (`Covered`), the trader's farther out (`TraderPast`), possibly another session's own not yet in
/// this one's record (`Pending`), or the trader's under a resting HyroTrader entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FullStopCovering {
    Covered,
    TraderPast,
    Pending,
    RestingOverTrader,
}

/// TS: fullStopCoveringIn, for a side Auto SL is active on. `orders` are the venue's rows.
fn full_stop_covering(
    state: &mut AutoStopState,
    account: &str,
    exchange_name: &str,
    orders: &[Rc<Order>],
    order: &CliOrder,
    stop: f64,
    now: f64,
) -> Option<FullStopCovering> {
    if !keeps_full_stop_on(exchange_name) {
        return None;
    }
    let side = position_side(order.side);
    let symbol = order.symbol.as_str();
    let open: Vec<Rc<Order>> = orders
        .iter()
        .filter(|o| o.status == OrderStatus::Open)
        .cloned()
        .collect();
    if !cannot_rest(order) {
        // HyroTrader applies a resting entry's attached stop as the position's Full stop on fill, replacing the trader's
        if exchange_name != "hyrotrader" {
            return None;
        }
        let trader =
            state.trader_full_slot_stop(account, &open, symbol, side, exchange_name, now)?;
        let pending = state.auto_stop_ownership_pending(&trader, account, exchange_name, now);
        return Some(if pending.is_some() {
            FullStopCovering::Pending
        } else {
            FullStopCovering::RestingOverTrader
        });
    }
    let covers = |at: f64| {
        let slack = 1e-9 * math_max(at, stop);
        match side {
            PositionSide::Long => at >= stop - slack,
            PositionSide::Short => at <= stop + slack,
        }
    };
    let own = state.whole_stop_of(account, &open, orders, symbol, side, now);
    let own_at = own
        .filter(|own| is_full_stop(own))
        .and_then(|own| stop_trigger_of(&own));
    if own_at.is_some_and(covers) {
        return Some(FullStopCovering::Covered);
    }
    let trader = state.trader_full_slot_stop(account, &open, symbol, side, exchange_name, now)?;
    if stop_trigger_of(&trader).is_some_and(covers) {
        return Some(FullStopCovering::Covered);
    }
    // possibly another session's own stop, not yet in this one's record: never told to the trader as theirs
    let pending = state.auto_stop_ownership_pending(&trader, account, exchange_name, now);
    Some(if pending.is_some() {
        FullStopCovering::Pending
    } else {
        FullStopCovering::TraderPast
    })
}

/// The side the opening grows still holds the position its Full stop guards. After a closing part the caller already
/// sent (`opening`), the store may not show that close yet: the stop is then not trusted to cover, except on
/// HyroTrader, where an entry's attached stop takes the Full slot on fill and would replace the trader's stop, so the
/// add goes bare there and Auto SL's next round protects a new position.
fn side_still_open(trade: &TradeRead, order: &CliOrder, exchange_name: &str) -> bool {
    let side = position_side(order.side);
    (order.opening != Some(true) || exchange_name == "hyrotrader")
        && trade.positions.iter().any(|p| {
            p.symbol == order.symbol
                && p.side == side
                && native_position_size(p, &trade.market).is_some_and(|size| size > 0.0)
        })
}

/// TS: fullStopRefusal. The refusal for a Full stop the bracket cannot be sent beside.
fn full_stop_refusal(covering: Option<FullStopCovering>, stop: f64) -> Option<String> {
    let message = match covering? {
        FullStopCovering::Covered => return None,
        FullStopCovering::TraderPast => host_messages::auto_trader_full_stop_opening(stop),
        FullStopCovering::Pending => host_messages::auto_moving(),
        FullStopCovering::RestingOverTrader => host_messages::auto_resting_unsupported(),
    };
    Some(message.text)
}

/// TS: marketFillPrice. Where a market order is assumed to fill: the far touch, else the last price.
pub fn market_fill_price(trade: &TradeRead, side: OrderSide) -> f64 {
    let touch = match side {
        OrderSide::Buy => trade.ask,
        OrderSide::Sell => trade.bid,
    };
    match touch {
        Some(touch) if positive(touch) => touch,
        _ => trade.reference_price.unwrap_or(f64::NAN),
    }
}

/// TS: legOf. A trigger entry rests at its trigger, then fills at its limit or the market.
pub fn leg_of(trade: &TradeRead, order: &CliOrder) -> Leg {
    let leg = |price: f64, market_filled: bool, trigger: Option<f64>| Leg {
        price,
        native_size: order.amount,
        market_filled,
        trigger,
    };
    if order.order_type == OrderType::Market && order.trigger_price.is_none() {
        return leg(market_fill_price(trade, order.side), true, None);
    }
    if order.order_type == OrderType::Limit && order.trigger_price.is_none() {
        return leg(order.price.unwrap_or(f64::NAN), false, None);
    }
    let trigger = order.trigger_price.or(order.price).unwrap_or(f64::NAN);
    let limit = (order.order_type == OrderType::Limit)
        .then_some(order.price)
        .flatten();
    match limit {
        Some(limit) => leg(limit, false, Some(trigger)),
        None => leg(trigger, true, Some(trigger)),
    }
}

/// TS: withOwnStop. Flat, the planned stop the decision uses is the farther of the plan and the
/// stop the order carries.
pub fn with_own_stop(book: &Book, side: OrderSide, own: Option<f64>) -> Book {
    let Some(own) = own else {
        return book.clone();
    };
    let mut out = book.clone();
    let planned = book.planned_stops.unwrap_or_default();
    out.planned_stops = Some(match side {
        OrderSide::Buy => PerSide {
            long: farther_long(planned.long, Some(own)),
            ..planned
        },
        OrderSide::Sell => PerSide {
            short: farther_short(planned.short, Some(own)),
            ..planned
        },
    });
    out
}

/// TS: openingWithOwnStop. The core reads a planned stop only while flat, so beside a position whose stops are all
/// sized an order's own stop goes in as its attached one; the fold alone left it without a stop, and it was refused.
fn opening_with_own_stop(
    book: &Book,
    candidate: Candidate,
    own: Option<f64>,
) -> (Book, Candidate, Outcome) {
    let folded = with_own_stop(book, candidate.side, own);
    let outcome = enforce_opening_risk(&folded, &candidate, GateMode::Cap);
    let sent_with_it = matches!(&outcome, Outcome::Sent(sent) if !sent.capped
        && sent.sends.iter().all(|part| part.reduce_only || part.bracket_stop == Some(own)));
    let attachable = executes_at_once(&candidate) || book.attached_stop_on_resting;
    if own.is_none() || sent_with_it || !attachable || !stops_all_sized(book, candidate.side) {
        return (folded, candidate, outcome);
    }
    let attached = Candidate {
        attached_stop: own,
        ..candidate
    };
    let outcome = enforce_opening_risk(book, &attached, GateMode::Cap);
    (book.clone(), attached, outcome)
}

fn stops_all_sized(book: &Book, side: OrderSide) -> bool {
    read_enforced_risk_budget(book, position_side(side), None, None)
        .is_some_and(|budget| budget.stop_state == StopState::SizedLadder)
}

/// TS: OpeningOrderSizing. What a sized-down order reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderSizing {
    pub symbol: String,
    pub requested_size: f64,
    pub sent_size: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_loss: Option<f64>,
    pub currency: String,
    /// The line the host prints before the send (`host.report`).
    pub reason: String,
}

/// One admitted opening: the order's new terms, and what the ledger holds for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Admitted {
    pub amount: f64,
    /// Sent reduce-only (the core's closing part).
    pub reduce_only: bool,
    /// The stop the order carries in place of its own (the core's bracket).
    pub stop_loss: Option<f64>,
    /// The send was reserved under the host's send id.
    pub reserved: bool,
    /// The trade's `sentBracketsOf` after the send (`noteSentBracket`).
    pub sent_brackets: PerSide,
    pub sizing: Option<OrderSizing>,
    /// Under Auto SL, where the side's stop goes for this order (the maintainer places it).
    pub auto_stop_price: Option<f64>,
    /// The order carries Auto SL's own stop: its settlement records the entry and this leg as Auto SL's.
    pub auto_stop_leg: Option<AutoStopLeg>,
}

/// Auto SL's stop an entry carries (TS settle's `bracketStop` and `restless`): what its settlement
/// hands `rememberOwnAutoStopEntries` and `rememberOwnAutoStopLeg`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopLeg {
    pub trigger: f64,
    /// An entry that cannot rest: no pass sees its leg before the fill (TEAL-692).
    pub restless: bool,
}

/// What `admitGated` decides for one order.
#[derive(Clone, Debug, PartialEq)]
pub enum Admission {
    /// The mode does not govern it (R3, spot, exempt, …): send it unchanged.
    Ungoverned,
    /// TS: EnforcedRiskRefusalError. Nothing is sent.
    Refused(String),
    Admitted(Admitted),
}

/// The Auto SL host an admission decides under: the maintainer's state and the side's positions.
/// The state is mutable: an ownership check notes when it first saw an unrecorded stop.
pub struct AutoStopHost<'a> {
    pub state: &'a mut AutoStopState,
    pub positions: &'a [HostPosition],
    pub now: f64,
    /// Nothing in this process moves the side's stops (a one-shot command): an order carrying Auto SL's stop must
    /// also fit the max loss with every other stop where it is now.
    pub stops_stay: bool,
}

/// TS: admitGated, the decision half. One governed opening decided and its send reserved under
/// `send_id`, in one step. Under Auto SL (`auto_stop` active for the side) the decision is the web
/// gate's (`decideEnforcedRiskOpening`): the order is sized against the auto stop, and carries no
/// stop of its own unless the trader set one.
///
/// Where orders held through a lost connection are why it is refused or smaller, the answer says so.
pub fn admit_cli_order(
    scene: &CliScene,
    host: Option<&CliHost>,
    ledger: &CliLedger,
    order: &CliOrder,
    send_id: &str,
    mut auto_stop: Option<&mut AutoStopHost>,
    at: f64,
) -> Gated<Admission> {
    let mut gated = decide_cli_order(
        scene,
        host,
        ledger,
        order,
        send_id,
        auto_stop.as_deref_mut(),
        at,
    );
    let (sent, text) = match &mut gated.outcome {
        Admission::Refused(message) => (0.0, message),
        Admission::Admitted(Admitted {
            amount,
            sizing: Some(sizing),
            ..
        }) => (*amount, &mut sizing.reason),
        _ => return gated,
    };
    let symbol = scene.trade.market.symbol.as_str();
    let unheld = host
        .and_then(|host| host.account.as_deref())
        .and_then(|account| ledger.unheld(account, symbol));
    if let Some(state) = unheld {
        let ledger = CliLedger {
            state: Some(&state),
            ..*ledger
        };
        // only a question: it must leave Auto SL's record as the real decision left it
        let mut kept = auto_stop.as_ref().map(|auto| auto.state.clone());
        let mut asked = auto_stop
            .zip(kept.as_mut())
            .map(|(auto, state)| AutoStopHost {
                state,
                positions: auto.positions,
                now: auto.now,
                stops_stay: auto.stops_stay,
            });
        let without = decide_cli_order(scene, host, &ledger, order, send_id, asked.as_mut(), at);
        if matches!(&without.outcome, Admission::Admitted(admitted) if admitted.amount > sent) {
            text.push_str(&messages::counts_held(symbol));
        }
    }
    gated
}

fn decide_cli_order(
    scene: &CliScene,
    host: Option<&CliHost>,
    ledger: &CliLedger,
    order: &CliOrder,
    send_id: &str,
    auto_stop: Option<&mut AutoStopHost>,
    at: f64,
) -> Gated<Admission> {
    if order.reduce_only == Some(true) || order.close == Some(true) {
        return Gated::unread(Admission::Ungoverned);
    }
    let governed = match governed_policy(scene, host, None) {
        Ok(Some(governed)) => governed,
        Ok(None) => return Gated::unread(Admission::Ungoverned),
        Err(message) => return Gated::unread(Admission::Refused(message)),
    };
    let mut read = read_book(scene, &governed, ledger, at);
    // web's `opening`: without a reduce-only market the core credits no part of the order as closing
    if order.opening == Some(true) {
        read.book.reduce_only_market = false;
    }
    read.book.entry_stop_refused = Some(entry_stop_refused_on(
        scene.exchange_name,
        &scene.trade.market.symbol,
    ));
    let has_auto_stop = auto_stop.as_ref().is_some_and(|host| {
        host.state.auto_stop_active_for_side(
            governed.account,
            Some(&scene.trade.market),
            scene.exchange_name,
            position_side(order.side),
        )
    });
    // Auto SL keeps a whole-position stop there, which has no minimum, in place of its own small ones
    if !has_auto_stop {
        read.book.partial_stop_minimum = partial_stop_minimum(scene.exchange_name);
    }
    let decided = order_decision(scene, &governed, &read, order, auto_stop);
    let mut state = read.ledger;
    let outcome = match decided {
        Err(message) => Admission::Refused(message),
        Ok(decided) => {
            match reserve_order(
                scene.trade,
                &state,
                &governed,
                order,
                &decided,
                read.hedged,
                send_id,
                at,
            ) {
                Err(message) => Admission::Refused(message),
                Ok(next) => {
                    let reserved = next.is_some();
                    if let Some(next) = next {
                        state = next;
                    }
                    let mut sent_brackets = ledger.sent_brackets;
                    if let (false, Some(Some(stop))) =
                        (decided.part.reduce_only, decided.part.bracket_stop)
                    {
                        sent_brackets = note_sent_bracket(sent_brackets, order.side, stop);
                    }
                    Admission::Admitted(Admitted {
                        amount: decided.part.native_size,
                        reduce_only: decided.part.reduce_only,
                        stop_loss: decided.stop_loss,
                        reserved,
                        sent_brackets,
                        sizing: decided.sizing,
                        auto_stop_price: decided.auto_stop_price,
                        auto_stop_leg: decided.auto_stop_leg,
                    })
                }
            }
        }
    };
    Gated {
        outcome,
        ledger: Some(state),
    }
}

struct OrderDecision {
    part: SendPart,
    leg: Leg,
    stop_loss: Option<f64>,
    sizing: Option<OrderSizing>,
    auto_stop_price: Option<f64>,
    auto_stop_leg: Option<AutoStopLeg>,
}

fn order_decision(
    scene: &CliScene,
    governed: &Governed,
    read: &ReadBook,
    order: &CliOrder,
    auto_stop: Option<&mut AutoStopHost>,
) -> Result<OrderDecision, String> {
    let trade = scene.trade;
    let book = &read.book;
    let own = order.stop_loss.filter(|stop| positive(*stop));
    let leg = leg_of(trade, order);
    let side = position_side(order.side);
    let auto = auto_stop.filter(|host| {
        host.state.auto_stop_active_for_side(
            governed.account,
            Some(&trade.market),
            scene.exchange_name,
            side,
        )
    });
    let Some(auto) = auto else {
        let candidate = Candidate {
            side: order.side,
            legs: vec![leg.clone()],
            own_stop: false,
            reduce_only: None,
            closes_position: None,
            position_side: None,
            attached_stop: None,
        };
        let (decision_book, candidate, outcome) = opening_with_own_stop(book, candidate, own);
        if waits_for_balance(book, side, &outcome) {
            return Err(messages::account_not_loaded());
        }
        let outcome = match outcome {
            Outcome::Sent(sent) => sent,
            Outcome::NotSent(refused) => {
                return Err(refusal_text(&refused.message, &decision_book));
            }
        };
        // one order in, one order out: a flip the core would split into a close and a new order is refused, as on web
        if outcome.sends.len() != 1 {
            return Err(messages::flip_refused());
        }
        let part = outcome.sends[0].clone();
        let mut stop_loss = None;
        if part.bracket_stop == Some(None) && own.is_some() {
            return Err(messages::stop_slot());
        }
        if let Some(Some(bracket)) = part.bracket_stop {
            if own.is_some_and(|own| own != bracket) {
                return Err(messages::stop_slot());
            }
            stop_loss = Some(bracket);
            market_stop_taken(scene, &leg, &part)?;
        }
        let sizing = sizing_of(&decision_book, &candidate, &outcome);
        assert_above_minimum(sizing.as_ref(), trade)?;
        return Ok(OrderDecision {
            part,
            leg,
            stop_loss,
            sizing: sizing.map(|sizing| order_sizing(&order.symbol, sizing)),
            auto_stop_price: None,
            auto_stop_leg: None,
        });
    };
    auto_order_decision(scene, governed, book, order, own, leg, auto)
}

/// A market entry carrying a stop the venue's engine would refuse, before sending it: the gate says why and reserves
/// nothing (TEAL-1038).
fn market_stop_taken(scene: &CliScene, leg: &Leg, part: &SendPart) -> Result<(), String> {
    if !leg.market_filled || leg.trigger.is_some() {
        return Ok(());
    }
    let limit = market_entry_stop_limit(
        scene.exchange_name,
        &scene.trade.market.symbol,
        scene.trade.maximum_amount,
    );
    if part.native_size <= limit {
        Ok(())
    } else if limit > 0.0 {
        Err(messages::market_stop_oversized(limit))
    } else {
        Err(messages::market_stop_unsupported())
    }
}

fn order_sizing(symbol: &str, sizing: Sizing) -> OrderSizing {
    OrderSizing {
        symbol: symbol.to_owned(),
        requested_size: sizing.requested,
        sent_size: sizing.sent,
        max_loss: sizing.max_loss,
        currency: sizing.currency,
        reason: sizing.reason,
    }
}

/// Auto SL's wording of a refusal, except where the venue's engine refuses any stop on a resting entry
/// (`entry_stop_refused`): neither a market order nor turning Auto SL off helps there, so the core's own text stands.
fn auto_worded(outcome: Outcome, book: &Book, admitted: &Candidate, mode: GateMode) -> Outcome {
    let by_venue = book
        .entry_stop_refused
        .is_some_and(|refused| refused.resting)
        && matches!(
            &outcome,
            Outcome::NotSent(refused) if matches!(
                &refused.decision,
                Decision::Refuse(refuse) if refuse.reason == Refusal::RestingNeedsStop
            )
        );
    if !by_venue {
        return auto_stop_worded(outcome, &book.ctx.market);
    }
    enforce_opening_risk(book, admitted, mode)
}

/// Web's `planOpening` under Auto SL, as far as the CLI sends: the trader's own stop takes the auto
/// stop's place for that order (TEAL-478); otherwise the core sizes the order against the auto stop
/// and the maintainer, not the order, carries it.
fn auto_order_decision(
    scene: &CliScene,
    governed: &Governed,
    book: &Book,
    order: &CliOrder,
    own: Option<f64>,
    leg: Leg,
    auto: &mut AutoStopHost,
) -> Result<OrderDecision, String> {
    let trade = scene.trade;
    let symbol = trade.market.symbol.as_str();
    let account = governed.account;
    let own_stop_under_auto = own.is_some();
    let saved = SavedMaxLoss {
        pricing: &CorePricing,
        account,
        symbol,
        positions: auto.positions,
        now: auto.now,
    };
    let frozen = auto.state.with_frozen_max_loss(book, saved, false);
    let candidate = Candidate {
        side: order.side,
        legs: vec![leg.clone()],
        own_stop: false,
        reduce_only: None,
        closes_position: None,
        position_side: None,
        attached_stop: own,
    };
    let decided = decide_enforced_risk_opening(
        auto.state,
        &frozen,
        &candidate,
        GateMode::Cap,
        !own_stop_under_auto,
        OpeningOptions {
            account,
            exchange_name: Some(scene.exchange_name),
        },
        auto.positions,
        auto.now,
    );
    let side = position_side(order.side);
    let (outcome, admitted, auto_stop, auto_sized) = match decided {
        OpeningDecision::Refuse { .. } if needs_unread_balance(&frozen, side) => {
            return Err(messages::account_not_loaded());
        }
        OpeningDecision::Refuse { message, .. } => return Err(message.text),
        OpeningDecision::Decision {
            outcome,
            candidate,
            auto_stop,
            auto_sized,
            ..
        } => (outcome, candidate, auto_stop, auto_sized),
    };
    if waits_for_balance(&frozen, side, &outcome)
        || (auto_sized && needs_unread_balance(&frozen, side))
    {
        return Err(messages::account_not_loaded());
    }
    let outcome = match auto_worded(outcome, &frozen, &admitted, GateMode::Cap) {
        Outcome::Sent(sent) => sent,
        Outcome::NotSent(refused) => return Err(refusal_text(&refused.message, &frozen)),
    };
    if outcome.sends.len() != 1 {
        return Err(messages::flip_refused());
    }
    let part = outcome.sends[0].clone();
    if auto.stops_stay && !own_stop_under_auto && !part.reduce_only {
        fits_with_stops_as_they_are(&frozen, &admitted, &part, &outcome.decision)?;
    }
    let Some((opening, reducing, max_loss)) = decision_sizes(&outcome.decision) else {
        return Ok(OrderDecision {
            part,
            leg: admitted.legs.first().cloned().unwrap_or(leg),
            stop_loss: None,
            sizing: None,
            auto_stop_price: auto_stop.map(|at| at.price),
            auto_stop_leg: None,
        });
    };
    let auto_trimmed = match &auto_stop {
        Some(at) if auto_sized => at.requested_size - at.sent_size,
        _ => 0.0,
    };
    let requested = opening + auto_trimmed;
    let sent = opening_sent(&outcome);
    let currency = risk_currency_of(&frozen.ctx);
    let sizing = (outcome.capped || auto_sized).then(|| {
        let reason = match max_loss {
            Some(max_loss) if sent > 0.0 => {
                messages::sized_down(requested, sent, max_loss, &currency)
            }
            _ if sent > 0.0 => messages::sized_down_mode(requested, sent),
            _ => {
                let core = enforce_opening_risk(&frozen, &admitted, GateMode::Refuse);
                let reason = match auto_worded(core, &frozen, &admitted, GateMode::Refuse) {
                    Outcome::Sent(_) => String::new(),
                    Outcome::NotSent(refused) => format!(" {}", refused.message),
                };
                messages::close_only(reducing, requested, &reason)
            }
        };
        Sizing {
            requested,
            sent,
            reason,
            max_loss,
            currency,
        }
    });
    assert_above_minimum(sizing.as_ref(), trade)?;
    // As web's gate (`applyBracketStop`): every entry carries the stop it was priced with, the trader's own or Auto
    // SL's, except where the side's Full stop already covers its fill. Beside the trader's Full stop farther out,
    // or over it on HyroTrader (whose entry stop takes the Full slot on fill), no stop of Auto SL's can go.
    let bracket = match part.bracket_stop {
        Some(Some(bracket)) => Some(bracket),
        _ => None,
    };
    let covering = match (bracket, own_stop_under_auto) {
        (Some(stop), false) => full_stop_covering(
            auto.state,
            account,
            scene.exchange_name,
            &trade.orders,
            order,
            stop,
            auto.now,
        ),
        _ => None,
    };
    // A Full stop covers only a position still open on the side: the venue cancels it with the position, so a row
    // left from a closed one, or one a close the caller already sent may have flattened, covers nothing
    let covering = covering.filter(|covering| {
        *covering != FullStopCovering::Covered || side_still_open(trade, order, scene.exchange_name)
    });
    if let Some(refusal) = bracket.and_then(|stop| full_stop_refusal(covering, stop)) {
        return Err(refusal);
    }
    let covered = covering == Some(FullStopCovering::Covered);
    let stop_loss = bracket.filter(|_| !covered);
    if stop_loss.is_some() {
        market_stop_taken(scene, &leg, &part)?;
    }
    Ok(OrderDecision {
        part,
        leg: admitted.legs.first().cloned().unwrap_or(leg),
        stop_loss,
        sizing: sizing.map(|sizing| order_sizing(&order.symbol, sizing)),
        auto_stop_price: if own_stop_under_auto || covered {
            None
        } else {
            auto_stop.map(|at| at.price)
        },
        // the trader's own stop stays theirs: Auto SL owns only the stops it set (TEAL-645)
        auto_stop_leg: stop_loss
            .filter(|_| !own_stop_under_auto)
            .map(|trigger| AutoStopLeg {
                trigger,
                restless: cannot_rest(order),
            }),
    })
}

/// The Auto SL decision counts the side's own stops as already moved to the price that holds with the order. Where
/// nothing here will move them, the order goes only if the max loss also holds on the book as it is.
fn fits_with_stops_as_they_are(
    book: &Book,
    admitted: &Candidate,
    part: &SendPart,
    decision: &Decision,
) -> Result<(), String> {
    let mut sent = admitted.clone();
    if let [leg] = sent.legs.as_mut_slice() {
        leg.native_size = part.native_size;
    }
    let Outcome::NotSent(refused) = enforce_opening_risk(book, &sent, GateMode::Refuse) else {
        return Ok(());
    };
    let over_max_loss = matches!(
        &refused.decision,
        Decision::Refuse(refuse) if matches!(
            refuse.reason,
            Refusal::OverRisked
                | Refusal::ExceedsMaxLoss
                | Refusal::NoStop
                | Refusal::NotFullyStopped
                | Refusal::BeyondLastStop
        )
    ) || !matches!(refused.decision, Decision::Refuse(_));
    Err(if over_max_loss {
        let max_loss = decision_sizes(decision).and_then(|(_, _, max_loss)| max_loss);
        messages::stops_must_move(max_loss, &risk_currency_of(&book.ctx))
    } else {
        refusal_text(&refused.message, book)
    })
}

/// The send's reservation (TS `reserveCliSends`), `None` where the core reserves nothing.
#[allow(clippy::too_many_arguments)]
fn reserve_order(
    trade: &TradeRead,
    state: &Reservations,
    governed: &Governed,
    order: &CliOrder,
    decided: &OrderDecision,
    hedged: bool,
    send_id: &str,
    at: f64,
) -> Result<Option<Reservations>, String> {
    let Some(reserve) = decided.part.reserve else {
        return Ok(None);
    };
    let row = NewReservation {
        price: decided.leg.price,
        native_size: decided.part.native_size,
        market_filled: decided.leg.market_filled,
        trigger: decided.leg.trigger,
        send_id: send_id.to_owned(),
        venue_order_ids: None,
        client_ids: Vec::new(),
        account: governed.account.to_owned(),
        symbol: order.symbol.clone(),
        side: order.side,
        leg: leg_side(hedged, order.side),
        bracket_stop: decided.part.bracket_stop,
        known_brackets: None,
        bracket_unread: false,
        confirmed_bracket: None,
        close_only: reserve == SendReserve::Close,
    };
    reserve_from_proven(state, trade, &row, at).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_trims_float_noise_as_js_does() {
        assert_eq!(messages::display_loss(100.00000000001), "100");
        assert_eq!(messages::display_loss(0.0021000001), "0.0021");
        assert_eq!(messages::display_size(0.30000000000000004), "0.3");
        assert_eq!(messages::display_size(1e-7), "1e-7");
        assert_eq!(messages::display_loss(f64::NAN), "NaN");
    }

    #[test]
    fn the_cli_names_the_stop_it_cannot_attach() {
        let core = format!("Not sent. {CORE_RESTING_NEEDS_STOP} {CORE_RESTING_NEEDS_STOP}");
        let mut book =
            crate::host::fixtures::book(&[], crate::settings::MaxLoss::Amount { value: 1.0 });
        assert_eq!(
            refusal_text(&core, &book),
            format!(
                "Not sent. {} {CORE_RESTING_NEEDS_STOP}",
                messages::resting_needs_stop()
            )
        );
        // the venue's own limit stays as the core words it (TEAL-1038)
        book.entry_stop_refused = Some(entry_stop_refused_on("derive", "BTCUSDT"));
        assert_eq!(refusal_text(&core, &book), core);
    }

    #[test]
    fn a_flip_refusal_keeps_only_its_reason() {
        let reason = "Over the max loss.";
        let flip = format!("{FLIP_REFUSED_PREFIX}{reason}{FLIP_REFUSED_SUFFIX}");
        assert_eq!(flip_refusal_reason(&flip), reason);
        assert_eq!(flip_refusal_reason(reason), reason);
        // prefix and suffix overlapping on their shared space: JS `slice` past its end is empty
        let overlap = format!("{FLIP_REFUSED_PREFIX}{}", &FLIP_REFUSED_SUFFIX[1..]);
        assert_eq!(flip_refusal_reason(&overlap), "");
    }

    #[test]
    fn only_verified_fill_events_count() {
        assert_eq!(fill_event_units("binance"), Some(FillEventUnits::Native));
        assert_eq!(fill_event_units("paradex"), Some(FillEventUnits::Native));
        assert_eq!(fill_event_units("okx"), Some(FillEventUnits::Base));
        assert_eq!(fill_event_units("phemex"), None);
    }

    fn exchange<'a>(
        store: &'a AlgoStore,
        extras: &'a StoreExtras,
        chases: &'a [RunningChase],
        twaps: &'a [RunningTwap],
    ) -> CliExchange<'a> {
        CliExchange {
            store,
            extras,
            fresh_positions_read: false,
            chases,
            twaps,
        }
    }

    #[test]
    fn an_out_of_date_list_proves_no_size_zero_or_not() {
        use crate::port::tests::{engine_market, engine_position};
        let long = |held: Option<f64>, complete: bool, stale: bool| {
            let mut store = AlgoStore {
                venue: "bybit".into(),
                ..AlgoStore::default()
            };
            store.markets.insert("S".into(), engine_market("S"));
            store.positions.extend(held.map(|size| {
                let mut position = engine_position("S", 60_000.0 * size);
                position.contracts = size;
                position
            }));
            store.loaded = Some(safe_cex_engine::model::Loaded {
                positions: true,
                positions_complete: complete,
                positions_stale: stale,
                ..Default::default()
            });
            let trade = crate::port::read_trade(&store, &StoreExtras::default(), "S");
            proven_legs(&trade.expect("a listed market")).long
        };
        assert_eq!(long(Some(2.0), true, false), Some(2.0));
        assert_eq!(long(Some(2.0), false, false), Some(2.0));
        assert_eq!(long(None, true, false), Some(0.0));
        assert_eq!(long(None, false, false), None);
        // the engine keeps `positions_complete` through a stream gap
        assert_eq!(long(Some(2.0), true, true), None);
        assert_eq!(long(None, true, true), None);
    }

    #[test]
    fn running_algos_count_at_their_unsent_size() {
        let chase = |id: &str, twap_id: Option<&str>, stopped: bool| RunningChase {
            id: id.into(),
            symbol: "S".into(),
            side: OrderSide::Buy,
            reduce_only: false,
            twap_id: twap_id.map(str::to_string),
            is_stopped: stopped,
            remaining_size: 2.0,
        };
        let chases = [
            chase("c1", None, false),
            chase("child", Some("t1"), false),
            chase("stopped", None, true),
            chase("blank-twap-id", Some(""), false),
        ];
        let twaps = [
            RunningTwap {
                id: "t1".into(),
                symbol: "S".into(),
                side: OrderSide::Sell,
                reduce_only: false,
                completed: false,
                orders_sizes: vec![0.1, 0.2],
                in_flight: Some(0.3),
            },
            RunningTwap {
                id: "done".into(),
                symbol: "S".into(),
                side: OrderSide::Sell,
                reduce_only: false,
                completed: true,
                orders_sizes: vec![1.0],
                in_flight: None,
            },
        ];
        let entries = running_cli_algo_entries(&chases, &twaps, "S", None);
        let ids: Vec<_> = entries.iter().map(|e| e.id.clone().unwrap()).collect();
        assert_eq!(ids, ["c1", "blank-twap-id", "t1"]);
        assert!(entries[0].price.is_nan() && entries[0].market_filled);
        assert_eq!(entries[2].native_size, 0.1 + 0.2 + 0.3);
    }

    #[test]
    fn an_ungoverned_start_passes_unchanged() {
        let store = AlgoStore::default();
        let extras = StoreExtras::default();
        let input = CliAlgoStartInput {
            symbol: "S".into(),
            side: OrderSide::Buy,
            native_size: 3.0,
            reduce_only: false,
            kind: AlgoKind::Twap,
        };
        let unchanged = AlgoStart::Start {
            native_size: 3.0,
            report: None,
        };
        // an unlisted market and no host are both outside the mode
        assert_eq!(
            gate_cli_algo_start(&exchange(&store, &extras, &[], &[]), None, &input, 0.0),
            unchanged
        );
    }

    /// A 0.03 long (or short) from 60,000 whose only stop covers `stopped` of it, on a 1% max loss of 10,000.
    fn admit_market_add(side: OrderSide, stopped: f64, own: Option<f64>) -> Admission {
        use crate::port::tests::{engine_market, engine_order, engine_position};
        use safe_cex_engine::model as engine;

        const SYMBOL: &str = "BTCUSDT";
        let long = side == OrderSide::Buy;
        let mut store = AlgoStore {
            venue: "bybit".into(),
            ..AlgoStore::default()
        };
        store.markets.insert(SYMBOL.into(), engine_market(SYMBOL));
        store.tickers.insert(
            SYMBOL.into(),
            engine::Ticker {
                symbol: SYMBOL.into(),
                last: 60_000.0,
                bid: 60_000.0,
                ask: 60_000.0,
                ..engine::Ticker::default()
            },
        );
        store.balance = Some(engine::Balance {
            used: 0.0,
            free: 10_000.0,
            total: 10_000.0,
            upnl: 0.0,
        });
        store.loaded = Some(engine::Loaded {
            balance: true,
            orders: true,
            markets: true,
            tickers: true,
            positions: true,
            positions_complete: true,
            orders_stale: false,
            positions_stale: false,
        });
        let mut position = engine_position(SYMBOL, 1_800.0);
        position.contracts = 0.03;
        let mut stop = engine_order("sized", SYMBOL);
        stop.kind = engine::OrderType::StopLoss;
        stop.reduce_only = true;
        stop.amount = stopped;
        stop.remaining = stopped;
        if long {
            stop.side = engine::OrderSide::Sell;
            stop.price = 59_500.0;
        } else {
            position.side = engine::PositionSide::Short;
            stop.side = engine::OrderSide::Buy;
            stop.price = 60_500.0;
        }
        store.positions.push(position);
        store.orders.push(stop);

        let trade = read_trade(&store, &StoreExtras::default(), SYMBOL).unwrap();
        let scene = CliScene {
            exchange_name: "bybit",
            trade: &trade,
            fresh_positions_read: true,
            chases: &[],
            twaps: &[],
        };
        let settings = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "maxLoss": { "kind": "percentOfAdjustedBalance", "value": 1 },
            "bufferBps": 0,
            "accountOverrides": {}
        }));
        let host = CliHost {
            settings: SettingsRead::Known {
                settings: settings.unwrap(),
                planned_stops: PlannedStops::default(),
            },
            account: Some("main".into()),
        };
        let order = CliOrder {
            symbol: SYMBOL.into(),
            side,
            order_type: OrderType::Market,
            amount: 0.01,
            price: None,
            trigger_price: None,
            stop_loss: own,
            reduce_only: None,
            close: None,
            time_in_force: None,
            opening: None,
        };
        let ledger = CliLedger::default();
        admit_cli_order(&scene, Some(&host), &ledger, &order, "send", None, 0.0).outcome
    }

    #[test]
    fn an_add_beside_sized_stops_goes_with_its_own_stop() {
        for (side, own) in [
            (OrderSide::Buy, 59_500.0),
            (OrderSide::Buy, 59_600.0),
            (OrderSide::Buy, 59_400.0),
            (OrderSide::Sell, 60_400.0),
        ] {
            let Admission::Admitted(admitted) = admit_market_add(side, 0.03, Some(own)) else {
                panic!("refused an add with its own stop at {own}");
            };
            assert_eq!((admitted.amount, admitted.stop_loss), (0.01, Some(own)));
        }
    }

    #[test]
    fn an_add_beside_sized_stops_is_refused_without_one_or_on_an_unstopped_part() {
        for (stopped, own) in [(0.03, None), (0.02, Some(59_500.0))] {
            let outcome = admit_market_add(OrderSide::Buy, stopped, own);
            assert!(matches!(outcome, Admission::Refused(_)), "{outcome:?}");
        }
    }
}

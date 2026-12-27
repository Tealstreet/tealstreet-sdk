//! TS: `packages/cli-core/src/order/enforcedRisk/` (`gateCliAlgoStart` and the book it builds).
//! The CLI's start rule for an opening chase or TWAP (Sam, 2026-12-13), on a fresh ledger: the host
//! (settings read, account, report) and the exchange (its [`AlgoStore`] and running algos) are plain
//! inputs, and the line the host reports comes back with the admitted size instead of a callback.

use std::rc::Rc;

use safe_cex_algos::AlgoStore;
use safe_cex_num::{math_max, math_min};
use serde::{Deserialize, Serialize};

use crate::attached_legs::fold_attached_legs;
use crate::core::decide::enforce_opening_risk;
use crate::currency::{RiskCurrencyContext, risk_currency_of};
use crate::landed_fills::LandedFills;
use crate::port::{StoreExtras, TradeRead, read_trade};
use crate::reservations::{
    RestingOptions, confirm_landed, no_reservations, reserve_resting_entries, with_reservations,
};
use crate::settings::{
    AccountPolicy, EnforcedPolicy, ModeSettings, PlannedStops, planned_stop_for,
    resolve_enforced_risk_account,
};
use crate::types::{
    Book, Candidate, Decision, GateMode, Leg, NotSentOutcome, Order, OrderSide, Outcome, PerSide,
    PositionMode, PositionSide, Refusal, SentOutcome, WorkingEntry,
};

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
#[derive(Clone, Debug, PartialEq)]
pub struct RunningChase {
    pub id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub reduce_only: bool,
    /// Set on a TWAP's own chase children.
    pub twap_id: Option<String>,
    pub is_stopped: bool,
    pub remaining_size: f64,
}

/// A TWAP the CLI's TWAP manager runs on this exchange.
#[derive(Clone, Debug, PartialEq)]
pub struct RunningTwap {
    pub id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub reduce_only: bool,
    /// `state.status === TwapStatus.Completed`.
    pub completed: bool,
    /// `state.ordersSizes`: the slices still to send.
    pub orders_sizes: Vec<f64>,
    /// `state.inFlight?.size`.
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
        "okx" | "okxeu" | "okxdemo" | "okxeudemo" | "kucoin" | "blofin" | "mexc" => {
            Some(FillEventUnits::Base)
        }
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

    pub fn not_sent(message: &str) -> String {
        format!("Not sent. {message}")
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

/// TS: refusalText. The core's refusal as the CLI says it (`String.replace`: the first only).
pub fn refusal_text(message: &str) -> String {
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

/// A governed order's account, policy and the planned stops its settings read carries.
struct Governed<'a> {
    account: &'a str,
    policy: EnforcedPolicy,
    planned_stops: &'a PlannedStops,
}

/// TS: governedPolicy. `Ok(None)` when the mode does not govern the order (no host, spot, options,
/// mode off or exempt); a refusal when it governs but the account cannot be named or counted.
fn governed_policy<'a>(
    exchange: &CliExchange,
    host: Option<&'a CliHost>,
    trade: &TradeRead,
    algo: Option<AlgoKind>,
) -> Result<Option<Governed<'a>>, String> {
    let Some(host) = host else { return Ok(None) };
    if trade.market.is_spot == Some(true) || trade.market.option.is_some() {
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
    let venue = exchange.store.venue.as_str();
    if !exchange.fresh_positions_read && fill_event_units(venue).is_none() {
        return Err(messages::cannot_confirm_fills(venue, algo));
    }
    Ok(Some(Governed {
        account,
        policy,
        planned_stops,
    }))
}

/// TS: nativeMinimumOf. The market's minimum order size in native units, or 0 (MEXC publishes base).
fn native_minimum_of(trade: &TradeRead, exchange_name: &str) -> f64 {
    let min = trade.minimum_amount;
    if !positive(min) {
        return 0.0;
    }
    if exchange_name != "mexc" {
        return min;
    }
    match trade.market.contract_size {
        Some(size) if positive(size) => min / size,
        _ => 0.0,
    }
}

fn is_hedged(book: &Book) -> bool {
    book.positions
        .iter()
        .any(|p| p.position_mode == Some(PositionMode::Hedged))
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
    exchange: &CliExchange,
    symbol: &str,
    reference: Option<f64>,
) -> Vec<Rc<WorkingEntry>> {
    let price = reference.unwrap_or(f64::NAN);
    let mut entries = Vec::new();
    for chase in exchange.chases {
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
    for twap in exchange.twaps {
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
    Book {
        // the engine lists no quanto market, so no BTC price is ever read
        ctx: RiskCurrencyContext {
            market: trade.market.clone(),
            balance_in_quote: trade.balance_in_quote,
            btc_price: None,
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

/// TS: readBook, on a fresh ledger: the core's book with every resting opening order reserved
/// first, as web does. `at` stamps those reservations (`Date.now()`).
fn read_book(exchange: &CliExchange, trade: &TradeRead, governed: &Governed, at: f64) -> Book {
    let symbol = trade.market.symbol.as_str();
    read_store_book(
        trade,
        governed.account,
        AccountPolicy::Enforced(governed.policy.clone()),
        Some(governed.planned_stops),
        running_cli_algo_entries(exchange, symbol, trade.reference_price),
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

/// The book of a host that knows only the account's store and its running algos: the CLI gate's,
/// and the resident's Auto SL maintainer's (TEAL-835). Every resting opening order is reserved on
/// a fresh ledger stamped `at`. What a row shows filled counts beside the position but for the part `landed`
/// proves the position holds; without it all of it does (TEAL-1150).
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
    let base = build_cli_enforced_risk_book(
        trade,
        account,
        policy,
        planned_stops,
        PerSide::default(),
        extra_entries,
    );
    let options = RestingOptions {
        at,
        hedged: is_hedged(&base),
    };
    let listed = with_unlisted(&base, landed.map_or_else(Vec::new, |l| l.unlisted(symbol)));
    let mut ledger =
        reserve_resting_entries(&no_reservations(), &listed, account, symbol, &options);
    if let Some(landed) = landed {
        for send in &mut ledger.sends {
            let held: f64 = send
                .venue_order_ids
                .iter()
                .map(|id| landed.landed(id))
                .sum();
            confirm_landed(send, held);
        }
    }
    with_reservations(&base, &ledger, account, symbol)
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
    let (requested, reducing, max_loss) = match &outcome.decision {
        Decision::Allow { .. } => return None,
        Decision::Fits(d) => (d.opening_size, d.reducing_size, Some(d.max_loss)),
        Decision::Cap(d) => (d.opening_size, d.reducing_size, Some(d.max_loss)),
        Decision::Refuse(d) => (d.opening_size, d.reducing_size, d.max_loss),
    };
    let currency = risk_currency_of(&book.ctx);
    let sent = outcome
        .sends
        .iter()
        .filter(|part| !part.reduce_only)
        .fold(0.0, |total, part| total + part.native_size);
    let reason = match max_loss {
        Some(max_loss) if sent > 0.0 => messages::sized_down(requested, sent, max_loss, &currency),
        _ if sent > 0.0 => messages::sized_down_mode(requested, sent),
        // a capped flip whose new size fits not at all still sends its closing part (R3), and says why
        _ => {
            let reason = match enforce_opening_risk(book, candidate, GateMode::Refuse) {
                Outcome::Sent(_) => String::new(),
                Outcome::NotSent(refused) => {
                    format!(" {}", refusal_text(&flip_refusal_reason(&refused.message)))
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

/// TS: assertAboveMinimum.
fn assert_above_minimum(
    sizing: Option<&Sizing>,
    trade: &TradeRead,
    exchange_name: &str,
) -> Result<(), String> {
    let Some(sizing) = sizing.filter(|sizing| sizing.sent > 0.0) else {
        return Ok(());
    };
    let minimum = native_minimum_of(trade, exchange_name);
    if sizing.sent < minimum * (1.0 - 1e-9) {
        let description = match sizing.max_loss {
            None => messages::mode(),
            Some(max_loss) => messages::max_loss_description(max_loss, &sizing.currency),
        };
        return Err(messages::below_minimum(&description, sizing.sent, minimum));
    }
    Ok(())
}

/// TS: gateCliAlgoStart. An opening chase or TWAP never blocks for being an algo: the WHOLE algo is
/// gated at start as one opening at its assumed fill, capped to fit, and refused only where an
/// ordinary order would be. No stop can ride an algo's children, so a planned stop does not count.
/// `at` is the host clock. The TWAP's start reservation is ledger state and is left to the host.
pub fn gate_cli_algo_start(
    exchange: &CliExchange,
    host: Option<&CliHost>,
    input: &CliAlgoStartInput,
    at: f64,
) -> AlgoStart {
    admit_algo_start(exchange, host, input, at).unwrap_or_else(AlgoStart::Refused)
}

fn admit_algo_start(
    exchange: &CliExchange,
    host: Option<&CliHost>,
    input: &CliAlgoStartInput,
    at: f64,
) -> Result<AlgoStart, String> {
    let unchanged = AlgoStart::Start {
        native_size: input.native_size,
        report: None,
    };
    if input.reduce_only {
        return Ok(unchanged);
    }
    let Some(trade) = read_trade(exchange.store, exchange.extras, &input.symbol) else {
        return Ok(unchanged);
    };
    let Some(governed) = governed_policy(exchange, host, &trade, Some(input.kind))? else {
        return Ok(unchanged);
    };
    let book = read_book(exchange, &trade, &governed, at);
    let side = match input.side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
    };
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
        reduce_only: None,
        closes_position: None,
        position_side: None,
        attached_stop: None,
    };
    // from flat the core finds no stop: the planned one was set aside because no stop can ride an algo's children
    let refuse_algo = |refused: &NotSentOutcome| -> String {
        match &refused.decision {
            Decision::Refuse(d)
                if d.reason == Refusal::NoStop && planned_on_side(&book).is_some() =>
            {
                messages::algo_needs_stop(input.kind)
            }
            _ => refusal_text(&refused.message),
        }
    };
    let mut decision_book = algo_book.clone();
    let mut outcome = match enforce_opening_risk(&decision_book, &candidate, GateMode::Cap) {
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
        return Ok(unchanged);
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
    assert_above_minimum(sizing.as_ref(), &trade, &exchange.store.venue)?;
    Ok(AlgoStart::Start {
        native_size: part.native_size,
        report: sizing.map(|sizing| messages::algo_sized_down(input.kind, &sizing.reason)),
    })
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
        assert_eq!(
            refusal_text(&core),
            format!(
                "Not sent. {} {CORE_RESTING_NEEDS_STOP}",
                messages::resting_needs_stop()
            )
        );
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
    fn running_algos_count_at_their_unsent_size() {
        let store = AlgoStore::default();
        let extras = StoreExtras::default();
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
        let entries =
            running_cli_algo_entries(&exchange(&store, &extras, &chases, &twaps), "S", None);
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
}

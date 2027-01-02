//! The Auto SL maintainer over JSON (the wasm `AutoStopMaintainer`): one [`Maintainer`] per signed-in
//! process holds the web host's page state ([`AutoStopState`], [`MaintainerState`]) and runs, one at
//! a time, the web host's account round (`scheduleAutoStopMaintenance` + `runPasses`) and pre-entry
//! tighten (`tightenAutoStopBeforeOpening`) in the order `apps/web/src/order/enforcedRiskAutoStop.ts`
//! calls them. Every venue write is a step the host executes and answers; timers and leases stay
//! the host's. Shapes are documented in `sdk-rs/hosts/wasm/js/engine.d.mts`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use serde::Deserialize;

use super::trade::trade_of;
use super::wire::{Res, Wire, obj};
use crate::cli_gate::{
    AutoStopHost, CliOrder, RunningChase, RunningTwap, build_cli_enforced_risk_book,
    is_hedged_trade, leg_of, messages as cli_messages, proven_legs, running_cli_algo_entries,
};
use crate::host::closed_trade::{SideAsk, SidePosition, TradesView, lists_live};
use crate::host::maintainer::{
    Action, AmountLimits, Connection, CorePricing, Event, MaintainerState, OrdersRead, PassContext,
    PassStep, SendResult, SentSideStop, SidePass, SidePlan, SideStopAnswer, StoreView,
    TightenResult, WaitReason, WaitStop, has_whole_position_tpsl, opening_on_its_way,
    places_before_cancel, plan_side, side_ownership_pending, tighten_lacks_full, tighten_settled,
    tighten_targets,
};
use crate::host::messages::{self, Param, RuntimeMessage};
use crate::host::owned_record::{AutoStopOwned, merge_auto_stop_owned};
use crate::host::state::{AutoStopState, ExclusionMark, HostPosition, keeps_full_stop_on};
use crate::host::telemetry::{FailureFields, WindowEnd};
use crate::port::TradeRead;
use crate::reservations::{
    Reservations, RestingOptions, absorb_fills, no_reservations, reserve_resting_entries,
    with_reservations,
};
use crate::settings::{AccountPolicy, PlannedStops, resolve_enforced_risk_account};
use crate::types::{
    AutoStopOrRefused, Book, Leg, Market, Order, OrderSide, PerSide, Position, PositionSide,
};
use crate::venues::attached_stop_held_by;

/// TS: TIGHTEN_WAIT_MS.
const TIGHTEN_WAIT_MS: f64 = 5_000.0;

/// The account's store as one call shows it.
struct ViewData {
    exchange_name: String,
    orders: Vec<Rc<Order>>,
    positions: Vec<HostPosition>,
    positions_loaded: bool,
    positions_complete: bool,
    balance_loaded: bool,
    positions_requested_at: Option<f64>,
    positions_undated: u64,
    private_live: bool,
    orders_loaded: bool,
    /// `store.loaded.orders === true`, where `orders_loaded` is `!== false`.
    orders_read: bool,
    /// The same, false where the host does not say.
    orders_list_read: bool,
    orders_stale: bool,
    positions_stale: bool,
    account_orders_read_at: Option<f64>,
    native: BTreeMap<String, f64>,
    markets: BTreeMap<String, Market>,
    amount_limits: BTreeMap<String, AmountLimits>,
    books: BTreeMap<String, Book>,
    /// Symbols with fills the host has not seen the position hold: their count may be low (TEAL-1150).
    unproven_fills: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ViewExtras {
    planned_stops: Option<PlannedStops>,
    sent_brackets: BTreeMap<String, PerSide>,
    ledger: Option<Reservations>,
    chases: Vec<RunningChase>,
    twaps: Vec<RunningTwap>,
}

fn host_positions(rows: &Wire) -> Res<Vec<HostPosition>> {
    rows.arr()?
        .iter()
        .map(|row| {
            Ok(HostPosition {
                position: row.read::<Position>()?,
                liquidation_price: match row.opt("liquidationPrice") {
                    Some(price) => price.maybe_number()?,
                    None => None,
                },
            })
        })
        .collect()
}

/// The CLI's live book for one trade: the gate's book (`readBook`) without its ledger write.
fn live_book(
    state: &AutoStopState,
    account: &str,
    trade: &TradeRead,
    extras: &ViewExtras,
    now: f64,
) -> Option<Book> {
    let policy = resolve_enforced_risk_account(&state.mode, account);
    if !matches!(policy, AccountPolicy::Enforced(_)) {
        return None;
    }
    let symbol = trade.market.symbol.as_str();
    let base = build_cli_enforced_risk_book(
        trade,
        account,
        policy,
        extras.planned_stops.as_ref(),
        extras
            .sent_brackets
            .get(symbol)
            .copied()
            .unwrap_or_default(),
        running_cli_algo_entries(&extras.chases, &extras.twaps, symbol, trade.reference_price),
    );
    let ledger = match &extras.ledger {
        Some(ledger) => absorb_fills(ledger, account, symbol, &proven_legs(trade)),
        None => no_reservations(),
    };
    let hedged = is_hedged_trade(&trade.positions, symbol, &ledger, trade.account_hedged);
    let ledger = reserve_resting_entries(
        &ledger,
        &base,
        account,
        symbol,
        &RestingOptions { at: now, hedged },
    );
    Some(with_reservations(&base, &ledger, account, symbol))
}

fn view_of(view: &Wire, state: &AutoStopState, account: &str, now: f64) -> Res<ViewData> {
    let positions = host_positions(view.get("positions"))?;
    let orders: Vec<Rc<Order>> = view
        .get("orders")
        .read::<Vec<Order>>()?
        .into_iter()
        .map(Rc::new)
        .collect();
    let rows: Vec<Position> = positions.iter().map(|row| row.position.clone()).collect();
    let extras: ViewExtras = view.read()?;
    let mut markets = BTreeMap::new();
    let mut amount_limits = BTreeMap::new();
    let mut books = BTreeMap::new();
    for (symbol, spec) in view.members("trades")?.into_iter().flatten() {
        let trade = trade_of(spec, Some((&rows, &orders)))
            .map_err(|error| format!("trades.{symbol}: {error}"))?;
        if let Some(book) = live_book(state, account, &trade, &extras, now) {
            books.insert(symbol.clone(), book);
        }
        let limits = spec.get("market").get("limits").get("amount");
        let limit = |key: &str| {
            limits
                .get(key)
                .num()
                .ok()
                .filter(|at| at.is_finite())
                .unwrap_or(0.0)
        };
        amount_limits.insert(
            symbol.clone(),
            AmountLimits {
                min: limit("min"),
                max: limit("max"),
            },
        );
        markets.insert(symbol.clone(), trade.market);
    }
    let unless_false = |key: &str| view.opt(key).is_none_or(|loaded| loaded.is_true());
    let orders_loaded = unless_false("ordersLoaded");
    Ok(ViewData {
        exchange_name: view.get("exchangeName").str()?.to_owned(),
        orders,
        positions,
        positions_loaded: view.get("positionsLoaded").is_true(),
        positions_complete: view.get("positionsComplete").is_true(),
        balance_loaded: unless_false("balanceLoaded"),
        positions_requested_at: view.maybe("positionsRequestedAt")?,
        positions_undated: view.maybe::<f64>("positionsUndated")?.unwrap_or(0.0) as u64,
        private_live: unless_false("privateLive"),
        orders_loaded,
        orders_read: view
            .opt("ordersRead")
            .map_or(orders_loaded, |read| read.is_true()),
        orders_list_read: view.get("ordersRead").is_true(),
        orders_stale: view.get("ordersStale").is_true(),
        positions_stale: view.get("positionsStale").is_true(),
        account_orders_read_at: view.maybe("accountOrdersReadAt")?,
        native: view.maybe("nativeRemaining")?.unwrap_or_default(),
        markets,
        amount_limits,
        books,
        unproven_fills: view.maybe("unprovenFills")?.unwrap_or_default(),
    })
}

impl ViewData {
    /// The CLI's view says only whether the whole list is complete.
    fn cover(&self) -> &'static dyn Fn(&str) -> bool {
        if self.positions_complete {
            &|_| true
        } else {
            &|_| false
        }
    }

    fn store<'a>(
        &'a self,
        symbol: &str,
        remaining: &'a dyn Fn(&Order) -> Option<f64>,
    ) -> StoreView<'a> {
        StoreView {
            exchange_name: &self.exchange_name,
            orders: &self.orders,
            positions: &self.positions,
            positions_loaded: self.positions_loaded,
            positions_cover: self.cover(),
            balance_loaded: self.balance_loaded,
            positions_requested_at: self.positions_requested_at,
            positions_undated: self.positions_undated,
            private_live: self.private_live,
            orders_loaded: self.orders_loaded,
            orders_list_read: self.orders_list_read,
            orders_stale: self.orders_stale,
            positions_stale: self.positions_stale,
            account_orders_read_at: self.account_orders_read_at,
            // the CLI never waits on a causal read before a first stop (`reads_first` is the resident's)
            orders_read: &|_| OrdersRead::Unprovable,
            amount_limits: self.amount_limits.get(symbol).copied().unwrap_or_default(),
            market: self.markets.get(symbol),
            live_book: self.books.get(symbol),
            remaining_native: remaining,
            count_may_be_low: self.unproven_fills.iter().any(|held| held == symbol),
            price_is_old: false,
        }
    }
}

/// One step of a run, as the host reads it.
enum Step {
    Send {
        action: Action,
        symbol: String,
        side: PositionSide,
    },
    Wait(f64),
    Finished,
    Refused(RuntimeMessage),
    Retired,
}

/// A wait answered before, given back by the host.
#[derive(Deserialize)]
struct KeptWait {
    symbol: String,
    side: PositionSide,
    reason: WaitReason,
    stop: WaitStop,
}

/// An account round: each side's pass with its outstanding write, the first one the host's.
/// One side's pass in a round, with the write it asks for next.
struct Queued {
    pass: SidePass,
    action: Action,
    symbol: String,
    side: PositionSide,
    k: String,
    m: String,
    /// It has sent a write: from then on only its answers drive it.
    sent: bool,
}

struct Round {
    pending: VecDeque<Queued>,
}

#[derive(Clone)]
enum Tighten {
    MoveRecheck {
        deadline: f64,
    },
    Full {
        placed: bool,
        deadline: f64,
    },
    AwaitFull {
        before: BTreeSet<String>,
        whole_tpsl_visible: bool,
        deadline: f64,
    },
    Pass {
        pass: Box<SidePass>,
        moved: BTreeSet<String>,
    },
    Amend {
        queue: VecDeque<Rc<Order>>,
        moved: BTreeSet<String>,
    },
    Settle {
        moved: BTreeSet<String>,
        deadline: f64,
    },
}

/// TS tightenAutoStop for one opening: `plan` and `price` are its first plan's.
struct TightenRun {
    account: String,
    symbol: String,
    side: PositionSide,
    k: String,
    m: String,
    legs: Vec<Leg>,
    plan: Option<SidePlan>,
    price: f64,
    stage: Tighten,
}

enum Run {
    Round { account: String, round: Round },
    Tighten(Box<TightenRun>),
}

/// The `AutoStopMaintainer`'s state: the web host's page memory for one signed-in process.
pub struct Maintainer {
    state: AutoStopState,
    maintainer: MaintainerState,
    run: Option<Run>,
}

/// TS `key` and `memoryKey`: the side's venue key and the memory key of its owner's lifetime.
fn keys(input: &Wire, account: &str, symbol: &str, side: PositionSide) -> Res<(String, String)> {
    let owner = input.opt("owner").map_or(Ok("cli"), Wire::str)?;
    let lifetime = match input.opt("lifetime") {
        Some(Wire::Num(n)) => safe_cex_num::js_number_string(*n),
        Some(other) => other.str()?.to_owned(),
        None => "0".to_owned(),
    };
    let k = format!("{owner}\u{0}{account}\u{0}{symbol}\u{0}{}", side_name(side));
    let m = format!("{lifetime}\u{0}{k}");
    Ok((k, m))
}

fn side_name(side: PositionSide) -> &'static str {
    match side {
        PositionSide::Long => "long",
        PositionSide::Short => "short",
    }
}

fn stop_side(side: PositionSide) -> OrderSide {
    match side {
        PositionSide::Long => OrderSide::Sell,
        PositionSide::Short => OrderSide::Buy,
    }
}

fn result_of(result: &Wire) -> Res<Option<SendResult>> {
    Ok(match result.get("kind").str().unwrap_or("poll") {
        "done" => Some(SendResult::Done {
            ids: result.maybe("ids")?.unwrap_or_default(),
        }),
        "failed" => Some(SendResult::Failed {
            message: result.get("message").str().unwrap_or_default().to_owned(),
            may_have_taken_effect: result.get("mayHaveTakenEffect").is_true(),
            fields: FailureFields {
                venue_code: result.maybe("venueCode")?,
                unprotected: result.get("unprotected").is_true(),
                ..FailureFields::default()
            },
        }),
        "accountChanged" => Some(SendResult::AccountChanged),
        "poll" => None,
        other => return Err(format!("unknown result kind {other}")),
    })
}

/// `venue` names the account's exchange: an Auto SL stop goes out on its trigger source (TEAL-755).
pub(super) fn action_wire(action: &Action, venue: &str) -> Wire {
    match action {
        Action::Amend {
            order,
            price,
            amount,
        } => {
            let mut out = obj([
                ("kind", Wire::Str("amend".into())),
                ("order", Wire::of(&**order)),
            ]);
            if let Wire::Obj(members) = &mut out {
                if let Some(price) = price {
                    members.insert("price".into(), Wire::Num(*price));
                }
                if let Some(amount) = amount {
                    members.insert("amount".into(), Wire::Num(*amount));
                }
            }
            out
        }
        Action::PlaceStop {
            symbol,
            side,
            price,
            amount,
            replaces,
        } => {
            let mut out = obj([
                ("kind", Wire::Str("placeStop".into())),
                ("symbol", Wire::Str(symbol.clone())),
                ("side", Wire::of(side)),
                ("price", Wire::Num(*price)),
                ("amount", Wire::Num(*amount)),
                ("reduceOnly", Wire::Bool(true)),
            ]);
            if let (Wire::Obj(members), Some(trigger)) =
                (&mut out, crate::auto_stop_trigger(venue, symbol))
            {
                members.insert("slTriggerType".into(), Wire::of(&trigger));
            }
            // else the engine counts the old stop too and refuses this one (TEAL-1122)
            if let (Wire::Obj(members), Some(old)) = (&mut out, replaces) {
                members.insert("replacesOrderId".into(), Wire::Str(old.clone()));
            }
            out
        }
        Action::Cancel { orders } => obj([
            ("kind", Wire::Str("cancel".into())),
            (
                "orders",
                Wire::Arr(orders.iter().map(|o| Wire::of(&**o)).collect()),
            ),
        ]),
        Action::Pause { delay_ms } => obj([
            ("kind", Wire::Str("pause".into())),
            ("delayMs", Wire::Num(*delay_ms)),
        ]),
        Action::ReadOrders { symbol } => obj([
            ("kind", Wire::Str("readOrders".into())),
            ("symbol", Wire::Str(symbol.clone())),
        ]),
        Action::ReadPosition { symbol, side } => obj([
            ("kind", Wire::Str("readPosition".into())),
            ("symbol", Wire::Str(symbol.clone())),
            ("side", Wire::of(side)),
        ]),
    }
}

fn step_wire(step: Step, venue: &str) -> Wire {
    match step {
        Step::Send {
            action,
            symbol,
            side,
        } => obj([
            ("send", action_wire(&action, venue)),
            ("symbol", Wire::Str(symbol)),
            ("side", Wire::of(&side)),
        ]),
        Step::Wait(ms) => obj([("wait", Wire::Num(ms))]),
        Step::Finished => obj([("finished", Wire::Bool(true))]),
        Step::Refused(message) => obj([
            ("finished", Wire::Bool(true)),
            ("refused", Wire::of(&message)),
        ]),
        Step::Retired => obj([
            ("finished", Wire::Bool(true)),
            ("retired", Wire::Bool(true)),
        ]),
    }
}

/// `k`'s account, symbol and side (`owner\0account\0symbol\0side`).
fn key_parts(k: &str) -> [(&'static str, Wire); 3] {
    let parts: Vec<&str> = k.split('\u{0}').collect();
    let part = |i: usize| Wire::Str(parts.get(i).copied().unwrap_or_default().to_owned());
    [("account", part(1)), ("symbol", part(2)), ("side", part(3))]
}

fn venue_key(m: &str) -> &str {
    m.split_once('\u{0}').map_or("", |(_, k)| k)
}

/// `None` for a telemetry record, which this host has no use for.
fn event_wire(event: Event) -> Option<Wire> {
    let timer = |kind: &str, k: &str, delay_ms: Option<f64>| {
        let mut out = obj([
            ("kind", Wire::Str(kind.into())),
            ("k", Wire::Str(k.to_owned())),
        ]);
        if let (Wire::Obj(members), Some(delay_ms)) = (&mut out, delay_ms) {
            members.insert("delayMs".into(), Wire::Num(delay_ms));
        }
        out
    };
    let mut out = match &event {
        Event::Warn { m, message } => obj([
            ("kind", Wire::Str("warn".into())),
            ("m", Wire::Str(m.clone())),
            ("message", Wire::of(message)),
        ]),
        Event::ClearWarning { m } => obj([
            ("kind", Wire::Str("clearWarning".into())),
            ("m", Wire::Str(m.clone())),
        ]),
        Event::NearLiquidation {
            m,
            symbol,
            side,
            committed_loss,
            currency,
        } => {
            let risk = format!("{} {currency}", cli_messages::display_loss(*committed_loss));
            obj([
                ("kind", Wire::Str("nearLiquidation".into())),
                ("m", Wire::Str(m.clone())),
                ("committedLoss", Wire::Num(*committed_loss)),
                ("currency", Wire::Str(currency.clone())),
                (
                    "message",
                    Wire::of(&messages::auto_near_liquidation(symbol, *side, &risk)),
                ),
            ])
        }
        Event::RecheckAfter { k, delay_ms } => timer("recheckAfter", k, Some(*delay_ms)),
        Event::RetryAfter { k, delay_ms } => timer("retryAfter", k, Some(*delay_ms)),
        Event::CancelRetry { k } => timer("cancelRetry", k, None),
        Event::CheckPastLossAfter { k, delay_ms } => {
            timer("checkPastLossAfter", k, Some(*delay_ms))
        }
        Event::CancelPastLossCheck { k } => timer("cancelPastLossCheck", k, None),
        Event::PassAgain { k } => timer("passAgain", k, None),
        // telemetry, and the resident's causal-read and turn-on events, which this host never enables
        Event::Record(_)
        | Event::MoveWaitsForPrice { .. }
        | Event::ReadOrders { .. }
        | Event::FirstStopUnproven { .. }
        | Event::JudgedPending { .. } => return None,
    };
    let k = match &event {
        Event::Warn { m, .. } | Event::ClearWarning { m } | Event::NearLiquidation { m, .. } => {
            venue_key(m).to_owned()
        }
        Event::RecheckAfter { k, .. }
        | Event::RetryAfter { k, .. }
        | Event::CancelRetry { k }
        | Event::CheckPastLossAfter { k, .. }
        | Event::CancelPastLossCheck { k }
        | Event::PassAgain { k } => k.clone(),
        Event::Record(_)
        | Event::MoveWaitsForPrice { .. }
        | Event::ReadOrders { .. }
        | Event::FirstStopUnproven { .. }
        | Event::JudgedPending { .. } => return None,
    };
    if let Wire::Obj(members) = &mut out {
        for (key, value) in key_parts(&k) {
            members.insert(key.to_owned(), value);
        }
    }
    Some(out)
}

/// TS tightenFailedMessage: the venue's reason after the sentence, without its full stop.
fn tighten_failed(reason: Param) -> RuntimeMessage {
    messages::auto_tighten_failed(Param::reason(reason))
}

impl Maintainer {
    /// `{mode, owned?, frozen?, excluded?}`: the raw stored settings (`trade.enforcedRiskMode` and
    /// its Auto SL records). The CLI supplies ownership evidence from that settings read.
    pub fn new(settings: &str) -> Res<Self> {
        let input = Wire::parse(settings)?;
        let mut state = AutoStopState::new(
            crate::settings::with_enforced_risk_defaults(&super::json_at(&input, "mode")),
            &super::json_at(&input, "owned"),
            &super::json_at(&input, "frozen"),
            &super::json_at(&input, "excluded"),
        )
        .keeps_ended_trades();
        state.set_auto_stop_owned_reader(false);
        Ok(Maintainer {
            state,
            maintainer: MaintainerState::default(),
            run: None,
        })
    }

    /// A settings read landed: the same shape as [`Maintainer::new`]; records left out are kept.
    pub fn set_settings(&mut self, settings: &str) -> Res<()> {
        let input = Wire::parse(settings)?;
        self.state.mode =
            crate::settings::with_enforced_risk_defaults(&super::json_at(&input, "mode"));
        if let Some(owned) = input.opt("owned") {
            self.state.set_stored_owned(&owned.to_json());
        }
        if let Some(frozen) = input.opt("frozen") {
            self.state.set_frozen_max_loss(&frozen.to_json());
        }
        if let Some(excluded) = input.opt("excluded") {
            self.state.set_auto_stop_excluded(&excluded.to_json());
        }
        Ok(())
    }

    /// `{account, market, exchangeName, side?}`: TS autoStopActive (autoStopActiveForSide with `side`).
    pub fn active(&self, input: &str) -> Res<bool> {
        let input = Wire::parse(input)?;
        let account = input.get("account").str()?;
        let market: Option<Market> = input.maybe("market")?;
        let exchange = input.get("exchangeName").str()?;
        Ok(match input.maybe::<PositionSide>("side")? {
            Some(side) => {
                self.state
                    .auto_stop_active_for_side(account, market.as_ref(), exchange, side)
            }
            None => self
                .state
                .auto_stop_active(account, market.as_ref(), exchange),
        })
    }

    /// The frozen max loss record as this maintainer holds it (`trade.enforcedRiskAutoStopFrozen`), so the
    /// host can send what its rounds froze to the server, as web's `frozenWriter` does (TEAL-726).
    pub fn frozen(&self) -> String {
        self.state.frozen().to_string()
    }

    /// What this maintainer recorded in the ownership record (`trade.enforcedRiskAutoStopOwned`) since the last
    /// call, merged into one record, else an empty string. The server merges it as a set (as web's
    /// `writeAutoStopOwnedToServer`), so only the changes travel and the next device still learns that an
    /// untaggable stop (Bybit's Full slot) is Auto SL's.
    pub fn take_owned_record(&mut self) -> String {
        self.state
            .take_owned_changes()
            .into_iter()
            .reduce(|a, b| merge_auto_stop_owned(&a, &b).unwrap_or_default())
            .filter(|merged| *merged != AutoStopOwned::default())
            .map(|merged| merged.to_json().to_string())
            .unwrap_or_default()
    }

    /// The Auto SL exclusions as this maintainer holds them (`trade.enforcedRiskAutoStopExcluded`), so a host
    /// that cannot write them back can keep a side it saw flat and forgot from being restored by a later read.
    pub fn excluded(&self) -> String {
        let mut out = serde_json::Map::new();
        for (account, symbols) in self.state.excluded() {
            let mut row = serde_json::Map::new();
            for (symbol, sides) in symbols {
                let mut flags = serde_json::Map::new();
                for (side, mark) in [("long", sides.long), ("short", sides.short)] {
                    let mark = match mark {
                        Some(ExclusionMark::Excluded) => serde_json::Value::Bool(true),
                        Some(ExclusionMark::Pending) => "pending".into(),
                        None => continue,
                    };
                    flags.insert(side.into(), mark);
                }
                if !flags.is_empty() {
                    row.insert(symbol.clone(), serde_json::Value::Object(flags));
                }
            }
            if !row.is_empty() {
                out.insert(account.clone(), serde_json::Value::Object(row));
            }
        }
        serde_json::Value::Object(out).to_string()
    }

    /// The events since the last drain, as a JSON array.
    pub fn take_events(&mut self) -> String {
        Wire::Arr(
            self.maintainer
                .take_events()
                .into_iter()
                .filter_map(event_wire)
                .collect(),
        )
        .to_text()
    }

    /// `cliAdmitOrder` under this process's Auto SL state: where Auto SL is active for the order's
    /// side, the web gate's opening decision. Positions may carry `liquidationPrice`. `stopsStay`: no
    /// tighten ran, so the order must also fit with the side's stops where they are.
    pub fn admit_order(&mut self, input: &str) -> Res<String> {
        let input = Wire::parse(input)?;
        let positions = host_positions(input.get("trade").get("positions"))?;
        let mut host = AutoStopHost {
            state: &mut self.state,
            positions: &positions,
            now: input.get("at").num()?,
            stops_stay: input.get("stopsStay").is_true(),
        };
        Ok(super::cli::admit_order(&input, Some(&mut host))?.to_text())
    }

    /// `cliAlgoStart` under this process's Auto SL state: a side Auto SL runs is priced at its
    /// frozen max loss, as `admitOrder` prices a direct order.
    pub fn algo_start(&self, input: &str) -> Res<String> {
        let input = Wire::parse(input)?;
        let trade = input.opt("trade").filter(|trade| !trade.is_null());
        let positions = match trade {
            Some(trade) => host_positions(trade.get("positions"))?,
            None => Vec::new(),
        };
        Ok(super::cli::algo_start(&input, Some((&self.state, &positions)))?.to_text())
    }

    /// `{account, exchangeName, symbol, side, entryIds, trigger, restless, mayBePlaced, now}`: an
    /// opening that carried Auto SL's stop (`autoStopLeg`) was answered (web's settle). Its entries
    /// are Auto SL's, and so is its stop leg once an entry is known placed, or a restless entry may be.
    pub fn note_own_entry(&mut self, input: &str) -> Res<()> {
        let input = Wire::parse(input)?;
        let account = input.get("account").str()?;
        let now = input.get("now").num()?;
        let entry_ids: Vec<String> = input.maybe("entryIds")?.unwrap_or_default();
        let restless = input.get("restless").is_true();
        self.state
            .remember_own_auto_stop_entries(&entry_ids, account, now);
        if !entry_ids.is_empty() || (restless && input.get("mayBePlaced").is_true()) {
            self.state.remember_own_auto_stop_leg(
                account,
                input.get("exchangeName").str()?,
                input.get("symbol").str()?,
                input.get("side").read::<PositionSide>()?,
                input.get("trigger").num()?,
                restless,
                now,
            );
        }
        Ok(())
    }

    /// `{account, exchangeName, symbol, side, orders, now}`: the trader sets the side's Full stop
    /// (web `createStopLossOrder`). `{refused: RuntimeMessage}` while an own HyroTrader entry's
    /// bracket rests on the side (it would replace that stop on fill), else `{taken: ids}`: every id
    /// in the slot is the trader's from now on, and `taken` were Auto SL's, to hand back on a refusal.
    pub fn note_trader_full_stop(&mut self, input: &str) -> Res<String> {
        let stop = TraderFullStop::read(input)?;
        if let Some(refused) = self.trader_full_stop_refused(&stop) {
            return Ok(refused);
        }
        let (account, orders, now) = (&stop.account, &stop.orders, stop.now);
        let mut taken: Vec<String> = orders
            .iter()
            .filter(|o| stop.edited.contains(&o.id))
            .filter(|o| self.state.owns_auto_stop(o, orders, account, now))
            .map(|o| o.id.clone())
            .collect();
        if keeps_full_stop_on(&stop.exchange) {
            let slot = self.state.note_trader_full_stop(
                account,
                orders,
                &stop.symbol,
                stop.side,
                &stop.exchange,
                now,
            );
            taken.extend(slot.into_iter().filter(|id| !stop.edited.contains(id)));
        }
        if !stop.edited.is_empty() {
            self.state.disown_auto_stops(&stop.edited, account, now);
        }
        Ok(obj([("taken", Wire::of(&taken))]).to_text())
    }

    /// `noteTraderFullStop`'s input, checked without taking the slot: `{refused: RuntimeMessage}`
    /// where it would refuse, else `{}`. A host asks before it removes the stop being replaced.
    pub fn trader_full_stop_refusal(&self, input: &str) -> Res<String> {
        let stop = TraderFullStop::read(input)?;
        Ok(self
            .trader_full_stop_refused(&stop)
            .unwrap_or_else(|| obj([]).to_text()))
    }

    fn trader_full_stop_refused(&self, stop: &TraderFullStop) -> Option<String> {
        let rests = keeps_full_stop_on(&stop.exchange)
            && self.state.own_bracket_rests_under_full_slot(
                &stop.account,
                &stop.orders,
                &stop.symbol,
                stop.side,
                &stop.exchange,
                stop.now,
            );
        rests.then(|| {
            let refused = messages::auto_bracket_rests_under_full_stop();
            obj([("refused", Wire::of(&refused))]).to_text()
        })
    }

    /// `{account, ids, now}`: a trader's Full stop was definitively refused, so the ids
    /// `noteTraderFullStop` took are Auto SL's again (web's hand-back).
    pub fn restore_own_auto_stops(&mut self, input: &str) -> Res<()> {
        let input = Wire::parse(input)?;
        let account = input.get("account").str()?;
        let now = input.get("now").num()?;
        let ids: Vec<String> = input.maybe("ids")?.unwrap_or_default();
        for id in ids {
            self.state.remember_own_auto_stop(&id, account, now);
        }
        Ok(())
    }

    /// `{account, owner?, view, listedMarkets, privateConnected, privateCloses, canAsk, now}`: the
    /// account's store changed, whoever maintains it. What only a store seen frame by frame shows is noted
    /// here: the connection, a shared stop on its way back, a trade's close. `{round, asks, dueAt?}`: run a
    /// round; read these sides' positions and answer each through [`Self::note_side_answer`]; look again then.
    pub fn note_store(&mut self, input: &str) -> Res<String> {
        let input = Wire::parse(input)?;
        let account = input.get("account").str()?;
        let owner = input.opt("owner").map_or(Ok("cli"), Wire::str)?;
        let now = input.get("now").num()?;
        let data = view_of(input.get("view"), &self.state, account, now)?;
        let listed: BTreeSet<String> = input.maybe("listedMarkets")?.unwrap_or_default();
        let connection = Connection {
            connected: input
                .opt("privateConnected")
                .is_none_or(|connected| connected.is_true()),
            closes: input.maybe::<f64>("privateCloses")?.unwrap_or(0.0) as u64,
        };
        let retry = self.maintainer.note_connection(
            account,
            connection,
            data.orders_read,
            data.orders_stale,
            now,
        );
        self.state
            .adopt_own_stops_placed_again(account, &data.exchange_name, &data.orders, now);
        let remaining = |order: &Order| data.native.get(&order.id).copied();
        self.maintainer
            .note_shared_stops(owner, account, &data.store("", &remaining), now);
        let ended = self.state.follow_closed_trades(
            account,
            None,
            &TradesView {
                positions: &data.positions,
                positions_loaded: data.positions_loaded,
                positions_cover: data.cover(),
                positions_stale: data.positions_stale,
                balance_loaded: data.balance_loaded,
                live: lists_live(data.private_live, data.orders_stale, data.positions_stale),
                positions_requested_at: data.positions_requested_at,
                positions_undated: data.positions_undated,
                has_market: &|symbol| listed.contains(symbol),
            },
            now,
        );
        let can_ask = input.get("canAsk").is_true();
        let asks = if can_ask {
            self.state.take_side_asks(account, now)
        } else {
            Vec::new()
        };
        let due = [
            self.maintainer.stale_orders_wait_ends(account, now),
            can_ask
                .then(|| self.state.closed_trades_due(account))
                .flatten(),
        ];
        let mut out = obj([
            ("round", Wire::Bool(retry || ended)),
            (
                "asks",
                Wire::Arr(
                    asks.iter()
                        .map(|ask| {
                            obj([
                                ("symbol", Wire::Str(ask.symbol.clone())),
                                ("side", Wire::of(&ask.side)),
                                ("id", Wire::Num(ask.id() as f64)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ]);
        if let (Wire::Obj(members), Some(at)) =
            (&mut out, due.into_iter().flatten().min_by(f64::total_cmp))
        {
            members.insert("dueAt".into(), Wire::Num(at));
        }
        Ok(out.to_text())
    }

    /// `{account, symbol, side, id, position: 'flat' | 'open' | 'unlisted'}`: the exchange answered an ask.
    /// True when it ended the trade, so a round saves that. A read that failed is not an answer.
    pub fn note_side_answer(&mut self, input: &str) -> Res<bool> {
        let input = Wire::parse(input)?;
        let ask = SideAsk::with_id(
            input.get("symbol").str()?.to_owned(),
            input.get("side").read()?,
            input.get("id").num()? as u64,
        );
        let position = match input.get("position").str()? {
            "flat" => SidePosition::Flat,
            "open" => SidePosition::Open,
            "unlisted" => SidePosition::Unlisted,
            other => return Err(format!("unknown position {other}")),
        };
        Ok(self
            .state
            .note_side_answer(input.get("account").str()?, &ask, position))
    }

    /// `{account, handedOver, now}`: this process no longer maintains the account, so its moves and
    /// waits start over when it does again (web `endAutoStopWindows`).
    pub fn end_maintenance(&mut self, input: &str) -> Res<()> {
        let input = Wire::parse(input)?;
        let end = if input.get("handedOver").is_true() {
            WindowEnd::HandedOver
        } else {
            WindowEnd::Inactive
        };
        self.maintainer.end_unprotected_windows(
            input.get("account").str()?,
            end,
            input.get("now").num()?,
        );
        Ok(())
    }

    /// `{account, owner?, lifetime?, view, now, settingsCurrent}`: the account's round, every side
    /// planned before any applies (TS starts every pass at once). The first step.
    pub fn begin_round(&mut self, input: &str) -> Res<String> {
        let input = Wire::parse(input)?;
        if self.run.is_some() {
            return Err("a round or tighten is already running".into());
        }
        let account = input.get("account").str()?.to_owned();
        let now = input.get("now").num()?;
        let settings_current = input.get("settingsCurrent").is_true();
        let data = view_of(input.get("view"), &self.state, &account, now)?;
        let venue = data.exchange_name.clone();
        let symbols = self.maintainer.begin_account_round(
            &mut self.state,
            &account,
            &data.exchange_name,
            &data.orders,
            &data.positions,
            data.positions_loaded,
            data.cover(),
            data.orders_read,
            data.orders_stale,
            data.positions_stale,
            &|symbol, side| {
                data.books
                    .get(symbol)
                    .is_some_and(|book| opening_on_its_way(book, symbol, side))
            },
            now,
        );
        let remaining = |order: &Order| data.native.get(&order.id).copied();
        let mut applying = Vec::new();
        for symbol in symbols {
            for side in [PositionSide::Long, PositionSide::Short] {
                let (k, m) = keys(&input, &account, &symbol, side)?;
                let mut pass = SidePass::new(&account, &symbol, side, &k, &m);
                let mut ctx = PassContext {
                    pricing: &CorePricing,
                    maintainer: &mut self.maintainer,
                    state: &mut self.state,
                    view: data.store(&symbol, &remaining),
                    settings_current,
                    now,
                };
                if pass.plan(&mut ctx).is_none() {
                    applying.push((pass, symbol.clone(), side, k, m));
                }
            }
        }
        let mut pending = VecDeque::new();
        for (mut pass, symbol, side, k, m) in applying {
            let mut ctx = PassContext {
                pricing: &CorePricing,
                maintainer: &mut self.maintainer,
                state: &mut self.state,
                view: data.store(&symbol, &remaining),
                settings_current,
                now,
            };
            if let PassStep::Send(action) = pass.next(&mut ctx) {
                pending.push_back(Queued {
                    pass,
                    action,
                    symbol,
                    side,
                    k,
                    m,
                    sent: false,
                });
            }
        }
        if let Some(front) = pending.front_mut() {
            front.sent = true;
        }
        let step = Self::round_step(&pending);
        if !matches!(step, Step::Finished) {
            self.run = Some(Run::Round {
                account,
                round: Round { pending },
            });
        }
        Ok(step_wire(step, &venue).to_text())
    }

    /// Whether the run's outstanding write is a stop placed for the side.
    fn sending_stop(&self, k: &str) -> bool {
        match &self.run {
            Some(Run::Round { round, .. }) => (round.pending.front())
                .is_some_and(|q| q.k == k && matches!(q.action, Action::PlaceStop { .. })),
            Some(Run::Tighten(run)) => {
                let placing = matches!(
                    run.stage,
                    Tighten::AwaitFull { .. } | Tighten::Full { placed: true, .. }
                );
                run.k == k && placing
            }
            None => false,
        }
    }

    /// `{account, owner?, lifetime?, view, now, kept?}`: `[{symbol, side, reason, stop}]`, each shown position auto
    /// stop loss waits on, by [`MaintainerState::side_wait`]. `kept`: earlier answers for sides the position list
    /// no longer shows but cannot clear. A read, for the host to show; ask at any time.
    pub fn waits(&self, input: &str) -> Res<String> {
        let input = Wire::parse(input)?;
        let account = input.get("account").str()?;
        let now = input.get("now").num()?;
        let data = view_of(input.get("view"), &self.state, account, now)?;
        let remaining = |order: &Order| data.native.get(&order.id).copied();
        let kept: Vec<KeptWait> = input.maybe("kept")?.unwrap_or_default();
        let wire = |symbol: &str, side: PositionSide, (reason, stop): (WaitReason, WaitStop)| {
            obj([
                ("symbol", Wire::Str(symbol.to_owned())),
                ("side", Wire::of(&side)),
                ("reason", Wire::of(&reason)),
                ("stop", Wire::of(&stop)),
            ])
        };
        let mut seen = BTreeSet::new();
        let mut waits = Vec::new();
        for row in &data.positions {
            let (symbol, side) = (row.position.symbol.as_str(), row.position.side);
            let (k, _) = keys(&input, account, symbol, side)?;
            if !seen.insert(k.clone()) {
                continue;
            }
            let view = data.store(symbol, &remaining);
            let wait = self.maintainer.side_wait(
                &CorePricing,
                &self.state,
                account,
                &k,
                &view,
                symbol,
                side,
                self.sending_stop(&k),
                now,
            );
            waits.extend(wait.map(|wait| wire(symbol, side, wait)));
        }
        for kept in &kept {
            let (symbol, side) = (kept.symbol.as_str(), kept.side);
            let (k, _) = keys(&input, account, symbol, side)?;
            if !seen.insert(k.clone()) {
                continue;
            }
            let wait = self.maintainer.kept_wait(
                &self.state,
                account,
                &k,
                &data.store(symbol, &remaining),
                symbol,
                side,
                (kept.reason, kept.stop),
                self.sending_stop(&k),
                now,
            );
            waits.extend(wait.map(|wait| wire(symbol, side, wait)));
        }
        Ok(Wire::Arr(waits).to_text())
    }

    fn round_step(pending: &VecDeque<Queued>) -> Step {
        match pending.front() {
            Some(queued) => Step::Send {
                action: queued.action.clone(),
                symbol: queued.symbol.clone(),
                side: queued.side,
            },
            None => Step::Finished,
        }
    }

    /// The next side's first write, planned again on the store as it is now. A round plans every
    /// side before any applies (as TS does), but this host sends one write at a time, so a later
    /// side's write was planned on an older store: a newer exclusion, a stop that appeared or a
    /// settings change since then must not be sent. Its old pass ends unsent and a fresh one plans.
    fn replan_front(
        &mut self,
        account: &str,
        pending: &mut VecDeque<Queued>,
        data: &ViewData,
        settings_current: bool,
        now: f64,
    ) {
        while let Some(front) = pending.front() {
            if front.sent {
                return;
            }
            let Queued {
                mut pass,
                symbol,
                side,
                k,
                m,
                ..
            } = pending.pop_front().expect("front exists");
            let remaining = |order: &Order| data.native.get(&order.id).copied();
            let mut ctx = PassContext {
                pricing: &CorePricing,
                maintainer: &mut self.maintainer,
                state: &mut self.state,
                view: data.store(&symbol, &remaining),
                settings_current,
                now,
            };
            pass.resolve(&mut ctx, SendResult::AccountChanged);
            let mut fresh = SidePass::new(account, &symbol, side, &k, &m);
            let step = match fresh.plan(&mut ctx) {
                Some(step) => step,
                None => fresh.next(&mut ctx),
            };
            if let PassStep::Send(action) = step {
                pending.push_front(Queued {
                    pass: fresh,
                    action,
                    symbol,
                    side,
                    k,
                    m,
                    sent: true,
                });
                return;
            }
        }
    }

    /// `{result, view, now, settingsCurrent}`: how the last step's write ended (or `{kind:'poll'}`
    /// after a wait), and the store as it is now. The next step.
    pub fn resolve(&mut self, input: &str) -> Res<String> {
        let input = Wire::parse(input)?;
        let result = result_of(input.get("result"))?;
        let now = input.get("now").num()?;
        let settings_current = input.get("settingsCurrent").is_true();
        if result.is_none() && matches!(self.run, Some(Run::Round { .. })) {
            return Err("a round's step is answered with its write's result".into());
        }
        let Some(run) = self.run.take() else {
            return Err("no round or tighten is running".into());
        };
        let account = match &run {
            Run::Round { account, .. } => account.clone(),
            Run::Tighten(run) => run.account.clone(),
        };
        let data = view_of(input.get("view"), &self.state, &account, now)?;
        let venue = data.exchange_name.clone();
        let step = match run {
            Run::Round { account, mut round } => {
                let Some(Queued {
                    mut pass,
                    symbol,
                    side,
                    k,
                    m,
                    ..
                }) = round.pending.pop_front()
                else {
                    return Ok(step_wire(Step::Finished, "").to_text());
                };
                let remaining = |order: &Order| data.native.get(&order.id).copied();
                let mut ctx = PassContext {
                    pricing: &CorePricing,
                    maintainer: &mut self.maintainer,
                    state: &mut self.state,
                    view: data.store(&symbol, &remaining),
                    settings_current,
                    now,
                };
                let answered = result.unwrap_or(SendResult::AccountChanged);
                let aborted = answered == SendResult::AccountChanged;
                // a side's next write goes next, planned on the store as it is now: queued behind the
                // other sides it would run on a store their writes and the venue have moved since
                // (a replacement stop gone by then would still see its original cancelled)
                if let PassStep::Send(action) = pass.resolve(&mut ctx, answered) {
                    round.pending.push_front(Queued {
                        pass,
                        action,
                        symbol,
                        side,
                        k,
                        m,
                        sent: true,
                    });
                }
                if aborted {
                    // the account changed (a lost grant, a new login): the whole round ends here,
                    // every queued side unsent, so a host that stops answering cannot wedge the run
                    for Queued {
                        mut pass, symbol, ..
                    } in round.pending.drain(..)
                    {
                        let mut ctx = PassContext {
                            pricing: &CorePricing,
                            maintainer: &mut self.maintainer,
                            state: &mut self.state,
                            view: data.store(&symbol, &remaining),
                            settings_current,
                            now,
                        };
                        pass.resolve(&mut ctx, SendResult::AccountChanged);
                    }
                } else {
                    self.replan_front(&account, &mut round.pending, &data, settings_current, now);
                }
                let step = Self::round_step(&round.pending);
                if !matches!(step, Step::Finished) {
                    self.run = Some(Run::Round { account, round });
                }
                step
            }
            Run::Tighten(mut run) => {
                let step = self.advance_tighten(&mut run, &data, result, settings_current, now);
                if matches!(step, Step::Send { .. } | Step::Wait(_)) {
                    self.run = Some(Run::Tighten(run));
                } else {
                    // held from when the tighten ends: the order is sent after it
                    self.maintainer.hold_loosening(&run.k, now);
                }
                step
            }
        };
        Ok(step_wire(step, &venue).to_text())
    }

    /// `{account, owner?, lifetime?, order, trade, view, now, settingsCurrent, settingsBehindPush?}`:
    /// TS tightenAutoStopBeforeOpening for this order, its legs priced as `cliAdmitOrder` prices
    /// them (`symbol, side, legs` in place of `order, trade` gives them directly). Finishes at once
    /// for a reduce-only or close order and where Auto SL is off for the side.
    pub fn begin_tighten(&mut self, input: &str) -> Res<String> {
        let mut input = Wire::parse(input)?;
        if self.run.is_some() {
            return Ok(step_wire(Step::Refused(messages::auto_moving()), "").to_text());
        }
        let account = input.get("account").str()?.to_owned();
        let now = input.get("now").num()?;
        let settings_current = input.get("settingsCurrent").is_true();
        let (symbol, side, legs) = match input.maybe::<CliOrder>("order")? {
            Some(order) => {
                // R3: an order that cannot open moves no stop
                if order.reduce_only == Some(true) || order.close == Some(true) {
                    return Ok(step_wire(Step::Finished, "").to_text());
                }
                let spec = input.get("trade").clone();
                let trade = trade_of(&spec, None)?;
                let side = match order.side {
                    OrderSide::Buy => PositionSide::Long,
                    OrderSide::Sell => PositionSide::Short,
                };
                // the view plans the order's trade from `trade` where it carries none of its own
                if let Wire::Obj(members) = &mut input
                    && let Some(Wire::Obj(view)) = members.get_mut("view")
                {
                    let trades = view
                        .entry("trades".to_owned())
                        .or_insert_with(|| Wire::Obj(BTreeMap::new()));
                    if let Wire::Obj(trades) = trades {
                        trades.entry(order.symbol.clone()).or_insert(spec);
                    }
                }
                let legs = vec![leg_of(&trade, &order)];
                (order.symbol, side, legs)
            }
            None => (
                input.get("symbol").str()?.to_owned(),
                input.get("side").read::<PositionSide>()?,
                input.get("legs").read::<Vec<Leg>>()?,
            ),
        };
        let data = view_of(input.get("view"), &self.state, &account, now)?;
        let venue = data.exchange_name.clone();
        let market = data.markets.get(&symbol);
        if !self
            .state
            .auto_stop_active_for_side(&account, market, &data.exchange_name, side)
        {
            return Ok(step_wire(Step::Finished, "").to_text());
        }
        let (k, m) = keys(&input, &account, &symbol, side)?;
        self.maintainer.hold_loosening(&k, now);
        let mut run = Box::new(TightenRun {
            account,
            symbol,
            side,
            k,
            m,
            legs,
            plan: None,
            price: f64::NAN,
            stage: Tighten::MoveRecheck {
                deadline: now + TIGHTEN_WAIT_MS,
            },
        });
        let step = if !settings_current {
            Step::Refused(if input.get("settingsBehindPush").is_true() {
                messages::auto_settings_syncing()
            } else {
                messages::auto_settings_unconfirmed()
            })
        } else {
            match self.plan_tighten(&run, &data, now) {
                Some(plan) => {
                    // a stop another session moved may be the trader's now: the recheck waits for it
                    self.maintainer.observe_side_trigger(
                        &mut self.state,
                        &run.k,
                        &run.account,
                        side,
                        &plan.stops,
                        &data.orders,
                        &data.exchange_name,
                        now,
                    );
                    run.price = price_of(&plan).unwrap_or(f64::NAN);
                    run.plan = Some(plan);
                    self.advance_tighten(&mut run, &data, None, settings_current, now)
                }
                None => Step::Finished,
            }
        };
        if matches!(step, Step::Send { .. } | Step::Wait(_)) {
            self.run = Some(Run::Tighten(run));
        } else {
            self.maintainer.hold_loosening(&run.k, now);
        }
        Ok(step_wire(step, &venue).to_text())
    }

    /// `planSide(..., legs)` with a price, or `None` (the gate then refuses with the reason).
    fn plan_tighten(&mut self, run: &TightenRun, data: &ViewData, now: f64) -> Option<SidePlan> {
        let remaining = |order: &Order| data.native.get(&order.id).copied();
        let plan = plan_side(
            &CorePricing,
            &mut self.state,
            &run.account,
            &data.store(&run.symbol, &remaining),
            &run.symbol,
            run.side,
            Some(&run.legs),
            now,
        )?;
        matches!(plan.result, AutoStopOrRefused::Price(_)).then_some(plan)
    }

    /// TS tightenStillWanted, after its settings check.
    fn still_wanted(&self, run: &TightenRun, data: &ViewData) -> bool {
        self.state.auto_stop_active(
            &run.account,
            data.markets.get(&run.symbol),
            &data.exchange_name,
        ) && !self
            .state
            .is_auto_stop_excluded(&run.account, &run.symbol, run.side)
            // not judged yet: nobody's to take over (TEAL-1035)
            && !self
                .state
                .is_auto_stop_exclusion_pending(&run.account, &run.symbol, run.side)
    }

    fn send(run: &TightenRun, action: Action) -> Step {
        Step::Send {
            action,
            symbol: run.symbol.clone(),
            side: run.side,
        }
    }

    /// TS tightenAutoStop from its current wait or send, on the store as `data` shows it now.
    fn advance_tighten(
        &mut self,
        run: &mut TightenRun,
        data: &ViewData,
        mut result: Option<SendResult>,
        settings_current: bool,
        now: f64,
    ) -> Step {
        if result == Some(SendResult::AccountChanged) {
            return Step::Retired;
        }
        let price = run.price;
        let side = run.side;
        loop {
            match run.stage.clone() {
                Tighten::MoveRecheck { deadline } => {
                    let Some(plan) = self.plan_tighten(run, data, now) else {
                        return Step::Finished;
                    };
                    let account = run.account.clone();
                    let rechecking = plan.stops.iter().any(|o| {
                        self.state
                            .auto_stop_move_recheck(o, &account, now)
                            .is_some()
                    });
                    if rechecking {
                        if now >= deadline {
                            return Step::Refused(messages::auto_moving());
                        }
                        return Step::Wait(200.0);
                    }
                    run.price = price_of(&plan).unwrap_or(f64::NAN);
                    let price = run.price;
                    run.plan = Some(plan.clone());
                    let remaining = |order: &Order| data.native.get(&order.id).copied();
                    let view = data.store(&run.symbol, &remaining);
                    let lacks = keeps_full_stop_on(&data.exchange_name)
                        && tighten_lacks_full(Some(&plan))
                        && !self.state.trader_holds_full_slot(
                            &run.account,
                            &data.orders,
                            &run.symbol,
                            side,
                            &data.exchange_name,
                            now,
                        )
                        && side_ownership_pending(
                            &mut self.state,
                            &run.account,
                            &view,
                            &run.symbol,
                            side,
                            now,
                        )
                        .is_none();
                    if lacks {
                        run.stage = Tighten::Full {
                            placed: false,
                            deadline: now + TIGHTEN_WAIT_MS,
                        };
                        continue;
                    }
                    match self.begin_moves(run, data, tighten_targets(&plan, price, side), now) {
                        Some(step) => return step,
                        None => continue,
                    }
                }
                Tighten::Full { placed, deadline } => {
                    let remaining = |order: &Order| data.native.get(&order.id).copied();
                    let view = data.store(&run.symbol, &remaining);
                    let Some(market) = data.markets.get(&run.symbol) else {
                        return Step::Finished;
                    };
                    let in_flight = self.maintainer.settle_frame_waits(
                        &mut self.state,
                        &run.account,
                        &run.k,
                        &run.symbol,
                        side,
                        market,
                        &view,
                        true,
                        now,
                    );
                    let current = plan_side(
                        &CorePricing,
                        &mut self.state,
                        &run.account,
                        &view,
                        &run.symbol,
                        side,
                        Some(&run.legs),
                        now,
                    );
                    if current.is_some() && !tighten_lacks_full(current.as_ref()) {
                        let Some(covered) = self.plan_tighten(run, data, now) else {
                            return Step::Finished;
                        };
                        match self.begin_moves(
                            run,
                            data,
                            tighten_targets(&covered, price, side),
                            now,
                        ) {
                            Some(step) => return step,
                            None => continue,
                        }
                    }
                    if current.is_some() && !placed && !in_flight {
                        if !settings_current {
                            return Step::Refused(messages::auto_settings_unconfirmed());
                        }
                        if !self.still_wanted(run, data) {
                            return Step::Finished;
                        }
                        // the slot may have become the trader's while an earlier placement was confirmed: theirs
                        // stays, and the admission that follows reads it
                        let theirs = self.state.trader_holds_full_slot(
                            &run.account,
                            &data.orders,
                            &run.symbol,
                            side,
                            &data.exchange_name,
                            now,
                        ) || side_ownership_pending(
                            &mut self.state,
                            &run.account,
                            &view,
                            &run.symbol,
                            side,
                            now,
                        )
                        .is_some();
                        if theirs {
                            return Step::Finished;
                        }
                        let before = data
                            .orders
                            .iter()
                            .filter(|o| o.parent_id.is_none())
                            .map(|o| o.id.clone())
                            .collect();
                        self.maintainer.note_own_write(&run.k, price, now);
                        run.stage = Tighten::AwaitFull {
                            before,
                            whole_tpsl_visible: data.exchange_name == "blofin"
                                && has_whole_position_tpsl(view, &run.symbol, side),
                            deadline,
                        };
                        return Self::send(
                            run,
                            Action::PlaceStop {
                                symbol: run.symbol.clone(),
                                side: stop_side(side),
                                price,
                                amount: 0.0,
                                replaces: None,
                            },
                        );
                    }
                    if now >= deadline {
                        return Step::Refused(messages::auto_awaiting_confirmation());
                    }
                    return Step::Wait(100.0);
                }
                Tighten::AwaitFull {
                    before,
                    whole_tpsl_visible,
                    deadline,
                } => {
                    let Some(answer) = result.take() else {
                        return Step::Wait(100.0);
                    };
                    let remaining = |order: &Order| data.native.get(&order.id).copied();
                    let answered = self.maintainer.side_stop_answered(
                        &mut self.state,
                        data.store(&run.symbol, &remaining),
                        (&run.account, &run.symbol, side),
                        &run.m,
                        SentSideStop {
                            before,
                            price,
                            amount: 0.0,
                            whole_tpsl_visible,
                            part: false,
                        },
                        &answer,
                        now,
                    );
                    if let SideStopAnswer::Refused { reason, .. } = answered {
                        return Step::Refused(tighten_failed(reason));
                    }
                    run.stage = Tighten::Full {
                        placed: true,
                        deadline,
                    };
                }
                Tighten::Pass { mut pass, moved } => {
                    let remaining = |order: &Order| data.native.get(&order.id).copied();
                    let mut ctx = PassContext {
                        pricing: &CorePricing,
                        maintainer: &mut self.maintainer,
                        state: &mut self.state,
                        view: data.store(&run.symbol, &remaining),
                        settings_current,
                        now,
                    };
                    let step = match result.take() {
                        Some(answer) => pass.resolve(&mut ctx, answer),
                        None => pass.next(&mut ctx),
                    };
                    match step {
                        PassStep::Send(action) => {
                            run.stage = Tighten::Pass { pass, moved };
                            return Self::send(run, action);
                        }
                        PassStep::Finished => match pass.tighten_result() {
                            Some(TightenResult::Failed(reason)) => {
                                return Step::Refused(tighten_failed(reason.clone()));
                            }
                            Some(TightenResult::Retired) => return Step::Retired,
                            _ => {
                                run.stage = Tighten::Settle {
                                    moved,
                                    deadline: now + TIGHTEN_WAIT_MS,
                                };
                            }
                        },
                    }
                }
                Tighten::Amend {
                    mut queue,
                    mut moved,
                } => {
                    if let Some(answer) = result.take() {
                        if let SendResult::Failed { message, .. } = answer {
                            self.maintainer.warn_once(
                                &run.m,
                                messages::auto_tighten_kept(&run.symbol, side, price),
                                now,
                            );
                            return Step::Refused(tighten_failed(Param::Text(message)));
                        }
                        queue.pop_front();
                    }
                    // each amend goes only to a stop still Auto SL's and still looser than the price, as the
                    // store and ownership show it now: one the trader moved, or a fresh read disowned, is left
                    if !queue.is_empty() {
                        let Some(plan) = self.plan_tighten(run, data, now) else {
                            return Step::Finished;
                        };
                        let targets = tighten_targets(&plan, run.price, side);
                        queue = queue
                            .into_iter()
                            .filter_map(|queued| {
                                let current =
                                    targets.iter().find(|stop| stop.id == queued.id).cloned();
                                if current.is_none() {
                                    moved.remove(&queued.id);
                                }
                                current
                            })
                            .collect();
                    }
                    let Some(stop) = queue.front().cloned() else {
                        run.stage = Tighten::Settle {
                            moved,
                            deadline: now + TIGHTEN_WAIT_MS,
                        };
                        continue;
                    };
                    if !settings_current {
                        return Step::Refused(messages::auto_settings_unconfirmed());
                    }
                    if !self.still_wanted(run, data) {
                        return Step::Finished;
                    }
                    run.stage = Tighten::Amend { queue, moved };
                    return Self::send(
                        run,
                        Action::Amend {
                            order: stop,
                            price: Some(run.price),
                            amount: None,
                        },
                    );
                }
                Tighten::Settle { moved, deadline } => {
                    let replacements = self
                        .plan_tighten_any(run, data, now)
                        .map(|plan| plan.stops)
                        .unwrap_or_default();
                    if tighten_settled(&data.orders, &moved, &replacements, price, side) {
                        return Step::Finished;
                    }
                    if now >= deadline {
                        return Step::Refused(messages::auto_awaiting_confirmation());
                    }
                    return Step::Wait(100.0);
                }
            }
        }
    }

    /// `planSide(..., legs)` whatever it priced.
    fn plan_tighten_any(
        &mut self,
        run: &TightenRun,
        data: &ViewData,
        now: f64,
    ) -> Option<SidePlan> {
        let remaining = |order: &Order| data.native.get(&order.id).copied();
        plan_side(
            &CorePricing,
            &mut self.state,
            &run.account,
            &data.store(&run.symbol, &remaining),
            &run.symbol,
            run.side,
            Some(&run.legs),
            now,
        )
    }

    /// The moves of a tighten: through the pass on a place-before-cancel venue, else one amend each.
    /// `None` goes on to the first move on this same store.
    fn begin_moves(
        &mut self,
        run: &mut TightenRun,
        data: &ViewData,
        to_move: Vec<Rc<Order>>,
        now: f64,
    ) -> Option<Step> {
        // where the venue moves no resting entry's stop, the admission refuses the add with the reason
        let to_move: Vec<Rc<Order>> = if attached_stop_held_by(&data.exchange_name).is_some() {
            to_move
                .into_iter()
                .filter(|o| {
                    !self
                        .state
                        .is_resting_entry_stop(o, &data.orders, &run.account)
                })
                .collect()
        } else {
            to_move
        };
        if to_move.is_empty() || !self.still_wanted(run, data) {
            return Some(Step::Finished);
        }
        let moved: BTreeSet<String> = to_move.iter().map(|o| o.id.clone()).collect();
        if places_before_cancel(&data.exchange_name) {
            let Some(plan) = run.plan.clone() else {
                return Some(Step::Finished);
            };
            let pass = SidePass::tighten(
                &run.account,
                &run.symbol,
                run.side,
                &run.k,
                &run.m,
                plan,
                run.legs.clone(),
            );
            run.stage = Tighten::Pass {
                pass: Box::new(pass),
                moved,
            };
        } else {
            self.maintainer.note_own_write(&run.k, run.price, now);
            run.stage = Tighten::Amend {
                queue: to_move.into_iter().collect(),
                moved,
            };
        }
        None
    }
}

fn price_of(plan: &SidePlan) -> Option<f64> {
    match &plan.result {
        AutoStopOrRefused::Price(at) => Some(at.price),
        _ => None,
    }
}

/// The trader's Full stop as `noteTraderFullStop` and `traderFullStopRefusal` read it.
struct TraderFullStop {
    account: String,
    exchange: String,
    symbol: String,
    side: PositionSide,
    orders: Vec<Rc<Order>>,
    /// The stops the trader edits themselves: theirs on every venue, whatever slot they sit in.
    edited: Vec<String>,
    now: f64,
}

impl TraderFullStop {
    fn read(input: &str) -> Res<Self> {
        let input = Wire::parse(input)?;
        Ok(Self {
            account: input.get("account").str()?.to_owned(),
            exchange: input.get("exchangeName").str()?.to_owned(),
            symbol: input.get("symbol").str()?.to_owned(),
            side: input.get("side").read::<PositionSide>()?,
            orders: input
                .get("orders")
                .read::<Vec<Order>>()?
                .into_iter()
                .map(Rc::new)
                .collect(),
            edited: input.maybe("edited")?.unwrap_or_default(),
            now: input.get("now").num()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `orders_loaded` stays `!== false`: only the exact "read" makes the list evidence for the planned-stop rules.
    #[test]
    fn an_order_list_not_known_to_be_read_is_not_shown_as_read() {
        for (loaded, read, expected) in [
            ("", "", (true, false)),
            (r#","ordersLoaded":true"#, "", (true, false)),
            (
                r#","ordersLoaded":true"#,
                r#","ordersRead":null"#,
                (true, false),
            ),
            (
                r#","ordersLoaded":true"#,
                r#","ordersRead":false"#,
                (true, false),
            ),
            (
                r#","ordersLoaded":true"#,
                r#","ordersRead":true"#,
                (true, true),
            ),
            (r#","ordersLoaded":false"#, "", (false, false)),
        ] {
            let raw = format!(
                r#"{{"exchangeName":"bybit","orders":[],"positions":[],"trades":{{}}{loaded}{read}}}"#
            );
            let wire = Wire::from_json(serde_json::from_str(&raw).unwrap()).unwrap();
            let settings = crate::settings::with_enforced_risk_defaults(&serde_json::json!({}));
            let none = serde_json::json!({});
            let state = AutoStopState::new(settings, &none, &none, &none);
            let data = view_of(&wire, &state, "main", 0.0).ok().unwrap();
            let remaining = |_: &Order| None;
            let view = data.store("BTCUSDT", &remaining);
            let seen = (view.orders_loaded, view.orders_list_read);
            assert_eq!(seen, expected, "{raw}");
        }
    }
}

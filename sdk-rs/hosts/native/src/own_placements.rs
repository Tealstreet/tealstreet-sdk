//! Order identities this account's own clients placed or amended (AGT-196).
//!
//! Two users can connect the same venue account, and each gets its own
//! account actor, so every actor's private stream carries the other user's
//! fills too. This records what is known to be this actor's: the identities
//! its engine generated at dispatch (`commandProgress`) and the native ids its
//! placement and amend completions, or a batch's proven legs, returned.
//! Bounded and memory-only, so a restarted actor knows none of the orders
//! placed before it; a miss means "not known here", never "someone else's".
//!
//! Every identity is scoped to its symbol: Binance USDⓈ-M order ids repeat
//! across symbols, so `7` on BTCUSDT never claims `7` on ETHUSDT. Each expires
//! `RETENTION` after it was last recorded.
//!
//! A CALLER-chosen client id (`desk`) is never claimed: a venue may report a
//! duplicate as Unknown, and a closed id can be reused by another order. Only
//! the venue's own native order id from a proven placement claims. Where the
//! venue keys orders by client id (Binance spot and portfolio margin, GRVT),
//! its completion carries the client id, so the ack's native id arrives as
//! `Notice::PlacementNativeId`; an ack without one records nothing. Coinbase
//! answers a repeated client id with the EXISTING order's id, so there no
//! caller-id placement claims at all.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Identities kept per account; the oldest are forgotten first.
const CAPACITY: usize = 4096;

/// How long a recorded identity claims fills. Most orders fill or cancel within
/// hours; a resting TP/SL or far limit can outlive this and is then unclaimed
/// (both logins notified, the fail-open side). Native ids are never reused, so
/// this only bounds memory and engine-generated client ids.
pub const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// Shared between the account actor, which records, and its handle's readers.
pub type Placements = Arc<Mutex<OwnPlacements>>;

/// Poison-safe: this ledger only labels notifications, so a panic elsewhere
/// while it was held must never take order placement down with it.
pub fn lock(placements: &Placements) -> MutexGuard<'_, OwnPlacements> {
    placements.lock().unwrap_or_else(PoisonError::into_inner)
}

/// (symbol, order id or client order id).
pub type Key = (String, String);

/// One leg of a placement: its symbol and the client id its caller chose.
pub type Leg = (String, Option<String>);

#[derive(Debug, Default)]
pub struct OwnPlacements {
    /// Each identity's expiry.
    recorded: HashMap<Key, Instant>,
    /// The venue completes a repeated client id with the existing order's id
    /// (Coinbase), so a caller-id placement proves nothing about who placed it.
    idempotent_client_ids: bool,
    /// A client-keyed venue's native ids (`Notice::OrderNativeId`), with their
    /// expiry: the latest by (symbol, client id), and each fill's by (symbol,
    /// client id, fill id). Fill keys and claims use them.
    native_ids: HashMap<Key, (String, Instant)>,
    fill_native_ids: HashMap<(String, String, String), (String, Instant)>,
    /// Leg suffixes and fixed full-position trigger prices last observed,
    /// by (symbol, native id).
    leg_rows: HashMap<Key, (LegBaseline, Instant)>,
    /// Own orders that gained a leg while this account's own command on that
    /// symbol was in flight: theirs or another login's, settled by the command.
    /// Each keeps the client ids and parents its rows carry, which a child may
    /// name instead of the native id.
    provisional: HashMap<Key, (Provisional, Instant)>,
    /// Own orders that gained a leg another client added (AGT-333: another
    /// login's OKX full-position leg joined this one's algo), by native id and
    /// by each of their rows' client ids and parents. Which leg fired is
    /// unknown, so their triggered children link to nobody.
    joint: HashMap<Key, ((), Instant)>,
    /// Ack-first joins and full-leg amends awaiting their sent trigger prices.
    /// Each price expires separately after `OWN_JOIN_WINDOW`.
    own_joins: HashMap<Key, (Vec<ExpectedPrice>, Instant)>,
    /// Latest proven command per leg; a delayed older ack cannot revive it.
    confirmed_joins: HashMap<Key, (Vec<(LegPrice, JoinCommand)>, Instant)>,
    /// Proof alternatives and observations retained while any proof window is live.
    join_history: HashMap<Key, (JoinHistory, Instant)>,
    /// The leg kinds the placement that recorded each id sent on its symbol
    /// (`leg_kinds`); an order's first look may carry no other.
    expected_legs: HashMap<Key, (Vec<LegGroup>, Instant)>,
}

/// The leg kinds (`sl`, `tp`, `tsl`) one native order a placement creates
/// could carry. `full`: the side of a full-position (`amount: 0`) stop or
/// take-profit, or of two such legs a venue may merge into one order (an OKX
/// `oco`); hedged, each side's position has its own.
#[derive(Debug, Clone, PartialEq)]
pub struct LegGroup {
    kinds: Vec<&'static str>,
    full: Option<safe_cex_engine::model::OrderSide>,
    prices: Vec<LegPrice>,
}

/// Fixed full-position triggers only: trailing levels can move on their own.
#[derive(Debug, Clone, PartialEq)]
struct LegPrice {
    name: String,
    price: Option<f64>,
    side: Option<safe_cex_engine::model::OrderSide>,
}

impl LegPrice {
    fn same_leg(&self, row: &Self) -> bool {
        leg_kind(&self.name) == leg_kind(&row.name) && self.side == row.side
    }

    fn matches(&self, row: &Self) -> bool {
        self.same_leg(row) && self.price == row.price
    }
}

#[derive(Debug)]
struct LegBaseline {
    rows: Vec<LegPrice>,
    present: bool,
}

#[derive(Debug, Default)]
struct Provisional {
    aliases: Vec<String>,
    changes: Vec<LegChange>,
    prices: Vec<ExpectedPrice>,
}

#[derive(Debug, Clone)]
struct LegChange {
    leg: LegPrice,
    dispatched_through: u32,
    observed_at: Instant,
}

#[derive(Debug, Clone)]
struct ExpectedPrice {
    leg: LegPrice,
    expiry: Instant,
    command: JoinCommand,
}

#[derive(Debug)]
struct JoinHistory {
    prices: Vec<ExpectedPrice>,
    changes: Vec<LegChange>,
}

/// Commands still pending at dispatch may apply in either order.
#[derive(Debug, Clone)]
pub struct JoinCommand {
    id: u32,
    in_flight: Arc<[u32]>,
}

impl JoinCommand {
    pub fn new(id: u32, in_flight: &[u32]) -> Self {
        Self {
            id,
            in_flight: Arc::from(in_flight),
        }
    }

    fn supersedes(&self, earlier: &Self) -> bool {
        earlier.id < self.id && !self.in_flight.contains(&earlier.id)
    }
}

/// A placement's `LegGroup`s, by symbol.
pub type LegKinds = Vec<(String, LegGroup)>;

/// What each native order a placement creates could carry as leg rows: one
/// order's own stop or take-profit kind and its attached SL/TP, or a
/// full-position SL and TP on one side merged.
pub fn leg_kinds(orders: &[safe_cex_engine::model::PlaceOrderOpts]) -> LegKinds {
    use safe_cex_engine::model::OrderType;
    let mut groups = Vec::new();
    for order in orders {
        let kind = match order.kind {
            OrderType::StopLoss => Some("sl"),
            OrderType::TakeProfit => Some("tp"),
            OrderType::TrailingStopLoss => Some("tsl"),
            _ => None,
        };
        // A zero attached price is no leg (`has_attached_legs`).
        let attached = |price: Option<f64>, kind| price.filter(|price| *price != 0.0).map(|_| kind);
        let attached = [
            attached(order.stop_loss, "sl"),
            attached(order.take_profit, "tp"),
        ];
        // OKX refuses a stop carrying attached legs (`stop_entry_legs_refusal`);
        // BloFin sends a full stop with its attached TP as one order, and lists
        // both legs full (TEAL-939).
        let full = (matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && order.amount == 0.0)
            .then_some(order.side);
        let kinds: Vec<_> = std::iter::once(kind).chain(attached).flatten().collect();
        if !kinds.is_empty() {
            let prices = [
                (kind, order.price),
                (attached[0], order.stop_loss),
                (attached[1], order.take_profit),
            ]
            .into_iter()
            .filter(|_| full.is_some())
            .filter_map(|(kind, price)| {
                kind.map(|kind| LegPrice {
                    name: kind.into(),
                    price,
                    side: full,
                })
            })
            .collect();
            groups.push((
                order.symbol.clone(),
                LegGroup {
                    kinds,
                    full,
                    prices,
                },
            ));
        }
        // A reduce-only OKX `trigger` row reads as a stop or take-profit by
        // where its price sits: either one leg, never both.
        if order.kind == OrderType::Conditional {
            for kind in ["sl", "tp"] {
                groups.push((
                    order.symbol.clone(),
                    LegGroup {
                        kinds: vec![kind],
                        full: None,
                        prices: Vec::new(),
                    },
                ));
            }
        }
    }
    let mut merged: HashMap<_, Vec<LegPrice>> = HashMap::new();
    for (symbol, group) in &groups {
        if let Some(side) = group.full {
            merged
                .entry((symbol.clone(), side))
                .or_default()
                .extend(group.prices.iter().cloned());
        }
    }
    for ((symbol, side), prices) in merged {
        if ["sl", "tp"]
            .iter()
            .all(|kind| prices.iter().any(|p| p.name == *kind))
        {
            groups.push((
                symbol,
                LegGroup {
                    kinds: vec!["sl", "tp"],
                    full: Some(side),
                    prices,
                },
            ));
        }
    }
    groups
}

/// An own fixed full-position leg edit supplies the same price proof as a join.
pub fn amend_leg_kinds(order: &safe_cex_engine::model::Order, price: Option<f64>) -> LegKinds {
    use safe_cex_engine::model::OrderType;
    let kind = match order.kind {
        OrderType::StopLoss => "sl",
        OrderType::TakeProfit => "tp",
        _ => return Vec::new(),
    };
    if order.amount != 0.0 || price.is_none() {
        return Vec::new();
    }
    vec![(
        order.symbol.clone(),
        LegGroup {
            kinds: vec![kind],
            full: Some(order.side),
            prices: vec![LegPrice {
                name: kind.into(),
                price,
                side: Some(order.side),
            }],
        },
    )]
}

/// Match OKX's fixed trigger tick adjustment before comparing stream prices.
pub fn adjust_leg_prices(kinds: &mut LegKinds, step: impl Fn(&str) -> Option<f64>) {
    for (symbol, group) in kinds {
        if let Some(step) = step(symbol).filter(|step| step.is_finite() && *step > 0.0) {
            for leg in &mut group.prices {
                leg.price = leg.price.map(|price| {
                    safe_cex_engine::num::parse(&safe_cex_engine::num::format(
                        safe_cex_engine::num::adjust(price, step),
                    ))
                });
            }
        }
    }
}

/// An order's leg suffixes, its rows' client ids and parents, and the sides
/// of its full-position (`amount: 0`) rows, as `observe_legs` gathers them.
type RowLegs = (
    Vec<LegPrice>,
    Vec<String>,
    Vec<safe_cex_engine::model::OrderSide>,
);

/// A row's leg suffix as a kind: OKX `_sl`, BloFin `__stop_loss`.
fn leg_kind(leg: &str) -> &str {
    match leg.trim_start_matches('_') {
        "stop_loss" => "sl",
        "take_profit" => "tp",
        other => other,
    }
}

/// How long an own join's acknowledgement waits for its new leg row. OKX
/// accepts only the fixed trigger price sent by the joining command.
const OWN_JOIN_WINDOW: Duration = Duration::from_secs(60);

/// A fill's native order id on a client-keyed venue (`OwnPlacements::resolve`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// The order id is already native: no `OrderNativeId` named it.
    Native,
    /// Named for this very fill: exact even when two orders share the id.
    Fill(String),
    /// The fill carried no id, so only the latest order under this client id
    /// is known; it may be another order's.
    Latest(String),
}

/// Insert into a bounded map of expiring entries, dropping expired then the
/// soonest-expiring entries when full.
fn insert_bounded<K: Eq + std::hash::Hash + Clone, V>(
    map: &mut HashMap<K, (V, Instant)>,
    key: K,
    value: V,
    now: Instant,
) {
    if !map.contains_key(&key) && map.len() >= CAPACITY {
        map.retain(|_, (_, expiry)| now < *expiry);
        if map.len() >= CAPACITY
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (_, expiry))| *expiry)
                .map(|(key, _)| key.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(key, (value, now + RETENTION));
}

impl OwnPlacements {
    /// Remember one identity this account placed on `symbol`. Host-owned: only
    /// the account actor's placement path (and tests) may call it. True when it
    /// was not already claimed here, so a refusal may `forget` it again.
    pub fn record(&mut self, symbol: &str, identity: &str) -> bool {
        self.record_at(symbol, identity, Instant::now())
    }

    pub fn record_at(&mut self, symbol: &str, identity: &str, now: Instant) -> bool {
        if symbol.is_empty() || identity.is_empty() {
            return false;
        }
        let fresh = !self.placed_at(symbol, identity, now);
        let key = (symbol.to_owned(), identity.to_owned());
        if !self.recorded.contains_key(&key) && self.recorded.len() >= CAPACITY {
            self.recorded.retain(|_, expiry| now < *expiry);
            if self.recorded.len() >= CAPACITY
                && let Some(oldest) = self
                    .recorded
                    .iter()
                    .min_by_key(|(_, expiry)| **expiry)
                    .map(|(key, _)| key.clone())
            {
                self.recorded.remove(&oldest);
            }
        }
        // A joint order stays joint as long as it stays recorded here.
        if self.joint.contains_key(&key) {
            insert_bounded(&mut self.joint, key.clone(), (), now);
        }
        self.recorded.insert(key, now + RETENTION);
        fresh
    }

    /// Drop identities a placement recorded before the venue definitively
    /// refused it.
    pub fn forget(&mut self, keys: &[Key]) {
        for key in keys {
            self.recorded.remove(key);
        }
    }

    /// A command's engine-generated dispatch receipts on the symbols it was
    /// checked against. A receipt naming another symbol, or a caller-chosen
    /// client id, records nothing. Returns the keys this added, for `forget`.
    pub fn record_receipts(
        &mut self,
        symbols: &[String],
        legs: &[Leg],
        receipts: &[safe_cex_engine::OrderIdentityReceipt],
        kinds: Option<&LegKinds>,
    ) -> Vec<Key> {
        let mut added = Vec::new();
        for receipt in receipts
            .iter()
            .filter(|receipt| symbols.contains(&receipt.symbol))
            .filter(|receipt| !caller_chosen(legs, &receipt.identity))
        {
            if self.record(&receipt.symbol, &receipt.identity) {
                added.push((receipt.symbol.clone(), receipt.identity.clone()));
            }
            self.expect(&receipt.symbol, &receipt.identity, kinds);
        }
        added
    }

    /// Coinbase: a repeated client id completes with the existing order's id.
    pub fn set_idempotent_client_ids(&mut self) {
        self.idempotent_client_ids = true;
    }

    /// Whether `set_idempotent_client_ids` applies to this account.
    pub fn idempotent_client_ids(&self) -> bool {
        self.idempotent_client_ids
    }

    /// Whether a caller-id placement's acknowledgement may name another
    /// login's order, so it must not be claimed.
    fn unprovable(&self, legs: &[Leg]) -> bool {
        self.idempotent_client_ids && legs.iter().any(|(_, caller)| caller.is_some())
    }

    /// A completed command's ids: every leg was accepted. A result names no
    /// symbol, so only a single-symbol command's ids are recorded, under that
    /// symbol; a multi-symbol batch's cannot be attributed and record nothing.
    /// An id equal to a caller-chosen client id (a client-keyed venue's
    /// completion) never claims: that venue's native id comes from
    /// `record_placement_native_id`.
    ///
    /// `held` lists the rows already open on the symbol when the command was
    /// dispatched that are not this account's (`held_rows`). A completion id
    /// naming one of them is an order the command joined, not one it placed
    /// (OKX completes a full-position join with the held algo's id, AGT-333),
    /// so it records nothing.
    pub fn record_completion(
        &mut self,
        symbols: &[String],
        legs: &[Leg],
        result: &str,
        held: &[String],
        kinds: Option<&LegKinds>,
    ) {
        let [symbol] = symbols else {
            return;
        };
        if self.unprovable(legs) {
            return;
        }
        for id in result_ids(result) {
            if !caller_chosen(legs, &id) && !names_held(held, &id) {
                self.record(symbol, &id);
                self.expect(symbol, &id, kinds);
            }
        }
    }

    /// The ids and parent ids of `orders` on `symbols` that this account did
    /// not place: what a placement dispatched now may join but never claims.
    pub fn held_rows(
        &self,
        symbols: &[String],
        orders: &[safe_cex_engine::model::Order],
    ) -> Vec<String> {
        let now = Instant::now();
        // A leg row (`{algoId}_sl`) is this account's when its native order is.
        let ours = |order: &safe_cex_engine::model::Order| {
            [
                Some(order.id.as_str()),
                order.id.split_once('_').map(|(native, _)| native),
                order.parent_id.as_deref(),
                order.client_order_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|identity| self.placed_at(&order.symbol, identity, now))
        };
        orders
            .iter()
            .filter(|order| symbols.contains(&order.symbol) && !ours(order))
            .flat_map(|order| [Some(order.id.clone()), order.parent_id.clone()])
            .flatten()
            .collect()
    }

    /// A failed batch's legs the venue proved accepted. A leg is matched by
    /// its client id to the (symbol, client id) its receipt named, never by
    /// position: venues number native rows (split TP/SL legs) separately. A
    /// client id sent on two symbols matches neither. Unknown, refused and
    /// unmatched legs, and caller-chosen client ids, record nothing.
    pub fn record_proven_legs(
        &mut self,
        sent: &[Key],
        legs: &[Leg],
        elements: &[safe_cex_engine::write_plan::ElementOutcome],
        kinds: Option<&LegKinds>,
    ) {
        use safe_cex_engine::write_plan::ElementResult;
        if self.unprovable(legs) {
            return;
        }
        for element in elements {
            let ElementResult::Placed { order_ids } = &element.result else {
                continue;
            };
            let Some(client) = element.element.client_order_id.as_deref() else {
                continue;
            };
            // An element names no symbol: a client id the batch sent on two
            // symbols cannot say which leg this is, so it records nothing.
            let mut named = sent.iter().filter(|(_, identity)| identity == client);
            let (Some((symbol, _)), None) = (named.next(), named.next()) else {
                continue;
            };
            let symbol = symbol.clone();
            for id in order_ids.iter().filter(|id| !caller_chosen(legs, id)) {
                self.record(&symbol, id);
                self.expect(&symbol, id, kinds);
            }
        }
    }

    /// The venue acknowledged a leg placed under the caller's `client_order_id`
    /// on `symbol` with its own `native_id` (`Notice::PlacementNativeId`):
    /// that native id, never the reusable client id, is this account's.
    pub fn record_placement_native_id(
        &mut self,
        legs: &[Leg],
        symbol: &str,
        client_order_id: &str,
        native_id: &str,
        kinds: Option<&LegKinds>,
    ) {
        let named = legs
            .iter()
            .any(|(leg, caller)| leg == symbol && caller.as_deref() == Some(client_order_id));
        if named && !self.unprovable(legs) {
            self.record(symbol, native_id);
            self.expect(symbol, native_id, kinds);
        }
    }

    /// A client-keyed venue named `native_id` for its order `order_id`, with
    /// the fill (`fill_id`) that named it. Bounded like the claims.
    pub fn note_native_id(
        &mut self,
        symbol: &str,
        order_id: &str,
        native_id: &str,
        fill_id: Option<&str>,
    ) {
        let now = Instant::now();
        let key = (symbol.to_owned(), order_id.to_owned());
        insert_bounded(&mut self.native_ids, key, native_id.to_owned(), now);
        if let Some(fill) = fill_id.filter(|fill| !fill.is_empty()) {
            let key = (symbol.to_owned(), order_id.to_owned(), fill.to_owned());
            insert_bounded(&mut self.fill_native_ids, key, native_id.to_owned(), now);
        }
    }

    /// The native order id of one fill of `order_id` on `symbol`.
    pub fn resolve(&self, symbol: &str, order_id: &str, fill_id: Option<&str>) -> Resolved {
        let now = Instant::now();
        let live = |entry: Option<&(String, Instant)>| {
            entry
                .filter(|(_, expiry)| now < *expiry)
                .map(|(native, _)| native.clone())
        };
        if let Some(fill) = fill_id
            && let Some(native) = live(self.fill_native_ids.get(&(
                symbol.to_owned(),
                order_id.to_owned(),
                fill.to_owned(),
            )))
        {
            return Resolved::Fill(native);
        }
        live(
            self.native_ids
                .get(&(symbol.to_owned(), order_id.to_owned())),
        )
        .map_or(Resolved::Native, Resolved::Latest)
    }

    /// Whether any native id seen under client id `order_id` on `symbol` is
    /// this account's: a fill without its own fill id cannot say which order
    /// it is, so it is claimed if any could be (a duplicate push, never a
    /// withheld one).
    pub fn claims_any_native_of(&self, symbol: &str, order_id: &str) -> bool {
        let now = Instant::now();
        self.fill_native_ids
            .iter()
            .filter(|((s, o, _), (_, expiry))| s == symbol && o == order_id && now < *expiry)
            .map(|(_, (native, _))| native)
            .chain(
                self.native_ids
                    .get(&(symbol.to_owned(), order_id.to_owned()))
                    .map(|(native, _)| native),
            )
            .any(|native| self.placed_at(symbol, native, now))
    }

    /// A venue order an algo's trigger created is this account's when the algo
    /// is, by its id or its client id. Never the reverse: a child cannot make
    /// its algo ours.
    pub fn link(&mut self, symbol: &str, order_id: &str, triggered_by: &[String]) {
        self.link_at(symbol, order_id, triggered_by, Instant::now());
    }

    pub fn link_at(&mut self, symbol: &str, order_id: &str, triggered_by: &[String], now: Instant) {
        let joint = |algo: &String| {
            self.joint
                .get(&(symbol.to_owned(), algo.clone()))
                .is_some_and(|(_, expiry)| now < *expiry)
        };
        let provisional = |algo: &String| {
            self.provisional
                .iter()
                .any(|((s, native), (pending, expiry))| {
                    s == symbol
                        && now < *expiry
                        && (native == algo || pending.aliases.contains(algo))
                })
        };
        // A joint (or unsettled) algo's child may be another login's leg.
        if triggered_by
            .iter()
            .filter(|algo| !algo.is_empty())
            .any(|algo| joint(algo) || provisional(algo))
        {
            return;
        }
        if triggered_by
            .iter()
            .any(|algo| self.placed_at(symbol, algo, now))
        {
            self.record_at(symbol, order_id, now);
        }
    }

    /// Note the leg rows (`{native}_{leg}`) of this account's own orders. A
    /// leg new since the last look was added by this account only if its own
    /// command on that symbol was in flight (`in_flight`), which `settle`
    /// decides; otherwise another client added it and the order is joint.
    /// `in_flight` returns the highest dispatched actor command ID while a symbol has a pending command;
    /// later dispatches cannot prove an earlier observed change.
    /// The first look at an order sets what it carries, whenever it comes; a
    /// leg its own placement never sent (`expected_legs`) was another client's,
    /// and the order is joint.
    pub fn observe_legs(
        &mut self,
        orders: &[safe_cex_engine::model::Order],
        in_flight: impl Fn(&str) -> Option<u32>,
    ) {
        let now = Instant::now();
        let mut current: HashMap<Key, RowLegs> = HashMap::new();
        for order in orders {
            // By its native id, or the client id or parent a child also links
            // through (an OKX algo whose ack was lost keeps its receipt's id).
            let Some((native, leg)) = order.id.split_once('_') else {
                continue;
            };
            let aliases = [order.client_order_id.as_deref(), order.parent_id.as_deref()];
            let ours = std::iter::once(Some(native))
                .chain(aliases)
                .flatten()
                .any(|identity| self.placed_at(&order.symbol, identity, now));
            if ours {
                let (legs, known, full) = current
                    .entry((order.symbol.clone(), native.to_owned()))
                    .or_default();
                legs.push(LegPrice {
                    name: leg.to_owned(),
                    price: (order.amount == 0.0 && matches!(leg_kind(leg), "sl" | "tp"))
                        .then_some(order.price),
                    side: (order.amount == 0.0 && matches!(leg_kind(leg), "sl" | "tp"))
                        .then_some(order.side),
                });
                if order.amount == 0.0 {
                    full.push(order.side);
                }
                for alias in aliases.into_iter().flatten() {
                    if !alias.is_empty() && alias != native && !known.iter().any(|k| k == alias) {
                        known.push(alias.to_owned());
                    }
                }
            }
        }
        for (key, (_, expiry)) in &self.leg_rows {
            if now < *expiry {
                current.entry(key.clone()).or_default();
            }
        }
        for (key, (legs, aliases, full)) in current {
            let seen = self
                .leg_rows
                .get(&key)
                .filter(|(_, expiry)| now < *expiry)
                .map(|(seen, _)| seen.rows.clone());
            if seen.is_none() && self.unsent_leg(&key, &aliases, &legs, &full, now) {
                self.mark_joint(&key, &aliases, now);
            }
            let lost: Vec<_> = seen
                .iter()
                .flatten()
                .filter(|old| !legs.iter().any(|row| row.name == old.name))
                .collect();
            // Losing the changed leg invalidates its provisional proof. Losing
            // the other leg does not invalidate an own join (TEAL-173 4b).
            if self.provisional.get(&key).is_some_and(|(pending, _)| {
                lost.iter()
                    .any(|old| pending.changes.iter().any(|p| p.leg.matches(old)))
            }) && let Some((pending, _)) = self.provisional.remove(&key)
            {
                self.mark_joint(&key, &pending.aliases, now);
            }
            if let Some((expected, expiry)) = self.own_joins.get_mut(&key) {
                expected.retain(|p| {
                    now < *expiry && now < p.expiry && !lost.iter().any(|old| p.leg.matches(old))
                });
            }
            if !lost.is_empty()
                && let Some((history, _)) = self.join_history.get_mut(&key)
            {
                history
                    .prices
                    .retain(|price| !lost.iter().any(|old| old.same_leg(&price.leg)));
                history
                    .changes
                    .retain(|change| !lost.iter().any(|old| old.same_leg(&change.leg)));
                if history.changes.is_empty() {
                    self.join_history.remove(&key);
                }
            }
            let mut changed: Vec<_> = legs
                .iter()
                .filter(|row| seen.as_ref().is_some_and(|seen| !seen.contains(row)))
                .cloned()
                .collect();
            let dispatched_through = in_flight(&key.0);
            if !self.provisional.contains_key(&key) {
                changed.retain(|row| !self.consume_join(&key, row, now, dispatched_through));
            }
            if !changed.is_empty() {
                if let Some(dispatched_through) = dispatched_through {
                    let mut pending = self
                        .provisional
                        .remove(&key)
                        .filter(|(_, expiry)| now < *expiry)
                        .map(|(pending, _)| pending)
                        .unwrap_or_default();
                    for alias in aliases {
                        if !pending.aliases.contains(&alias) {
                            pending.aliases.push(alias);
                        }
                    }
                    for row in changed {
                        pending.changes.push(LegChange {
                            leg: row,
                            dispatched_through,
                            observed_at: now,
                        });
                    }
                    if pending.changes.len() > CAPACITY {
                        self.mark_joint(&key, &pending.aliases, now);
                    } else {
                        insert_bounded(&mut self.provisional, key.clone(), pending, now);
                        self.remember_pending_prices(&key, now);
                    }
                } else {
                    self.mark_joint(&key, &aliases, now);
                }
            }
            if legs.is_empty() {
                if let Some((previous, _)) = self.leg_rows.get_mut(&key) {
                    previous.present = false;
                }
            } else {
                insert_bounded(
                    &mut self.leg_rows,
                    key,
                    LegBaseline {
                        rows: legs,
                        present: true,
                    },
                    now,
                );
            }
        }
    }

    /// Whether an order's rows carry legs that no one native order of a
    /// placement recording it, by its native id or an alias, could: each leg
    /// must be a kind it sent, and all its legs must fit one `LegGroup` (a
    /// full-position stop or take-profit row only a full order's on its side,
    /// several legs only a merged pair). Unknown when none did (an amend).
    fn unsent_leg(
        &self,
        (symbol, native): &Key,
        aliases: &[String],
        legs: &[LegPrice],
        full: &[safe_cex_engine::model::OrderSide],
        now: Instant,
    ) -> bool {
        let mut expected: Option<Vec<&LegGroup>> = None;
        for identity in std::iter::once(native).chain(aliases) {
            if let Some((groups, expiry)) =
                self.expected_legs.get(&(symbol.clone(), identity.clone()))
                && now < *expiry
            {
                expected.get_or_insert_default().extend(groups);
            }
        }
        let Some(groups) = expected else {
            return false;
        };
        // Only a full order's group fits a full stop or take-profit row (Review
        // G): another client can join a full order, never a sized one.
        let needs_full = !full.is_empty()
            && legs
                .iter()
                .any(|leg| matches!(leg_kind(&leg.name), "sl" | "tp"));
        let fits = |group: &&LegGroup| {
            (!needs_full
                || group
                    .full
                    .is_some_and(|side| full.iter().all(|row| *row == side)))
                && legs
                    .iter()
                    .all(|leg| group.kinds.contains(&leg_kind(&leg.name)))
                && legs
                    .iter()
                    .filter(|leg| leg.price.is_some())
                    .all(|leg| group.prices.iter().any(|price| price.matches(leg)))
        };
        !groups.iter().any(fits)
    }

    /// Note the leg groups a placement sent on `symbol` (`kinds`) against an
    /// id it recorded; `None` (an amend) notes nothing.
    fn expect(&mut self, symbol: &str, identity: &str, kinds: Option<&LegKinds>) {
        let Some(kinds) = kinds else {
            return;
        };
        if symbol.is_empty() || identity.is_empty() {
            return;
        }
        let now = Instant::now();
        let key = (symbol.to_owned(), identity.to_owned());
        let mut expected = self
            .expected_legs
            .get(&key)
            .filter(|(_, expiry)| now < *expiry)
            .map(|(groups, _)| groups.clone())
            .unwrap_or_default();
        for (_, group) in kinds.iter().filter(|(leg_symbol, _)| leg_symbol == symbol) {
            if !expected.contains(group) {
                if expected.len() == CAPACITY {
                    self.mark_joint(&key, &[], now);
                    return;
                }
                expected.push(group.clone());
            }
        }
        insert_bounded(&mut self.expected_legs, key, expected, now);
    }

    fn mark_joint(&mut self, (symbol, native): &Key, aliases: &[String], now: Instant) {
        for identity in std::iter::once(native).chain(aliases) {
            insert_bounded(&mut self.joint, (symbol.clone(), identity.clone()), (), now);
        }
    }

    fn remember_pending_prices(&mut self, key: &Key, now: Instant) {
        let Some((pending, _)) = self.provisional.get_mut(key) else {
            return;
        };
        if let Some((expected, _)) = self.own_joins.get(key) {
            for price in expected {
                if pending.changes.iter().any(|change| {
                    change.leg.matches(&price.leg)
                        && change.observed_at < price.expiry
                        && price.command.id <= change.dispatched_through
                }) && !pending.prices.iter().any(|known| {
                    known.command.id == price.command.id && known.leg.matches(&price.leg)
                }) {
                    pending.prices.push(price.clone());
                }
            }
        }
        if pending.prices.len() > CAPACITY {
            if let Some((pending, _)) = self.provisional.remove(key) {
                self.mark_joint(key, &pending.aliases, now);
            }
            return;
        }
        if let Some((_, expiry)) = self.join_history.get_mut(key)
            && now < *expiry
        {
            *expiry = now + RETENTION;
        }
    }

    fn consume_join(
        &mut self,
        key: &Key,
        row: &LegPrice,
        now: Instant,
        dispatched_through: Option<u32>,
    ) -> bool {
        let known = self
            .own_joins
            .get(key)
            .filter(|(_, expiry)| now < *expiry)
            .into_iter()
            .flat_map(|(prices, _)| prices.iter().map(|price| price.command.id))
            .chain(
                self.join_history
                    .get(key)
                    .filter(|(_, expiry)| now < *expiry)
                    .into_iter()
                    .flat_map(|(history, _)| history.prices.iter().map(|price| price.command.id)),
            )
            .max()
            .unwrap_or(0);
        self.prove_changes(
            key,
            &[LegChange {
                leg: row.clone(),
                dispatched_through: dispatched_through.unwrap_or(known),
                observed_at: now,
            }],
            &[],
            now,
        )
    }

    fn prove_changes(
        &mut self,
        key: &Key,
        changes: &[LegChange],
        retained: &[ExpectedPrice],
        now: Instant,
    ) -> bool {
        let history = self
            .join_history
            .get(key)
            .filter(|(_, expiry)| now < *expiry);
        let mut prices = history
            .map(|(history, _)| history.prices.clone())
            .unwrap_or_default();
        let mut observed = history
            .map(|(history, _)| history.changes.clone())
            .unwrap_or_default();
        if let Some((expected, expiry)) =
            self.own_joins.get(key).filter(|(_, expiry)| now < *expiry)
        {
            for price in expected
                .iter()
                .filter(|price| now < price.expiry && now < *expiry)
            {
                if !prices.iter().any(|known| {
                    known.command.id == price.command.id && known.leg.matches(&price.leg)
                }) {
                    prices.push(price.clone());
                }
            }
        }
        for price in retained {
            if !prices
                .iter()
                .any(|known| known.command.id == price.command.id && known.leg.matches(&price.leg))
            {
                prices.push(price.clone());
            }
        }
        observed.extend_from_slice(changes);
        if prices.len() > CAPACITY || observed.len() > CAPACITY {
            return false;
        }
        let Some(proofs) = Self::match_changes(&prices, &observed) else {
            return false;
        };
        let Some(expiry) = prices.iter().map(|price| price.expiry).max() else {
            return false;
        };
        for (change, proof) in observed.iter().zip(proofs) {
            self.accept_join(key, &change.leg, proof, now);
        }
        insert_bounded(
            &mut self.join_history,
            key.clone(),
            JoinHistory {
                prices,
                changes: observed,
            },
            now,
        );
        if let Some((_, until)) = self.join_history.get_mut(key) {
            *until = expiry;
        }
        true
    }

    fn accept_join(&mut self, key: &Key, row: &LegPrice, accepted: JoinCommand, now: Instant) {
        if let Some((expected, _)) = self.own_joins.get_mut(key) {
            expected.retain(|price| {
                !price.leg.same_leg(row)
                    || !(price.command.id == accepted.id || accepted.supersedes(&price.command))
            });
        }
        self.confirm_join(key, row.clone(), accepted, now);
    }

    fn match_changes(
        expected: &[ExpectedPrice],
        changes: &[LegChange],
    ) -> Option<Vec<JoinCommand>> {
        if changes.is_empty() {
            return Some(Vec::new());
        }
        if changes.len() > expected.len() {
            return None;
        }
        let mut available = vec![true; expected.len()];
        let mut choices: Vec<(usize, Vec<usize>)> = Vec::new();
        let mut next = 0;
        let mut attempts = 0;
        loop {
            let change = &changes[choices.len()];
            let candidate = (next..expected.len()).find(|&index| {
                let price = &expected[index];
                available[index]
                    && change.observed_at < price.expiry
                    && price.command.id <= change.dispatched_through
                    && price.leg.matches(&change.leg)
            });
            if let Some(index) = candidate {
                // Bound ambiguous search like ledger capacity; exhaustion fails open.
                attempts += 1;
                if attempts > CAPACITY {
                    return None;
                }
                let accepted = &expected[index];
                let mut removed = Vec::new();
                for (other, price) in expected.iter().enumerate() {
                    if available[other]
                        && price.leg.same_leg(&change.leg)
                        && (price.command.id == accepted.command.id
                            || accepted.command.supersedes(&price.command))
                    {
                        available[other] = false;
                        removed.push(other);
                    }
                }
                choices.push((index, removed));
                if choices.len() == changes.len() {
                    return Some(
                        choices
                            .iter()
                            .map(|(index, _)| expected[*index].command.clone())
                            .collect(),
                    );
                }
                next = 0;
            } else {
                let (index, removed) = choices.pop()?;
                for index in removed {
                    available[index] = true;
                }
                next = index + 1;
            }
        }
    }

    fn confirm_join(&mut self, key: &Key, leg: LegPrice, command: JoinCommand, now: Instant) {
        let mut proven = self
            .confirmed_joins
            .remove(key)
            .filter(|(_, expiry)| now < *expiry)
            .map(|(proven, _)| proven)
            .unwrap_or_default();
        if !proven.iter().any(|(known, proof)| {
            known.same_leg(&leg) && (proof.id == command.id || proof.supersedes(&command))
        }) {
            proven.retain(|(known, proof)| !known.same_leg(&leg) || !command.supersedes(proof));
            if proven.len() == CAPACITY {
                self.mark_joint(key, &[], now);
                return;
            }
            proven.push((leg, command));
        }
        insert_bounded(&mut self.confirmed_joins, key.clone(), proven, now);
    }

    /// This account's own command on `symbols` ended. An order that gained a
    /// leg while it was in flight is this account's own join only if the
    /// command completed naming it (`result`); a failed or unnamed one is joint.
    /// A placement that completes naming an own order it could join (`joinable`,
    /// its `joinable` at dispatch) joined it; if that new leg has not been seen
    /// yet, it is expected (`OWN_JOIN_WINDOW`). Evidence another pending own
    /// command may still prove stays provisional (`deferred`).
    pub fn settle(
        &mut self,
        symbols: &[String],
        result: Option<&str>,
        joinable: &[String],
        kinds: Option<&LegKinds>,
        deferred: &[(Key, u32)],
        command: &JoinCommand,
    ) {
        let named: Vec<_> = result
            .map(result_ids)
            .unwrap_or_default()
            .into_iter()
            .map(|id| {
                id.split_once('_')
                    .filter(|(native, _)| joinable.iter().any(|id| id == native))
                    .map(|(native, _)| native.to_owned())
                    .unwrap_or(id)
            })
            .collect();
        let now = Instant::now();
        if let [symbol] = symbols {
            for id in named.into_iter().filter(|id| joinable.contains(id)) {
                let key = (symbol.clone(), id);
                let mut prices = join_prices(kinds, symbol);
                let outstanding = self
                    .own_joins
                    .get(&key)
                    .is_some_and(|(expected, expiry)| now < *expiry && !expected.is_empty());
                // A matching current price can belong to an earlier ack while
                // intervening own edits still await rows. Keep repeated expectations.
                prices.retain(|price| {
                    !self
                        .confirmed_joins
                        .get(&key)
                        .is_some_and(|(known, expiry)| {
                            now < *expiry
                                && known.iter().any(|(leg, proof)| {
                                    leg.same_leg(price)
                                        && (proof.id == command.id || proof.supersedes(command))
                                })
                        })
                        && (self.provisional.contains_key(&key)
                            || outstanding
                            || !command.in_flight.is_empty()
                            || !self.leg_rows.get(&key).is_some_and(|(rows, expiry)| {
                                now < *expiry && rows.rows.iter().any(|row| price.matches(row))
                            }))
                });
                if !self.joint.contains_key(&key) && !prices.is_empty() {
                    let mut expected = self
                        .own_joins
                        .remove(&key)
                        .filter(|(_, expiry)| now < *expiry)
                        .map(|(expected, _)| expected)
                        .unwrap_or_default();
                    expected.retain(|price| now < price.expiry);
                    expected.extend(prices.into_iter().map(|leg| ExpectedPrice {
                        leg,
                        expiry: now + OWN_JOIN_WINDOW,
                        command: command.clone(),
                    }));
                    expected.sort_by_key(|price| price.command.id);
                    if expected.len() > CAPACITY {
                        self.mark_joint(&key, &[], now);
                        continue;
                    }
                    insert_bounded(&mut self.own_joins, key.clone(), expected, now);
                    if let Some((_, expiry)) = self.own_joins.get_mut(&key) {
                        *expiry = now + OWN_JOIN_WINDOW;
                    }
                }
            }
        }
        let settled: Vec<_> = self
            .provisional
            .keys()
            .filter(|(symbol, _)| symbols.contains(symbol))
            .cloned()
            .collect();
        for key in settled {
            self.remember_pending_prices(&key, now);
            if self.provisional.get(&key).is_some_and(|(pending, _)| {
                pending.changes.iter().any(|change| {
                    deferred
                        .iter()
                        .any(|(native, id)| native == &key && *id <= change.dispatched_through)
                })
            }) {
                continue;
            }
            let Some((pending, _)) = self.provisional.remove(&key) else {
                continue;
            };
            if !self.prove_changes(&key, &pending.changes, &pending.prices, now) {
                self.mark_joint(&key, &pending.aliases, now);
            }
        }
    }

    /// The own orders on `symbols` whose leg rows are tracked: what a placement
    /// dispatched now could join.
    pub fn joinable(&self, symbols: &[String]) -> Vec<String> {
        let now = Instant::now();
        self.leg_rows
            .iter()
            .filter(|((symbol, _), (legs, expiry))| {
                symbols.contains(symbol) && now < *expiry && legs.present
            })
            .map(|((_, native), _)| native.clone())
            .collect()
    }

    /// Whether this account placed the order on `symbol` with exactly this id
    /// or client order id, and it has not expired. Never by prefix: fills carry
    /// native ids, and a caller's `desk_sl` is not the leg of another's `desk`.
    pub fn placed(&self, symbol: &str, identity: &str) -> bool {
        self.placed_at(symbol, identity, Instant::now())
    }

    /// Only a proven full-position SL/TP can own a synthetic leg by suffix.
    pub fn placed_full_leg(&self, order: &safe_cex_engine::model::Order) -> bool {
        use safe_cex_engine::model::OrderType;
        let (suffix, kind) = match order.kind {
            OrderType::StopLoss => ("_sl", "sl"),
            OrderType::TakeProfit => ("_tp", "tp"),
            _ => return false,
        };
        let Some(native) = order
            .id
            .strip_suffix(suffix)
            .filter(|_| order.amount == 0.0)
        else {
            return false;
        };
        let now = Instant::now();
        self.placed_at(&order.symbol, native, now)
            && self
                .expected_legs
                .get(&(order.symbol.clone(), native.into()))
                .is_some_and(|(groups, expiry)| {
                    now < *expiry
                        && groups.iter().any(|group| {
                            group.full == Some(order.side) && group.kinds.contains(&kind)
                        })
                })
    }

    pub fn placed_at(&self, symbol: &str, identity: &str, now: Instant) -> bool {
        self.recorded
            .get(&(symbol.to_owned(), identity.to_owned()))
            .is_some_and(|expiry| now < *expiry)
    }
}

/// Whether `id` is a held row, or the native order a held row is a leg of
/// (OKX stores an algo's legs as `{algoId}_sl`/`_tp`). Matching a leg by its
/// prefix only ever withholds a claim, the fail-open side.
fn names_held(held: &[String], id: &str) -> bool {
    held.iter()
        .any(|row| row == id || row.strip_prefix(id).is_some_and(|leg| leg.starts_with('_')))
}

fn join_prices(kinds: Option<&LegKinds>, symbol: &str) -> Vec<LegPrice> {
    let mut prices = Vec::new();
    for (_, group) in kinds.into_iter().flatten().filter(|(s, _)| s == symbol) {
        for price in &group.prices {
            if !prices.contains(price) {
                prices.push(price.clone());
            }
        }
    }
    prices
}

fn caller_chosen(legs: &[Leg], identity: &str) -> bool {
    legs.iter()
        .any(|(_, caller)| caller.as_deref() == Some(identity))
}

/// Hyperliquid's amend completion: the replacement order's ids and cloid.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Replacement {
    order_ids: Vec<String>,
    client_order_id: String,
}

/// The ids in a placement or amend completion's result: a JSON array of
/// strings, one string, or an amend's `Replacement`. Any other shape records
/// nothing, so an unknown order is never claimed.
pub(crate) fn result_ids(result: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(result)
        .or_else(|_| serde_json::from_str::<String>(result).map(|id| vec![id]))
        .or_else(|_| {
            serde_json::from_str::<Replacement>(result).map(|replacement| {
                let mut ids = replacement.order_ids;
                ids.push(replacement.client_order_id);
                ids
            })
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BTC: &str = "BTCUSDT";

    #[test]
    fn answers_for_recorded_ids_only() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "o-1");
        assert!(placements.placed(BTC, "o-1"));
        assert!(!placements.placed(BTC, "o-2"));
        assert!(!placements.placed(BTC, "o"));
        placements.record(BTC, "");
        assert!(!placements.placed(BTC, ""));
        placements.record("", "o-3");
        assert!(!placements.placed("", "o-3"));
    }

    /// Binance USDⓈ-M order ids are per symbol: this account's BTCUSDT order 7
    /// is not another login's ETHUSDT order 7 (AGT-196 review B).
    #[test]
    fn an_id_claims_only_on_its_own_symbol() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "7");
        placements.record("ETHUSDT", "algo-1");
        placements.link(BTC, "child-1", &["algo-1".into()]);
        assert!(placements.placed(BTC, "7"));
        assert!(!placements.placed("ETHUSDT", "7"));
        assert!(
            !placements.placed(BTC, "child-1"),
            "an algo on another symbol links nothing here"
        );
    }

    /// Review B (e49c33ac90): receipts record only on the symbols the command
    /// was checked against, and report only what they newly added.
    #[test]
    fn receipts_record_only_on_checked_symbols() {
        let receipt = |symbol: &str, identity: &str| safe_cex_engine::OrderIdentityReceipt {
            symbol: symbol.into(),
            kind: safe_cex_engine::OrderIdentityKind::ClientOrderId,
            identity: identity.into(),
        };
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "held");
        let added = placements.record_receipts(
            &[BTC.into()],
            &[(BTC.into(), Some("desk".into()))],
            &[
                receipt(BTC, "desk"),
                receipt(BTC, "new"),
                receipt(BTC, "held"),
                receipt("ETHUSDT", "other"),
            ],
            None,
        );
        assert_eq!(added, [(BTC.to_owned(), "new".to_owned())]);
        assert!(!placements.placed("ETHUSDT", "other"));
        assert!(
            !placements.placed(BTC, "desk"),
            "a caller's id is never claimed from a receipt"
        );
        placements.forget(&added);
        assert!(!placements.placed(BTC, "new") && placements.placed(BTC, "held"));
    }

    fn placed_leg(
        index: usize,
        client: Option<&str>,
        ids: &[&str],
    ) -> safe_cex_engine::write_plan::ElementOutcome {
        use safe_cex_engine::write_plan::{Element, ElementOutcome, ElementResult};
        ElementOutcome {
            element: Element {
                index,
                client_order_id: client.map(Into::into),
                role: None,
            },
            result: ElementResult::Placed {
                order_ids: ids.iter().map(|id| (*id).into()).collect(),
            },
        }
    }

    /// Review B (942d22190f, e6e681d490): a failed batch records only the legs
    /// the venue proved placed, each matched by its client id to the symbol its
    /// receipt named, never by position (Binance numbers split TP/SL rows
    /// separately). Synthetic elements.
    #[test]
    fn a_failed_batch_records_only_its_proven_legs_by_client_id() {
        use safe_cex_engine::write_plan::{Element, ElementOutcome, ElementResult};
        let legs: Vec<Leg> = vec![(BTC.into(), None), ("ETHUSDT".into(), None)];
        let sent: Vec<Key> = vec![
            (BTC.into(), "c-btc".into()),
            ("ETHUSDT".into(), "c-eth".into()),
        ];
        let mut placements = OwnPlacements::default();
        placements.record_proven_legs(
            &sent,
            &legs,
            &[
                // Index 0 is the ETH leg's row: the index is not the batch position.
                placed_leg(0, Some("c-eth"), &["eth-1"]),
                ElementOutcome {
                    element: Element {
                        index: 1,
                        client_order_id: Some("c-btc".into()),
                        role: None,
                    },
                    result: ElementResult::Unknown {
                        error: Box::new(safe_cex_engine::VenueError::new("lost")),
                    },
                },
                placed_leg(2, None, &["no-client"]),
                placed_leg(3, Some("unsent"), &["no-receipt"]),
            ],
            None,
        );
        assert!(placements.placed("ETHUSDT", "eth-1"));
        assert!(!placements.placed(BTC, "eth-1"));
        for id in ["no-client", "no-receipt"] {
            assert!(
                !placements.placed(BTC, id) && !placements.placed("ETHUSDT", id),
                "{id}"
            );
        }
    }

    /// Review A (5f75821a55): a batch that sent one client id on two symbols
    /// cannot say which leg a proven element is, so it records nothing for it.
    #[test]
    fn a_leg_whose_client_id_names_two_symbols_records_nothing() {
        let legs: Vec<Leg> = vec![(BTC.into(), None), ("ETHUSDT".into(), None)];
        let sent: Vec<Key> = vec![
            (BTC.into(), "same".into()),
            ("ETHUSDT".into(), "same".into()),
        ];
        let mut placements = OwnPlacements::default();
        placements.record_proven_legs(&sent, &legs, &[placed_leg(0, Some("same"), &["x-1"])], None);
        assert!(!placements.placed(BTC, "x-1") && !placements.placed("ETHUSDT", "x-1"));
    }

    /// Review B (e6e681d490): a completed batch over several symbols cannot say
    /// which id is whose, so it records none; a single-symbol one records all.
    #[test]
    fn a_completion_records_ids_only_under_its_one_symbol() {
        let mut placements = OwnPlacements::default();
        let legs: Vec<Leg> = vec![(BTC.into(), None), ("ETHUSDT".into(), None)];
        placements.record_completion(
            &[BTC.into(), "ETHUSDT".into()],
            &legs,
            r#"["1","2"]"#,
            &[],
            None,
        );
        assert!(!placements.placed(BTC, "1") && !placements.placed("ETHUSDT", "2"));
        placements.record_completion(&[BTC.into()], &[(BTC.into(), None)], r#"["3"]"#, &[], None);
        assert!(placements.placed(BTC, "3") && !placements.placed("ETHUSDT", "3"));
    }

    /// AGT-333: OKX completes a full-position join with the HELD algo's id.
    /// Another login's held algo (stored as its `_sl` leg) is never claimed by
    /// the login that joined it; this login's own held algo still is, and a
    /// fresh id beside it records as before. Synthetic rows.
    #[test]
    fn a_completion_never_claims_an_order_it_joined() {
        use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
        let row = |id: &str, symbol: &str| Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: symbol.into(),
            kind: if id.ends_with("tp") || id.ends_with("take_profit") {
                OrderType::TakeProfit
            } else {
                OrderType::StopLoss
            },
            side: OrderSide::Sell,
            price: if id.ends_with("tp") || id.ends_with("take_profit") {
                45000.0
            } else {
                36000.0
            },
            amount: 0.0,
            filled: 0.0,
            remaining: 0.0,
            reduce_only: true,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        };
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "88");
        let orders = [
            row("77_sl", BTC),
            row("88_sl", BTC),
            row("99_sl", "ETHUSDT"),
        ];
        let held = placements.held_rows(&[BTC.into()], &orders);
        assert_eq!(held, ["77_sl"], "only another login's rows on this symbol");
        let one = [(BTC.to_owned(), None)];
        placements.record_completion(&[BTC.into()], &one, r#"["77"]"#, &held, None);
        assert!(
            !placements.placed(BTC, "77"),
            "a joined algo is not placed here"
        );
        placements.record_completion(&[BTC.into()], &one, r#"["7","770"]"#, &held, None);
        assert!(placements.placed(BTC, "7") && placements.placed(BTC, "770"));
    }

    fn leg(id: &str) -> safe_cex_engine::model::Order {
        use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
        Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: BTC.into(),
            kind: if id.ends_with("tp") || id.ends_with("take_profit") {
                OrderType::TakeProfit
            } else {
                OrderType::StopLoss
            },
            side: OrderSide::Sell,
            price: if id.ends_with("tp") || id.ends_with("take_profit") {
                45000.0
            } else {
                36000.0
            },
            amount: 0.0,
            filled: 0.0,
            remaining: 0.0,
            reduce_only: true,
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

    /// AGT-333 review: an own algo that gains a leg no own command added is
    /// joint, and its children link to nobody. The first look only sets what
    /// it carries; a leg deleted and later re-added by another client is new
    /// again. Synthetic rows.
    #[test]
    fn an_own_algo_that_gains_a_foreign_leg_links_nobody() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.record(BTC, "88");
        placements.observe_legs(&[leg("77_sl"), leg("88_sl"), leg("88_tp")], |_| None);
        placements.link(BTC, "child-88", &["88".into()]);
        assert!(
            placements.placed(BTC, "child-88"),
            "a first look is no growth"
        );
        placements.observe_legs(&[leg("77_sl"), leg("77_tp"), leg("88_sl")], |_| None);
        placements.observe_legs(
            &[leg("77_sl"), leg("77_tp"), leg("88_sl"), leg("88_tp")],
            |_| None,
        );
        for algo in ["77", "88"] {
            let child = format!("child-{algo}-2");
            placements.link(BTC, &child, &[algo.into(), "its-client-id".into()]);
            assert!(!placements.placed(BTC, &child), "{algo}: joint");
        }
        assert!(
            placements.placed(BTC, "77"),
            "the algo itself stays recorded"
        );
    }

    /// Review A (8e01a745a1): an algo known here only by its client id (the
    /// ack was lost) is still tracked through its rows' client id, under its
    /// native id, so a foreign leg makes it joint for both identities.
    #[test]
    fn an_algo_known_only_by_its_client_id_still_becomes_joint() {
        let with_client = |id: &str| {
            let mut row = leg(id);
            row.client_order_id = Some("algo-client".into());
            row
        };
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "algo-client");
        placements.observe_legs(&[with_client("77_sl")], |_| None);
        placements.observe_legs(&[with_client("77_sl"), with_client("77_tp")], |_| None);
        placements.link(BTC, "child", &["77".into(), "algo-client".into()]);
        assert!(!placements.placed(BTC, "child"));
    }

    /// CodeRabbit (7fe0f26557): a joint algo's child that names only the
    /// algo's client id links nobody, and so does a provisional one's.
    #[test]
    fn a_joint_algos_child_named_only_by_client_id_links_nobody() {
        let with_client = |id: &str, client: &str| {
            let mut row = leg(id);
            row.client_order_id = Some(client.into());
            row
        };
        let mut placements = OwnPlacements::default();
        for (native, client) in [("77", "c77"), ("88", "c88")] {
            placements.record(BTC, native);
            placements.record(BTC, client);
        }
        placements.observe_legs(
            &[with_client("77_sl", "c77"), with_client("88_sl", "c88")],
            |_| None,
        );
        placements.observe_legs(
            &[with_client("77_sl", "c77"), with_client("77_tp", "c77")],
            |_| None,
        );
        placements.observe_legs(
            &[
                with_client("77_sl", "c77"),
                with_client("77_tp", "c77"),
                with_client("88_sl", "c88"),
                with_client("88_tp", "c88"),
            ],
            |_| Some(u32::MAX),
        );
        placements.link(BTC, "child-77", &[String::new(), "c77".into()]);
        placements.link(BTC, "child-88", &[String::new(), "c88".into()]);
        assert!(!placements.placed(BTC, "child-77"), "joint");
        assert!(!placements.placed(BTC, "child-88"), "provisional");
        placements.settle(
            &[BTC.into()],
            None,
            &[],
            None,
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.link(BTC, "child-88-2", &[String::new(), "c88".into()]);
        assert!(
            !placements.placed(BTC, "child-88-2"),
            "settled joint by alias too"
        );
    }

    /// CodeRabbit (7fe0f26557): recording a joint order again keeps it joint
    /// for as long as it stays recorded.
    #[test]
    fn a_joint_order_recorded_again_stays_joint() {
        let start = Instant::now();
        let mut placements = OwnPlacements::default();
        placements.record_at(BTC, "77", start);
        placements.observe_legs(&[leg("77_sl")], |_| None);
        placements.observe_legs(&[leg("77_sl"), leg("77_tp")], |_| None);
        let refreshed = start + RETENTION - Duration::from_secs(1);
        placements.record_at(BTC, "77", refreshed);
        let later = start + RETENTION + Duration::from_secs(60);
        assert!(placements.placed_at(BTC, "77", later));
        placements.link_at(BTC, "child", &["77".into()], later);
        assert!(!placements.placed_at(BTC, "child", later));
    }

    /// CodeRabbit (7fe0f26557): an own join acknowledged before its new leg row
    /// is seen expects that leg; a placement that could not join (not joinable
    /// at dispatch) expects nothing, so a later foreign leg is still joint.
    #[test]
    fn an_own_join_acknowledged_before_its_row_keeps_the_order_claimable() {
        let symbols = [BTC.to_owned()];
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.record(BTC, "99");
        placements.observe_legs(&[leg("77_sl"), leg("99_sl")], |_| None);
        placements.settle(
            &symbols,
            Some(r#"["77"]"#),
            &["77".into()],
            sent(&format!("[{FULL_TP}]")).as_ref(),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.settle(
            &symbols,
            Some(r#"["99"]"#),
            &[],
            None,
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.observe_legs(
            &[leg("77_sl"), leg("77_tp"), leg("99_sl"), leg("99_tp")],
            |_| None,
        );
        placements.link(BTC, "c77", &["77".into()]);
        placements.link(BTC, "c99", &["99".into()]);
        assert!(placements.placed(BTC, "c77"), "its own join");
        assert!(!placements.placed(BTC, "c99"), "not joinable: joint");
    }

    /// Review at 590b4945: an own join whose leg row arrived before its ack is
    /// settled from `provisional` and must leave no `own_joins` expectation, or a
    /// later leg another login adds to the same algo would be claimed here.
    #[test]
    fn a_row_first_own_join_leaves_no_expectation_for_another_logins_leg() {
        let symbols = [BTC.to_owned()];
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl")], |_| None);
        let joinable = placements.joinable(&symbols);
        placements.observe_legs(&[leg("77_sl"), leg("77_tp")], |_| Some(u32::MAX));
        placements.settle(
            &symbols,
            Some(r#"["77"]"#),
            &joinable,
            sent(&format!("[{FULL_TP}]")).as_ref(),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.observe_legs(&[leg("77_sl")], |_| None);
        placements.observe_legs(&[leg("77_sl"), leg("77_tp")], |_| None);
        placements.link(BTC, "b-child", &["77".into()]);
        assert!(!placements.placed(BTC, "b-child"), "A claimed B's leg");
    }

    /// Review at eb76a5c9: an algo this account's command creates can gain another
    /// login's leg before the command completes. Completing with its id proves the
    /// command placed it, not that it added that leg, so the order is joint.
    #[test]
    fn a_leg_another_login_adds_to_an_algo_the_command_created_is_joint() {
        let symbols = [BTC.to_owned()];
        let mut placements = OwnPlacements::default();
        let joinable = placements.joinable(&symbols);
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl")], |_| Some(u32::MAX));
        placements.observe_legs(&[leg("77_sl"), leg("77_tp")], |_| Some(u32::MAX));
        placements.settle(
            &symbols,
            Some(r#"["77"]"#),
            &joinable,
            sent(&format!("[{FULL_TP}]")).as_ref(),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.link(BTC, "b-child", &["77".into()]);
        assert!(!placements.placed(BTC, "b-child"), "A claimed B's leg");
    }

    /// The leg groups a placement of these orders sent (`leg_kinds`).
    fn sent(orders: &str) -> Option<LegKinds> {
        let orders: Vec<safe_cex_engine::model::PlaceOrderOpts> =
            serde_json::from_str(orders).unwrap();
        Some(leg_kinds(&orders))
    }

    const FULL_SL: &str =
        r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":36000}"#;
    const FULL_TP: &str = r#"{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":45000}"#;
    const FULL_SL_ZERO_TP: &str = r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":36000,"takeProfit":0}"#;
    const SHORT_FULL_SL: &str =
        r#"{"symbol":"BTCUSDT","type":"stop_market","side":"buy","amount":0,"price":45000}"#;
    const SHORT_FULL_TP: &str =
        r#"{"symbol":"BTCUSDT","type":"take_profit_market","side":"buy","amount":0,"price":36000}"#;
    const SIZED_TP: &str = r#"{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":1,"price":45000}"#;
    const TRIGGER: &str = r#"{"symbol":"BTCUSDT","type":"conditional","side":"sell","amount":1,"price":36000,"triggerPrice":36000,"reduceOnly":true}"#;
    const BRACKET: &str = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":40000,"stopLoss":36000,"takeProfit":45000}"#;

    fn priced(id: &str, price: f64) -> safe_cex_engine::model::Order {
        let mut row = leg(id);
        row.price = price;
        row
    }

    fn complete_join(placements: &mut OwnPlacements, joinable: &[String]) {
        let symbols = [BTC.to_owned()];
        let kinds = sent(&format!("[{FULL_TP}]"));
        placements.record_completion(
            &symbols,
            &[(BTC.into(), None)],
            r#"["77"]"#,
            &[],
            kinds.as_ref(),
        );
        placements.settle(
            &symbols,
            Some(r#"["77"]"#),
            joinable,
            kinds.as_ref(),
            &[],
            &JoinCommand::new(1, &[]),
        );
    }

    #[test]
    fn teal_173_lagging_join_cannot_claim_a_foreign_price() {
        for row_first in [false, true] {
            let mut placements = OwnPlacements::default();
            placements.record(BTC, "77");
            placements.observe_legs(&[leg("77_sl")], |_| None);
            let joinable = placements.joinable(&[BTC.into()]);
            if row_first {
                placements.observe_legs(&[leg("77_sl"), priced("77_tp", 44000.0)], |_| {
                    Some(u32::MAX)
                });
                placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| {
                    Some(u32::MAX)
                });
            }
            complete_join(&mut placements, &joinable);
            placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| None);
            if !row_first {
                placements.observe_legs(&[leg("77_sl"), priced("77_tp", 46000.0)], |_| None);
            }
            placements.link(BTC, "child", &["77".into()]);
            assert!(!placements.placed(BTC, "child"), "row_first={row_first}");
        }
    }

    #[test]
    fn teal_173_same_kind_swap_at_a_foreign_price_is_joint() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| None);
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 46000.0)], |_| None);
        placements.link(BTC, "child", &["77".into()]);
        assert!(!placements.placed(BTC, "child"));
    }

    #[test]
    fn teal_173_reprice_then_delete_before_ack_cannot_claim_the_next_tp() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 44000.0)], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        placements.observe_legs(&[leg("77_sl")], |_| Some(u32::MAX));
        complete_join(&mut placements, &joinable);
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 46000.0)], |_| None);
        placements.link(BTC, "child", &["77".into()]);
        assert!(!placements.placed(BTC, "child"));
    }

    #[test]
    fn teal_173_own_replacement_ack_before_delete_keeps_its_claim() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 44000.0)], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        complete_join(&mut placements, &joinable);
        placements.observe_legs(&[leg("77_sl")], |_| None);
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| None);
        placements.link(BTC, "child", &["77".into()]);
        assert!(placements.placed(BTC, "child"));
    }

    #[test]
    fn teal_173_ack_first_join_survives_the_other_legs_deletion() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl")], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        complete_join(&mut placements, &joinable);
        placements.observe_legs(&[], |_| None);
        placements.observe_legs(&[priced("77_tp", 45000.0)], |_| None);
        placements.link(BTC, "child", &["77".into()]);
        assert!(placements.placed(BTC, "child"));
    }

    #[test]
    fn an_own_full_leg_amend_proves_only_its_adjusted_price() {
        for row_first in [false, true] {
            let mut placements = OwnPlacements::default();
            let original = priced("77_tp", 44000.0);
            placements.record(BTC, "77");
            placements.observe_legs(&[leg("77_sl"), original.clone()], |_| None);
            let joinable = placements.joinable(&[BTC.into()]);
            let mut kinds = amend_leg_kinds(&original, Some(45000.14));
            adjust_leg_prices(&mut kinds, |_| Some(0.1));
            let amended = [leg("77_sl"), priced("77_tp", 45000.1)];
            if row_first {
                placements.observe_legs(&amended, |_| Some(u32::MAX));
            }
            placements.settle(
                &[BTC.into()],
                Some(r#""77_tp""#),
                &joinable,
                Some(&kinds),
                &[],
                &JoinCommand::new(1, &[]),
            );
            placements.observe_legs(&amended, |_| None);
            placements.link(BTC, "own-child", &["77".into()]);
            assert!(placements.placed(BTC, "own-child"), "row_first={row_first}");
            placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.2)], |_| None);
            placements.link(BTC, "foreign-child", &["77".into()]);
            assert!(!placements.placed(BTC, "foreign-child"));
        }
    }

    #[test]
    fn an_expired_join_price_cannot_accept_a_later_leg() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl")], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        complete_join(&mut placements, &joinable);
        placements
            .own_joins
            .get_mut(&(BTC.into(), "77".into()))
            .unwrap()
            .1 = Instant::now();
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| None);
        placements.link(BTC, "child", &["77".into()]);
        assert!(!placements.placed(BTC, "child"));
    }

    #[test]
    fn consecutive_ack_first_amends_keep_both_prices_until_observed() {
        let mut placements = OwnPlacements::default();
        let original = priced("77_tp", 44000.0);
        placements.record(BTC, "77");
        placements.observe_legs(std::slice::from_ref(&original), |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        for (index, price) in [45000.0, 46000.0].into_iter().enumerate() {
            placements.settle(
                &[BTC.into()],
                Some(r#""77_tp""#),
                &joinable,
                Some(&amend_leg_kinds(&original, Some(price))),
                &[],
                &JoinCommand::new(index as u32 + 1, &[]),
            );
        }
        for price in [45000.0, 46000.0] {
            placements.observe_legs(&[priced("77_tp", price)], |_| None);
            let child = format!("own-{price}");
            placements.link(BTC, &child, &["77".into()]);
            assert!(placements.placed(BTC, &child));
        }
    }

    #[test]
    fn observing_the_latest_amend_consumes_superseded_price_expectations() {
        let mut placements = OwnPlacements::default();
        let original = priced("77_tp", 44000.0);
        placements.record(BTC, "77");
        placements.observe_legs(std::slice::from_ref(&original), |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        for (index, price) in [45000.0, 46000.0].into_iter().enumerate() {
            placements.settle(
                &[BTC.into()],
                Some(r#""77_tp""#),
                &joinable,
                Some(&amend_leg_kinds(&original, Some(price))),
                &[],
                &JoinCommand::new(index as u32 + 1, &[]),
            );
        }
        placements.observe_legs(&[priced("77_tp", 46000.0)], |_| None);
        placements.link(BTC, "own", &["77".into()]);
        assert!(placements.placed(BTC, "own"));
        placements.observe_legs(&[priced("77_tp", 45000.0)], |_| None);
        placements.link(BTC, "foreign", &["77".into()]);
        assert!(!placements.placed(BTC, "foreign"));
    }

    #[test]
    fn a_row_first_newer_amend_consumes_the_older_ack_first_expectation() {
        let mut placements = OwnPlacements::default();
        let original = priced("77_tp", 44000.0);
        placements.record(BTC, "77");
        placements.observe_legs(std::slice::from_ref(&original), |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        placements.settle(
            &[BTC.into()],
            Some(r#""77_tp""#),
            &joinable,
            Some(&amend_leg_kinds(&original, Some(45000.0))),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.observe_legs(&[priced("77_tp", 46000.0)], |_| Some(u32::MAX));
        placements.settle(
            &[BTC.into()],
            Some(r#""77_tp""#),
            &joinable,
            Some(&amend_leg_kinds(&original, Some(46000.0))),
            &[],
            &JoinCommand::new(2, &[]),
        );
        placements.link(BTC, "own", &["77".into()]);
        assert!(placements.placed(BTC, "own"));
        placements.observe_legs(&[priced("77_tp", 45000.0)], |_| None);
        placements.link(BTC, "foreign", &["77".into()]);
        assert!(!placements.placed(BTC, "foreign"));
    }

    #[test]
    fn repeated_ack_first_prices_preserve_each_own_transition() {
        for first_row_before_last_ack in [false, true] {
            let mut placements = OwnPlacements::default();
            let original = priced("77_tp", 44000.0);
            placements.record(BTC, "77");
            placements.observe_legs(std::slice::from_ref(&original), |_| None);
            let joinable = placements.joinable(&[BTC.into()]);
            for (index, price) in [45000.0, 46000.0, 45000.0].into_iter().enumerate() {
                if first_row_before_last_ack && index == 2 {
                    placements.observe_legs(&[priced("77_tp", 45000.0)], |_| Some(u32::MAX));
                }
                placements.settle(
                    &[BTC.into()],
                    Some(r#""77_tp""#),
                    &joinable,
                    Some(&amend_leg_kinds(&original, Some(price))),
                    &[],
                    &JoinCommand::new(index as u32 + 1, &[]),
                );
            }
            let prices: &[f64] = if first_row_before_last_ack {
                &[46000.0, 45000.0]
            } else {
                &[45000.0, 46000.0, 45000.0]
            };
            for (index, price) in prices.iter().enumerate() {
                placements.observe_legs(&[priced("77_tp", *price)], |_| None);
                let child = format!("own-{index}");
                placements.link(BTC, &child, &["77".into()]);
                assert!(
                    placements.placed(BTC, &child),
                    "first_row_before_last_ack={first_row_before_last_ack}, price={price}"
                );
            }
        }
    }

    #[test]
    fn an_older_row_first_completion_preserves_a_newer_ack_first_join() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl")], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| {
            Some(u32::MAX)
        });
        let newer = sent(&format!("[{}]", FULL_TP.replace("45000", "46000")));
        placements.settle(
            &[BTC.into()],
            Some(r#"["77"]"#),
            &joinable,
            newer.as_ref(),
            &[((BTC.into(), "77".into()), 1)],
            &JoinCommand::new(2, &[1]),
        );
        complete_join(&mut placements, &joinable);
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 46000.0)], |_| None);
        placements.link(BTC, "own", &["77".into()]);
        assert!(placements.placed(BTC, "own"));
    }

    #[test]
    fn overlapping_joins_accept_either_apply_and_ack_order() {
        for first_row in [45000.0, 46000.0] {
            for acknowledgements in [[1, 2], [2, 1]] {
                let mut placements = OwnPlacements::default();
                placements.record(BTC, "77");
                placements.observe_legs(&[leg("77_sl")], |_| None);
                let joinable = placements.joinable(&[BTC.into()]);
                placements.observe_legs(&[leg("77_sl"), priced("77_tp", first_row)], |_| {
                    Some(u32::MAX)
                });
                for (index, id) in acknowledgements.into_iter().enumerate() {
                    let price = if id == 1 { 45000.0 } else { 46000.0 };
                    let kinds = amend_leg_kinds(&priced("77_tp", 44000.0), Some(price));
                    let deferred = if index == 0 {
                        vec![((BTC.into(), "77".into()), 3 - id)]
                    } else {
                        vec![]
                    };
                    placements.settle(
                        &[BTC.into()],
                        Some(r#"["77"]"#),
                        &joinable,
                        Some(&kinds),
                        &deferred,
                        &JoinCommand::new(id, if id == 1 { &[] } else { &[1] }),
                    );
                }
                placements.link(BTC, "first", &["77".into()]);
                assert!(placements.placed(BTC, "first"));
                let second = if first_row == 45000.0 {
                    46000.0
                } else {
                    45000.0
                };
                placements.observe_legs(&[leg("77_sl"), priced("77_tp", second)], |_| None);
                placements.link(BTC, "second", &["77".into()]);
                assert!(
                    placements.placed(BTC, "second"),
                    "first={first_row}, acks={acknowledgements:?}"
                );
                placements.observe_legs(&[leg("77_sl"), priced("77_tp", 47000.0)], |_| None);
                placements.link(BTC, "foreign", &["77".into()]);
                assert!(!placements.placed(BTC, "foreign"));
            }
        }
    }

    #[test]
    fn three_overlapping_repeated_prices_survive_every_ack_order() {
        for acks in [
            [1, 2, 3],
            [1, 3, 2],
            [2, 1, 3],
            [2, 3, 1],
            [3, 1, 2],
            [3, 2, 1],
        ] {
            let mut placements = OwnPlacements::default();
            placements.record(BTC, "77");
            placements.observe_legs(&[leg("77_sl")], |_| None);
            let joinable = placements.joinable(&[BTC.into()]);
            placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| {
                Some(u32::MAX)
            });
            for (index, id) in acks.into_iter().enumerate() {
                let price = if id == 2 { 46000.0 } else { 45000.0 };
                let kinds = amend_leg_kinds(&priced("77_tp", 44000.0), Some(price));
                let deferred = if index < 2 {
                    acks[index + 1..]
                        .iter()
                        .map(|id| ((BTC.into(), "77".into()), *id))
                        .collect()
                } else {
                    vec![]
                };
                let pending: &[u32] = match id {
                    1 => &[],
                    2 => &[1],
                    _ => &[1, 2],
                };
                placements.settle(
                    &[BTC.into()],
                    Some(r#"["77"]"#),
                    &joinable,
                    Some(&kinds),
                    &deferred,
                    &JoinCommand::new(id, pending),
                );
            }
            for (index, price) in [46000.0, 45000.0].into_iter().enumerate() {
                placements.observe_legs(&[leg("77_sl"), priced("77_tp", price)], |_| None);
                let child = format!("own-{index}");
                placements.link(BTC, &child, &["77".into()]);
                assert!(
                    placements.placed(BTC, &child),
                    "acks={acks:?}, price={price}"
                );
            }
        }
    }

    #[test]
    fn a_later_dispatch_cannot_prove_an_earlier_foreign_price() {
        let mut placements = OwnPlacements::default();
        let original = priced("77_tp", 44000.0);
        placements.record(BTC, "77");
        placements.observe_legs(std::slice::from_ref(&original), |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        // Only unrelated command 1 existed when the foreign change arrived.
        placements.observe_legs(&[priced("77_tp", 45000.0)], |_| Some(1));
        placements.settle(
            &[BTC.into()],
            Some(r#""88""#),
            &[],
            None,
            &[((BTC.into(), "77".into()), 1)],
            &JoinCommand::new(1, &[]),
        );
        placements.settle(
            &[BTC.into()],
            Some(r#""77_tp""#),
            &joinable,
            Some(&amend_leg_kinds(&original, Some(45000.0))),
            &[],
            &JoinCommand::new(2, &[1]),
        );
        placements.link(BTC, "foreign", &["77".into()]);
        assert!(!placements.placed(BTC, "foreign"));
    }

    #[test]
    fn repeated_provisional_transitions_require_separate_command_proofs() {
        for acks in [[1, 2], [2, 1]] {
            let mut placements = OwnPlacements::default();
            placements.record(BTC, "77");
            placements.observe_legs(&[priced("77_tp", 44000.0)], |_| None);
            let joinable = placements.joinable(&[BTC.into()]);
            for price in [45000.0, 46000.0, 45000.0] {
                placements.observe_legs(&[priced("77_tp", price)], |_| Some(u32::MAX));
            }
            for (index, id) in acks.into_iter().enumerate() {
                let price = if id == 1 { 45000.0 } else { 46000.0 };
                let deferred = if index == 0 {
                    vec![((BTC.into(), "77".into()), 3 - id)]
                } else {
                    vec![]
                };
                placements.settle(
                    &[BTC.into()],
                    Some(r#""77_tp""#),
                    &joinable,
                    Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(price))),
                    &deferred,
                    &JoinCommand::new(id, if id == 1 { &[] } else { &[1] }),
                );
            }
            placements.link(BTC, "foreign", &["77".into()]);
            assert!(!placements.placed(BTC, "foreign"), "acks={acks:?}");
        }
    }

    #[test]
    fn acknowledgement_between_rows_keeps_proofs_in_observation_order() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[priced("77_tp", 44000.0)], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        placements.observe_legs(&[priced("77_tp", 45000.0)], |_| Some(2));
        let key = [((BTC.into(), "77".into()), 1)];
        placements.settle(
            &[BTC.into()],
            Some(r#""77_tp""#),
            &joinable,
            Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(45000.0))),
            &key,
            &JoinCommand::new(1, &[]),
        );
        for price in [46000.0, 45000.0] {
            placements.observe_legs(&[priced("77_tp", price)], |_| Some(3));
        }
        for (id, price) in [(2, 46000.0), (3, 45000.0)] {
            placements.settle(
                &[BTC.into()],
                Some(r#""77_tp""#),
                &joinable,
                Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(price))),
                if id == 2 { &key } else { &[] },
                &JoinCommand::new(id, if id == 2 { &[1] } else { &[2] }),
            );
        }
        placements.link(BTC, "own", &["77".into()]);
        assert!(placements.placed(BTC, "own"));
    }

    #[test]
    fn an_unchanged_algo_returning_after_absence_stays_owned() {
        for price in [44000.0, 45000.0] {
            let mut placements = OwnPlacements::default();
            placements.record(BTC, "77");
            placements.observe_legs(&[priced("77_tp", 44000.0)], |_| None);
            placements.observe_legs(&[], |_| None);
            assert!(placements.joinable(&[BTC.into()]).is_empty());
            placements.observe_legs(&[priced("77_tp", price)], |_| None);
            placements.link(BTC, "child", &["77".into()]);
            assert_eq!(placements.placed(BTC, "child"), price == 44000.0);
        }
    }

    #[test]
    fn repeated_prices_match_a_valid_full_provisional_sequence() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[priced("77_tp", 44000.0)], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        placements.observe_legs(&[priced("77_tp", 45000.0)], |_| Some(2));
        placements.settle(
            &[BTC.into()],
            Some(r#""77_tp""#),
            &joinable,
            Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(45000.0))),
            &[((BTC.into(), "77".into()), 1)],
            &JoinCommand::new(2, &[1]),
        );
        for price in [46000.0, 45000.0] {
            placements.observe_legs(&[priced("77_tp", price)], |_| Some(3));
        }
        for (id, price) in [(3, 46000.0), (1, 45000.0)] {
            let deferred = if id == 3 {
                vec![((BTC.into(), "77".into()), 1)]
            } else {
                vec![]
            };
            placements.settle(
                &[BTC.into()],
                Some(r#""77_tp""#),
                &joinable,
                Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(price))),
                &deferred,
                &JoinCommand::new(id, if id == 3 { &[1] } else { &[] }),
            );
        }
        placements.link(BTC, "own", &["77".into()]);
        assert!(placements.placed(BTC, "own"));
    }

    #[test]
    fn acknowledged_prefixes_keep_ambiguous_price_proofs_for_later_rows() {
        for first_row_before_acks in [false, true] {
            let mut placements = OwnPlacements::default();
            let original = priced("77_tp", 44000.0);
            placements.record(BTC, "77");
            placements.observe_legs(std::slice::from_ref(&original), |_| None);
            let joinable = placements.joinable(&[BTC.into()]);
            if first_row_before_acks {
                placements.observe_legs(&[priced("77_tp", 45000.0)], |_| Some(2));
            }
            for (id, price) in [(2, 45000.0), (1, 45000.0), (3, 46000.0)] {
                let deferred = if id == 2 {
                    vec![((BTC.into(), "77".into()), 1)]
                } else if id == 1 {
                    vec![((BTC.into(), "77".into()), 3)]
                } else {
                    vec![]
                };
                placements.settle(
                    &[BTC.into()],
                    Some(r#""77_tp""#),
                    &joinable,
                    Some(&amend_leg_kinds(&original, Some(price))),
                    &deferred,
                    &JoinCommand::new(id, if id == 1 { &[] } else { &[1] }),
                );
            }
            let rows: &[f64] = if first_row_before_acks {
                &[46000.0, 45000.0]
            } else {
                &[45000.0, 46000.0, 45000.0]
            };
            for (index, price) in rows.iter().enumerate() {
                placements.observe_legs(&[priced("77_tp", *price)], |_| None);
                let child = format!("own-{index}");
                placements.link(BTC, &child, &["77".into()]);
                assert!(
                    placements.placed(BTC, &child),
                    "early={first_row_before_acks}, price={price}"
                );
            }
            placements.observe_legs(&[priced("77_tp", 46000.0)], |_| None);
            placements.link(BTC, "foreign", &["77".into()]);
            assert!(!placements.placed(BTC, "foreign"), "proof cannot be reused");
        }
    }

    #[test]
    fn deleting_a_leg_invalidates_its_cached_unused_price_proofs() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 44000.0)], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        for id in [1, 2] {
            placements.settle(
                &[BTC.into()],
                Some(r#""77_tp""#),
                &joinable,
                Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(45000.0))),
                &[],
                &JoinCommand::new(id, if id == 1 { &[] } else { &[1] }),
            );
        }
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| None);
        placements.observe_legs(&[leg("77_sl")], |_| None);
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| None);
        placements.link(BTC, "foreign", &["77".into()]);
        assert!(!placements.placed(BTC, "foreign"));
    }

    #[test]
    fn an_expired_unused_leg_does_not_erase_other_valid_price_alternatives() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 44000.0)], |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        placements.settle(
            &[BTC.into()],
            Some(r#""77_sl""#),
            &joinable,
            Some(&amend_leg_kinds(&leg("77_sl"), Some(37000.0))),
            &[],
            &JoinCommand::new(1, &[]),
        );
        for (id, price) in [(3, 45000.0), (4, 46000.0), (2, 45000.0)] {
            placements.settle(
                &[BTC.into()],
                Some(r#""77_tp""#),
                &joinable,
                Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(price))),
                &[],
                &JoinCommand::new(id, if id == 2 { &[] } else { &[2] }),
            );
        }
        let key = (BTC.into(), "77".into());
        let expires = Instant::now() + Duration::from_secs(1);
        placements
            .own_joins
            .get_mut(&key)
            .unwrap()
            .0
            .iter_mut()
            .find(|proof| proof.command.id == 1)
            .unwrap()
            .expiry = expires;
        placements.observe_legs(&[leg("77_sl"), priced("77_tp", 45000.0)], |_| None);
        let later = expires + Duration::from_secs(1);
        for price in [46000.0, 45000.0] {
            assert!(placements.prove_changes(
                &key,
                &[LegChange {
                    leg: LegPrice {
                        name: "tp".into(),
                        price: Some(price),
                        side: Some(safe_cex_engine::model::OrderSide::Sell)
                    },
                    dispatched_through: 4,
                    observed_at: later,
                }],
                &[],
                later
            ));
        }
    }

    #[test]
    fn a_provisional_row_keeps_its_proof_when_settlement_outlives_the_window() {
        for prior_history in [false, true] {
            for observed_in_time in [true, false] {
                let mut placements = OwnPlacements::default();
                placements.record(BTC, "77");
                let original = if prior_history { 43000.0 } else { 44000.0 };
                placements.observe_legs(&[priced("77_tp", original)], |_| None);
                let joinable = placements.joinable(&[BTC.into()]);
                if prior_history {
                    placements.settle(
                        &[BTC.into()],
                        Some(r#""77_tp""#),
                        &joinable,
                        Some(&amend_leg_kinds(&priced("77_tp", original), Some(44000.0))),
                        &[],
                        &JoinCommand::new(1, &[]),
                    );
                    placements.observe_legs(&[priced("77_tp", 44000.0)], |_| None);
                }
                placements.settle(
                    &[BTC.into()],
                    Some(r#""77_tp""#),
                    &joinable,
                    Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(45000.0))),
                    &[],
                    &JoinCommand::new(2, &[]),
                );
                for price in [46000.0, 45000.0] {
                    placements.observe_legs(&[priced("77_tp", price)], |_| Some(3));
                }
                let key = (BTC.into(), "77".into());
                let expires = Instant::now() - Duration::from_secs(1);
                for change in &mut placements.provisional.get_mut(&key).unwrap().0.changes {
                    change.observed_at = if observed_in_time {
                        expires - Duration::from_secs(1)
                    } else {
                        expires + Duration::from_secs(1)
                    };
                }
                placements.own_joins.get_mut(&key).unwrap().0[0].expiry = expires;
                placements.own_joins.get_mut(&key).unwrap().1 = expires;
                for price in &mut placements.provisional.get_mut(&key).unwrap().0.prices {
                    price.expiry = expires;
                }
                if let Some((history, _)) = placements.join_history.get_mut(&key) {
                    for proof in &mut history.prices {
                        proof.expiry = expires;
                    }
                    for change in &mut history.changes {
                        change.observed_at = expires - Duration::from_secs(2);
                    }
                }
                placements.observe_legs(&[priced("77_tp", 45000.0)], |_| Some(3));
                placements.settle(
                    &[BTC.into()],
                    Some(r#""77_tp""#),
                    &joinable,
                    Some(&amend_leg_kinds(&priced("77_tp", 44000.0), Some(46000.0))),
                    &[],
                    &JoinCommand::new(3, &[2]),
                );
                placements.link(BTC, "own", &["77".into()]);
                assert_eq!(
                    placements.placed(BTC, "own"),
                    observed_in_time,
                    "history={prior_history}"
                );
            }
        }
    }

    #[test]
    fn only_a_proven_full_position_leg_can_inherit_its_native_identity() {
        let mut placements = OwnPlacements::default();
        placements.record_completion(
            &[BTC.into()],
            &[(BTC.into(), Some("desk".into()))],
            r#"["77"]"#,
            &[],
            sent(&format!("[{FULL_SL}]")).as_ref(),
        );
        let mut row = leg("77_sl");
        row.client_order_id = Some("desk".into());
        assert!(placements.placed_full_leg(&row));
        row.amount = 1.0;
        assert!(!placements.placed_full_leg(&row));
        row.amount = 0.0;
        row.kind = safe_cex_engine::model::OrderType::Limit;
        assert!(!placements.placed_full_leg(&row));
        row.kind = safe_cex_engine::model::OrderType::StopLoss;
        row.id = "77_foreign".into();
        assert!(!placements.placed_full_leg(&row));
        placements.record(BTC, "88");
        row.id = "88_sl".into();
        assert!(
            !placements.placed_full_leg(&row),
            "no full-position placement proof"
        );
    }

    #[test]
    fn pending_changes_on_both_legs_settle_independently() {
        let mut placements = OwnPlacements::default();
        let original = [leg("77_sl"), priced("77_tp", 44000.0)];
        placements.record(BTC, "77");
        placements.observe_legs(&original, |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        placements.observe_legs(
            &[priced("77_sl", 37000.0), priced("77_tp", 45000.0)],
            |_| Some(u32::MAX),
        );
        placements.settle(
            &[BTC.into()],
            Some(r#""77_sl""#),
            &joinable,
            Some(&amend_leg_kinds(&original[0], Some(37000.0))),
            &[((BTC.into(), "77".into()), 1)],
            &JoinCommand::new(1, &[]),
        );
        placements.link(BTC, "early", &["77".into()]);
        assert!(!placements.placed(BTC, "early"));
        placements.settle(
            &[BTC.into()],
            Some(r#""77_tp""#),
            &joinable,
            Some(&amend_leg_kinds(&original[1], Some(45000.0))),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.link(BTC, "own", &["77".into()]);
        assert!(placements.placed(BTC, "own"));
    }

    #[test]
    fn an_unrelated_completion_waits_for_the_pending_own_amend() {
        let mut placements = OwnPlacements::default();
        let original = priced("77_tp", 44000.0);
        placements.record(BTC, "77");
        placements.observe_legs(std::slice::from_ref(&original), |_| None);
        let joinable = placements.joinable(&[BTC.into()]);
        placements.observe_legs(&[priced("77_tp", 45000.0)], |_| Some(u32::MAX));
        placements.settle(
            &[BTC.into()],
            Some(r#"["88"]"#),
            &joinable,
            None,
            &[((BTC.into(), "77".into()), 1)],
            &JoinCommand::new(1, &[]),
        );
        placements.settle(
            &[BTC.into()],
            Some(r#""77_tp""#),
            &joinable,
            Some(&amend_leg_kinds(&original, Some(45000.0))),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.link(BTC, "child", &["77".into()]);
        assert!(placements.placed(BTC, "child"));
    }

    #[test]
    fn full_leg_batch_groups_do_not_expand_price_combinations() {
        let mut orders = Vec::new();
        for price in 1..=20 {
            for order in [FULL_SL, FULL_TP] {
                let mut order: safe_cex_engine::model::PlaceOrderOpts =
                    serde_json::from_str(order).unwrap();
                order.price = Some(10000.0 + f64::from(price));
                orders.push(order);
            }
        }
        assert_eq!(leg_kinds(&orders).len(), orders.len() + 1);
    }

    /// Review O (ab6be53e): A's own join is provisional (its row came before
    /// its ack) when B deletes that leg and joins its own; A's completion still
    /// names the order, but the lost leg makes it joint.
    #[test]
    fn a_leg_swapped_while_an_own_join_is_provisional_is_joint() {
        let symbols = [BTC.to_owned()];
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl")], |_| None);
        let joinable = placements.joinable(&symbols);
        placements.observe_legs(&[leg("77_sl"), leg("77_tp")], |_| Some(u32::MAX));
        placements.observe_legs(&[leg("77_sl")], |_| Some(u32::MAX));
        placements.observe_legs(&[leg("77_sl"), leg("77_tp")], |_| Some(u32::MAX));
        placements.settle(
            &symbols,
            Some(r#"["77"]"#),
            &joinable,
            sent(&format!("[{FULL_TP}]")).as_ref(),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.link(BTC, "b-child", &["77".into()]);
        assert!(
            !placements.placed(BTC, "b-child"),
            "A claimed B's swapped leg"
        );
    }

    /// Review Q (036dd9a6): A's join only re-priced its own TP (its delete was
    /// in flight), so it expects no new leg; B's TP added within a minute,
    /// after A saw its own deleted, is joint.
    #[test]
    fn a_join_that_only_re_priced_a_leg_expects_none() {
        let symbols = [BTC.to_owned()];
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "77");
        placements.observe_legs(&[leg("77_sl"), leg("77_tp")], |_| None);
        let joinable = placements.joinable(&symbols);
        placements.settle(
            &symbols,
            Some(r#"["77"]"#),
            &joinable,
            sent(&format!("[{FULL_TP}]")).as_ref(),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.observe_legs(&[leg("77_sl")], |_| None);
        placements.observe_legs(&[leg("77_sl"), leg("77_tp")], |_| None);
        placements.link(BTC, "b-child", &["77".into()]);
        assert!(!placements.placed(BTC, "b-child"), "A claimed B's leg");
    }

    /// Review B's and C's first-look variants: B's TP joins A's new full SL
    /// algo before A first sees it, in A's completion turn or a later census,
    /// whether A's command sent only that SL or also a sized TP or a bracket.
    #[test]
    fn a_first_look_at_a_leg_the_placement_never_sent_is_joint() {
        let symbols = [BTC.to_owned()];
        let both = [leg("77_sl"), leg("77_tp")];
        let commands = [
            format!("[{FULL_SL}]"),
            format!("[{FULL_SL},{SIZED_TP}]"),
            format!("[{FULL_SL},{BRACKET}]"),
            // Review E (3a49471a), hedged: the short side's SL and TP merge,
            // the long side's SL `77` stays alone.
            format!("[{FULL_SL},{SHORT_FULL_SL},{SHORT_FULL_TP}]"),
            // Review I (6983697a): a zero attached TP is no leg.
            format!("[{FULL_SL_ZERO_TP}]"),
        ];
        for (command, late) in commands.iter().flat_map(|c| [(c, false), (c, true)]) {
            let mut placements = OwnPlacements::default();
            let joinable = placements.joinable(&symbols);
            let one = [(BTC.into(), None)];
            let kinds = sent(command);
            placements.record_completion(&symbols, &one, r#"["77","78"]"#, &[], kinds.as_ref());
            placements.settle(
                &symbols,
                Some(r#"["77","78"]"#),
                &joinable,
                kinds.as_ref(),
                &[],
                &JoinCommand::new(1, &[]),
            );
            if late {
                placements.observe_legs(&[], |_| None);
            }
            // An own amend recording it again expects nothing more.
            placements.record_completion(&symbols, &one, r#"["77"]"#, &[], None);
            placements.observe_legs(&both, |_| late.then_some(u32::MAX));
            placements.link(BTC, "b-child", &["77".into()]);
            assert!(
                !placements.placed(BTC, "b-child"),
                "A claimed B's leg: {command} late {late}"
            );
        }
        // Review G (bf77e193): A's leg deleted before the late first look,
        // which sees only B's full TP; A's sized TP never fits it.
        let mut placements = OwnPlacements::default();
        let kinds = sent(&format!("[{FULL_SL},{SIZED_TP}]"));
        let one = [(BTC.into(), None)];
        placements.record_completion(&symbols, &one, r#"["77","78"]"#, &[], kinds.as_ref());
        placements.observe_legs(&[leg("77_tp")], |_| None);
        placements.link(BTC, "b-child", &["77".into()]);
        assert!(!placements.placed(BTC, "b-child"), "A claimed B's lone leg");
    }

    /// A first look that carries only what one of its placement's orders could
    /// stays own, even while another own placement on the symbol sends others;
    /// a reduce-only trigger (Review D) may read as either leg.
    #[test]
    fn a_first_look_at_the_legs_a_placement_sent_stays_own() {
        let symbols = [BTC.to_owned()];
        let one = [(BTC.into(), None)];
        let mut placements = OwnPlacements::default();
        let oco = sent(&format!("[{FULL_SL},{FULL_TP}]"));
        placements.record_completion(&symbols, &one, r#"["88"]"#, &[], oco.as_ref());
        let bracket = sent(&format!("[{BRACKET}]"));
        placements.record_completion(&symbols, &one, r#"["66"]"#, &[], bracket.as_ref());
        let sl = sent(&format!("[{FULL_SL}]"));
        placements.record_completion(&symbols, &one, r#"["55"]"#, &[], sl.as_ref());
        // Review J (dc3bc4ab): BloFin sends a full SL with its TP as one order;
        // both its whole-position rows are listed at 0 (TEAL-939).
        let blofin = sent(
            r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":36000,"takeProfit":45000}]"#,
        );
        placements.record_completion(&symbols, &one, r#"["T1"]"#, &[], blofin.as_ref());
        let trigger = sent(&format!("[{TRIGGER}]"));
        placements.record_completion(&symbols, &one, r#"["44"]"#, &[], trigger.as_ref());
        let mut sized = leg("66_sl");
        sized.amount = 1.0;
        let mut sized_tp = leg("66_tp");
        sized_tp.amount = 1.0;
        let blofin_sl = leg("T1__stop_loss");
        let blofin_tp = leg("T1__take_profit");
        let mut trigger_row = leg("44_tp");
        trigger_row.amount = 1.0;
        let rows = [
            leg("88_sl"),
            leg("88_tp"),
            sized,
            sized_tp,
            leg("55_sl"),
            blofin_sl,
            blofin_tp,
            trigger_row,
        ];
        placements.observe_legs(&rows, |_| Some(u32::MAX));
        for algo in ["88", "66", "55", "T1", "44"] {
            let child = format!("child-{algo}");
            placements.link(BTC, &child, &[algo.into()]);
            assert!(placements.placed(BTC, &child), "{algo}");
        }
    }

    /// A leg that appears while this account's own command on the symbol is in
    /// flight is its own only if that command completes naming the algo.
    #[test]
    fn a_leg_added_during_an_own_command_is_settled_by_it() {
        let symbols = [BTC.to_owned()];
        let mut placements = OwnPlacements::default();
        for algo in ["1", "2", "3"] {
            placements.record(BTC, algo);
        }
        placements.observe_legs(&[leg("1_sl"), leg("2_sl"), leg("3_sl")], |_| None);
        let joined = [
            leg("1_sl"),
            leg("1_tp"),
            leg("2_sl"),
            leg("2_tp"),
            leg("3_sl"),
            leg("3_tp"),
        ];
        placements.observe_legs(&joined, |symbol| (symbol == BTC).then_some(u32::MAX));
        placements.link(BTC, "early", &["1".into()]);
        assert!(!placements.placed(BTC, "early"), "unsettled: nobody");
        // Joinable at dispatch: its leg rows were tracked before the command.
        placements.settle(
            &symbols,
            Some(r#"["1"]"#),
            &["1".into()],
            sent(&format!("[{FULL_TP}]")).as_ref(),
            &[],
            &JoinCommand::new(1, &[]),
        );
        placements.settle(&symbols, None, &[], None, &[], &JoinCommand::new(1, &[]));
        placements.link(BTC, "c1", &["1".into()]);
        placements.link(BTC, "c2", &["2".into()]);
        assert!(
            placements.placed(BTC, "c1"),
            "named by its completion: own join"
        );
        assert!(!placements.placed(BTC, "c2"), "not named: joint");
        placements.observe_legs(&joined, |_| None);
        placements.link(BTC, "c1-again", &["1".into()]);
        assert!(placements.placed(BTC, "c1-again"), "no growth since");
    }

    /// Review B (e6e681d490): Coinbase completes a repeated client id with the
    /// existing order's id, which may be another login's, so no caller-id
    /// placement claims there. Generated ids still do. Synthetic.
    #[test]
    fn coinbase_caller_id_placements_never_claim() {
        let mut placements = OwnPlacements::default();
        placements.set_idempotent_client_ids();
        let desk: Vec<Leg> = vec![(BTC.into(), Some("desk".into()))];
        placements.record_completion(&[BTC.into()], &desk, r#"["their-order"]"#, &[], None);
        placements.record_proven_legs(
            &[(BTC.into(), "desk".into())],
            &desk,
            &[placed_leg(0, Some("desk"), &["their-order"])],
            None,
        );
        assert!(!placements.placed(BTC, "their-order"));
        placements.record_completion(
            &[BTC.into()],
            &[(BTC.into(), None)],
            r#"["mine"]"#,
            &[],
            None,
        );
        assert!(placements.placed(BTC, "mine"));
    }

    /// A caller-reused client id, or a portfolio-margin client-keyed id, ages
    /// out: an old `desk` must not claim a much later `desk` placed elsewhere.
    #[test]
    fn an_identity_claims_only_within_its_retention() {
        let start = Instant::now();
        let mut placements = OwnPlacements::default();
        placements.record_at(BTC, "desk", start);
        let fresh = start + RETENTION - Duration::from_secs(1);
        assert!(placements.placed_at(BTC, "desk", fresh));
        let later = start + RETENTION;
        assert!(!placements.placed_at(BTC, "desk", later));
        placements.link_at(BTC, "child-1", &["desk".into()], later);
        assert!(
            !placements.placed_at(BTC, "child-1", later),
            "an expired algo links nothing"
        );
        placements.record_at(BTC, "desk", later);
        assert!(
            placements.placed_at(BTC, "desk", later + RETENTION / 2),
            "recording it again restarts its retention"
        );
    }

    /// A caller's client id that happens to end in a leg suffix is another
    /// order: `desk` must never claim `desk_sl` (AGT-196 review).
    #[test]
    fn a_leg_suffixed_client_id_is_not_claimed_by_its_prefix() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "desk");
        for other in [
            "desk_sl",
            "desk_tp",
            "desk_tsl",
            "desk__stop_loss",
            "desk__take_profit",
        ] {
            assert!(!placements.placed(BTC, other), "{other}");
        }
    }

    #[test]
    fn a_triggered_order_is_ours_when_its_algo_is_by_id_or_client_id() {
        let mut placements = OwnPlacements::default();
        placements.record(BTC, "algo-1");
        placements.record(BTC, "algo-client-2");
        placements.link(BTC, "child-1", &["algo-1".into(), String::new()]);
        placements.link(
            BTC,
            "child-2",
            &["unknown-algo".into(), "algo-client-2".into()],
        );
        placements.link(BTC, "child-3", &["someone-elses-algo".into()]);
        assert!(placements.placed(BTC, "child-1"), "by algoId");
        assert!(placements.placed(BTC, "child-2"), "by algoClOrdId alone");
        assert!(!placements.placed(BTC, "child-3"));
        assert!(
            !placements.placed(BTC, "someone-elses-algo"),
            "never the reverse"
        );
    }

    #[test]
    fn forgets_the_oldest_past_capacity() {
        let start = Instant::now();
        let mut placements = OwnPlacements::default();
        for index in 0..=CAPACITY {
            let at = start + Duration::from_millis(index as u64);
            placements.record_at(BTC, &index.to_string(), at);
        }
        let now = start + Duration::from_secs(60);
        assert!(!placements.placed_at(BTC, "0", now));
        assert!(placements.placed_at(BTC, "1", now));
        assert!(placements.placed_at(BTC, &CAPACITY.to_string(), now));
    }

    #[test]
    fn a_poisoned_ledger_still_answers() {
        let placements = Placements::default();
        let poisoner = placements.clone();
        let _ = std::thread::spawn(move || {
            let _held = poisoner.lock().unwrap();
            panic!("poison the ledger");
        })
        .join();
        assert!(placements.is_poisoned());
        lock(&placements).record(BTC, "after-poison");
        assert!(lock(&placements).placed(BTC, "after-poison"));
    }

    /// Hyperliquid completes an amend with its replacement's object
    /// (`venues/hyperliquid/src/trading.rs`), not an array (AGT-196 review).
    #[test]
    fn result_ids_read_arrays_strings_and_amend_replacements() {
        assert_eq!(result_ids(r#""9""#), vec!["9"]);
        assert_eq!(result_ids(r#"["7","8"]"#), vec!["7", "8"]);
        assert_eq!(
            result_ids(r#"{"orderIds":["7"],"clientOrderId":"0xabc"}"#),
            vec!["7", "0xabc"]
        );
        assert!(result_ids(r#"{"orderIds":[7]}"#).is_empty());
        assert!(result_ids(r#"{"partial":{"orderIds":["7"]}}"#).is_empty());
        assert!(result_ids("[7]").is_empty());
        assert!(result_ids("null").is_empty());
    }

    /// Review A and B (b515532bfa): a caller-chosen client id never claims,
    /// whatever its completion says; only the ack's native id does, for this
    /// command's own leg. An ack without a native id records nothing.
    #[test]
    fn only_an_acked_native_id_claims_a_caller_id_placement() {
        let desk: Vec<Leg> = vec![(BTC.into(), Some("desk".into()))];
        let mut placements = OwnPlacements::default();
        placements.record_completion(&[BTC.into()], &desk, r#"["desk"]"#, &[], None);
        assert!(!placements.placed(BTC, "desk"), "a client-keyed completion");
        placements.record_placement_native_id(&desk, BTC, "other", "n-other", None);
        placements.record_placement_native_id(&desk, "ETHUSDT", "desk", "n-eth", None);
        assert!(!placements.placed(BTC, "n-other") && !placements.placed("ETHUSDT", "n-eth"));
        placements.record_placement_native_id(&desk, BTC, "desk", "n-1", None);
        assert!(placements.placed(BTC, "n-1"));
        assert!(!placements.placed(BTC, "desk"), "still never the client id");
    }
}

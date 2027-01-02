//! Our own stops that became larger than their position (TEAL-1543). KuCoin cancels such a stop whole
//! when it fires and leaves the position open, so a smaller one takes its place, and only then the old
//! one goes. `filledPartsDue` names them and the host sends each; two hosts may do so at the same time.
use super::entry_stops::{LISTED_MS, SETTLE_MS, bounded, fields};
use super::*;
use safe_cex_engine::log::code;
use safe_cex_engine::{Level, Store};

/// Starts the client ID of each sized stop sent from here, and of each entry with a stop of its own.
/// A generated ID has letters and digits only, and no caller may name one for these orders.
pub(super) const MARK: &str = "ts-";
/// Starts the client ID of a stop made smaller here.
pub(super) const FITTED: &str = "ts-fit-";

/// A position that keeps changing puts a smaller stop off no longer than this.
const LONGEST_MS: f64 = 30_000.0;
/// A stop the trader just placed or edited is left alone this long.
const EDITED_MS: f64 = 10_000.0;
const RETRY_MS: f64 = 5_000.0;
const RETRY_DOUBLINGS: u32 = 6;
/// KuCoin takes no request signed over 5 s ago, so a list this much later shows one that arrived.
const LANDED_MS: f64 = 10_000.0;
/// The order list is this much behind at most, and KuCoin's clock this much ahead.
const LEG_BEFORE_MS: f64 = 1_000.0;
const LEG_AFTER_MS: f64 = 5_000.0;

/// A resting stop for a size.
struct Watched {
    id: String,
    ours: bool,
    /// The entry KuCoin made this stop for.
    entry: Option<String>,
    seen: f64,
    /// What the stop could close, in lots, and when that last changed.
    open: f64,
    changed: f64,
    /// Since when the stop has been too large.
    since: Option<f64>,
    tries: u32,
    retry_at: f64,
    /// When a smaller one went out that was not refused. Until a later list, no second one follows.
    sent: Option<f64>,
    /// The trader knows that KuCoin's open stops couldn't be read for it.
    unread_told: bool,
}
/// An entry of ours with a stop of its own that has filled. Times are KuCoin's.
struct Filled {
    client: String,
    symbol: String,
    side: OrderSide,
    amount: f64,
    filled: f64,
    first: f64,
    last: f64,
}
#[derive(Default)]
pub(crate) struct State {
    watched: Vec<Watched>,
    filled: VecDeque<Filled>,
}

fn sized_stop(order: &Order) -> bool {
    order.kind == OrderType::StopLoss
        && order.status == OrderStatus::Open
        && order.reduce_only
        && order.close != Some(true)
        && order.parent_id.is_none()
}
fn lots(store: &Store, order: &Order) -> f64 {
    let native = order.extra.as_ref().and_then(|e| e.remaining_native);
    native.unwrap_or(order.remaining / crate::account::contract_size(store, &order.symbol))
}
fn step(store: &Store, symbol: &str) -> f64 {
    store
        .market(symbol)
        .map_or(1.0, |market| market.precision.amount)
}
pub(super) const UNREADABLE: &str =
    "KuCoin's open stops couldn't be read, so your stop was not changed";
/// Whether KuCoin lists `old` and no stop that our own list does not have yet. Such a stop may be
/// the smaller one from another device; once it is in our list, `smaller` decides again.
pub(super) fn only_known(store: &Store, status: u16, body: &str, old: &str) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Row<'a> {
        id: &'a str,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Listed<'a> {
        total_num: usize,
        #[serde(borrow)]
        items: Vec<Row<'a>>,
    }
    let listed = serde_json::from_str::<Envelope<'_>>(body)
        .ok()
        .filter(|row| (200..300).contains(&status) && row.code == "200000")
        .and_then(|row| serde_json::from_str::<Listed<'_>>(row.data?.get()).ok())
        .filter(|listed| listed.total_num == listed.items.len())
        .ok_or(UNREADABLE)?;
    if !listed.items.iter().any(|row| row.id == old) {
        return Err("KuCoin no longer lists this stop, so no smaller one was placed".into());
    }
    let known = |id: &str| {
        store
            .orders()
            .iter()
            .any(|o| o.id.split("__").next() == Some(id))
    };
    if listed.items.iter().any(|row| !known(row.id)) {
        return Err(
            "Another stop was just placed for this coin, so this one was not changed".into(),
        );
    }
    Ok(())
}
/// What an order on `side` could close, in lots.
fn open_lots(store: &Store, symbol: &str, side: OrderSide) -> f64 {
    let step = step(store, symbol);
    num::adjust(whole_stop::closable(store, &[], symbol, side, step), step)
}
/// Another stop closes all of `open` before this one could fire, or with it.
fn covered(store: &Store, stop: &Order, open: f64) -> bool {
    store.orders().iter().any(|other| {
        other.id != stop.id
            && other.symbol == stop.symbol
            && other.side == stop.side
            && other.kind == OrderType::StopLoss
            && other.status == OrderStatus::Open
            && other.trigger_type == stop.trigger_type
            && (other.close == Some(true) || other.reduce_only && lots(store, other) == open)
            && match stop.side {
                OrderSide::Sell => other.price >= stop.price,
                OrderSide::Buy => other.price <= stop.price,
            }
    })
}
/// The size in lots a stop should have instead of its own, if it is too large.
fn smaller(store: &Store, stop: &Order, watched: &Watched) -> Option<f64> {
    let open = open_lots(store, &stop.symbol, stop.side);
    let entry_rests = watched.entry.as_ref().is_some_and(|client| {
        let mut orders = store.orders().iter();
        orders.any(|order| order.client_order_id.as_ref() == Some(client))
    });
    (open > 0.0 && open < lots(store, stop) && !entry_rests && !covered(store, stop, open))
        .then_some(open)
}

impl State {
    /// Every fill of an order on the account's stream.
    pub(super) fn entry_filled(&mut self, client: &str, order: &Order) {
        if !client.starts_with(MARK) || order.reduce_only {
            return;
        }
        let at = order.last_update;
        if let Some(entry) = self.filled.iter_mut().find(|e| e.client == client) {
            entry.amount = entry.amount.max(order.amount);
            entry.filled = entry.filled.max(order.filled);
            entry.last = entry.last.max(at);
            return;
        }
        let entry = Filled {
            client: client.into(),
            symbol: order.symbol.clone(),
            side: if order.side == OrderSide::Buy {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            },
            amount: order.amount,
            filled: order.filled,
            first: at,
            last: at,
        };
        bounded(&mut self.filled, entry);
    }

    /// The entry a stop without a client ID was made for: KuCoin lists it right after the fill.
    fn entry_of(&self, leg: &Order) -> Option<&str> {
        let same = |size: f64| (size - leg.amount).abs() <= leg.amount * 1e-9;
        let entry = self.filled.iter().find(|entry| {
            entry.symbol == leg.symbol
                && entry.side == leg.side
                && (same(entry.amount) || same(entry.filled))
                && leg.last_update >= entry.first - LEG_BEFORE_MS
                && leg.last_update <= entry.last + LEG_AFTER_MS
        });
        entry.map(|entry| entry.client.as_str())
    }

    /// The smaller stop for `id` is on its way, or was not accepted after all.
    pub(super) fn smaller_sent(&mut self, id: &str, sent: Option<f64>) {
        if let Some(row) = self.watched.iter_mut().find(|row| row.id == id) {
            row.sent = sent;
        }
    }
}

impl Trading {
    /// A complete list of stops, asked for at `asked`, settles every smaller stop sent well before:
    /// one that arrived rests in it and covers the position, any other never will.
    pub(crate) fn stops_listed(&mut self, asked: f64) {
        for row in &mut self.fit_stops.watched {
            if self.protective.editing(&row.id) {
                row.sent = row.sent.map(|at| at.max(asked));
            } else if row.sent.is_some_and(|at| asked >= at + LANDED_MS) {
                row.sent = None;
            }
        }
    }
}

impl Kucoin {
    /// Whether the list of positions is newer than every fill, or than `since` once that is long ago.
    fn fit_known(&self, store: &Store, now: f64, symbol: &str, since: f64) -> bool {
        let moved = self.trading.entry_stops.moved.get(symbol);
        self.positions_asked(store).is_some_and(|asked| {
            now - asked <= LISTED_MS
                && (moved.is_none_or(|at| asked >= at + SETTLE_MS)
                    || now >= since + LONGEST_MS && asked > since)
        })
    }

    /// The stops that need a smaller size now, and when to ask again, as `cover_due` answers it.
    pub(crate) fn oversized_stops(&mut self, store: &Store, now: f64) -> String {
        let loaded = store.loaded();
        if !loaded.orders || loaded.orders_stale {
            return format!(r#"{{"due":[],"next":{}}}"#, now + 1_000.0);
        }
        let state = &mut self.trading.fit_stops;
        let mut watched = std::mem::take(&mut state.watched);
        watched.retain(|row| store.order(&row.id).is_some_and(sized_stop));
        let mut due = vec![];
        let mut next = f64::INFINITY;
        for stop in store.orders().iter().filter(|order| sized_stop(order)) {
            let index = watched.iter().position(|row| row.id == stop.id);
            let index = index.unwrap_or_else(|| {
                watched.push(Watched {
                    id: stop.id.clone(),
                    ours: false,
                    entry: None,
                    seen: now,
                    open: f64::NAN,
                    changed: now,
                    since: None,
                    tries: 0,
                    retry_at: 0.0,
                    sent: None,
                    unread_told: false,
                });
                watched.len() - 1
            });
            let row = &mut watched[index];
            if !row.ours {
                let client = stop.client_order_id.as_deref().unwrap_or("");
                if client.is_empty() {
                    let entry = self.trading.fit_stops.entry_of(stop);
                    row.entry = entry.map(str::to_owned);
                }
                row.ours = client.starts_with(MARK) || row.entry.is_some();
            }
            if !row.ours || row.sent.is_some() {
                continue;
            }
            let open = open_lots(store, &stop.symbol, stop.side);
            if row.open != open {
                row.open = open;
                row.changed = now;
                row.tries = 0;
                row.retry_at = 0.0;
            }
            let since = smaller(store, stop, row).map(|_| row.since.unwrap_or(now));
            row.since = since;
            // A position can shrink without an event of any order.
            let Some(since) = since else {
                next = next.min(now + RETRY_MS);
                continue;
            };
            let at = (row.changed + SETTLE_MS)
                .min(since + LONGEST_MS)
                .max(row.seen + EDITED_MS)
                .max(row.retry_at);
            if at > now {
                next = next.min(at);
            } else if self.trading.protective.editing(&stop.id)
                || !self.fit_known(store, now, &stop.symbol, since)
            {
                next = next.min(now + 1_000.0);
            } else {
                let id = serde_json::to_string(&stop.id).expect("a string");
                due.push(format!(r#"{{"id":{id},"again":{}}}"#, row.tries > 0));
                next = next.min(now + RETRY_MS);
            }
        }
        self.trading.fit_stops.watched = watched;
        let next = match next.is_finite() {
            true => next.to_string(),
            false => "null".into(),
        };
        format!(r#"{{"due":[{}],"next":{next}}}"#, due.join(","))
    }

    /// The size in lots that `id` gets, as the account stands now.
    pub(super) fn fit_size(&self, store: &Store, now: f64, id: &str) -> Result<f64, String> {
        let mut watched = self.trading.fit_stops.watched.iter();
        let row = watched.find(|row| row.id == id && row.ours && row.sent.is_none());
        store
            .order(id)
            .filter(|stop| sized_stop(stop))
            .zip(row)
            .filter(|(stop, row)| {
                let since = row.since.unwrap_or(f64::INFINITY);
                self.fit_known(store, now, &stop.symbol, since)
            })
            .and_then(|(stop, row)| smaller(store, stop, row))
            .ok_or_else(|| "This stop does not need a smaller size now".into())
    }

    /// Whether a smaller stop of `size` lots still fits the position, so that `old` can go. An
    /// unknown position does not. An `old` that no longer rests is only asked about.
    pub(super) fn fit_holds(&self, store: &Store, now: f64, old: &Order, size: f64) -> bool {
        let mut watched = self.trading.fit_stops.watched.iter();
        let row = watched.find(|row| row.id == old.id);
        let since = row.and_then(|row| row.since).unwrap_or(f64::INFINITY);
        !store.order(&old.id).is_some_and(sized_stop)
            || self.fit_known(store, now, &old.symbol, since)
                && open_lots(store, &old.symbol, old.side) <= size
    }

    /// Admits one try for `id`, and puts the next one off.
    pub(super) fn fit_asked(&mut self, store: &Store, now: f64, id: &str) -> Result<(), String> {
        self.fit_size(store, now, id)?;
        if self.trading.protective.editing(id) {
            return Err("This stop is being changed already".into());
        }
        let mut watched = self.trading.fit_stops.watched.iter_mut();
        if let Some(row) = watched.find(|row| row.id == id) {
            row.retry_at = now + RETRY_MS * f64::from(1u32 << row.tries.min(RETRY_DOUBLINGS));
            row.tries += 1;
        }
        Ok(())
    }

    /// Whether KuCoin's open stops could be read for a smaller `old`. The trader is told once if not,
    /// and again only after a list that could be read.
    pub(super) fn stops_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        old: Option<&str>,
        readable: bool,
    ) {
        let mut watched = self.trading.fit_stops.watched.iter_mut();
        let row = watched.find(|row| Some(row.id.as_str()) == old);
        let Some((row, stop)) = row.and_then(|row| Some((row, cx.store.order(old?)?))) else {
            return;
        };
        let told = std::mem::replace(&mut row.unread_told, !readable);
        if readable || told {
            return;
        }
        let symbol = stop.symbol.clone();
        let message = format!(
            "Your {symbol} stop is larger than your position, and KuCoin would cancel it without closing anything. KuCoin's open stops couldn't be read, so it wasn't made smaller yet. This is tried again."
        );
        cx.event(Level::Warn, code::ENTRY_STOP, message, fields(&symbol));
    }
}

/// Tells the trader once that `old` was replaced by a stop of `size` lots.
pub(super) fn made_smaller(cx: &mut Cx<'_, Pending>, old: &Order, size: f64) {
    let symbol = &old.symbol;
    let base = cx.store.market(symbol).map_or("", |m| m.base.as_str());
    let coins = |size: f64| num::format(num::significant15(size));
    let size = coins(size * crate::account::contract_size(cx.store, symbol));
    let message = format!(
        "Your {symbol} stop was larger than your position, and KuCoin would have cancelled it without closing anything. It is now {size} {base} instead of {} {base}.",
        coins(old.remaining)
    );
    cx.event(Level::Warn, code::ENTRY_STOP, message, fields(symbol));
}

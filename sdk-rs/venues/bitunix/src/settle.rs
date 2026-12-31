//! The real trades behind an order's later fills (TEAL-1453). The stream states only a total and an
//! average cut off at the price step, so all but an order's first fill wait for their trades. Each is
//! announced once: at its trades' prices, or without a price when they never come.
use crate::account::ReadCustody;
use crate::history::TRADES;
use crate::sign::Params;
use crate::wire::{data, time_ms};
use crate::{BitunixFutures, Pending};
use safe_cex_engine::backoff::Backoff;
use safe_cex_engine::model::OrderSide;
use safe_cex_engine::num::decimal_subtract;
use safe_cex_engine::{Cx, Fill, Response, TimerId};
use std::collections::{BTreeMap, HashSet};

/// Fills that come together are looked up together.
const FIRST_MS: f64 = 500.0;
const RETRY: Backoff = Backoff::new(2_000.0, 16, 30_000.0);
/// Between look-ups, whatever they are for, and between the pages of one. Bitunix allows ten
/// requests a second.
const SPACING_MS: f64 = 2_000.0;
const PAGE_MS: f64 = 250.0;
/// How long a fill waits for its trades while look-ups are answered, and while they are not:
/// Bitrue's times.
const WAIT_MS: f64 = 30_000.0;
const MAX_WAIT_MS: f64 = 15.0 * 60_000.0;
/// Bitunix's maximum. A shorter page is the last.
const PAGE: usize = 100;
const MAX_PAGES: usize = 10;
const MARGIN_MS: f64 = 1_000.0;

#[derive(Default)]
pub(crate) struct Settling {
    orders: BTreeMap<String, Filling>,
    walk: Option<Walk>,
    /// Look-ups started, so a page of an earlier one is not taken for this one's.
    serial: u64,
    next_at: f64,
    timer: Option<TimerId>,
}
/// An order that filled more than once, and what was announced of it.
struct Filling {
    symbol: String,
    side: OrderSide,
    created: Option<f64>,
    /// How much was announced.
    told: f64,
    /// Which trades that was, but for `blind` of it: the first fill, and what had no price.
    known: HashSet<String>,
    blind: f64,
    /// Some of `blind` are trades that never came. They may come yet.
    lost: bool,
    /// When the latest known trade happened.
    newest: f64,
    /// Every total the stream stated that is not announced yet, and when.
    totals: Vec<(f64, f64)>,
    attempts: u32,
    due: f64,
    /// Looked up by its ID: its age is not known, or too much traded since.
    alone: bool,
}
/// One look-up, read page by page. It answers for every order that was due.
struct Walk {
    orders: Vec<String>,
    params: Params,
    pages: usize,
    trades: Vec<Trade>,
}
struct Trade {
    id: String,
    order: String,
    time: f64,
    quantity: f64,
    price: f64,
}
pub struct Read {
    serial: u64,
    pub(crate) custody: Option<ReadCustody>,
}

fn same(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}
fn add(a: f64, b: f64) -> f64 {
    decimal_subtract(a, -b)
}
/// How many of the trades, from the first, add up to exactly `goal`.
fn reach(trades: &[&Trade], goal: f64) -> Option<usize> {
    let mut sum = 0.0;
    let at = trades.iter().position(|trade| {
        sum = add(sum, trade.quantity);
        same(sum, goal)
    });
    at.map(|at| at + 1)
}

impl Filling {
    /// Its trades that are not known yet, in the order they happened. Neither their IDs nor the
    /// list's order says which came first, and their times are whole seconds. But within one an
    /// order works through the book, so a buy pays more with each trade and a sell gets less.
    fn unknown<'a>(&self, id: &str, trades: &'a [Trade]) -> Vec<&'a Trade> {
        let mut unknown: Vec<_> = (trades.iter())
            .filter(|t| t.order == id && !self.known.contains(&t.id))
            .filter(|t| !t.id.is_empty() && t.quantity > 0.0 && t.price > 0.0)
            .collect();
        unknown.sort_by(|a, b| {
            let price = match self.side {
                OrderSide::Buy => a.price.total_cmp(&b.price),
                OrderSide::Sell => b.price.total_cmp(&a.price),
            };
            (a.time.total_cmp(&b.time))
                .then(price)
                .then_with(|| a.id.cmp(&b.id))
        });
        unknown
    }
    /// The trades that bring what was announced to `total`, and how much of them, from the first, was
    /// announced already without knowing them. None while one may still be missing.
    fn complete<'a>(&self, unknown: &[&'a Trade], total: f64) -> Option<(Vec<&'a Trade>, f64)> {
        let owed = decimal_subtract(total, self.told);
        if let Some(count) = reach(unknown, add(self.blind, owed)) {
            return Some((unknown[..count].to_vec(), self.blind));
        }
        // What never came stays away, and all that is new is there.
        let new = self.lost && unknown.iter().all(|trade| trade.time >= self.newest);
        let count = reach(unknown, owed).filter(|_| new)?;
        Some((unknown[..count].to_vec(), 0.0))
    }
    /// Announces `trades` up to `total`, but for the first `skip` of them. If they are not all of it,
    /// the rest is announced without a price: no other price may stand in for it.
    fn tell(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        trades: &[&Trade],
        mut skip: f64,
        total: f64,
    ) {
        let mut fill = |trade: Option<&Trade>, amount| {
            cx.fill(Fill {
                id: trade.map(|trade| trade.id.clone()),
                order_id: id.to_owned(),
                symbol: self.symbol.clone(),
                side: self.side,
                price: trade.map_or(0.0, |trade| trade.price),
                amount,
            });
        };
        for trade in trades {
            let skipped = skip.min(trade.quantity);
            let amount = decimal_subtract(trade.quantity, skipped);
            let told = add(self.told, amount);
            if told > total && !same(told, total) {
                break;
            }
            skip = decimal_subtract(skip, skipped);
            self.blind = decimal_subtract(self.blind, skipped);
            self.known.insert(trade.id.clone());
            self.newest = self.newest.max(trade.time);
            if amount > 0.0 {
                self.told = told;
                fill(Some(trade), amount);
            }
        }
        let missing = decimal_subtract(total, self.told);
        if missing > 0.0 && !same(total, self.told) {
            fill(None, missing);
            self.blind = add(self.blind, missing);
            self.lost = true;
        }
        self.lost &= self.blind > 0.0;
        self.told = total;
    }
}

impl Settling {
    /// Orders that are gone are forgotten once all their fills are announced.
    pub(crate) fn retain(&mut self, kept: impl Fn(&str) -> bool) {
        (self.orders).retain(|id, order| !order.totals.is_empty() || kept(id));
    }
}

impl BitunixFutures {
    /// The order filled on from `from` to `to`: its trades say at what price.
    pub(crate) fn owe_fill(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        (symbol, side): (&str, OrderSide),
        created: f64,
        (from, to): (f64, f64),
    ) {
        let created = (created > 0.0).then_some(created);
        let order = (self.settling.orders)
            .entry(id.to_owned())
            .or_insert_with(|| Filling {
                symbol: symbol.to_owned(),
                side,
                created,
                told: from,
                known: HashSet::new(),
                blind: from,
                lost: false,
                newest: 0.0,
                totals: Vec::new(),
                attempts: 0,
                due: f64::INFINITY,
                alone: created.is_none(),
            });
        order.totals.push((to, cx.now));
        order.attempts = 0;
        order.due = order.due.min(cx.now + FIRST_MS);
        self.arm_settling(cx);
    }
    fn arm_settling(&mut self, cx: &mut Cx<'_, Pending>) {
        // The look-up that is out goes on by itself.
        if self.settling.walk.is_some() {
            return;
        }
        if let Some(timer) = self.settling.timer.take() {
            cx.clear_timer(timer);
        }
        let ready = (self.settling.next_at).max(self.account.recovery.paused_until());
        let due = self.settling.orders.values().map(|order| order.due);
        self.settling.timer = due
            .min_by(f64::total_cmp)
            .filter(|due| due.is_finite())
            .map(|due| cx.set_timer((due.max(ready) - cx.now).max(0.0)));
    }
    pub(crate) fn settle_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.settling.timer != Some(timer) {
            return false;
        }
        self.settling.timer = None;
        if self.settling.walk.is_some() {
            self.next_page(cx);
        } else {
            self.start_walk(cx);
        }
        true
    }
    fn start_walk(&mut self, cx: &mut Cx<'_, Pending>) {
        let settling = &mut self.settling;
        // A fill just heard of joins the look-up that goes out for an older one.
        let mut due: Vec<_> = (settling.orders.iter())
            .filter(|(_, order)| !order.totals.is_empty())
            .filter(|(_, order)| order.due <= cx.now || order.attempts == 0)
            .collect();
        due.sort_by(|a, b| a.1.due.total_cmp(&b.1.due));
        let Some((_, first)) = due.first().filter(|(_, first)| first.due <= cx.now) else {
            return self.arm_settling(cx);
        };
        if first.alone {
            due.truncate(1);
        } else {
            due.retain(|(_, order)| !order.alone);
        }
        let (id, first) = due[0];
        let mut params = Params::default().num("limit", PAGE as f64);
        if due.len() == 1 {
            params = params.str("orderId", id);
        } else {
            let start = due.iter().filter_map(|(_, order)| order.created);
            let start = start.min_by(f64::total_cmp);
            params = params.opt_num("startTime", start.map(|at| (at - MARGIN_MS).max(0.0)));
        }
        if due.iter().all(|(_, order)| order.symbol == first.symbol) {
            params = params.str("symbol", &first.symbol);
        }
        settling.walk = Some(Walk {
            orders: due.into_iter().map(|(id, _)| id.clone()).collect(),
            params,
            pages: 0,
            trades: Vec::new(),
        });
        settling.serial += 1;
        settling.next_at = cx.now + SPACING_MS;
        self.next_page(cx);
    }
    fn next_page(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(walk) = &self.settling.walk else {
            return;
        };
        let skip = (walk.pages > 0).then_some((walk.pages * PAGE) as f64);
        let params = walk.params.clone().opt_num("skip", skip);
        let pending = Pending::FillTrades(Read {
            serial: self.settling.serial,
            custody: None,
        });
        self.signed_request(cx, TRADES, params, pending);
    }
    pub(crate) fn settle_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Read,
        response: Option<&Response<'_>>,
    ) {
        if read.serial != self.settling.serial {
            return;
        }
        let Some(mut walk) = self.settling.walk.take() else {
            return;
        };
        let rows = response
            .filter(|response| crate::recovery::success(response))
            .and_then(|response| data(response.body).ok())
            .and_then(crate::trading::history_rows);
        let Some((_, rows)) = rows else {
            let pause = response.map_or(0.0, crate::recovery::pause);
            self.account.recovery.pause_for(cx, pause);
            crate::recovery::notice(cx, response);
            for id in &walk.orders {
                self.settle_order(cx, id, &[], MAX_WAIT_MS);
            }
            return self.arm_settling(cx);
        };
        let full = rows.len() >= PAGE;
        for row in rows {
            // New trades push old ones onto the next page, so a row can come twice.
            if walk.trades.iter().any(|trade| trade.id == row.trade_id) {
                continue;
            }
            walk.trades.push(Trade {
                id: row.trade_id.to_string(),
                order: row.order_id.to_string(),
                time: time_ms(&row.ctime),
                quantity: row.qty.0,
                price: row.price.0,
            });
        }
        walk.pages += 1;
        if full && walk.pages < MAX_PAGES {
            self.settling.walk = Some(walk);
            self.settling.timer = Some(cx.set_timer(PAGE_MS));
            return;
        }
        if full {
            // Cut off: the list may lack an order's first trades.
            walk.trades.clear();
        }
        for id in &walk.orders {
            if let Some(order) = self.settling.orders.get_mut(id).filter(|_| full) {
                order.alone = true;
            }
            self.settle_order(cx, id, &walk.trades, WAIT_MS);
        }
        self.arm_settling(cx);
    }
    /// Announces the order's fills once its trades add up to the last total the stream stated. One
    /// that has waited `limit` waits no longer: only what is missing then goes without a price.
    fn settle_order(&mut self, cx: &mut Cx<'_, Pending>, id: &str, trades: &[Trade], limit: f64) {
        let Some(order) = self.settling.orders.get_mut(id) else {
            return;
        };
        let Some(&(last, _)) = order.totals.last() else {
            return;
        };
        let unknown = order.unknown(id, trades);
        if let Some((complete, skip)) = order.complete(&unknown, last) {
            order.tell(cx, id, &complete, skip, last);
            order.totals.clear();
        }
        let expired = (order.totals.iter()).rposition(|(_, heard)| cx.now - heard >= limit);
        if let Some(index) = expired {
            // Older than a known trade: one that was given up on, and has come after all.
            let late = unknown.iter().filter(|trade| trade.time < order.newest);
            let late = late.fold(0.0, |sum, trade| add(sum, trade.quantity));
            let skip = if order.lost {
                order.blind.min(late)
            } else {
                order.blind
            };
            order.tell(cx, id, &unknown, skip, order.totals[index].0);
            order.totals.drain(..=index);
        }
        let Some((_, heard)) = order.totals.first() else {
            order.due = f64::INFINITY;
            return;
        };
        // The oldest fill's last look-up comes when its wait ends, not later.
        let end = Some(heard + WAIT_MS).filter(|end| *end > cx.now);
        let retry = cx.now + RETRY.delay(order.attempts);
        order.due = end.map_or(retry, |end| end.min(retry));
        order.attempts = order.attempts.saturating_add(1);
    }
}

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
use std::collections::BTreeMap;

/// Fills that come together are looked up together.
const FIRST_MS: f64 = 500.0;
const RETRY: Backoff = Backoff::new(2_000.0, 16, 30_000.0);
/// Between look-ups, whatever they are for. Bitunix allows ten requests a second.
const SPACING_MS: f64 = 2_000.0;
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
    owed: BTreeMap<String, Owed>,
    walk: Option<Walk>,
    /// Look-ups started, so a page of an earlier one is not taken for this one's.
    serial: u64,
    next_at: f64,
    timer: Option<TimerId>,
}
/// An order with fills not announced yet.
struct Owed {
    symbol: String,
    side: OrderSide,
    created: Option<f64>,
    /// What was announced of it.
    from: f64,
    /// Every total the stream has stated since, and when.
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
    trades: BTreeMap<String, Trade>,
}
struct Trade {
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
        let due = cx.now + FIRST_MS;
        let created = (created > 0.0).then_some(created);
        let owed = (self.settling.owed)
            .entry(id.to_owned())
            .or_insert_with(|| Owed {
                symbol: symbol.to_owned(),
                side,
                created,
                from,
                totals: Vec::new(),
                attempts: 0,
                due,
                alone: created.is_none(),
            });
        owed.totals.push((to, cx.now));
        owed.attempts = 0;
        owed.due = owed.due.min(due);
        self.arm_settling(cx);
    }
    fn arm_settling(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(timer) = self.settling.timer.take() {
            cx.clear_timer(timer);
        }
        if self.settling.walk.is_some() {
            return;
        }
        let due = self.settling.owed.values().map(|owed| owed.due);
        let ready = (self.settling.next_at).max(self.account.recovery.paused_until());
        self.settling.timer = due
            .min_by(f64::total_cmp)
            .map(|due| cx.set_timer((due.max(ready) - cx.now).max(0.0)));
    }
    pub(crate) fn settle_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.settling.timer != Some(timer) {
            return false;
        }
        self.settling.timer = None;
        self.start_walk(cx);
        true
    }
    fn start_walk(&mut self, cx: &mut Cx<'_, Pending>) {
        let settling = &mut self.settling;
        // A fill just heard of joins the look-up that goes out for an older one.
        let mut due: Vec<_> = (settling.owed.iter())
            .filter(|(_, owed)| owed.due <= cx.now || owed.attempts == 0)
            .collect();
        due.sort_by(|a, b| a.1.due.total_cmp(&b.1.due));
        let Some((_, first)) = due.first().filter(|(_, first)| first.due <= cx.now) else {
            return self.arm_settling(cx);
        };
        if first.alone {
            due.truncate(1);
        } else {
            due.retain(|(_, owed)| !owed.alone);
        }
        let (id, first) = due[0];
        let mut params = Params::default().num("limit", PAGE as f64);
        if due.len() == 1 {
            params = params.str("orderId", id);
        } else {
            let start = due.iter().filter_map(|(_, owed)| owed.created);
            let start = start.min_by(f64::total_cmp);
            params = params.opt_num("startTime", start.map(|at| (at - MARGIN_MS).max(0.0)));
        }
        if due.iter().all(|(_, owed)| owed.symbol == first.symbol) {
            params = params.str("symbol", &first.symbol);
        }
        settling.walk = Some(Walk {
            orders: due.into_iter().map(|(id, _)| id.clone()).collect(),
            params,
            pages: 0,
            trades: BTreeMap::new(),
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
                self.wait_on(cx, id, MAX_WAIT_MS);
            }
            return self.arm_settling(cx);
        };
        let full = rows.len() >= PAGE;
        for row in rows {
            // New trades push old ones onto the next page, so a row can come twice.
            walk.trades.insert(
                row.trade_id.to_string(),
                Trade {
                    order: row.order_id.to_string(),
                    time: time_ms(&row.ctime),
                    quantity: row.qty.0,
                    price: row.price.0,
                },
            );
        }
        walk.pages += 1;
        if full && walk.pages < MAX_PAGES {
            self.settling.walk = Some(walk);
            return self.next_page(cx);
        }
        for id in std::mem::take(&mut walk.orders) {
            // Cut off: the list may lack the order's first trades.
            if !full {
                self.settle_order(cx, &id, &walk.trades);
            } else if let Some(owed) = self.settling.owed.get_mut(&id) {
                owed.alone = true;
            }
            self.wait_on(cx, &id, WAIT_MS);
        }
        self.arm_settling(cx);
    }
    /// Announces the trades up to the last total the stream stated that they add up to.
    fn settle_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        trades: &BTreeMap<String, Trade>,
    ) {
        let Some(owed) = self.settling.owed.get_mut(id) else {
            return;
        };
        let mut trades: Vec<_> = trades.iter().filter(|(_, t)| t.order == id).collect();
        trades.sort_by(|(a, x), (b, y)| {
            let by_id = (a.len(), a).cmp(&(b.len(), b));
            x.time.total_cmp(&y.time).then(by_id)
        });
        if trades
            .iter()
            .any(|(id, t)| id.is_empty() || t.quantity <= 0.0 || t.price <= 0.0)
        {
            return;
        }
        // Each trade with the totals before and after it.
        let mut sum = 0.0;
        let steps: Vec<_> = (trades.into_iter())
            .map(|(id, trade)| {
                let start = sum;
                sum = decimal_subtract(sum, -trade.quantity);
                (id, trade, start, sum)
            })
            .collect();
        let reached = |total: f64| steps.iter().position(|step| same(step.3, total));
        let Some((index, last)) = (owed.totals.iter().enumerate().rev())
            .find_map(|(index, (total, _))| Some((index, reached(*total)?)))
        else {
            return;
        };
        for (trade_id, trade, start, end) in &steps[..=last] {
            let amount = decimal_subtract(*end, start.max(owed.from));
            if amount > 0.0 {
                cx.fill(Fill {
                    id: Some((*trade_id).clone()),
                    order_id: id.to_owned(),
                    symbol: owed.symbol.clone(),
                    side: owed.side,
                    price: trade.price,
                    amount,
                });
            }
        }
        owed.from = owed.totals[index].0;
        owed.totals.drain(..=index);
        owed.attempts = 0;
    }
    /// What is still owed is looked up again later. A fill that has waited `limit` is announced
    /// without a price: no other price may stand in for it.
    fn wait_on(&mut self, cx: &mut Cx<'_, Pending>, id: &str, limit: f64) {
        let Some(owed) = self.settling.owed.get_mut(id) else {
            return;
        };
        let expired = (owed.totals.iter()).rposition(|(_, heard)| cx.now - heard >= limit);
        if let Some(index) = expired {
            let to = owed.totals[index].0;
            let amount = decimal_subtract(to, owed.from);
            if amount > 0.0 {
                cx.fill(Fill {
                    id: None,
                    order_id: id.to_owned(),
                    symbol: owed.symbol.clone(),
                    side: owed.side,
                    price: 0.0,
                    amount,
                });
            }
            owed.from = to;
            owed.totals.drain(..=index);
        }
        let Some((_, heard)) = owed.totals.first() else {
            self.settling.owed.remove(id);
            return;
        };
        // The oldest fill's last look-up comes when its wait ends, not later.
        let last = Some(heard + WAIT_MS).filter(|last| *last > cx.now);
        let retry = cx.now + RETRY.delay(owed.attempts);
        owed.due = last.map_or(retry, |last| last.min(retry));
        owed.attempts = owed.attempts.saturating_add(1);
    }
}

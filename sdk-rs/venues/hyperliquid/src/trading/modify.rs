//! A plain limit amend's one `batchModify` row, read by what HL's answer proves.
//! HL cancels the original first, then places the new order under a new oid.
use super::custody::{
    LEG_MODIFY, MODIFY, MODIFY_PLACEMENT, NOT_MODIFIABLE, POST_ONLY, table_message, without_asset,
};
use super::*;
use safe_cex_engine::classify::{Native, NativeCode, WriteFact};
use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};

/// The new order failed after HL's cancel ran, so nothing rests (live 2026-12-01, TEAL-29).
const PLACEMENT_FAILED: &str = "Error placing new order during modify: ";

/// The market reached the new price while the amend waited; a retry plans cancel-replace.
pub(super) const NOW_EXECUTABLE: &str = "the market reached its new price before it was sent";

/// Its new price may cross, so HL's ALO modify would cancel it and then fail.
pub(super) const POST_ONLY_CROSSES: &str =
    "a post-only order can't move through the market; cancel it and place a new order";

pub(super) const QUOTE_UNAVAILABLE: &str =
    "a fresh opposing quote is unavailable; load the order book and try again";
const QUOTE_MAX_AGE_MS: f64 = 5_000.;
const QUOTE_MAX_FUTURE_SKEW_MS: f64 = 1_000.;

pub(super) struct Quote {
    symbol: String,
    time: f64,
    levels: [Option<crate::wire::Level>; 2],
}

fn post_only_lost_text(symbol: &str) -> String {
    format!(
        "Your {symbol} order was cancelled but not replaced: Hyperliquid treats amended orders as post-only and the new price would have filled immediately. Place it again if you still want it."
    )
}

pub(super) fn unchanged(symbol: &str, detail: &str) -> String {
    safe_cex_engine::error::with_detail(&format!("Your {symbol} order was not changed"), detail)
}

pub(super) fn quote_refusal(symbol: &str, detail: &str, linked: bool) -> VenueError {
    if linked && detail == POST_ONLY_CROSSES {
        safe_cex_engine::protective_amend::refused(Some(protective::LINKED_ENTRY.into()))
    } else {
        not_sent(unchanged(symbol, detail))
    }
}

fn fresh(time: f64, now: f64) -> bool {
    time.is_finite() && time - now <= QUOTE_MAX_FUTURE_SKEW_MS && now - time <= QUOTE_MAX_AGE_MS
}

fn check_quote(
    level: Option<&crate::wire::Level>,
    time: f64,
    now: f64,
    order_side: OrderSide,
    price: f64,
) -> Result<(), &'static str> {
    let level = level
        .filter(|l| l.px.is_finite() && l.px > 0. && l.sz.is_finite() && l.sz > 0.)
        .ok_or(QUOTE_UNAVAILABLE)?;
    if !fresh(time, now) {
        return Err(QUOTE_UNAVAILABLE);
    }
    let crosses = if order_side == OrderSide::Buy {
        price >= level.px
    } else {
        price <= level.px
    };
    if crosses {
        Err(POST_ONLY_CROSSES)
    } else {
        Ok(())
    }
}

/// The order a modify was accepted as, under its new oid.
fn record_with(record: &crate::account::Placement, oid: u64) -> Order {
    let mut order = record.order.clone();
    order.id = oid.to_string();
    order.status = OrderStatus::Open;
    order
}

impl Hyperliquid {
    /// Native modify cancels first even for GTC; compare the exact wire price before release.
    pub(super) fn amend_quote_check(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<(), &'static str> {
        let market = cx.store.market(&opts.symbol).ok_or(QUOTE_UNAVAILABLE)?;
        let price: f64 = price_wire(
            opts.price.unwrap_or(0.),
            market.precision.amount,
            self.spot_market(cx, &opts.symbol),
        )
        .map_err(|_| QUOTE_UNAVAILABLE)?
        .parse()
        .map_err(|_| QUOTE_UNAVAILABLE)?;
        let at = cx.protocol_now();
        self.modify_quote_check(&opts.symbol, opts.side, price, at)
    }

    /// `now` is calibrated venue time; no extra quote-age margin gates a write.
    pub(crate) fn modify_quote_check(
        &self,
        symbol: &str,
        order_side: OrderSide,
        price: f64,
        now: f64,
    ) -> Result<(), &'static str> {
        let side = if order_side == OrderSide::Buy { 1 } else { 0 };
        let acquired = self
            .trading
            .under_way()
            .filter_map(|job| job.amend_quote.as_ref())
            .find(|quote| quote.symbol == symbol);
        let Some(ladder) = self.books.get(symbol) else {
            let quote = acquired.ok_or(QUOTE_UNAVAILABLE)?;
            return check_quote(
                quote.levels[side].as_ref(),
                quote.time,
                now,
                order_side,
                price,
            );
        };
        let (time, level) = if self.spot {
            // A coarser tier cannot freshen the finer tier providing the best quote.
            let finest = ladder.spot_depth.iter().flatten().next();
            let (time, level) = match (finest, acquired) {
                (Some((time, _)), Some(quote)) if quote.time > *time => {
                    (quote.time, quote.levels[side].as_ref())
                }
                (Some((time, depth)), _) => (*time, depth[side].first()),
                (None, Some(quote)) => (quote.time, quote.levels[side].as_ref()),
                _ => return Err(QUOTE_UNAVAILABLE),
            };
            for (newer, levels) in ladder
                .spot_depth
                .iter()
                .flatten()
                .filter(|(other, _)| *other >= time)
            {
                if fresh(*newer, now) {
                    check_quote(levels[side].first(), *newer, now, order_side, price)?;
                }
            }
            (time, level)
        } else {
            let streamed = match &ladder.bbo {
                Some((time, bbo)) if ladder.depth_time.is_none_or(|depth| *time >= depth) => {
                    Some((*time, bbo[side].as_ref()))
                }
                _ => ladder.depth_time.map(|time| {
                    (
                        time,
                        ladder.fast_depth.as_ref().unwrap_or(&ladder.depth)[side].first(),
                    )
                }),
            };
            match (streamed, acquired) {
                (Some((time, _)), Some(quote)) if quote.time > time => {
                    (quote.time, quote.levels[side].as_ref())
                }
                (Some(streamed), _) => streamed,
                (None, Some(quote)) => (quote.time, quote.levels[side].as_ref()),
                _ => return Err(QUOTE_UNAVAILABLE),
            }
        };
        check_quote(level, time, now, order_side, price)
    }

    pub(super) fn read_missing_amend_quote(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
    ) -> bool {
        let Some(job) = self.trading.active.as_ref() else {
            return false;
        };
        let Some(Step::Modify { opts, .. }) = job.steps.front() else {
            return false;
        };
        if job.linked_leg
            || job.amend_quote_read
            || self.amend_quote_check(cx, opts) != Err(QUOTE_UNAVAILABLE)
        {
            return false;
        }
        let symbol = opts.symbol.clone();
        self.trading.active.as_mut().unwrap().amend_quote_read = true;
        self.trading.amend_wait = Some((cx.set_timer(amend.deadline - cx.now), amend));
        self.read_amend_quote(cx, id, amend, &symbol);
        true
    }

    pub(crate) fn amend_quote_answered(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
        symbol: &str,
        raw: Option<&str>,
    ) {
        if !self.amend_read_pending(cx, id, amend) {
            return;
        }
        let quote = raw
            .and_then(|raw| serde_json::from_str::<crate::wire::Depth>(raw).ok())
            .filter(|depth| {
                self.coin(cx, symbol) == Some(depth.coin.as_ref())
                    && !depth.fast
                    && crate::valid_perp_depth(depth)
            })
            .map(|depth| Quote {
                symbol: symbol.to_owned(),
                time: depth.time,
                levels: depth.levels.map(|levels| levels.into_iter().next()),
            });
        self.trading.active.as_mut().unwrap().amend_quote = quote;
        let job = self.trading.active.as_ref().unwrap();
        // A failed read leaves any streamed quote that is still fresh as the evidence.
        let detail = match job.steps.front() {
            Some(Step::Modify { opts, .. }) => self.amend_quote_check(cx, opts).err(),
            _ => Some(QUOTE_UNAVAILABLE),
        };
        if let Some((timer, _)) = self.trading.amend_wait.take() {
            cx.clear_timer(timer);
        }
        if let Some(detail) = detail {
            self.finish_trade(cx, Err(quote_refusal(symbol, detail, job.linked_entry)));
        } else {
            self.release_trade_builder(cx);
        }
    }

    pub(super) fn modify_reply(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        statuses: Vec<Status>,
    ) {
        match statuses.into_iter().next() {
            Some(Status::Resting { resting }) => {
                self.modify_applied(cx, &request, resting.oid, true)
            }
            Some(Status::Filled { filled }) => self.modify_applied(cx, &request, filled.oid, false),
            Some(Status::Error { error }) => match error.strip_prefix(PLACEMENT_FAILED) {
                Some(detail) => self.modify_lost(cx, &request, detail),
                None => self.modify_refused(cx, &request, &error),
            },
            _ => {
                let _ =
                    cx.http_write_unproven(&request.context, "Invalid Hyperliquid modify response");
                self.schedule_orders(cx);
                self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            }
        }
    }

    /// Accepted: the original is cancelled and the new oid rests (or filled) in its place.
    fn modify_applied(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        oid: u64,
        resting: bool,
    ) {
        let Effect::Modify { source, record, .. } = &request.effect else {
            return;
        };
        let id = oid.to_string();
        let moved = id != source.id;
        let created = if moved { vec![id.clone()] } else { Vec::new() };
        if cx
            .http_write_fact(
                &request.context,
                WriteFact::Accepted { order_ids: created },
                None,
            )
            .is_err()
            || cx.validate_http_write_effects(&request.context).is_err()
        {
            self.schedule_orders(cx);
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            return;
        }
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.settle(vec![ElementResult::Applied {
                effect: AppliedEffect::Amend,
                target_order_id: Some(source.id.clone()),
                position_key: None,
            }]);
        }
        let intent = self
            .trading
            .intended_tif
            .remove(&source.id)
            .unwrap_or(source.time_in_force);
        if moved || !resting {
            self.retire_modify_source(cx, source);
        } else {
            self.acknowledge_order_write(cx, &source.symbol);
        }
        let leg = self.moving_leg();
        let mut order = record.order.clone();
        order.id = id.clone();
        if leg {
            order.parent_id = self.account.entry_of_leg.get(&source.id).cloned();
        }
        if let Some(cloid) = &order.client_order_id {
            self.account.records.insert(
                cloid.clone(),
                crate::account::Placement {
                    order: order.clone(),
                    at: cx.now,
                    with_legs: record.with_legs,
                },
            );
        }
        if resting {
            if self.trading.intended_tif.len() >= 500 {
                self.trading
                    .intended_tif
                    .retain(|id, _| cx.store.order(id).is_some());
            }
            if !leg {
                self.trading.intended_tif.insert(id.clone(), intent);
            }
            order.status = OrderStatus::Open;
            // A stream row can precede the ACK; it keeps its own fills and status.
            if cx.store.order(&id).is_some() {
                cx.store.update_order(&id, |live| {
                    live.price = order.price;
                    live.client_order_id = order.client_order_id.clone();
                    live.time_in_force = order.time_in_force;
                    live.parent_id = order.parent_id.clone().or(live.parent_id.take());
                });
            } else if !self.account.suppressed.contains_key(&id) {
                cx.store.upsert_order(order);
            }
        } else {
            if !self.spot_market(cx, &source.symbol) {
                self.schedule_position_refresh(cx, &source.symbol);
            }
            self.schedule_orders(cx);
        }
        if leg {
            self.account.leg_moved(&source.id, &id, record.order.price);
        } else if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.linked_entry)
        {
            self.move_legs(cx, &source.id, resting.then_some(id.as_str()));
        }
        if let Some(job) = self.trading.active.as_mut() {
            if job.linked_entry {
                self.account.native_linked_orders.insert(id.clone());
                if !leg {
                    self.account.native_linked_parents.insert(id.clone());
                }
            }
            job.ids.push(id);
            job.effective = true;
        }
        if self.spot {
            self.refresh_account(cx);
        }
        if moved && self.read_final_fills(cx, &request.context, Some(record_with(record, oid))) {
            return;
        }
        self.pump_trades(cx);
    }

    /// HL's cancel ran and the new order was refused: the cancel-replace gone outcome.
    fn modify_lost(&mut self, cx: &mut Cx<'_, Pending>, request: &Request, detail: &str) {
        let Effect::Modify { source, .. } = &request.effect else {
            return;
        };
        let native = Native {
            code: NativeCode::None,
            message: table_message(detail),
        };
        // HL rests every modified order as ALO, even one sent as GTC (fixture
        // `accepted_new_oid_original_cancelled`), so a price the book reached in flight lands here.
        let crossed = native.message == POST_ONLY;
        let text = match crossed {
            true => post_only_lost_text(&source.symbol),
            false => without_asset(detail).to_owned(),
        };
        // A placement refusal HL documents is a known partial beside the applied cancel,
        // never Unknown, so nothing is fenced behind it (F23). An admitted linked entry's
        // children may have gone with it, so its loss stays Unknown.
        let linked = self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.linked_entry);
        let table = if linked { &MODIFY } else { &MODIFY_PLACEMENT };
        let recorded = cx
            .classify_write(&request.context, table, Some(&native), text.as_str())
            .and_then(|fact| {
                cx.http_write_fact(
                    &request.context,
                    WriteFact::Failed {
                        fact,
                        known_effects: true,
                    },
                    None,
                )
            });
        self.schedule_orders(cx);
        // The recorded cancel is what authorizes retiring the source row.
        if recorded.is_err() || cx.validate_http_write_effects(&request.context).is_err() {
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            return;
        }
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.settle(vec![ElementResult::Applied {
                effect: AppliedEffect::Cancel,
                target_order_id: Some(source.id.clone()),
                position_key: None,
            }]);
            // `finish_trade` notes the lost order and keeps the outcome Unknown, as cancel-replace does.
            job.effective = true;
            // The crossed text already says the order is gone and not replaced.
            // A lost TP or SL is told as that (`replacing_stop`), never as an order.
            job.replacing_order = (!crossed && !job.linked_leg).then(|| source.symbol.clone());
        }
        // HL said it cancelled the original; a lagging read must not bring it back.
        self.retire_modify_source(cx, source);
        self.restore_cancel(cx, &request.effect);
        let error = VenueError::new(text)
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected)
            .venue_message(native.message);
        self.finish_trade(cx, Err(error));
    }

    /// HL cancelled the source: retire its row as a confirmed cancel does, so neither a
    /// late stream frame nor a lagging snapshot can restore it.
    fn retire_modify_source(&mut self, cx: &mut Cx<'_, Pending>, source: &Order) {
        self.acknowledge_order_write(cx, &source.symbol);
        self.account.suppressed.insert(source.id.clone(), cx.now);
        cx.store.remove_orders(&[&source.id]);
        self.account
            .preplacements
            .retain(|p| p.order.symbol != source.symbol || p.order.side != source.side);
        self.account.pending.remove(&source.id);
        self.trading.intended_tif.remove(&source.id);
        // A cut's source is this amend's own replacement, which no longer rests.
        if let Some(job) = self.trading.active.as_mut() {
            job.ids.retain(|id| *id != source.id);
        }
    }

    /// Refused before the cancel, leaving the order as it was, or an unproven refusal.
    fn modify_refused(&mut self, cx: &mut Cx<'_, Pending>, request: &Request, text: &str) {
        let Effect::Modify { source, .. } = &request.effect else {
            return;
        };
        let native = Native {
            code: NativeCode::None,
            message: table_message(text),
        };
        let table = if self.moving_leg() {
            &LEG_MODIFY
        } else {
            &MODIFY
        };
        let fact = match cx.classify_write(&request.context, table, Some(&native), text) {
            Ok(fact) => fact,
            Err(_) => {
                self.schedule_orders(cx);
                self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
                return;
            }
        };
        let refused = matches!(
            fact.error().outcome,
            Some(Outcome::Rejected | Outcome::NotSent)
        );
        // The published refusal is the recorded fact's own text.
        let fact = match refused {
            true => cx.classify_write(
                &request.context,
                table,
                Some(&native),
                unchanged(&source.symbol, text),
            ),
            false => Ok(fact),
        };
        let Ok(mut fact) = fact else {
            self.schedule_orders(cx);
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            return;
        };
        if native.message == NOT_MODIFIABLE {
            fact = fact.order_gone();
        }
        let error = fact.error().clone();
        let recorded = cx.http_write_fact(
            &request.context,
            WriteFact::Failed {
                fact,
                known_effects: false,
            },
            None,
        );
        if recorded.is_err() {
            self.schedule_orders(cx);
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            return;
        }
        self.restore_cancel(cx, &request.effect);
        // HL says the order already ended, but not whether it filled or was cancelled.
        if refused && native.message == NOT_MODIFIABLE {
            self.schedule_orders(cx);
            if !self.spot_market(cx, &source.symbol) {
                self.schedule_position_refresh(cx, &source.symbol);
            }
        }
        let row = if refused {
            ElementResult::NotSent {
                error: Some(Box::new(error.clone())),
            }
        } else {
            self.schedule_orders(cx);
            ElementResult::Unknown {
                error: Box::new(error.clone()),
            }
        };
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.settle(vec![row]);
        }
        self.finish_trade(cx, Err(error));
    }
}

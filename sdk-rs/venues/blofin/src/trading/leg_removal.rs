//! Cancelling one half of a TP/SL order. An amend-tpsl takes it off and the other half keeps
//! resting, which is never cancelled for it (TEAL-1547): after a refusal BloFin's own list says
//! what is left to do, and only a half BloFin dropped after accepting the edit is placed again.
use super::cover::{PAGE, rows};
use super::*;
use crate::wire::{OrderRow, PositionRow};

/// What is read next.
#[derive(Clone, Copy)]
enum Ask {
    /// The order itself among the open ones.
    Order,
    /// How the order ended, once it is no longer open.
    End,
    /// Every open TP/SL order of the instrument.
    Stops,
    Position,
}
/// The half an amend-tpsl takes off, as planned, and what the reads after it have shown.
pub(super) struct RemovedLeg {
    inst_id: String,
    pub(super) tpsl_id: String,
    id: String,
    symbol: String,
    pub(super) kind: OrderType,
    price: f64,
    /// The half that stays.
    kept: Order,
    margin_mode: String,
    ask: Ask,
    /// Why BloFin refused the edit, if it did.
    refused: Option<VenueError>,
}
enum Next {
    /// The same read once more, after a pause.
    Again,
    Ask(Ask),
    /// On with the queued steps, or the end of the command.
    Go,
    Fail(VenueError),
}

fn half(kind: OrderType) -> &'static str {
    if kind == OrderType::TakeProfit {
        "take profit"
    } else {
        "stop"
    }
}

impl RemovedLeg {
    pub(super) fn path(&self) -> String {
        let (inst, id) = (&self.inst_id, &self.tpsl_id);
        match self.ask {
            Ask::Order => format!("{TPSL_PENDING}?instId={inst}&tpslId={id}"),
            Ask::End => format!("{TPSL_HISTORY}?instId={inst}&tpslId={id}"),
            Ask::Stops => format!("{TPSL_PENDING}?instId={inst}&limit={PAGE}"),
            Ask::Position => format!("/api/v1/account/positions?instId={inst}"),
        }
    }
    /// The edit was accepted, but what became of the half that stays is not known.
    fn unconfirmed(&self, why: &str) -> Next {
        let (off, kept) = (half(self.kind), half(self.kept.kind));
        let error = VenueError::new(format!(
            "BloFin accepted removing the {} {off}, but no longer lists its {kept}, and {why}. Nothing was placed again. Check that your position still has its {kept}",
            self.symbol
        ));
        Next::Fail(error.kind(ErrorKind::VenueUnavailable))
    }
    /// How the order ended is unclear, so at most the stop goes back.
    fn only_the_stop(&self) -> Next {
        if self.kept.kind == OrderType::StopLoss {
            return Next::Ask(Ask::Stops);
        }
        self.unconfirmed("how it ended could not be read")
    }
}

impl Blofin {
    /// An amend-tpsl that removes one half of a pair, when that is the whole cancel, and its read.
    pub(super) fn single_leg_amend(
        &self,
        cx: &Cx<'_, Pending>,
        ids: &[String],
        targets: &[Target],
        kept: &Order,
    ) -> Option<(Step, Step)> {
        // An id that already ended asks for nothing more.
        let mut open = ids.iter().filter(|id| {
            !(cx.store.order(id)).is_some_and(|order| {
                matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
            })
        });
        let (Some(id), None, [target]) = (open.next(), open.next(), targets) else {
            return None;
        };
        let order = cx.store.order(id)?;
        let leg = order.kind;
        if target.family != 1 || !matches!(leg, OrderType::StopLoss | OrderType::TakeProfit) {
            return None;
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Amend<'a> {
            inst_id: &'a str,
            tpsl_id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_tp_trigger_price: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_tp_trigger_price_type: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price_type: Option<&'a str>,
        }
        let source = self.account.sources.get(id);
        let [tp_type, sl_type] = source.map_or([None; 2], kept_trigger_types);
        // BloFin: a trigger price of 0 removes that leg.
        let removing_tp = leg == OrderType::TakeProfit;
        let body = Amend {
            inst_id: &target.inst_id,
            tpsl_id: &target.id,
            new_tp_trigger_price: removing_tp.then_some("0"),
            new_tp_trigger_price_type: tp_type.filter(|_| !removing_tp),
            new_sl_trigger_price: (!removing_tp).then_some("0"),
            new_sl_trigger_price_type: sl_type.filter(|_| removing_tp),
        };
        let step = |path, body, effect| Step {
            write_index: None,
            placement: None,
            receipts: Vec::new(),
            orders: Vec::new(),
            path,
            body,
            effect,
            delay: 0.0,
        };
        let amend = step(
            "/api/v1/trade/amend-tpsl",
            serde_json::to_string(&body).ok()?,
            Effect::AmendTpsl,
        );
        let leg = RemovedLeg {
            inst_id: target.inst_id.clone(),
            tpsl_id: target.id.clone(),
            id: id.clone(),
            symbol: order.symbol.clone(),
            kind: leg,
            price: order.price,
            kept: kept.clone(),
            margin_mode: source.map(|s| s.margin_mode.clone()).unwrap_or_default(),
            ask: Ask::Order,
            refused: None,
        };
        let verify = Effect::VerifyTpsl(Box::new(leg));
        Some((amend, step(TPSL_PENDING, String::new(), verify)))
    }

    /// BloFin refused the edit: its list, read once, says what is left to do.
    pub(super) fn removal_refused(job: &mut Job, error: VenueError) {
        if let Some(mut verify) = job.amend_verify.take() {
            if let Effect::VerifyTpsl(leg) = &mut verify.effect {
                leg.refused = Some(error);
            }
            job.steps.push_front(verify);
        }
    }

    /// The answer to one of the reads after the edit; `None` when none came.
    pub(super) fn removal_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut active: Active,
        request: Request,
        response: Option<&Response<'_>>,
    ) {
        let Request {
            slot,
            context,
            mut step,
            ..
        } = request;
        let Effect::VerifyTpsl(leg) = &mut step.effect else {
            return self.drive(cx, active, At::Data(&slot, &context));
        };
        // A call that failed is already finished.
        let current = response.map(|_| (&slot, &context));
        let job = &mut active.job;
        let last = job.amend_reads + 1 >= VERIFY_READS;
        let next = match leg.ask {
            Ask::Order => self.removal_listed(cx, job, leg, response, last),
            Ask::End => self.removal_ended(cx, job, leg, response, last),
            Ask::Stops => self.removal_stops(cx, leg, response, last),
            Ask::Position => self.removal_position(cx, job, leg, response, last),
        };
        match next {
            Next::Go => self.drive(cx, active, At::Data(&slot, &context)),
            Next::Ask(ask) => {
                leg.ask = ask;
                active.job.amend_reads = 0;
                active.job.steps.push_front(step);
                self.drive(cx, active, At::Data(&slot, &context));
            }
            Next::Again => {
                active.job.amend_reads += 1;
                let next = serial(&step);
                active.job.steps.push_front(step);
                let plan = active.plan.clone().expect("live Plan");
                match cx.continue_serial_plan_after(&plan, &slot, &context, VERIFY_PAUSE_MS, next) {
                    Ok(()) => self.trading.active = Some(active),
                    Err(reason) => {
                        let error = VenueError::new(reason.venue_error().message);
                        self.end(cx, active, current, error);
                    }
                }
            }
            Next::Fail(error) => {
                active.job.owed.put_backs.clear();
                active.job.owed.pair_stays = leg.refused.is_some();
                self.reconcile_orders(cx);
                self.end(cx, active, current, error);
            }
        }
    }

    fn removal_listed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        leg: &RemovedLeg,
        response: Option<&Response<'_>>,
        last: bool,
    ) -> Next {
        let read = match response {
            Some(response) => removal_read(response, leg),
            None => Err("the read got no answer".to_owned()),
        };
        let (off, kept) = (half(leg.kind), half(leg.kept.kind));
        match (read, &leg.refused) {
            (Ok((true, true)), refused) => {
                if refused.is_some() {
                    Self::removal_done(job, leg);
                }
                self.apply_removed_leg(cx, leg);
                job.owed.put_backs.clear();
                Next::Go
            }
            (Ok((true, false)), None) => Next::Ask(Ask::End),
            (Ok((true, false)), Some(_)) => {
                Self::removal_done(job, leg);
                self.pair_ended(cx, job, None);
                Next::Go
            }
            // Only the half to remove is left, so the order can go. An accepted edit may still apply.
            (Ok((false, false)), refused) => {
                if refused.is_none() && !last {
                    return Next::Again;
                }
                self.drop_kept(cx, leg);
                job.owed.put_backs.clear();
                job.kept_protection.clear();
                job.replacement_targets.clear();
                let mut fallback = std::mem::take(&mut job.amend_fallback);
                fallback.retain(Step::is_cancel);
                for step in fallback.into_iter().rev() {
                    job.steps.push_front(step);
                }
                Next::Go
            }
            (Ok((false, true)), Some(refused)) => {
                let mut error = refused.clone();
                error.message = format!(
                    "Your {} {off} and {kept} both stay open: {}",
                    leg.symbol, refused.message
                );
                Next::Fail(error)
            }
            (Err(why), Some(refused)) => {
                let mut error = refused.clone();
                error.message = format!(
                    "{}, and your {} {off} and {kept} could not be read ({why}). Nothing else was sent. Check Open Orders",
                    refused.message.trim_end_matches('.'),
                    leg.symbol,
                );
                Next::Fail(error)
            }
            (_, None) if !last => Next::Again,
            (read, None) => {
                let (why, kind) = match read {
                    Ok(_) => ("BloFin still lists it".to_owned(), ErrorKind::Internal),
                    Err(why) => (
                        format!("it could not be read back ({why})"),
                        ErrorKind::VenueUnavailable,
                    ),
                };
                let error = VenueError::new(format!(
                    "BloFin accepted removing the {} {off}, but {why}. Check Open Orders",
                    leg.symbol
                ));
                Next::Fail(error.kind(kind))
            }
        }
    }

    /// The edit was accepted and the order is no longer open: its past row names the halves it
    /// still had when it ended (live, 2027-01-01).
    fn removal_ended(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        leg: &RemovedLeg,
        response: Option<&Response<'_>>,
        last: bool,
    ) -> Next {
        let read = response.and_then(rows::<OrderRow<'_>>).unwrap_or_default();
        let row = read.iter().find(|row| row.tpsl_id == leg.tpsl_id.as_str());
        match row.map(|row| (&*row.state, row)) {
            Some(("effective", _)) => {
                self.pair_ended(cx, job, Some(OrderEnd::Triggered));
                Next::Go
            }
            Some(("canceled" | "partially_canceled", row)) => {
                let tp = (
                    row.tp_trigger_price.0,
                    row.tp_order_price.0,
                    &*row.tp_trigger_price_type,
                );
                let sl = (
                    row.sl_trigger_price.0,
                    row.sl_order_price.0,
                    &*row.sl_trigger_price_type,
                );
                let (off, kept) = match leg.kept.kind {
                    OrderType::TakeProfit => (sl.0, tp),
                    _ => (tp.0, sl),
                };
                self.apply_removed_leg(cx, leg);
                self.drop_kept(cx, leg);
                // Only the removed half missing: the edit applied and the other one went with it.
                if kept.0 > 0.0 && off <= 0.0 {
                    let contract = contract_of(cx, leg);
                    let place = job.amend_fallback.iter_mut().find(|step| step.is_place());
                    if let Some(step) = place
                        && let Err(why) = rewrite(step, contract, |payload| {
                            // A whole-position pair reads back without a size.
                            let size = if row.size.0 > 0.0 { row.size.0 } else { -1.0 };
                            payload.size = num::format(size);
                            payload.protection.set_leg(leg.kept.kind, kept);
                        })
                    {
                        return leg.unconfirmed(&why);
                    }
                    return Next::Ask(Ask::Position);
                }
                // It was taken off on BloFin itself, or the whole order cancelled: never placed again.
                job.owed.put_backs.clear();
                Next::Go
            }
            Some(("order_failed", _)) => leg.only_the_stop(),
            _ if !last => Next::Again,
            _ => leg.only_the_stop(),
        }
    }
    fn removal_stops(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        leg: &RemovedLeg,
        response: Option<&Response<'_>>,
        last: bool,
    ) -> Next {
        let Some(read) = response.and_then(rows::<OrderRow<'_>>) else {
            return match last {
                true => leg.unconfirmed("your open stops could not be read"),
                false => Next::Again,
            };
        };
        // The other margin mode's position has stops of its own.
        let ours = (read.iter()).filter(|row| cover::same_mode(&row.margin_mode, &leg.margin_mode));
        let mut open = ours.flat_map(|row| self.map_orders(cx, row));
        let stop = open.any(|order| {
            order.kind == OrderType::StopLoss
                && order.side == leg.kept.side
                && order.status == OrderStatus::Open
        });
        // A full page may leave one out.
        if stop || read.len() >= PAGE {
            return leg.unconfirmed("how it ended could not be read");
        }
        self.apply_removed_leg(cx, leg);
        self.drop_kept(cx, leg);
        Next::Ask(Ask::Position)
    }
    fn removal_position(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        leg: &RemovedLeg,
        response: Option<&Response<'_>>,
        last: bool,
    ) -> Next {
        let Some(read) = response.and_then(rows::<PositionRow<'_>>) else {
            return match last {
                true => leg.unconfirmed("your position could not be read"),
                false => Next::Again,
            };
        };
        let long = leg.kept.side == OrderSide::Sell;
        let held: f64 = (read.iter())
            .filter(|row| row.inst_id == leg.inst_id.as_str())
            .filter(|row| leg.margin_mode.is_empty() || row.margin_mode == leg.margin_mode.as_str())
            .filter(|row| {
                (self.map_position(cx, row))
                    .is_some_and(|position| (position.side == PositionSide::Long) == long)
            })
            .map(|row| row.positions.0.abs())
            .sum();
        let place = job.amend_fallback.iter().position(Step::is_place);
        let Some(mut step) = place
            .filter(|_| held > 0.0)
            .and_then(|at| job.amend_fallback.remove(at))
        else {
            job.owed.put_backs.clear();
            return Next::Go;
        };
        // Never more than BloFin says the position holds.
        let contract = contract_of(cx, leg);
        let capped = rewrite(&mut step, contract, |payload| {
            if payload.size.parse().is_ok_and(|size: f64| size > held) {
                payload.size = num::format(held);
            }
        });
        if let Err(why) = capped {
            return leg.unconfirmed(&why);
        }
        let kept = &leg.kept;
        job.replacement_targets.clear();
        job.replacing_stop = Some((kept.id.clone(), kept.symbol.clone(), kept.side, kept.kind));
        job.owed.placed_again = Some(format!(
            "BloFin dropped your {} {} together with the {} you cancelled, so it was placed again as a new order.",
            leg.symbol,
            half(kept.kind),
            half(leg.kind)
        ));
        job.steps.push_front(step);
        Next::Go
    }

    /// The half asked for is off, though BloFin refused the edit.
    fn removal_done(job: &mut Job, leg: &RemovedLeg) {
        let applied = ElementResult::Applied {
            effect: AppliedEffect::Amend,
            target_order_id: Some(leg.tpsl_id.clone()),
            position_key: Some(leg.inst_id.clone()),
        };
        job.record_write(0, applied);
    }
    fn apply_removed_leg(&mut self, cx: &mut Cx<'_, Pending>, leg: &RemovedLeg) {
        if cx
            .store
            .order(&leg.id)
            .is_some_and(|row| !crate::account::near(row.price, leg.price))
        {
            return;
        }
        self.drop_half(cx, &leg.tpsl_id, &leg.id, leg.kind);
    }
    /// The half that should have stayed is not on BloFin any more.
    fn drop_kept(&mut self, cx: &mut Cx<'_, Pending>, leg: &RemovedLeg) {
        self.drop_half(cx, &leg.tpsl_id, &leg.kept.id, leg.kept.kind);
    }
    fn drop_half(&mut self, cx: &mut Cx<'_, Pending>, tpsl_id: &str, id: &str, kind: OrderType) {
        cx.store.set_order_status(id, OrderStatus::Canceled);
        self.account.sources.remove(id);
        self.account.source_written.remove(id);
        for source in self.account.sources.values_mut() {
            if source.tpsl_id == tpsl_id {
                source.clear_leg(kind);
            }
        }
        cx.store.invalidate_order_snapshots();
    }
    /// The whole order ended on its own; without `end` the engine reads how.
    fn pair_ended(&mut self, cx: &mut Cx<'_, Pending>, job: &mut Job, end: Option<OrderEnd>) {
        job.owed.put_backs.clear();
        let target = (job.amend_fallback.iter()).find_map(|step| match &step.effect {
            Effect::Cancel(targets) => targets.first().cloned(),
            _ => None,
        });
        let Some(target) = target else { return };
        if end.is_none() {
            job.owed.gone.push(0);
        }
        self.cancel_found_gone(cx, job.command, &target, end);
        for id in &target.store_ids {
            self.remember_terminal(id);
            self.account.sources.remove(id);
        }
        let ids: Vec<&str> = target.store_ids.iter().map(String::as_str).collect();
        cx.store.remove_orders(&ids);
        cx.store.invalidate_order_snapshots();
    }
}

fn contract_of(cx: &Cx<'_, Pending>, leg: &RemovedLeg) -> f64 {
    let market = cx.store.market(&leg.symbol);
    market.and_then(|m| m.contract_size).unwrap_or(1.0)
}

/// Changes the placement in `step`, and the rows it shows until BloFin lists them.
fn rewrite(step: &mut Step, contract: f64, change: impl Fn(&mut Placement)) -> Result<(), String> {
    let Some(write) = &step.placement else {
        return Ok(());
    };
    let mut payloads = write.payloads.clone();
    for (payload, order) in payloads.iter_mut().zip(&mut step.orders) {
        change(payload);
        // -1 is the whole position, which a row shows as 0.
        let size = payload.size.parse::<f64>().unwrap_or_default().max(0.0);
        order.amount = size * contract;
        order.remaining = order.amount;
        let protection = &payload.protection;
        let trigger =
            (protection.sl_trigger_price.as_ref()).or(protection.tp_trigger_price.as_ref());
        if let Some(price) = trigger.and_then(|price| price.parse().ok()) {
            order.price = price;
        }
    }
    let write = Blofin::placement_write(1, &payloads)?;
    step.body.clone_from(&write.body);
    step.placement = Some(write);
    Ok(())
}

/// Whether a tpsl read shows the leg removed, and the other one kept; or why it proves neither.
fn removal_read(response: &Response<'_>, leg: &RemovedLeg) -> Result<(bool, bool), String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        #[serde(borrow, default)]
        tpsl_id: crate::wire::Str<'a>,
        // Null or blank is no leg; malformed text proves nothing, so it fails the read.
        #[serde(default, deserialize_with = "safe_cex_engine::de::number_or_zero")]
        tp_trigger_price: f64,
        #[serde(default, deserialize_with = "safe_cex_engine::de::number_or_zero")]
        sl_trigger_price: f64,
    }
    let misread = || "the read was not understood".to_owned();
    // BloFin answers most errors as HTTP 200 with its code in the body. Without a code the
    // body can be a firewall's or gateway's whole page, which is never shown.
    check(response).map_err(|why| {
        let coded = serde_json::from_str::<crate::wire::Envelope<'_>>(response.body)
            .is_ok_and(|envelope| !matches!(&*envelope.code, "" | "0"));
        if coded {
            why.trim_end_matches('.').to_owned()
        } else if (200..300).contains(&response.status) {
            misread()
        } else {
            format!("the read answered HTTP {}", response.status)
        }
    })?;
    let reply =
        serde_json::from_str::<Data<OneOrMany<Row<'_>>>>(response.body).map_err(|_| misread())?;
    let rows = match &reply.data {
        OneOrMany::One(row) => std::slice::from_ref(row),
        OneOrMany::Many(rows) => rows.as_slice(),
    };
    let holds = |kind: OrderType| {
        rows.iter().any(|row| {
            &*row.tpsl_id == leg.tpsl_id.as_str()
                && if kind == OrderType::TakeProfit {
                    row.tp_trigger_price > 0.0
                } else {
                    row.sl_trigger_price > 0.0
                }
        })
    };
    let kept = if leg.kind == OrderType::TakeProfit {
        OrderType::StopLoss
    } else {
        OrderType::TakeProfit
    };
    Ok((!holds(leg.kind), holds(kept)))
}

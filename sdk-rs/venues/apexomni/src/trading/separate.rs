//! Editing an order keeps the stop for the part that already filled. One order of steps serves
//! every case: look up the separate legs an earlier edit left, place and prove what is missing,
//! remove those at an old price, cancel, cover what filled in the meantime, replace; or, when the
//! order filled whole, remove the separate legs once ApeX's own are proven. README "Editing a
//! partly filled order".
use super::*;

/// Separate legs kept, over all orders.
const KEPT: usize = 64;
/// ApeX's own legs showed within 1.5 s of a whole fill (live 2026-12-30).
const OWN_MS: f64 = 3000.0;
/// A leg sent this recently may still arrive, so not finding it proves nothing.
const ARRIVAL_MS: f64 = 5000.0;

/// A reduce-only stop or take profit for a part of `entry` that filled.
#[derive(Clone)]
pub(super) struct Separate {
    pub(super) entry: String,
    symbol: String,
    base: String,
    pub(super) kind: OrderType,
    trigger: f64,
    reference: Option<StopTriggerType>,
    amount: f64,
    phase: Phase,
    client: String,
}
/// When a separate leg is placed.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Phase {
    BeforeCancel,
    /// After the cancel, for what filled in the meantime.
    Late,
    /// The order filled whole and ApeX's own leg was not seen.
    Whole,
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Known {
    /// Sent, and not proven to rest or to be gone.
    Maybe,
    Resting,
    /// It fired, so its part is closed.
    Fired,
}
pub(super) struct Kept {
    leg: Separate,
    id: Option<String>,
    known: Known,
    sent_at: f64,
}
/// What one edit still has to know about its separate legs.
#[derive(Default)]
pub(super) struct Edit {
    pub(super) entry: String,
    /// The replacement as edited: its legs are the separate ones' prices.
    pub(super) order: Option<PlaceOrderOpts>,
    pub(super) total: f64,
    /// Client ids ApeX's own legs will have, stop first.
    pub(super) own: [Option<String>; 2],
    /// A separate leg was sent by this edit, or stood already.
    pub(super) covered: bool,
    /// What filled during the edit, when that filled the order whole.
    pub(super) rest: f64,
    pub(super) looks: u32,
    pub(super) retried: bool,
    /// When the reads of the present step began.
    pub(super) since: Option<f64>,
    /// ApeX refused the cancel: the order is read once before this is told.
    pub(super) refused: Option<VenueError>,
}

impl Separate {
    fn part(&self) -> String {
        format!("{} {}", num::format(self.amount), self.base)
    }
    pub(super) fn declined_text(&self, reason: &str) -> String {
        let (symbol, what, part) = (&self.symbol, what(self.kind), self.part());
        match self.phase {
            Phase::BeforeCancel => format!(
                "Your {symbol} order was not changed: ApeX declined a separate {what} for the {part} already filled ({reason})"
            ),
            Phase::Late => format!(
                "Your {symbol} order was cancelled and not replaced: {part} filled in the meantime and has no {what}, because ApeX declined it ({reason}). Place a {what} for {part}."
            ),
            Phase::Whole => format!(
                "Your {symbol} order has filled: {part} of it has no {what}, because ApeX declined it ({reason}). Place a {what} for {part}."
            ),
        }
    }
    pub(super) fn unconfirmed_text(&self) -> String {
        let (symbol, what, part) = (&self.symbol, what(self.kind), self.part());
        match self.phase {
            Phase::BeforeCancel => format!(
                "Your {symbol} order was not changed. A separate {what} for the {part} already filled wasn’t confirmed and may still be open. Check your open orders."
            ),
            Phase::Late => format!(
                "Your {symbol} order was cancelled and not replaced: {part} filled in the meantime and its {what} wasn’t confirmed. It may still be open. Check your open orders."
            ),
            Phase::Whole => format!(
                "Your {symbol} order has filled. A separate {what} for {part} wasn’t confirmed and may still be open. Check your open orders."
            ),
        }
    }
    fn left_text(&self) -> String {
        format!(
            "Your {} order has filled. A separate {} at {} for {} is still open. Check whether you still need it.",
            self.symbol,
            what(self.kind),
            num::format(self.trigger),
            self.part()
        )
    }
}

pub(super) fn too_small_text(market: &Market, part: f64) -> String {
    format!(
        "{} {} of your {} order filled while it was being edited. That is too small for its own stop, so it has no stop.",
        num::format(part),
        market.base,
        market.symbol
    )
}

fn legs(order: &PlaceOrderOpts) -> [(OrderType, Option<f64>, Option<StopTriggerType>); 2] {
    [
        (OrderType::StopLoss, order.stop_loss, order.sl_trigger_type),
        (
            OrderType::TakeProfit,
            order.take_profit,
            order.tp_trigger_type,
        ),
    ]
}
pub(super) fn has_legs(order: &PlaceOrderOpts) -> bool {
    order.stop_loss.is_some() || order.take_profit.is_some()
}
fn read(path: &'static str, key: &str, value: &str, accepted: Accepted) -> Step {
    let request = sign::Request::get(path, vec![pair(key, value)]);
    Step::Write(request, accepted, vec![], vec![])
}

impl Trading {
    fn kept_mut(&mut self, client: &str) -> Option<&mut Kept> {
        self.separate.iter_mut().find(|k| k.leg.client == client)
    }
    pub(super) fn forget(&mut self, client: &str) {
        self.separate.retain(|k| k.leg.client != client);
    }
    /// Recorded before it is sent: an answer may be lost.
    pub(super) fn record(&mut self, leg: &Separate, now: f64) {
        if self.kept_mut(&leg.client).is_none() {
            if self.separate.len() >= KEPT {
                self.separate.pop_front();
            }
            self.separate.push_back(Kept {
                leg: leg.clone(),
                id: None,
                known: Known::Maybe,
                sent_at: now,
            });
        }
    }
    pub(super) fn native_id(&self, client: &str) -> Option<String> {
        let mut kept = self.separate.iter();
        kept.find(|k| k.leg.client == client)?.id.clone()
    }
    pub(super) fn accepted(&mut self, client: &str, id: &str) {
        if let Some(kept) = self.kept_mut(client) {
            kept.id = Some(id.to_owned());
        }
    }
    fn resting<'a>(&'a self, entry: &'a str) -> impl Iterator<Item = &'a Kept> {
        self.separate
            .iter()
            .filter(move |k| k.leg.entry == entry && k.known == Known::Resting)
    }
    /// What an edit that changed nothing leaves, stop first: one sentence for each kind.
    pub(super) fn stays_texts(&self, entry: &str) -> Vec<String> {
        [OrderType::StopLoss, OrderType::TakeProfit]
            .into_iter()
            .filter_map(|kind| {
                let mut rests = self.resting(entry).map(|k| &k.leg);
                let leg = rests.find(|leg| leg.kind == kind)?;
                Some(format!(
                    "Your {} order was not changed. A separate {} for the {} already filled was placed and stays.",
                    leg.symbol,
                    what(kind),
                    leg.part()
                ))
            })
            .collect()
    }
    pub(crate) fn is_editing(&self, entry: &str) -> bool {
        self.active
            .as_ref()
            .is_some_and(|job| job.edit.entry == entry)
    }
    /// One sentence for each kind and price that still rests.
    fn left_texts(&self, entry: &str) -> Vec<String> {
        let mut left: Vec<Separate> = Vec::new();
        for Kept { leg, .. } in self.resting(entry) {
            let same = |l: &&mut Separate| l.kind == leg.kind && l.trigger == leg.trigger;
            match left.iter_mut().find(same) {
                Some(sum) => sum.amount = crate::account::subtract(sum.amount, -leg.amount),
                None => left.push(leg.clone()),
            }
        }
        left.iter().map(Separate::left_text).collect()
    }
    /// Told once, when an order fills whole outside an edit: only a command may cancel here.
    pub(crate) fn left_after_fill(&mut self, entry: &str) -> Vec<String> {
        if self.is_editing(entry) {
            return vec![];
        }
        let texts = self.left_texts(entry);
        self.separate.retain(|k| k.leg.entry != entry);
        texts
    }
}

impl ApexOmni {
    /// The steps before the cancel. An error refuses the edit with nothing sent.
    pub(super) fn plan_separate(
        &self,
        cx: &Cx<'_, Pending>,
        parent: &Order,
        order: &PlaceOrderOpts,
    ) -> Result<Vec<Step>, String> {
        let market = cx
            .store
            .market(&parent.symbol)
            .ok_or("ApeX Omni market not found")?;
        let symbol = &parent.symbol;
        let part = format!("{} {}", num::format(parent.filled), market.base);
        if parent.filled < market.limits.amount.min {
            return Err(format!(
                "Your {symbol} order was not changed: the {part} already filled is too small for its own stop."
            ));
        }
        let opens = if parent.side == OrderSide::Buy {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        let mut positions = cx.store.positions().iter();
        let held =
            positions.any(|p| p.symbol == parent.symbol && p.side == opens && p.contracts > 0.0);
        // A position row can arrive after the fill's. ApeX takes a reduce-only stop with no
        // position, so it would not say that the part is gone.
        if !held && !self.account.changed_lately(&parent.id, cx.now) {
            return Err(format!(
                "Your {symbol} order was not changed: no position is showing for the {part} already filled. Check your positions before trying again."
            ));
        }
        for opts in self.separate_opts(market, order, parent.filled) {
            validate(std::slice::from_ref(&opts), cx)?;
        }
        let looks = self.trading.separate.iter();
        let mut steps: Vec<_> = looks
            .filter(|kept| kept.leg.entry == parent.id)
            .map(|kept| Step::Look(kept.leg.client.clone()))
            .collect();
        steps.push(Step::Cover(parent.filled, Phase::BeforeCancel));
        steps.push(Step::DropOld);
        Ok(steps)
    }

    fn separate_opts(
        &self,
        market: &Market,
        order: &PlaceOrderOpts,
        amount: f64,
    ) -> Vec<PlaceOrderOpts> {
        legs(order)
            .into_iter()
            .filter_map(|(kind, trigger, _)| {
                let trigger = num::adjust(trigger?, market.precision.price);
                Some(PlaceOrderOpts {
                    kind,
                    side: order.side.opposite(),
                    amount,
                    price: Some(trigger),
                    trigger_price: Some(trigger),
                    stop_loss: None,
                    take_profit: None,
                    reduce_only: Some(true),
                    time_in_force: Some(TimeInForce::ImmediateOrCancel),
                    close: None,
                    ..order.clone()
                })
            })
            .collect()
    }

    /// Turns the front step into requests until it is one, or none is left.
    pub(super) fn expand(&self, cx: &Cx<'_, Pending>, job: &mut Job) -> Result<(), String> {
        while job
            .steps
            .front()
            .is_some_and(|step| !matches!(step, Step::Write(..)))
        {
            let steps = match job.steps.pop_front() {
                Some(Step::Look(client)) => self.look_step(&client).into_iter().collect(),
                Some(Step::Cover(part, phase)) => {
                    let steps = self.cover_steps(cx, &job.edit, part, phase, None);
                    steps.map_err(|reason| match (&job.edit.order, phase) {
                        (Some(order), Phase::Late) => format!(
                            "Your {} order was cancelled and not replaced: {} filled in the meantime and has no stop or take profit ({reason})",
                            order.symbol,
                            num::format(part)
                        ),
                        _ => reason,
                    })?
                }
                Some(Step::CoverRest(kind)) => {
                    let (rest, phase) = (job.edit.rest, Phase::Whole);
                    self.cover_steps(cx, &job.edit, rest, phase, Some(kind))?
                }
                Some(Step::DropOld) => self.drop_steps(&job.edit, |leg, price| {
                    price.is_some_and(|(trigger, reference)| {
                        trigger != leg.trigger || reference != leg.reference
                    })
                }),
                // A whole fill alone does not prove that ApeX made its own legs.
                Some(Step::Settle) => {
                    let wanted = job.edit.order.as_ref().map(legs).into_iter().flatten();
                    wanted
                        .zip(&job.edit.own)
                        .filter(|((_, trigger, _), _)| trigger.is_some())
                        .map(|((kind, ..), own)| match own {
                            Some(client) => {
                                let path = "/v3/order-by-client-order-id";
                                read(path, "id", client, Accepted::Own(kind))
                            }
                            None => Step::CoverRest(kind),
                        })
                        .collect()
                }
                _ => vec![],
            };
            (job.edit.looks, job.edit.retried, job.edit.since) = (0, false, None);
            steps
                .into_iter()
                .rev()
                .for_each(|s| job.steps.push_front(s));
        }
        Ok(())
    }

    fn look_step(&self, client: &str) -> Option<Step> {
        let mut all = self.trading.separate.iter();
        let kept = all.find(|kept| kept.leg.client == client)?;
        let accepted = Accepted::Look(client.to_owned());
        Some(match &kept.id {
            Some(id) => read("/v3/order", "id", id, accepted),
            None => read("/v3/order-by-client-order-id", "id", client, accepted),
        })
    }

    /// `drops` judges a resting leg against its kind's edited price.
    fn drop_steps(
        &self,
        edit: &Edit,
        drops: impl Fn(&Separate, Option<(f64, Option<StopTriggerType>)>) -> bool,
    ) -> Vec<Step> {
        let Some(order) = &edit.order else {
            return vec![];
        };
        let rests = self.trading.resting(&edit.entry);
        rests
            .filter(|kept| {
                let price = legs(order)
                    .into_iter()
                    .find(|(kind, ..)| *kind == kept.leg.kind)
                    .and_then(|(_, trigger, reference)| Some((trigger?, reference)));
                drops(&kept.leg, price)
            })
            .filter_map(|kept| {
                let request =
                    sign::Request::form("/v3/delete-order", vec![pair("id", kept.id.clone()?)]);
                let accepted = Accepted::Drop(kept.leg.client.clone());
                Some(Step::Write(request, accepted, vec![], vec![]))
            })
            .collect()
    }

    /// Reduce-only legs for `part`, at the price and trigger source the edited order's have,
    /// less what stands already. The stop comes first.
    fn cover_steps(
        &self,
        cx: &Cx<'_, Pending>,
        edit: &Edit,
        part: f64,
        phase: Phase,
        only: Option<OrderType>,
    ) -> Result<Vec<Step>, String> {
        let Some(order) = &edit.order else {
            return Ok(vec![]);
        };
        let market = cx
            .store
            .market(&order.symbol)
            .ok_or("ApeX Omni market not found")?;
        let mut issued = cx
            .store
            .orders()
            .iter()
            .filter_map(|o| o.client_order_id.clone())
            .collect();
        let mut steps = Vec::new();
        for mut opts in self.separate_opts(market, order, part) {
            if only.is_some_and(|kind| kind != opts.kind) {
                continue;
            }
            if phase == Phase::Whole && part > 0.0 && part < market.limits.amount.min {
                return Err(too_small_text(market, part));
            }
            let trigger = opts.price.unwrap_or_default();
            let reference = legs(order)
                .into_iter()
                .find(|(kind, ..)| *kind == opts.kind)
                .and_then(|(_, _, reference)| reference);
            let stands = self.trading.separate.iter().filter(|kept| {
                phase == Phase::BeforeCancel
                    && kept.leg.entry == edit.entry
                    && kept.leg.kind == opts.kind
                    && kept.leg.trigger == trigger
                    && kept.leg.reference == reference
            });
            let standing = stands.fold(0.0, |sum, kept| sum + kept.leg.amount);
            opts.amount = num::adjust(
                crate::account::subtract(part, standing),
                market.precision.amount,
            );
            if opts.amount <= 0.0 {
                continue;
            }
            validate(std::slice::from_ref(&opts), cx)?;
            // The market type, as the legs ApeX makes of a whole fill: it fills through a gap.
            let writes = self.prepare_order(cx, &opts, &mut issued, true)?;
            for (step, amount) in writes.into_iter().zip(lots(&opts, market)?) {
                let Step::Write(request, _, receipts, contracts) = step else {
                    unreachable!("a placement is one write");
                };
                let leg = Separate {
                    entry: edit.entry.clone(),
                    symbol: order.symbol.clone(),
                    base: market.base.clone(),
                    kind: opts.kind,
                    trigger,
                    reference,
                    amount,
                    phase,
                    client: receipts[0].identity.clone(),
                };
                let accepted = Accepted::Cover(Box::new(leg));
                steps.push(Step::Write(request, accepted, receipts, contracts));
            }
        }
        Ok(steps)
    }

    /// A read about a separate leg, sent at once or after a pause.
    fn read_next(&mut self, cx: &mut Cx<'_, Pending>, delivery: &Request, step: Step, now: bool) {
        if let Some(job) = self.trading.active.as_mut() {
            job.steps.push_front(step);
        }
        self.trading.waiting = false;
        let (plan, slot, context) = (&delivery.plan, &delivery.slot, &delivery.context);
        let next = if now {
            cx.continue_serial_plan(plan, slot, context, read_call())
                .map(drop)
        } else {
            cx.continue_serial_plan_after(plan, slot, context, CONFIRM_MS, read_call())
        };
        match next {
            Ok(()) if now => self.drive_trading(cx),
            Ok(()) => {}
            Err(error) => {
                let _ = cx.fail_plan(plan, error.venue_error());
            }
        }
    }

    /// The same read again, or `None` once its tries are used up.
    fn again(&mut self, now: f64, delivery: &Request, failed: bool) -> Option<Step> {
        let edit = &mut self.trading.active.as_mut()?.edit;
        let since = *edit.since.get_or_insert(now);
        let own = matches!(delivery.accepted, Accepted::Own(_)) && now - since >= OWN_MS;
        if own
            || failed && std::mem::replace(&mut edit.retried, true)
            || edit.looks >= CONFIRM_POLLS
        {
            return None;
        }
        edit.looks += u32::from(!failed);
        Some(Step::Write(
            delivery.unsigned.clone(),
            delivery.accepted.clone(),
            vec![],
            vec![],
        ))
    }

    pub(super) fn cover_accepted(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        leg: Separate,
        id: &str,
    ) {
        self.trading.accepted(&leg.client, id);
        let read = read("/v3/order", "id", id, Accepted::ConfirmCover(Box::new(leg)));
        self.read_next(cx, delivery, read, true);
    }

    pub(super) fn drop_accepted(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        client: &str,
    ) {
        let id = self.trading.native_id(client).unwrap_or_default();
        let read = read("/v3/order", "id", &id, Accepted::ConfirmDrop(client.into()));
        self.read_next(cx, delivery, read, true);
    }

    /// The answer to a read about a leg; `None` when it could not be read.
    pub(super) fn separate_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: Request,
        response: Option<Response<'_>>,
    ) {
        let body = response
            .as_ref()
            .filter(|response| (200..300).contains(&response.status))
            .map(|response| response.body);
        let data = response.is_some();
        if let Accepted::LookAll(client) = &delivery.accepted {
            let client = client.clone();
            return self.look_all_response(cx, delivery, &client, body, data);
        }
        let row = body
            .and_then(|body| serde_json::from_str::<OrderEnvelope<'_>>(body).ok())
            .and_then(|envelope| envelope.data);
        let status = row.as_ref().map(|row| row.status.as_ref());
        let state = match status {
            // ApeX answers an unknown id with an empty row.
            Some(_) if row.as_ref().is_some_and(|row| row.id.is_empty()) => Some("absent"),
            Some("UNTRIGGERED" | "OPEN") => Some("rests"),
            Some("FILLED") => Some("fired"),
            Some("CANCELED" | "EXPIRED") => Some("ended"),
            _ => None,
        };
        let id = row.as_ref().map(|row| row.id.clone()).unwrap_or_default();
        match (delivery.accepted.clone(), state) {
            (Accepted::ConfirmCover(leg), Some("rests" | "fired")) => {
                self.know(&leg.client, &id, state == Some("fired"));
                self.continue_amend(cx, &delivery);
            }
            (Accepted::ConfirmCover(leg), Some("ended")) => {
                self.trading.forget(&leg.client);
                let reason = row.map(|row| row.cancel_reason.into_owned());
                let reason = reason
                    .filter(|r| !r.is_empty() && r != "UNKNOWN_ORDER_CANCEL_REASON")
                    .unwrap_or_else(|| "no reason given".into());
                let error = VenueError::new(reason)
                    .kind(ErrorKind::Rejected)
                    .outcome(Outcome::Rejected);
                self.trading.waiting = false;
                let _ = cx.finish_plan_call(&delivery.plan, &delivery.slot, &delivery.context);
                let _ = self.cover_failed(cx, &delivery, &leg, error, false);
            }
            (Accepted::Look(client), Some("rests" | "fired")) => {
                self.know(&client, &id, state == Some("fired"));
                self.continue_amend(cx, &delivery);
            }
            (Accepted::Look(client), Some("ended")) => {
                self.trading.forget(&client);
                self.continue_amend(cx, &delivery);
            }
            (Accepted::Look(client), Some("absent")) => {
                let sent = self.trading.kept_mut(&client).map(|kept| kept.sent_at);
                if sent.is_some_and(|at| cx.now - at < ARRIVAL_MS) {
                    return self.separate_unproven(cx, &delivery, true);
                }
                let accepted = Accepted::LookAll(client);
                let request = sign::Request::get("/v3/open-orders", vec![]);
                let step = Step::Write(request, accepted, vec![], vec![]);
                self.read_next(cx, &delivery, step, true);
            }
            (Accepted::Own(kind), Some("rests" | "fired")) => {
                let job = self.trading.active.as_ref().expect("an active amend");
                let whole = row.is_some_and(|row| row.size == Some(job.edit.total));
                let steps = if whole {
                    self.drop_steps(&job.edit, |leg, _| leg.kind == kind)
                } else {
                    vec![Step::CoverRest(kind)]
                };
                let job = self.trading.active.as_mut().expect("an active amend");
                steps
                    .into_iter()
                    .rev()
                    .for_each(|s| job.steps.push_front(s));
                self.continue_amend(cx, &delivery);
            }
            (Accepted::ConfirmDrop(client), Some("ended" | "fired")) => {
                self.trading.forget(&client);
                self.continue_amend(cx, &delivery);
            }
            (_, _) => match self.again(cx.now, &delivery, row.is_none()) {
                Some(step) => self.read_next(cx, &delivery, step, false),
                None => self.separate_unproven(cx, &delivery, data),
            },
        }
    }

    fn know(&mut self, client: &str, id: &str, fired: bool) {
        if let Some(kept) = self.trading.kept_mut(client) {
            kept.id = Some(id.to_owned());
            kept.known = if fired { Known::Fired } else { Known::Resting };
        }
    }

    /// The whole list, every row read: a leg it does not name was never placed.
    fn look_all_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: Request,
        client: &str,
        body: Option<&str>,
        data: bool,
    ) {
        #[derive(Deserialize)]
        struct Listed<'a> {
            #[serde(borrow)]
            data: Vec<crate::private_wire::OrderRow<'a>>,
        }
        let list = body
            .and_then(|body| serde_json::from_str::<Listed<'_>>(body).ok())
            .filter(|list| list.data.iter().all(|row| !row.id.is_empty()));
        let Some(list) = list else {
            return match self.again(cx.now, &delivery, true) {
                Some(step) => self.read_next(cx, &delivery, step, false),
                None => self.separate_unproven(cx, &delivery, data),
            };
        };
        let named = |row: &&crate::private_wire::OrderRow<'_>| {
            row.client_order_id == client || row.client_id == client
        };
        match list.data.iter().find(named) {
            Some(row) => self.know(client, &row.id, false),
            None => self.trading.forget(client),
        }
        self.continue_amend(cx, &delivery);
    }

    /// A read that never answered. Before the cancel nothing more is sent. After a whole fill
    /// the legs stay and the user is told.
    fn separate_unproven(&mut self, cx: &mut Cx<'_, Pending>, delivery: &Request, data: bool) {
        let client = match &delivery.accepted {
            Accepted::ConfirmCover(leg) => leg.client.clone(),
            Accepted::Look(client) | Accepted::LookAll(client) | Accepted::ConfirmDrop(client) => {
                client.clone()
            }
            _ => String::new(),
        };
        let settling = self.trading.amendment.is_none();
        let placing = matches!(&delivery.accepted, Accepted::ConfirmCover(_));
        if settling && !placing && data {
            if let Accepted::Own(kind) = delivery.accepted
                && let Some(job) = self.trading.active.as_mut()
            {
                job.steps.push_front(Step::CoverRest(kind));
            }
            return self.continue_amend(cx, delivery);
        }
        self.trading.waiting = false;
        let job = self.trading.active.as_ref().expect("an active amend");
        let entry = job.replaces.as_ref();
        let symbol = entry.map_or(String::new(), |(symbol, ..)| symbol.clone());
        let text = match self.trading.kept_mut(&client) {
            Some(kept) => kept.leg.unconfirmed_text(),
            None => format!(
                "Your {symbol} order has filled, but its stop and take profit weren’t confirmed. Check your open orders."
            ),
        };
        let mut error = unknown(text);
        error.presents = true;
        let sent = matches!(
            delivery.accepted,
            Accepted::ConfirmCover(_) | Accepted::ConfirmDrop(_)
        );
        if sent {
            let _ = cx.inherit_plan_uncertainty(&delivery.plan);
        }
        if data {
            let _ = cx.finish_plan_call(&delivery.plan, &delivery.slot, &delivery.context);
        }
        self.trading.amendment = None;
        if sent {
            self.emit_native_unknown(cx, delivery, &error, true);
        }
        let _ = cx.fail_plan(&delivery.plan, error);
    }

    /// The order filled whole during its edit: what still stands beside ApeX's own legs.
    pub(super) fn tell_left(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(job) = self.trading.active.as_ref() else {
            return;
        };
        let (texts, entry) = (
            self.trading.left_texts(&job.edit.entry),
            job.edit.entry.clone(),
        );
        if !job.ids.is_empty() || texts.is_empty() || !job.filled_whole {
            return;
        }
        for text in texts {
            cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
        }
        self.trading.separate.retain(|k| k.leg.entry != entry);
    }

    /// A separate leg's placement failed: nothing is sent after it.
    pub(super) fn cover_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        leg: &Separate,
        error: impl Into<VenueError>,
        unknown: bool,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        let mut error = error.into();
        error.message = if unknown {
            leg.unconfirmed_text()
        } else {
            self.trading.forget(&leg.client);
            leg.declined_text(&error.message)
        };
        if leg.phase == Phase::BeforeCancel {
            for stays in self.trading.stays_texts(&leg.entry) {
                cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, stays);
            }
        }
        error.presents = true;
        if leg.phase != Phase::BeforeCancel && !unknown && leg.kind == OrderType::StopLoss {
            error.protection = Some(safe_cex_engine::error::Protection::Unprotected);
        }
        if unknown {
            self.emit_native_unknown(cx, delivery, &error, false);
        }
        cx.fail_plan(&delivery.plan, error)
    }
}

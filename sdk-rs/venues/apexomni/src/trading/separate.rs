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
    pub(super) amount: f64,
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
    /// All that is known to have filled, and what the last positions read shows for its side.
    pub(super) filled: f64,
    pub(super) held: Option<f64>,
    /// The resting legs were looked up again, since the position was smaller than they told.
    pub(super) rechecked: bool,
    /// What of the last positions read is still held: less the legs that fired after it. With what
    /// had filled then.
    pub(super) left: Option<(f64, f64)>,
    /// The kinds ApeX's own leg was seen for, so it covers the whole order.
    pub(super) proven: Vec<OrderType>,
    /// The cancel was sent: from now on the edit ends with everything covered or named.
    pub(super) cancelling: bool,
    /// What the edit's own error already names as uncovered, or as unconfirmed: stop, take profit.
    pub(super) named: [f64; 2],
    /// What is uncovered was judged, at the edit's end.
    pub(super) judged: bool,
    /// ApeX's own legs that still have the price or trigger source from before the edit.
    pub(super) differs: Vec<(OrderType, f64)>,
    pub(super) looks: u32,
    pub(super) retried: bool,
    /// When the reads of the present step began.
    pub(super) since: Option<f64>,
    /// ApeX refused the cancel: the order is read once before this is told.
    pub(super) refused: Option<VenueError>,
}

/// An order whose separate leg is being removed: an orders read asked for later than `mark`
/// settles it when the removal's own answer never came.
pub(super) struct Removing {
    entry: String,
    whole: bool,
    mark: u64,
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
            "Your {} order has filled. A separate {} at {} for {} is still open. You can cancel it if you don’t need it.",
            self.symbol,
            what(self.kind),
            num::format(self.trigger),
            self.part()
        )
    }
    fn never_confirmed_text(&self) -> String {
        format!(
            "A separate {} for {} of your {} order was never confirmed and may still be open. Check your open orders.",
            what(self.kind),
            self.part(),
            self.symbol
        )
    }
    pub(super) fn removal_text(&self, whole: bool) -> String {
        let ended = if whole {
            "has filled"
        } else {
            "was not changed"
        };
        format!(
            "Your {} order {ended}. Removing the separate {} at {} for {} wasn’t confirmed, so it may still be open. Check your open orders.",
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

/// Nothing could be sent for what filled after the cancel.
fn unplaced_text(edit: &Edit, part: f64, reason: &str) -> String {
    let symbol = edit.order.as_ref().map_or("", |order| &order.symbol);
    format!(
        "Your {symbol} order was cancelled and not replaced: {} filled in the meantime and has no stop or take profit ({reason})",
        num::format(part)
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
/// What no stop covers of the part an order filled and has not closed again. The position bounds
/// it, so what else the trader holds without a stop is not told at every edit.
fn uncovered(held: f64, open: f64, resting: f64) -> f64 {
    crate::account::subtract(held.min(open), resting).max(0.0)
}

pub(super) fn slot(kind: OrderType) -> usize {
    usize::from(kind == OrderType::TakeProfit)
}
/// The trigger source ApeX is sent, and answers with, for a leg.
fn source(kind: OrderType, reference: Option<StopTriggerType>) -> &'static str {
    match (kind, reference) {
        (OrderType::StopLoss, Some(StopTriggerType::LastPrice)) => "MARKET",
        (OrderType::StopLoss, _) | (_, Some(StopTriggerType::IndexPrice)) => "INDEX",
        _ => "MARKET",
    }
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
    /// A separate stop placed outside an edit counts like the edit's own.
    pub(super) fn adopt_stop(&mut self, stop: &Order, entry: &str, base: String) {
        let Some(client) = stop.client_order_id.clone() else {
            return;
        };
        if self.kept_mut(&client).is_some() || self.separate.len() >= KEPT {
            return;
        }
        self.separate.push_back(Kept {
            leg: Separate {
                entry: entry.to_owned(),
                symbol: stop.symbol.clone(),
                base,
                kind: OrderType::StopLoss,
                trigger: stop.price,
                reference: stop.trigger_type,
                amount: stop.remaining,
                phase: Phase::BeforeCancel,
                client,
            },
            id: Some(stop.id.clone()),
            known: Known::Resting,
            sent_at: 0.0,
        });
    }
    /// Recorded before it is sent: an answer may be lost. A full list drops a leg whose state is
    /// known first; one never confirmed goes only when there is no other, and its text is returned.
    pub(super) fn record(&mut self, leg: &Separate, now: f64) -> Option<String> {
        if self.kept_mut(&leg.client).is_some() {
            return None;
        }
        let mut lost = None;
        if self.separate.len() >= KEPT {
            let find = |known| self.separate.iter().position(|k| k.known == known);
            let at = find(Known::Fired).or_else(|| find(Known::Resting));
            let gone = self.separate.remove(at.unwrap_or(0));
            let maybe = gone.filter(|k| k.known == Known::Maybe);
            lost = maybe.map(|k| k.leg.never_confirmed_text());
        }
        self.separate.push_back(Kept {
            leg: leg.clone(),
            id: None,
            known: Known::Maybe,
            sent_at: now,
        });
        lost
    }
    /// Before a leg's removal is sent.
    pub(super) fn removing(&mut self, client: &str, whole: bool, mark: u64) -> Option<String> {
        let leg = self.kept_mut(client)?.leg.clone();
        let text = leg.removal_text(whole);
        self.removal = Some(Removing {
            entry: leg.entry,
            whole,
            mark,
        });
        Some(text)
    }
    /// Whether a removal without an answer was sent after this orders read was asked for.
    pub(crate) fn outruns(&self, revision: u64) -> bool {
        self.removal.as_ref().is_some_and(|r| revision < r.mark)
    }
    /// A clean list of every order, asked for after a removal whose answer never came: a leg it
    /// lacks is gone. Returns what stays beside a whole fill.
    pub(crate) fn settle_removal(&mut self, revision: u64, listed: &[Order]) -> Vec<String> {
        let due = |r: &Removing| revision >= r.mark && !self.is_editing(&r.entry);
        if !self.removal.as_ref().is_some_and(due) {
            return vec![];
        }
        let Some(Removing { entry, whole, .. }) = self.removal.take() else {
            return vec![];
        };
        self.separate.retain_mut(|k| {
            let Some(id) = k.id.as_ref().filter(|_| k.leg.entry == entry) else {
                return true;
            };
            k.known = Known::Resting;
            listed.iter().any(|row| row.id == *id)
        });
        if whole {
            self.left_after_fill(&entry)
        } else {
            vec![]
        }
    }
    pub(crate) fn is_editing(&self, entry: &str) -> bool {
        let mut active = self.active.iter();
        active.any(|job| job.edit.entry == entry)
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
    /// What of the entry its fired legs closed again. A stop and a take profit cover the same part.
    fn closed(&self, entry: &str) -> f64 {
        let fired = |kind| {
            let legs = self.separate.iter();
            legs.filter(|k| k.known == Known::Fired && k.leg.entry == entry && k.leg.kind == kind)
                .fold(0.0, |sum, k| sum + k.leg.amount)
        };
        fired(OrderType::StopLoss).max(fired(OrderType::TakeProfit))
    }
    /// What an edit that changed nothing leaves, stop first: one sentence for each kind, over all
    /// its legs.
    pub(super) fn stays_texts(&self, entry: &str) -> Vec<String> {
        [OrderType::StopLoss, OrderType::TakeProfit]
            .into_iter()
            .filter_map(|kind| {
                let leg = self.sum_of(entry, |leg| leg.kind == kind)?;
                Some(format!(
                    "Your {} order was not changed. A separate {} for the {} already filled was placed and stays.",
                    leg.symbol,
                    what(kind),
                    leg.part()
                ))
            })
            .collect()
    }
    /// The entry's resting legs that `of` accepts, as one.
    fn sum_of(&self, entry: &str, of: impl Fn(&Separate) -> bool) -> Option<Separate> {
        let legs = self.resting(entry).map(|k| &k.leg).filter(|leg| of(leg));
        legs.cloned().reduce(|mut sum, leg| {
            sum.amount = crate::account::subtract(sum.amount, -leg.amount);
            sum
        })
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
        // A stop tied to the order is taken back (`cover`), so it is nothing to tell.
        self.separate.retain(|k| {
            k.leg.entry != entry
                || k.leg.kind != OrderType::StopLoss
                || !filled_part::is_tied(&k.leg.client, entry)
        });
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
                Some(step @ (Step::Cover(..) | Step::CoverRest(_))) if job.edit.held.is_none() => {
                    if matches!(step, Step::CoverRest(_)) && job.edit.rest <= 0.0 {
                        vec![]
                    } else {
                        let request = sign::Request::get("/v3/account", vec![]);
                        let read = Step::Write(request, Accepted::Held, vec![], vec![]);
                        vec![read, step]
                    }
                }
                Some(Step::Cover(part, phase)) => {
                    let steps = self.cover_steps(cx, &job.edit, part, phase, None);
                    job.edit.left = job.edit.held.take().map(|held| (held, job.edit.filled));
                    job.edit.rechecked = false;
                    steps.map_err(|reason| match phase {
                        Phase::Late => {
                            job.edit.named = [part; 2];
                            unplaced_text(&job.edit, part, &reason)
                        }
                        _ => reason,
                    })?
                }
                Some(Step::CoverRest(kind)) => {
                    let (rest, phase) = (job.edit.rest, Phase::Whole);
                    let steps = self.cover_steps(cx, &job.edit, rest, phase, Some(kind));
                    job.edit.left = job.edit.held.take().map(|held| (held, job.edit.filled));
                    job.edit.rechecked = false;
                    steps?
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
            let rests = self.trading.resting(&edit.entry).filter(|kept| {
                kept.leg.kind == opts.kind
                    && kept.leg.trigger == trigger
                    && kept.leg.reference == reference
            });
            let resting = rests.fold(0.0, |sum, kept| sum + kept.leg.amount);
            let minus = crate::account::subtract;
            // Everything that filled, was not closed again and has no leg that surely rests.
            let open = minus(edit.filled, self.trading.closed(&edit.entry));
            let missing = minus(open, resting);
            // Never more than the position holds: the trader may have closed some of the part.
            let left = minus(edit.held.unwrap_or(0.0), resting);
            opts.amount = num::adjust(missing.min(left), market.precision.amount);
            if opts.amount <= 0.0 {
                continue;
            }
            validate(std::slice::from_ref(&opts), cx)?;
            // Its client id names the order it belongs to, where ApeX's own ids name the account.
            if lots(&opts, market)?.len() == 1 {
                // A stop's also ties it to its order for `cover`, which takes it back once the order
                // has filled whole.
                let id = match opts.kind {
                    OrderType::StopLoss => filled_part::tied_id(cx, &edit.entry, &mut issued)?,
                    _ => generated_id(cx, &edit.entry, cx.now, &mut issued)?,
                };
                opts.client_order_id = Some(id);
            }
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

    /// The safety net at the end of every edit whose cancel was sent, however it ends: a filled part
    /// that is still held must have the resting stop and the take profit the order asks for.
    /// Stops the trader placed count too.
    pub(super) fn tell_uncovered(&mut self, cx: &mut Cx<'_, Pending>) {
        let seen = self.trading.amendment.as_ref().map_or(0.0, |a| a.filled);
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        job.edit.filled = job.edit.filled.max(seen);
        if !job.edit.cancelling || std::mem::replace(&mut job.edit.judged, true) {
            return;
        }
        job.trust_unread_leg();
        let edit = std::mem::take(&mut job.edit);
        self.tell_uncovered_of(cx, &edit);
        if let Some(job) = self.trading.active.as_mut() {
            job.edit = edit;
        }
    }
    /// Edits the engine ended by itself: told at the next event of any kind, all of them.
    pub(crate) fn tell_ended(&mut self, cx: &mut Cx<'_, Pending>) {
        while let Some(edit) = self.trading.ended.pop_front() {
            self.tell_uncovered_of(cx, &edit);
        }
    }
    fn tell_uncovered_of(&self, cx: &mut Cx<'_, Pending>, edit: &Edit) {
        let wanted = edit.order.as_ref().map(legs).into_iter().flatten();
        for (kind, ..) in wanted.filter(|(_, trigger, _)| trigger.is_some()) {
            if let Some(text) = self.uncovered_text(cx, edit, kind) {
                cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
            }
        }
    }
    fn uncovered_text(&self, cx: &Cx<'_, Pending>, edit: &Edit, kind: OrderType) -> Option<String> {
        let order = edit.order.as_ref()?;
        if edit.proven.contains(&kind) {
            return None;
        }
        let market = cx.store.market(&order.symbol)?;
        let of_kind = self.trading.separate.iter().filter(|k| k.leg.kind == kind);
        let ids: Vec<_> = of_kind.filter_map(|k| k.id.as_deref()).collect();
        let others = cx.store.orders().iter().filter(|other| {
            other.symbol == order.symbol
                && other.kind == kind
                && other.side != order.side
                && other.reduce_only
                && other.parent_id.is_none()
                && other.status == OrderStatus::Open
                && !ids.contains(&other.id.as_str())
        });
        let others = others.fold(0.0, |sum, other| sum + other.remaining);
        let resting = self.trading.resting(&edit.entry);
        let resting = resting
            .filter(|k| k.leg.kind == kind)
            .fold(0.0, |sum, k| sum + k.leg.amount);
        let minus = crate::account::subtract;
        // What filled after the last positions read is held too, as far as is known.
        let held = edit.left.map_or(edit.filled, |(left, filled)| {
            left + minus(edit.filled, filled)
        });
        let closed = self.trading.closed(&edit.entry);
        let part = uncovered(minus(held, others), minus(edit.filled, closed), resting);
        let part = num::adjust(part, market.precision.amount);
        // A part under the minimum is told where it is found.
        if part <= edit.named[slot(kind)] || part < market.limits.amount.min {
            return None;
        }
        let (what, part) = (what(kind), format!("{} {}", num::format(part), market.base));
        Some(format!(
            "{part} of your {} order has filled and has no {what}. Place a {what} for {part}.",
            order.symbol
        ))
    }

    /// Ends an edit. Once its cancel was sent, what is uncovered is told, and that nothing replaced
    /// the order when `error` does not say so.
    pub(super) fn fail_edit(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        plan: &Plan,
        error: impl Into<VenueError>,
        says_so: bool,
    ) {
        self.tell_uncovered(cx);
        let cancelled = self.trading.amendment.is_none();
        let job = self.trading.active.as_ref().filter(|job| {
            !says_so && cancelled && job.edit.cancelling && !job.filled_whole && job.ids.is_empty()
        });
        let gone = job
            .and_then(|job| job.replaces.as_ref())
            .map(|r| gone_text(r, false));
        let _ = match gone {
            Some(gone) => cx.fail_plan_noted(plan, error, &gone),
            None => cx.fail_plan(plan, error),
        };
    }

    /// Goes on after a read, also one that never answered. After that only another read may
    /// follow, so before a write or the end the order is read once more.
    fn carry_on(&mut self, cx: &mut Cx<'_, Pending>, delivery: &Request, data: bool) {
        if data {
            return self.continue_amend(cx, delivery);
        }
        self.trading.waiting = false;
        let mut job = self.trading.active.take().expect("an active amend");
        let expanded = self.expand(cx, &mut job);
        if expanded.is_ok() && job.next_call().operation != Operation::Read {
            let entry = job.edit.entry.clone();
            let reach = self::read("/v3/order", "id", &entry, Accepted::Reach);
            job.steps.push_front(reach);
            (job.edit.looks, job.edit.retried) = (0, false);
        }
        self.trading.active = Some(job);
        if let Err(reason) = expanded {
            let mut error = VenueError::new(reason);
            error.presents = true;
            return self.fail_edit(cx, &delivery.plan, error, true);
        }
        let (plan, slot, context) = (&delivery.plan, &delivery.slot, &delivery.context);
        if let Err(error) =
            cx.continue_serial_plan_after(plan, slot, context, CONFIRM_MS, read_call())
        {
            self.fail_edit(cx, plan, error.venue_error(), false);
        }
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
            Err(error) => self.fail_edit(cx, plan, error.venue_error(), false),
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
        if matches!(delivery.accepted, Accepted::Held) {
            return self.held_response(cx, delivery, body, data);
        }
        if let Accepted::LookAll(client) = &delivery.accepted {
            let client = client.clone();
            return self.look_all_response(cx, delivery, &client, body, data);
        }
        if matches!(delivery.accepted, Accepted::Reach) && data {
            return self.continue_amend(cx, &delivery);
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
                self.skip_closed();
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
                let row = row.filter(|row| row.size == Some(job.edit.total));
                let own = row.and_then(|row| Some((row.trigger_price?, row.trigger_price_type)));
                let edited = self.edited_trigger(cx, &job.edit, kind);
                let steps = match own {
                    Some((price, source)) if edited == Some((price, source.as_ref())) => {
                        self.drop_steps(&job.edit, |leg, _| leg.kind == kind)
                    }
                    // ApeX's own leg has the price or source from before the edit: both stay.
                    Some((own, _)) => {
                        let job = self.trading.active.as_mut().expect("an active amend");
                        job.edit.differs.push((kind, own));
                        vec![]
                    }
                    None => vec![Step::CoverRest(kind)],
                };
                let job = self.trading.active.as_mut().expect("an active amend");
                if !matches!(steps.first(), Some(Step::CoverRest(_))) {
                    job.edit.proven.push(kind);
                }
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

    fn edited_trigger(
        &self,
        cx: &Cx<'_, Pending>,
        edit: &Edit,
        kind: OrderType,
    ) -> Option<(f64, &'static str)> {
        let order = edit.order.as_ref()?;
        let tick = cx.store.market(&order.symbol)?.precision.price;
        let mut legs = legs(order).into_iter();
        let (_, price, reference) = legs.find(|(other, ..)| *other == kind)?;
        Some((num::adjust(price?, tick), source(kind, reference)))
    }

    /// The positions, asked for by this edit: how much of the filled part is still held.
    fn held_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: Request,
        body: Option<&str>,
        data: bool,
    ) {
        let edit = &self.trading.active.as_ref().expect("an active amend").edit;
        let (entry, filled) = (edit.entry.clone(), edit.filled);
        let Some(order) = edit.order.clone() else {
            return;
        };
        let side = if order.side == OrderSide::Buy {
            "LONG"
        } else {
            "SHORT"
        };
        let market = cx.store.market(&order.symbol).map(|m| m.id.clone());
        let held = body.and_then(|body| held_of(body, &market?, side));
        let open = crate::account::subtract(filled, self.trading.closed(&entry));
        let short = held.is_some_and(|held| held < open);
        // A leg that fired since it was last read explains a smaller position.
        let rests = self.trading.resting(&entry);
        let looks: Vec<_> = rests.map(|k| Step::Look(k.leg.client.clone())).collect();
        if let Some(job) = self.trading.active.as_mut()
            && short
            && !looks.is_empty()
            && !std::mem::replace(&mut job.edit.rechecked, true)
        {
            looks.into_iter().for_each(|s| job.steps.push_front(s));
            return self.continue_amend(cx, &delivery);
        }
        // A list may lag a fill the stream has just told.
        let behind = short && self.account.changed_lately(&entry, cx.now);
        if held.is_none() || behind {
            if let Some(step) = self.again(cx.now, &delivery, held.is_none()) {
                return self.read_next(cx, &delivery, step, false);
            }
            return self.held_unread(cx, &delivery, &order, data, behind);
        }
        if let Some(job) = self.trading.active.as_mut() {
            job.edit.held = held;
        }
        self.continue_amend(cx, &delivery);
    }

    /// Before the cancel nothing was sent. After it, the stream's position is the next best.
    fn held_unread(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        order: &PlaceOrderOpts,
        data: bool,
        behind: bool,
    ) {
        let opens = if order.side == OrderSide::Buy {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        let shown = cx.store.positions().iter();
        let shown = shown
            .filter(|p| p.symbol == order.symbol && p.side == opens)
            .fold(0.0, |sum, p| sum + p.contracts);
        let cancelled = self.trading.amendment.is_none();
        let job = self.trading.active.as_mut().expect("an active amend");
        if cancelled && shown > 0.0 {
            job.edit.held = Some(shown);
            return self.carry_on(cx, delivery, data);
        }
        let symbol = &order.symbol;
        let text = if !cancelled && behind {
            format!(
                "Your {symbol} order was not changed because your positions are still updating. Try again in a few seconds."
            )
        } else if !cancelled {
            format!(
                "Your {symbol} order was not changed because your positions couldn’t be read. Try again."
            )
        } else if job.filled_whole {
            format!(
                "Your {symbol} order has filled, but its stop and take profit weren’t confirmed. Check your open orders."
            )
        } else {
            let part = match job.steps.front() {
                Some(Step::Cover(part, _)) => *part,
                _ => job.edit.rest,
            };
            let reason = if behind {
                "your positions are still updating"
            } else {
                "your positions couldn’t be read"
            };
            job.edit.named = [part; 2];
            unplaced_text(&job.edit, part, reason)
        };
        self.trading.waiting = false;
        if data {
            let _ = cx.finish_plan_call(&delivery.plan, &delivery.slot, &delivery.context);
        }
        let mut error = VenueError::new(text);
        error.presents = true;
        self.fail_edit(cx, &delivery.plan, error, true);
    }

    fn know(&mut self, client: &str, id: &str, fired: bool) {
        let Some(kept) = self.trading.kept_mut(client) else {
            return;
        };
        kept.id = Some(id.to_owned());
        let fires = fired && kept.known != Known::Fired;
        kept.known = if fired { Known::Fired } else { Known::Resting };
        let closed = if fires { kept.leg.amount } else { 0.0 };
        let kind = kept.leg.kind;
        if let Some(job) = self.trading.active.as_mut() {
            job.edit.named[slot(kind)] = 0.0;
            if let Some((left, _)) = job.edit.left.as_mut() {
                *left = crate::account::subtract(*left, closed).max(0.0);
            }
        }
    }

    /// A leg that fired at once closed its part: the other kind's needs none any more.
    fn skip_closed(&mut self) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        let closed = self.trading.closed(&job.edit.entry);
        let open = crate::account::subtract(job.edit.filled, closed);
        job.steps.retain(|step| match step {
            Step::Write(_, Accepted::Cover(leg), ..) if closed > 0.0 => {
                // One at another price or source is about to be removed.
                let rests = self.trading.sum_of(&leg.entry, |l| {
                    l.kind == leg.kind && l.trigger == leg.trigger && l.reference == leg.reference
                });
                open > rests.map_or(0.0, |leg| leg.amount)
            }
            _ => true,
        });
        self.trading.active = Some(job);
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

    /// A read that never answered. Before the cancel nothing more is sent. After it, only a new
    /// leg that is not proven ends the edit: what filled still needs its stop, and the order its
    /// replacement.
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
        if settling && !placing && !matches!(delivery.accepted, Accepted::Reach) {
            if let Accepted::Own(kind) = delivery.accepted
                && let Some(job) = self.trading.active.as_mut()
            {
                job.steps.push_front(Step::CoverRest(kind));
            }
            // Whether it still rests is open, so it covers nothing.
            if matches!(delivery.accepted, Accepted::Look(_) | Accepted::LookAll(_))
                && let Some(kept) = self.trading.kept_mut(&client)
            {
                kept.known = Known::Maybe;
                let text = kept.leg.never_confirmed_text();
                cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
            }
            return self.carry_on(cx, delivery, data);
        }
        self.trading.waiting = false;
        let job = self.trading.active.as_ref().expect("an active amend");
        let entry = job.replaces.as_ref();
        let symbol = entry.map_or(String::new(), |(symbol, ..)| symbol.clone());
        let mut kept = self.trading.separate.iter();
        let text = match kept.find(|kept| kept.leg.client == client) {
            Some(kept) if matches!(delivery.accepted, Accepted::ConfirmDrop(_)) => {
                kept.leg.removal_text(settling)
            }
            Some(kept) => kept.leg.unconfirmed_text(),
            None if !job.filled_whole => "ApeX couldn’t be reached".to_owned(),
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
        if sent {
            self.emit_native_unknown(cx, delivery, &error, true);
        }
        self.fail_edit(cx, &delivery.plan, error, sent);
    }

    /// The order filled whole during its edit: what still stands beside ApeX's own legs is told.
    /// Returns the words of an edit that came too late to move ApeX's own.
    pub(super) fn tell_left(&mut self, cx: &mut Cx<'_, Pending>) -> Option<String> {
        let job = self.trading.active.as_ref()?;
        if !job.ids.is_empty() || !job.filled_whole {
            return None;
        }
        let entry = job.edit.entry.clone();
        let symbol = job.replaces.as_ref()?.0.clone();
        let mut late = Vec::new();
        for (kind, own) in &job.edit.differs {
            let (what, own) = (what(*kind), num::format(*own));
            let ours = self.trading.sum_of(&entry, |leg| leg.kind == *kind);
            let too = ours.map_or(".".to_owned(), |leg| {
                let (at, part) = (num::format(leg.trigger), leg.part());
                format!(", and a separate {what} at {at} for {part} is there too.")
            });
            late.push(format!(
                "Your {symbol} order filled completely before the change. ApeX’s {what} at {own} is still there{too}"
            ));
        }
        let differs: Vec<_> = job.edit.differs.iter().map(|(kind, _)| *kind).collect();
        let kept = &mut self.trading.separate;
        kept.retain(|k| k.leg.entry != entry || !differs.contains(&k.leg.kind));
        let mut texts = self.trading.left_texts(&entry);
        self.trading.separate.retain(|k| k.leg.entry != entry);
        let error = (!late.is_empty()).then(|| late.remove(0));
        texts.extend(late);
        for text in texts {
            cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
        }
        error
    }

    /// No answer came to a removal: the next list of every order settles it.
    pub(super) fn drop_unknown(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        client: &str,
        mut error: VenueError,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        let whole = self.trading.active.as_ref().is_some_and(|j| j.filled_whole);
        if let Some(kept) = self.trading.kept_mut(client) {
            kept.known = Known::Maybe;
            error.message = kept.leg.removal_text(whole);
        }
        error.presents = true;
        self.emit_native_unknown(cx, delivery, &error, false);
        self.heal_orders(cx);
        self.tell_uncovered(cx);
        cx.fail_plan(&delivery.plan, error)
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
        self.tell_uncovered(cx);
        cx.fail_plan(&delivery.plan, error)
    }
}

/// What `/v3/account` holds on one side of a market. `None` unless every row can be read.
pub(super) fn held_of(body: &str, market: &str, side: &str) -> Option<f64> {
    use crate::private_wire::{Envelope, Metadata, PositionRow};
    let envelope = serde_json::from_str::<Envelope<'_>>(body).ok()?;
    let account = serde_json::from_str::<Metadata<'_>>(envelope.data.get()).ok()?;
    let rows = serde_json::from_str::<Vec<PositionRow<'_>>>(account.positions.get()).ok()?;
    let mut held = 0.0;
    for row in rows {
        let size = row
            .size
            .filter(|size| *size >= 0.0 && !row.symbol.is_empty())?;
        if !matches!(row.side.as_ref(), "LONG" | "SHORT") {
            return None;
        }
        if row.symbol == market && row.side == side {
            held += size;
        }
    }
    Some(held)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leg(client: usize) -> Separate {
        Separate {
            entry: "entry".into(),
            symbol: "BTCUSDT".into(),
            base: "BTC".into(),
            kind: OrderType::StopLoss,
            trigger: 50000.0,
            reference: None,
            amount: 1.0,
            phase: Phase::BeforeCancel,
            client: client.to_string(),
        }
    }

    #[test]
    fn a_filled_part_is_uncovered_only_where_it_is_held_and_nothing_of_its_own_rests() {
        for (held, filled, fired, resting, left) in [
            // A leg for 6 fired, then 2 more filled.
            (2.0, 8.0, 6.0, 0.0, 2.0),
            (3.0, 9.0, 6.0, 0.0, 3.0),
            (2.0, 8.0, 6.0, 2.0, 0.0),
            (5.0, 6.0, 0.0, 4.0, 1.0),
            // Closed by hand, and a position of the trader's own beside the order's.
            (0.0, 6.0, 0.0, 0.0, 0.0),
            (16.0, 6.0, 0.0, 6.0, 0.0),
        ] {
            assert_eq!(uncovered(held, filled - fired, resting), left);
        }
    }

    #[test]
    fn a_full_record_drops_a_known_leg_first_and_warns_when_none_is() {
        let mut trading = Trading::default();
        for client in 0..KEPT {
            assert!(trading.record(&leg(client), 0.0).is_none());
        }
        trading.kept_mut("5").unwrap().known = Known::Resting;
        trading.kept_mut("9").unwrap().known = Known::Fired;
        assert!(trading.record(&leg(100), 0.0).is_none());
        assert!(trading.kept_mut("9").is_none());
        assert!(trading.record(&leg(101), 0.0).is_none());
        assert!(trading.kept_mut("5").is_none());
        let lost = trading.record(&leg(102), 0.0).expect("a warning");
        assert!(
            lost.starts_with("A separate stop for 1 BTC of your BTCUSDT order was never confirmed")
        );
        assert!(trading.kept_mut("0").is_none());
        assert_eq!(trading.separate.len(), KEPT);
    }
}

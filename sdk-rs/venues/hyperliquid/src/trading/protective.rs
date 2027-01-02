//! Protective edits retain native trigger parameters under the existing amend owner.
use super::*;
use crate::wire::OrderRow;
use safe_cex_engine::Store;
use safe_cex_engine::error::Protection;

/// Native linkage the SDK cannot carry refuses NotSent as a typed protective-amend
/// warning (DZG): expected, with a way forward in the text.
pub(crate) const LINKED_LEG: &str = "Hyperliquid can't safely edit a TP/SL attached to an entry order; order unchanged. Edit it on Hyperliquid.";
/// HL's modify keeps an entry's children but not their size (live 2026-12-09).
pub(crate) const LINKED_ENTRY: &str = "With TP/SL attached, Hyperliquid can only move an unfilled order's price, not its size or past the current price; order unchanged. Edit it on Hyperliquid.";
/// Stays an untyped NotSent: NX groups its exact prefixed text as its own expected refusal (F1W).
pub(crate) const UNVERIFIED_ENTRY_LINK: &str = "Hyperliquid cannot verify this protective order's entry linkage; order unchanged. Edit its TP/SL on Hyperliquid.";
/// Starts a refusal that is a whole sentence of its own.
pub(super) const NOT_MOVED: &str = "Your";
pub(crate) const STALE_MARK: &str =
    "Hyperliquid requires a fresh mark price before editing protection; order unchanged";
/// A mark that would not stay fresh this long past sizing (or until the amend bound,
/// the latest possible cancel release) is re-read before the cancel is released.
const MARK_HEADROOM_MS: f64 = 1_000.0;

/// Starts the warning of a put-back with no known outcome (`terminal_failure_text` keeps it).
pub(super) const RESTORE_UNCONFIRMED: &str = "Restoring your";

pub(super) struct Amend {
    before: Order,
    original: OrderWire,
    grouping: Option<&'static str>,
    target_kind: OrderType,
    target: f64,
    restoring: bool,
    refusal: Option<VenueError>,
    peers: Vec<String>,
}
impl Hyperliquid {
    pub(crate) fn capture_protective_source(
        &mut self,
        cx: &Cx<'_, Pending>,
        id: &str,
        row: &OrderRow<'_>,
    ) -> Result<(), String> {
        // Once it or its TP/SL was moved, HL's status lists none or the old ones; only the open
        // orders list stays right (live 2027-01-02). So the status is believed only the first time.
        if !self.account.native_linked_parents.contains(id) {
            self.observe_order_links(row);
        }
        let old = cx.store.order(id).ok_or(crate::trading::SOURCE_ENDED)?;
        if row.oid.to_string() != id
            || self.coin(cx, &old.symbol) != Some(row.coin.as_ref())
            || !matches!(row.side.as_ref(), "A" | "B")
            || (row.side == "B") != (old.side == OrderSide::Buy)
        {
            return Err("Hyperliquid sizing response does not identify the amended order".into());
        }
        // `may_wait` skips the list read for a leg it knows, so what it knows must count here too:
        // otherwise a second move would cancel a waiting leg and place a working stop.
        if self.account.native_linked_orders.contains(id)
            || self.account.entry_of_leg.contains_key(id)
            || self.amend_entry_link() == Some(true)
        {
            if matches!(old.kind, OrderType::StopLoss | OrderType::TakeProfit) {
                let old = old.clone();
                return self.admit_waiting_leg(cx, old, row);
            }
            self.admit_linked_entry(row)?;
        }
        if !matches!(old.kind, OrderType::StopLoss | OrderType::TakeProfit) {
            if row.children.is_none()
                || row.order_type != "Limit"
                || row.is_trigger
                || row.trigger_px.is_some_and(|price| price > 0.0)
                || row.reduce_only != Some(old.reduce_only)
            {
                return Err(
                    "Hyperliquid original order protection is not proven; order unchanged".into(),
                );
            }
            return Ok(());
        }
        if row.children.is_none() || row.is_position_tpsl.is_none() {
            return Err(
                "Hyperliquid original protection grouping is not proven; order unchanged".into(),
            );
        }
        let (kind, market) =
            match row.order_type.as_ref() {
                "Stop Market" => (OrderType::StopLoss, true),
                "Stop Limit" => (OrderType::StopLoss, false),
                "Take Profit Market" => (OrderType::TakeProfit, true),
                "Take Profit Limit" => (OrderType::TakeProfit, false),
                _ => return Err(
                    "Hyperliquid protective order execution type is not proven; order unchanged"
                        .into(),
                ),
            };
        let trigger = row
            .trigger_px
            .filter(|v| v.is_finite() && *v > 0.)
            .ok_or("Hyperliquid original trigger is unavailable; order unchanged")?;
        if kind != old.kind
            || trigger != old.price
            || row.reduce_only != Some(old.reduce_only)
            || old
                .client_order_id
                .as_deref()
                .is_some_and(|c| row.cloid.as_deref() != Some(c))
            || !row.sz.is_finite()
            || row.sz < 0.
            || !row.orig_sz.is_finite()
            || row.orig_sz < row.sz
        {
            return Err(
                "Hyperliquid original protection changed or is incomplete; order unchanged".into(),
            );
        }
        let job = self
            .trading
            .active
            .as_ref()
            .ok_or("Hyperliquid amendment owner is unavailable")?;
        let opts = job
            .steps
            .iter()
            .find_map(|s| match s {
                Step::Place(o) => Some(o),
                _ => None,
            })
            .ok_or("Hyperliquid replacement is unavailable")?;
        let precision = cx
            .store
            .market(&old.symbol)
            .ok_or("Market not found")?
            .precision
            .amount;
        let original = OrderWire {
            a: *self
                .assets
                .get(&old.symbol)
                .ok_or("Unknown Hyperliquid asset")?,
            b: old.side == OrderSide::Buy,
            p: float_wire(row.limit_px)?,
            s: float_wire(row.sz)?,
            r: old.reduce_only,
            t: WireType::Trigger {
                trigger: TriggerWire {
                    is_market: market,
                    trigger_px: float_wire(trigger)?,
                    tpsl: if kind == OrderType::TakeProfit {
                        "tp"
                    } else {
                        "sl"
                    },
                },
            },
            c: row.cloid.as_deref().unwrap_or_default().to_owned(),
        };
        if row.limit_px <= 0. || (!original.c.is_empty() && !valid_cloid(&original.c)) {
            return Err("Hyperliquid original execution price or client identity is not proven; order unchanged".into());
        }
        let grouping = (row.is_position_tpsl == Some(true)
            && row.orig_sz == 0.
            && row.sz == 0.
            && row.reduce_only == Some(true))
        .then_some("positionTpsl");
        // A child's empty children list does not prove it has no entry parent; only a
        // fresh open-orders read that lists no entry holding it does.
        if cx.frame_fed() && grouping.is_none() && self.amend_entry_link() != Some(false) {
            return Err(UNVERIFIED_ENTRY_LINK.into());
        }
        if !cx.store.loaded().positions {
            return Err("Hyperliquid positions still loading; try again".into());
        }
        if !has_position(cx.store, old) {
            return Err(
                "Hyperliquid position not loaded or already closed; order unchanged".into(),
            );
        }
        let mut before = old.clone();
        before.amount = row.orig_sz;
        before.filled = (row.orig_sz - row.sz).max(0.);
        before.remaining = row.sz;
        let captured = Amend {
            before,
            original,
            grouping,
            target_kind: opts.kind,
            target: price_wire(opts.price.unwrap_or(0.), precision, false)?
                .parse()
                .map_err(|_| "Invalid trigger")?,
            restoring: false,
            refusal: None,
            peers: cx
                .store
                .orders()
                .iter()
                .filter(|o| o.symbol == old.symbol && o.side == old.side && o.kind == old.kind)
                .map(|o| o.id.clone())
                .collect(),
        };
        let job = self.trading.active.as_mut().unwrap();
        job.protection = Some(Box::new(captured));
        Ok(())
    }
    /// Whether the amend now under way moves a waiting TP or SL in place.
    pub(super) fn moving_leg(&self) -> bool {
        (self.trading.active.as_ref()).is_some_and(|job| job.linked_leg)
    }
    /// The entry this TP or SL waits for, while nothing of it has filled.
    fn waiting_entry<'a>(&self, store: &'a Store, leg: &str) -> Option<&'a Order> {
        let entry = store.order(self.account.entry_of_leg.get(leg)?)?;
        (entry.status == OrderStatus::Open && entry.filled <= 0.).then_some(entry)
    }
    /// Whether an edit asks only for a new price of a TP or SL whose entry still waits whole.
    pub(super) fn moves_waiting_leg(
        &self,
        cx: &Cx<'_, Pending>,
        old: &Order,
        amount: Option<f64>,
    ) -> bool {
        matches!(old.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && amount.is_none_or(|amount| amount == old.amount)
            && self.waiting_entry(cx.store, &old.id).is_some()
    }
    /// HL moves a waiting TP or SL in place: the new order ID stays tied to its entry, goes with
    /// it, and works once it has filled (live 2027-01-02, TEAL-1600).
    fn admit_waiting_leg(
        &mut self,
        cx: &Cx<'_, Pending>,
        old: Order,
        row: &OrderRow<'_>,
    ) -> Result<(), String> {
        let market = matches!(
            row.order_type.as_ref(),
            "Stop Market" | "Take Profit Market"
        );
        let total = self.trading.active.as_ref().and_then(|job| job.amend_total);
        if !market
            || row.reduce_only != Some(true)
            || row.sz <= 0.
            || row.sz != row.orig_sz
            || total.is_some_and(|total| total != row.orig_sz)
        {
            return Err(LINKED_LEG.into());
        }
        let entry = (self.waiting_entry(cx.store, &old.id)).ok_or(LINKED_LEG)?;
        let (entry_side, entry_price) = (entry.side, entry.price);
        let job = self
            .trading
            .active
            .as_mut()
            .ok_or("Hyperliquid amendment owner is unavailable")?;
        let Some(mut opts) = job.steps.iter().find_map(|step| match step {
            Step::Place(opts) => Some(opts.clone()),
            Step::Modify { opts, .. } => Some((**opts).clone()),
            _ => None,
        }) else {
            return Err("Hyperliquid replacement is unavailable".into());
        };
        let price = opts.price.unwrap_or(0.);
        let above = (entry_side == OrderSide::Buy) == (old.kind == OrderType::TakeProfit);
        if (above && price <= entry_price) || (!above && price >= entry_price) {
            let (name, where_to) = (
                if old.kind == OrderType::TakeProfit {
                    "take-profit"
                } else {
                    "stop-loss"
                },
                if above { "above" } else { "below" },
            );
            return Err(format!(
                "{NOT_MOVED} {} {name} was not moved: it must stay {where_to} your order’s price of {entry_price}.",
                old.symbol
            ));
        }
        opts.kind = old.kind;
        opts.client_order_id = old.client_order_id.clone().filter(|c| valid_cloid(c));
        job.replacement = opts.client_order_id.clone();
        job.steps = VecDeque::from([Step::Modify {
            source: Box::new(old),
            opts: Box::new(opts),
        }]);
        job.journal = write_plan::Journal::new(&job.steps);
        job.linked_entry = true;
        job.linked_leg = true;
        Ok(())
    }
    /// A price-only native modify of an unfilled entry keeps its TP/SL children: HL
    /// rests the new oid with the same children (live 2026-12-09). Anything else refuses.
    fn admit_linked_entry(&mut self, row: &OrderRow<'_>) -> Result<(), String> {
        let known = |id| self.account.native_linked_parents.contains(&id);
        if row.children.as_ref().is_none_or(Vec::is_empty) && !known(row.oid.to_string()) {
            return Err(LINKED_LEG.into());
        }
        let job = self
            .trading
            .active
            .as_mut()
            .ok_or("Hyperliquid amendment owner is unavailable")?;
        let unfilled = row.sz > 0. && row.sz == row.orig_sz;
        let price_only = job.amend_total.is_none_or(|total| total == row.orig_sz);
        if !(matches!(job.steps.front(), Some(Step::Modify { .. })) && unfilled && price_only) {
            return Err(LINKED_ENTRY.into());
        }
        job.linked_entry = true;
        Ok(())
    }
    /// The open orders list shows TP/SL under a limit whose own status named none.
    pub(crate) fn admit_listed_entry(
        &mut self,
        rows: &[OrderRow<'_>],
        id: &str,
    ) -> Result<(), String> {
        let listed = rows.iter().find(|row| row.oid.to_string() == id);
        let Some(row) = listed.filter(|row| row.children.iter().flatten().next().is_some()) else {
            return Ok(());
        };
        self.observe_order_links(row);
        let limit = (self.trading.active.as_ref())
            .is_some_and(|job| job.fills.is_some() && !job.linked_entry);
        match limit {
            true => self.admit_linked_entry(row),
            false => Ok(()),
        }
    }
    /// The protected symbol, when its mark must be re-read before the cancel.
    pub(super) fn protective_mark_unfresh(
        &self,
        cx: &Cx<'_, Pending>,
        deadline: f64,
    ) -> Option<String> {
        let symbol = &self
            .trading
            .active
            .as_ref()?
            .protection
            .as_ref()?
            .before
            .symbol;
        let fresh = cx
            .store
            .reference_seen_at(symbol, StopTriggerType::MarkPrice)
            .is_some_and(|seen| seen <= cx.now)
            && safe_cex_engine::protective_amend::fresh_reference(
                cx.store,
                symbol,
                StopTriggerType::MarkPrice,
                (cx.now + MARK_HEADROOM_MS).min(deadline),
            )
            .is_some();
        (!fresh).then(|| symbol.clone())
    }
    /// The protected symbol while its on-demand mark read is outstanding.
    pub(super) fn protective_mark_reading(&self) -> Option<String> {
        let job = self
            .trading
            .active
            .as_ref()
            .filter(|job| job.amend_mark_read)?;
        Some(job.protection.as_ref()?.before.symbol.clone())
    }
    pub(super) fn prepare_protective_replace(
        &self,
        cx: &Cx<'_, Pending>,
        opts: PlaceOrderOpts,
    ) -> Result<(Action, Effect), String> {
        let protected = self
            .trading
            .active
            .as_ref()
            .and_then(|j| j.protection.as_ref())
            .ok_or("Hyperliquid protective source is not proven")?;
        let mut wire = protected.original.clone();
        let precision = cx
            .store
            .market(&opts.symbol)
            .ok_or("Market not found")?
            .precision
            .amount;
        let keep_full = wire.s == "0"
            && self
                .trading
                .active
                .as_ref()
                .is_some_and(|j| j.amend_total.is_none_or(|amount| amount == 0.));
        let size = if keep_full {
            0.
        } else {
            num::adjust(opts.amount, precision)
        };
        if !keep_full && size <= 0. {
            return Err("Hyperliquid protective replacement is below the minimum".into());
        }
        wire.s = float_wire(size)?;
        let WireType::Trigger { trigger } = &mut wire.t else {
            unreachable!();
        };
        trigger.trigger_px = float_wire(protected.target)?;
        trigger.tpsl = if opts.kind == OrderType::TakeProfit {
            "tp"
        } else {
            "sl"
        };
        wire.c = opts
            .client_order_id
            .clone()
            .ok_or("Replacement client identity is unavailable")?;
        let mut after = protected.before.clone();
        after.id.clear();
        after.kind = opts.kind;
        after.status = OrderStatus::Creating;
        after.price = protected.target;
        after.amount = size;
        after.remaining = size;
        after.filled = 0.;
        after.last_update = cx.now;
        after.client_order_id = (!wire.c.is_empty()).then(|| wire.c.clone());
        let grouping = if keep_full { "positionTpsl" } else { "na" };
        let builder = self.placement_builder(std::slice::from_ref(&wire));
        Ok((
            Action::Order {
                orders: vec![wire],
                grouping,
                builder,
            },
            Effect::Place(vec![Placement {
                at: cx.now,
                order: after,
                with_legs: false,
            }]),
        ))
    }
    pub(crate) fn protective_release_veto(
        &self,
        store: &Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        let Pending::Trade(trade) = pending else {
            return Ok(());
        };
        let leg = self.sent_job(trade).is_some_and(|job| job.linked_leg);
        if let Effect::Modify { source, .. } = &trade.effect
            && leg
            && self.waiting_entry(store, &source.id).is_none()
        {
            return Err(not_sent(
                "The order of this stop or target changed or filled meanwhile, so it was not moved. Try again.",
            ));
        }
        if let Effect::Modify { record, source, .. } = &trade.effect
            && !leg
        {
            self.modify_quote_check(
                &record.order.symbol,
                record.order.side,
                record.order.price,
                release.time.protocol_ms,
            )
            .map_err(|detail| {
                modify::quote_refusal(
                    &source.symbol,
                    detail,
                    self.sent_job(trade).is_some_and(|job| job.linked_entry),
                )
            })?;
            // HL keeps an admitted entry's children but never resizes them: a fill
            // seen after the sizing read withdraws the admission.
            let cutting = self.sent_job(trade).is_some_and(Job::cutting);
            let admitted = self.sent_job(trade).is_some_and(|job| job.linked_entry);
            if admitted
                && store.order(&source.id).is_none_or(|live| {
                    live.filled > 0.
                        || !cutting
                            && (live.remaining - record.order.amount).abs()
                                > record.order.amount * 1e-9
                })
            {
                return Err(safe_cex_engine::protective_amend::refused(Some(
                    LINKED_ENTRY.into(),
                )));
            }
        }
        let Some(job) = self.sent_job(trade) else {
            return Ok(());
        };
        if !job.effective && !job.cancel_missed && self.linkage_fenced(job) {
            return Err(not_sent(
                "Hyperliquid attached TP/SL children were observed during amendment; pending write not sent. Check the order and protection.",
            ));
        }
        if !job.effective
            && !job.cancel_missed
            && let Some(id) = &job.amend_source
        {
            let reduce_only = match &trade.effect {
                Effect::Modify { record, .. } => Some(record.order.reduce_only),
                Effect::Cancel(_) => job.steps.iter().find_map(|step| match step {
                    Step::Place(opts) => opts.reduce_only,
                    _ => None,
                }),
                _ => None,
            };
            if reduce_only.is_some_and(|reduce_only| {
                store
                    .order(id)
                    .is_none_or(|source| source.reduce_only != reduce_only)
            }) {
                return Err(not_sent(
                    "Hyperliquid reduce-only changed after sizing; order unchanged, retry the edit",
                ));
            }
        }
        let Some(protected) = job.protection.as_ref() else {
            return Ok(());
        };
        let placing = job
            .stop_move
            .as_ref()
            .is_some_and(|moving| moving.placing());
        if let (Some(moving), Effect::Cancel(_)) = (&job.stop_move, &trade.effect) {
            return moving.cancel_veto(store);
        }
        let restoring = protected.restoring && matches!(trade.effect, Effect::Place(_));
        if !restoring && !placing && !matches!(trade.effect, Effect::Cancel(_)) {
            return Ok(());
        }
        if restoring {
            if job.amend_filled || restore_obsolete(store, protected) {
                return Err(not_sent(
                    "Hyperliquid original protection is obsolete; restoration not sent",
                ));
            }
            // The original trigger goes back as-is, even through the mark: the venue
            // fires it, which is the user's own stop (AGT-47, Sam 2026-11-20).
            return Ok(());
        }
        let now = release.time.raw_ms;
        if !store.loaded().positions || !has_position(store, &protected.before) {
            return Err(not_sent(
                "Hyperliquid position closed or is not loaded; original protection unchanged",
            ));
        }
        let source = store.order(&protected.before.id).ok_or_else(|| {
            not_sent("Hyperliquid original protection is no longer open; amendment not sent")
        })?;
        if source.symbol != protected.before.symbol
            || source.side != protected.before.side
            || source.kind != protected.before.kind
            || source.price != protected.before.price
            || source.filled != protected.before.filled
            || source.client_order_id != protected.before.client_order_id
            || !matches!(
                source.status,
                OrderStatus::Open | OrderStatus::Creating | OrderStatus::Canceling
            )
        {
            return Err(not_sent(
                "Hyperliquid protection changed after sizing; order unchanged, retry the edit",
            ));
        }
        let mark = store
            .reference_seen_at(&source.symbol, StopTriggerType::MarkPrice)
            .filter(|seen| now.is_finite() && *seen <= now)
            .and_then(|_| {
                safe_cex_engine::protective_amend::fresh_reference(
                    store,
                    &source.symbol,
                    StopTriggerType::MarkPrice,
                    now,
                )
            });
        let Some(mark) = mark else {
            return Err(not_sent(STALE_MARK));
        };
        let (kind, trigger) = (protected.target_kind, protected.target);
        let fires = match (source.side, kind) {
            (OrderSide::Sell, OrderType::StopLoss) | (OrderSide::Buy, OrderType::TakeProfit) => {
                trigger >= mark
            }
            _ => trigger <= mark,
        };
        if fires {
            return Err(not_sent(
                "Hyperliquid protective trigger would immediately execute against the fresh mark price; request not sent",
            ));
        }
        Ok(())
    }
    pub(super) fn prepare_protective_restore(
        &self,
        cx: &Cx<'_, Pending>,
    ) -> Result<(Action, Effect), String> {
        let p = self
            .trading
            .active
            .as_ref()
            .and_then(|j| j.protection.as_ref())
            .ok_or("Original protection is unavailable")?;
        // A sized original goes back standalone, the way its replacement was sent.
        let grouping = p.grouping.unwrap_or("na");
        // HL documents cloid format, without guaranteeing reuse after cancellation.
        // Put-back preserves economic parameters but is a new order/identity. It keeps the
        // original's namespace: Auto SL knows its own stop by that tag alone (TEAL-1182).
        let mut wire = p.original.clone();
        let original = Some(wire.c.as_str()).filter(|cloid| !cloid.is_empty());
        wire.c = keep_namespace(original, mint_cloid(cx)?);
        let mut order = p.before.clone();
        order.id.clear();
        order.status = OrderStatus::Creating;
        order.last_update = cx.now;
        order.client_order_id = Some(wire.c.clone());
        Ok((
            Action::Order {
                // A put-back restores protection, so it never needs an approval it may lack.
                builder: self.reducing_builder(),
                orders: vec![wire],
                grouping,
            },
            Effect::Place(vec![Placement {
                at: cx.now,
                order,
                with_legs: false,
            }]),
        ))
    }
}

impl Amend {
    /// `moves_whole_stop`, proven by the exchange's own row.
    pub(super) fn moves_whole_stop(&self, amount: Option<f64>) -> bool {
        self.grouping.is_some() && moves_whole_stop(&self.before, self.target_kind, amount)
    }
    fn restore_unconfirmed(&self) -> String {
        let noun = match self.before.kind {
            OrderType::TakeProfit => "take profit",
            _ => "stop",
        };
        format!(
            "{RESTORE_UNCONFIRMED} {} {noun} wasn’t confirmed, so your position may have no {noun}. Check your open orders before adding protection.",
            self.before.symbol
        )
    }
    pub(super) fn restored_error(&self) -> Option<VenueError> {
        if !self.restoring {
            return None;
        }
        let refusal = self.refusal.as_ref()?;
        Some(VenueError {
            kind: Some(ErrorKind::Rejected),
            outcome: Some(Outcome::Rejected),
            protection: Some(Protection::Restored),
            ..VenueError::new(format!(
                "Hyperliquid replacement refused; original {} protection restored unchanged as a new order: {}",
                self.before.symbol, refusal.message
            ))
        })
    }
}
impl Hyperliquid {
    pub(super) fn protective_replacement_active(&self) -> bool {
        self.placing_cover()
            || self.trading.active.as_ref().is_some_and(|j| {
                j.protection.is_some()
                    && match &j.stop_move {
                        Some(moving) => moving.placing(),
                        None => j.effective,
                    }
            })
    }
    pub(super) fn placing_stop_first(&self) -> bool {
        self.trading
            .active
            .as_ref()
            .and_then(|job| job.stop_move.as_ref())
            .is_some_and(|moving| moving.placing())
    }
    pub(super) fn protective_trade_failure(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut error: VenueError,
    ) -> Option<VenueError> {
        let Some(job) = self.trading.active.as_mut() else {
            return Some(error);
        };
        if let Some(moving) = &job.stop_move {
            job.stop_note = moving.explain(cx.store, &mut error);
            return Some(error);
        }
        let Some(p) = job.protection.as_mut() else {
            return Some(error);
        };
        if p.restoring {
            if !matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
                || error.kind == Some(ErrorKind::RateLimited)
            {
                error.message = p.restore_unconfirmed();
                error.outcome = Some(Outcome::Unknown);
                error.protection = None;
                error.presents = true;
                job.replacing_stop = None;
                return Some(error);
            }
            if error.outcome == Some(Outcome::NotSent) && restore_obsolete(cx.store, p) {
                job.stop_note = Some("Original protection was not restored because the position closed or newer protection superseded it".into());
                job.replacing_stop = None;
                return Some(error);
            }
            let prior = p
                .refusal
                .as_ref()
                .map_or("replacement failed", |e| e.message.as_str());
            error.message = format!(
                "Your original {} protection could not be restored after {prior}: {}. Add protection for this position.",
                p.before.symbol, error.message
            );
            error.protection = Some(Protection::Unprotected);
            return Some(error);
        }
        let definitive = error.kind != Some(ErrorKind::RateLimited)
            && (error.outcome == Some(Outcome::NotSent)
                || (error.outcome == Some(Outcome::Rejected)
                    && custody::known_protective_refusal(&error.message)));
        if !job.effective || !definitive || job.amend_filled {
            return Some(error);
        }
        // A stop entry protects no position: its loss reads as any replaced order's.
        if !p.before.reduce_only && !closes_position(cx.store, &p.before) {
            job.replacing_order = job.replacing_stop.take().map(|(symbol, ..)| symbol);
            return Some(error);
        }
        if restore_obsolete(cx.store, p) {
            job.stop_note = Some("Original protection was not restored because the position closed or newer protection superseded it".into());
            job.replacing_stop = None;
            return Some(error);
        }
        // An original already closed by the venue, or with no provable size, is not put back.
        if p.grouping.is_none() && (job.cancel_missed || p.before.remaining <= 0.) {
            // A terminal-miss cancel cannot say whether the stop triggered (TEAL-58).
            error.message = if job.cancel_missed {
                format!(
                    "Your {} stop was already closed (filled or cancelled) and its replacement was declined: {}. Check your position and add a new stop if it is still open.",
                    p.before.symbol, error.message
                )
            } else {
                format!(
                    "Your {} stop was removed and its replacement was declined: {}. Add a new stop.",
                    p.before.symbol, error.message
                )
            };
            error.protection = Some(Protection::Unprotected);
            return Some(error);
        }
        p.refusal = Some(error);
        p.restoring = true;
        // The engine settles a 429 or a retired owner itself: those need these words staged.
        if let Some(plan) = job.custody.as_ref().and_then(|c| c.plan.as_ref()) {
            let _ = cx.present_plan_failure(plan, p.restore_unconfirmed());
        }
        job.steps.clear();
        job.steps.push_back(Step::Restore);
        self.pump_trades(cx);
        None
    }
}

/// A read mark answers as of some moment after `issued_at`; a mark the stream observed
/// since then may be newer, so it is kept and the snapshot discarded.
pub(super) fn apply_read_mark(cx: &mut Cx<'_, Pending>, symbol: &str, mark: f64, issued_at: f64) {
    if cx
        .store
        .reference_seen_at(symbol, StopTriggerType::MarkPrice)
        .is_some_and(|seen| seen >= issued_at)
    {
        return;
    }
    cx.store.update_ticker(symbol, |t| t.mark = mark);
    cx.store.observe_ticker_fields(symbol, 1 << 3);
}

/// A reduce-only trigger needs the position it closes; a stop entry opens or adds
/// to one and needs none (TEALSTREET-NEXT-DZG variant).
fn has_position(store: &Store, order: &Order) -> bool {
    !order.reduce_only || closes_position(store, order)
}

pub(super) fn closes_position(store: &Store, order: &Order) -> bool {
    store.positions().iter().any(|p| {
        p.symbol == order.symbol
            && p.contracts > 0.
            && ((p.side == PositionSide::Long && order.side == OrderSide::Sell)
                || (p.side == PositionSide::Short && order.side == OrderSide::Buy))
    })
}

fn restore_obsolete(store: &Store, p: &Amend) -> bool {
    !store.loaded().positions
        || !has_position(store, &p.before)
        // Sized and whole stops rest side by side, so nothing newer supersedes a sized one.
        || p.grouping.is_some() && store.orders().iter().any(|o| {
            o.symbol == p.before.symbol
                && o.side == p.before.side
                && o.kind == p.before.kind
                && !p.peers.contains(&o.id)
        })
}

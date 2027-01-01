use super::*;
use safe_cex_engine::error::Protection;
use safe_cex_engine::request_context::HttpRelease;
use safe_cex_engine::store::Store;
use serde::{Deserialize, Serialize};

#[derive(Default)]
pub struct References([Option<(f64, f64)>; 3], [Option<f64>; 3]);
impl References {
    // Index receipts serve only the limit price band; index triggers are refused.
    fn slot(source: StopTriggerType) -> Option<usize> {
        match source {
            StopTriggerType::LastPrice => Some(0),
            StopTriggerType::MarkPrice => Some(1),
            StopTriggerType::IndexPrice => Some(2),
        }
    }
    fn observe(&mut self, source: StopTriggerType, value: f64, now: f64) {
        if let Some(slot) = Self::slot(source) {
            if !now.is_finite() {
                self.0[slot] = None;
                return;
            }
            if self.1[slot].is_some_and(|seen| now < seen) {
                return;
            }
            self.1[slot] = Some(now);
            self.0[slot] = (value.is_finite() && value > 0.0).then_some((value, now));
        }
    }
    pub(super) fn received_after(&self, source: StopTriggerType, at: f64) -> bool {
        Self::slot(source)
            .and_then(|slot| self.1[slot])
            .is_some_and(|seen| seen > at)
    }
    pub(super) fn invalidate(&mut self) {
        self.0 = [None; 3];
    }
    pub(super) fn get(&self, source: StopTriggerType, now: f64) -> Option<f64> {
        let (value, at) = self.0[Self::slot(source)?]?;
        (now.is_finite() && (0.0..=5_000.0).contains(&(now - at))).then_some(value)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NativeScalar {
    Text(String),
    Boolean(bool),
    Number(serde_json::Number),
}
impl NativeScalar {
    fn disabled(&self) -> bool {
        match self {
            Self::Boolean(b) => !b,
            Self::Text(s) => s.is_empty() || s.eq_ignore_ascii_case("false"),
            Self::Number(_) => false,
        }
    }
    fn add(&self, params: Params, key: &str) -> Option<Params> {
        Some(match self {
            Self::Text(s) => params.str(key, s),
            // BingX types these flags as strings and refuses a JSON boolean (EK1).
            Self::Boolean(b) => params.str(key, if *b { "true" } else { "false" }),
            Self::Number(n) if key == "positionId" => params.integer(key, n.as_u64()?),
            Self::Number(_) => return None,
        })
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Original {
    pub symbol: String,
    #[serde(rename = "type")]
    pub native_kind: String,
    pub side: String,
    pub position_side: String,
    pub quantity: f64,
    pub price: Option<f64>,
    pub stop_price: Option<f64>,
    pub working_type: Option<String>,
    pub reduce_only: Option<bool>,
    #[serde(default)]
    pub close_position: bool,
    pub client_order_id: Option<String>,
    pub time_in_force: Option<String>,
    pub stop_guaranteed: Option<NativeScalar>,
    pub price_protect: Option<NativeScalar>,
    pub position_id: Option<NativeScalar>,
}
impl Original {
    pub(super) fn matches(&self, order: &Order, kind: &str, position_side: &str) -> bool {
        self.symbol.replace('-', "") == order.symbol
            && self.native_kind == kind
            && self.side == side(order.side)
            && self.position_side == position_side
            && self.quantity == order.amount
            && (if order.kind == OrderType::Limit {
                self.price
            } else {
                self.stop_price
            }) == Some(order.price)
            && self.close_position == (order.close == Some(true))
            && (position_side != "BOTH"
                || self.close_position
                || self.reduce_only == Some(order.reduce_only))
            && (order.kind == OrderType::Limit
                || self.working_type.as_deref()
                    == order.trigger_type.and_then(|s| working_type(s).ok()))
    }
    /// `held` is the opposite position's size: a full-position stop reads quantity 0,
    /// and BingX swap still requires `quantity` beside `closePosition`, as placement sends.
    pub(super) fn params(&self, held: Option<f64>) -> Option<Params> {
        let quantity = if self.close_position && self.quantity == 0.0 {
            held?
        } else {
            self.quantity
        };
        if !quantity.is_finite() || quantity <= 0.0 {
            return None;
        }
        let mut p = Params::new()
            .str("symbol", &self.symbol)
            .str("type", &self.native_kind)
            .str("side", &self.side)
            .str("positionSide", &self.position_side)
            .num("quantity", quantity)
            .opt_num("price", self.price)
            .opt_num("stopPrice", self.stop_price)
            .opt_str("workingType", self.working_type.as_deref())
            .opt_str("timeInForce", self.time_in_force.as_deref());
        if self.close_position {
            p = p.str("closePosition", "true");
        } else if let Some(reduce) = self.reduce_only {
            p = p.boolean("reduceOnly", reduce);
        }
        // Trigger orders do not accept caller ids; limit ids have no documented reuse contract.
        if self.client_order_id.as_ref().is_some_and(|s| !s.is_empty()) {
            return None;
        }
        self.native_flags(p)
    }
    /// The native flags a replacement must keep; `None` when one cannot be carried.
    /// A disabled guarantee or price protection is BingX's default and is left out, as
    /// placement does; an enabled one goes out as a string. EK1's replay sent the JSON
    /// boolean BingX's docs forbid and drew 109400 after the cancel had landed.
    pub(super) fn native_flags(&self, mut p: Params) -> Option<Params> {
        for (key, value) in [
            ("stopGuaranteed", &self.stop_guaranteed),
            ("priceProtect", &self.price_protect),
            ("positionId", &self.position_id),
        ] {
            if let Some(value) = value
                .as_ref()
                .filter(|v| key == "positionId" || !v.disabled())
            {
                p = value.add(p, key)?;
            }
        }
        Some(p)
    }
}

#[derive(Clone)]
pub(super) struct Guard {
    pub order: Order,
    pub trigger: Option<f64>,
    pub kind: OrderType,
    pub source: Option<StopTriggerType>,
    pub closing: bool,
}
impl Guard {
    // Admission may obtain missing proof once; the final Claim never does I/O.
    pub(super) fn needs_reference(
        &self,
        store: &Store,
        references: &HashMap<String, References>,
        now: f64,
    ) -> bool {
        self.trigger.is_some()
            && self.source.is_some_and(|source| {
                !references
                    .get(&self.order.symbol)
                    .and_then(|r| r.get(source, now))
                    .is_some_and(|value| {
                        store.ticker(&self.order.symbol).is_some_and(|t| {
                            value
                                == match source {
                                    StopTriggerType::LastPrice => t.last,
                                    StopTriggerType::MarkPrice => t.mark,
                                    StopTriggerType::IndexPrice => t.index,
                                }
                        })
                    })
            })
    }

    /// The replacement's final Claim: the proven-cancelled original may only have
    /// changed status, so a fill or change learned after the cancel proof refuses it.
    /// A row that has since left the Store keeps its proven zero-execution cancel.
    pub(super) fn check_replacement(&self, store: &Store) -> Result<(), VenueError> {
        let Some(current) = store.order(&self.order.id) else {
            return Ok(());
        };
        let mut expected = self.order.clone();
        expected.status = current.status;
        expected.last_update = current.last_update;
        // A late link is reported at completion; it cannot veto the captured successor.
        expected.parent_id = current.parent_id.clone();
        if *current != expected
            || current.status != OrderStatus::Canceled
            || current.filled != 0.0
            || current.remaining != current.amount
        {
            let mut error = not_sent(format!(
                "Your {} replacement was not placed: the cancelled order changed or filled",
                self.order.symbol
            ))
            .kind(ErrorKind::InvalidInput);
            error.presents = true;
            return Err(error);
        }
        Ok(())
    }
    pub(super) fn check(
        &self,
        store: &Store,
        references: &HashMap<String, References>,
        now: f64,
    ) -> Result<(), VenueError> {
        let refuse = |cause: &str| {
            let mut error = safe_cex_engine::protective_amend::refused(Some(format!(
                "Your {} stop was not changed: {cause}",
                self.order.symbol
            )));
            error.presents = true;
            error
        };
        let current = store
            .order(&self.order.id)
            .ok_or_else(|| refuse("order changed"))?;
        if *current != self.order || current.filled != 0.0 || current.remaining != current.amount {
            return Err(refuse("order changed or filled"));
        }
        if self.closing {
            let side = if self.order.side == OrderSide::Sell {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            if !store.positions().iter().any(|p| {
                p.symbol == self.order.symbol
                    && p.side == side
                    && p.contracts.is_finite()
                    && p.contracts > 0.0
            }) {
                return Err(refuse(
                    "protected position is no longer on that side. Refresh and check your positions before editing it.",
                ));
            }
        }
        if let Some(trigger) = self.trigger {
            let source = self.source.ok_or_else(|| refuse("reference stale"))?;
            let reference = references
                .get(&self.order.symbol)
                .and_then(|r| r.get(source, now))
                .filter(|value| {
                    store.ticker(&self.order.symbol).is_some_and(|t| {
                        *value
                            == match source {
                                StopTriggerType::LastPrice => t.last,
                                StopTriggerType::MarkPrice => t.mark,
                                StopTriggerType::IndexPrice => t.index,
                            }
                    })
                })
                .ok_or_else(|| refuse("reference stale"))?;
            let crossed = match (self.kind, self.order.side) {
                (OrderType::StopLoss, OrderSide::Sell)
                | (OrderType::TakeProfit, OrderSide::Buy) => trigger >= reference,
                _ => trigger <= reference,
            };
            if crossed {
                return Err(refuse("replacement trigger would execute immediately"));
            }
        }
        Ok(())
    }
}

impl Trading {
    pub(crate) fn observe_reference(
        &mut self,
        symbol: &str,
        source: StopTriggerType,
        value: f64,
        now: f64,
    ) {
        if let Some(receipt) = self.references.get_mut(symbol) {
            receipt.observe(source, value, now);
        } else {
            let mut receipt = References::default();
            receipt.observe(source, value, now);
            self.references.insert(symbol.to_owned(), receipt);
        }
    }

    // Every destructive managed attempt, including a re-sign, checks the same snapshot.
    // No scheduling or mutation is permitted in the final Claim veto.
    pub(crate) fn protective_release(
        &self,
        store: &Store,
        request: &Request,
        release: &HttpRelease,
    ) -> Result<(), VenueError> {
        let job = self
            .jobs
            .get(&request.command)
            .filter(|r| r.plan.owner() == request.plan.owner())
            .map(|r| &r.job);
        if let Call::Cancel {
            ids,
            link: Some(cascade::Link::Leg(index, kind)),
            ..
        } = &request.call
        {
            let facts =
                cascade::LegFacts::gather(request.command, &self.jobs, &self.links, &self.moves);
            let confirmed = ids.len() == 1
                && job
                    .and_then(|job| job.cascade.as_ref())
                    .is_some_and(|cascade| cascade.confirms_leg(*index, *kind, &ids[0], &facts));
            if !confirmed {
                return Err(not_sent(
                    "BingX protection changed; pending leg cancel not sent. Check your open orders.",
                ));
            }
        }
        // A replaced order's confirmation read writes nothing (TEAL-510).
        if !request.confirms_protection()
            && job
                .filter(|job| !job.cancelled)
                .and_then(|job| job.amend_source.as_ref())
                .is_some_and(|id| {
                    self.native_protection.contains(id) || self.unconfirmed_protection.contains(id)
                })
        {
            return Err(not_sent(
                "BingX linked protection was observed during amendment; pending write not sent. Check the order and protection.",
            ));
        }
        // The put-back sends the stop without its links, so doubt that arrives while it is
        // queued stops it; an omission a read already settled is no doubt (EK1).
        if !request.confirms_protection()
            && job.is_some_and(|job| {
                job.restoring.is_some()
                    && (job.attachment_evidence
                        || job.attachment_unconfirmed && !job.attachment_reproved
                        || job
                            .source_in_doubt(&self.native_protection, &self.unconfirmed_protection))
            })
        {
            return Err(not_sent(
                "BingX linked protection was observed while the old order was being put back; put-back not sent",
            ));
        }
        if request.banded {
            job.and_then(|job| job.band.as_ref())
                .ok_or_else(|| not_sent("Limit price band proof is no longer available"))?
                .check(self, store, release.time.raw_ms)?;
        }
        if !request.protective && !request.replacement {
            return Ok(());
        }
        let guard = job
            .and_then(|job| job.guard.as_ref())
            .ok_or_else(|| not_sent("Protective edit guard is no longer available"))?;
        if request.replacement {
            return guard.check_replacement(store);
        }
        guard.check(store, &self.references, release.time.raw_ms)
    }
}

impl Job {
    /// A limit order's move; a stop's own parent link is no TP/SL on it.
    pub(super) fn moves_limit(&self) -> bool {
        self.replaces_order.is_some()
            || self
                .guard
                .as_ref()
                .is_some_and(|guard| guard.kind == OrderType::Limit)
    }
    /// Whether the amended order has a TP/SL link, or may have one no read has ruled out.
    pub(super) fn source_in_doubt(
        &self,
        linked: &HashSet<String>,
        unconfirmed: &HashSet<String>,
    ) -> bool {
        self.amend_source.as_ref().is_some_and(|id| {
            linked.contains(id) || (unconfirmed.contains(id) && !self.attachment_reproved)
        })
    }
    /// The placed-replacement warning, naming why protection stayed unconfirmed (F94).
    pub(super) fn replaced_unconfirmed(&self, fallback: Option<&str>) -> String {
        let cause = self.attachment_cause.as_deref().or(fallback);
        if self.restoring.is_some() {
            return NOT_REPLACED_UNCONFIRMED.into();
        }
        if self.restored {
            let because = cause.map_or_else(String::new, |cause| format!(" because {cause}"));
            return format!(
                "{}. Attached protection could not be confirmed{because}. Check open orders and TP/SL.",
                self.put_back_words(true)
            );
        }
        if self.moved_protection == Some(MovedProtection::Gone) {
            return REPLACED_WITHOUT.into();
        }
        match cause {
            Some(cause) => {
                REPLACED_UNCONFIRMED.replace("; check", &format!(" because {cause}; check"))
            }
            None => REPLACED_UNCONFIRMED.into(),
        }
    }
    /// What a put-back did. "Unchanged" only for BingX's own copy whose TP/SL is not in doubt.
    pub(super) fn put_back_words(&self, doubt: bool) -> String {
        let (symbol, what) = match &self.replaces_cancelled {
            Some((symbol, _, OrderType::TakeProfit)) => (symbol.as_str(), "take profit"),
            Some((symbol, ..)) => (symbol.as_str(), "stop"),
            None => ("order", "stop"),
        };
        let state = if self.restore_change.is_none() && !doubt {
            "is unchanged"
        } else {
            "did not move"
        };
        let change = self.restore_change.as_deref().unwrap_or_default();
        if let Some(reason) = &self.unsent {
            let reason = &reason.message;
            return format!("{reason}; your original order was put back{change}");
        }
        format!(
            "Your {symbol} {what} {state}: its replacement was refused, so the old {what} was put back as a new order{change}"
        )
    }
    pub(super) fn unknown_words(&self) -> Option<String> {
        self.guard.as_ref().map(|guard| {
            format!(
                "{UNKNOWN_WORDS}. Your {} order change was not confirmed; check protection before re-placing it",
                guard.order.symbol
            )
        })
    }
    /// After a confirmed cancel the original is put back once when its replacement was refused
    /// (EK1) or never left; a put-back that fails, or none, leaves the user to re-place.
    /// Only then is it Unprotected; a lost or unclear placement may be resting.
    pub(super) fn protection_error(&self, mut error: VenueError) -> VenueError {
        let Some(guard) = &self.guard else {
            return error;
        };
        error.presents = true;
        if !matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected)) {
            error.protection = None;
            error.message = self.unknown_words().unwrap();
        } else {
            error.protection = Some(Protection::Unprotected);
            if self.unsent.is_some() {
                error.message += "; protection is not in place; re-place it now";
                return error;
            }
            error.message = format!(
                "Your {} position is unprotected: the original order was cancelled and its replacement was refused; re-place protection. {}",
                guard.order.symbol, error.message
            );
        }
        error
    }
}

impl Run {
    /// Whether the next call is a placement.
    pub(super) fn owes_placement(&self) -> bool {
        (self.job.steps.front()).is_some_and(|step| matches!(step.call, Call::Place))
    }

    /// Whether `error` says the first placement after a confirmed cancel never left.
    pub(super) fn unsent_after_cancel(&self, call: &Call, error: &VenueError) -> bool {
        matches!(call, Call::Place)
            && self.job.cancelled
            && self.native_ids.is_empty()
            && error.outcome == Some(Outcome::NotSent)
    }

    /// Makes the old order the next call when its replacement never left. Not while its TP/SL
    /// is in doubt: the engine admits no read after an unsent write, so nothing could settle it.
    pub(super) fn put_back_unsent(
        &mut self,
        store: &Store,
        call: &Call,
        error: &VenueError,
    ) -> bool {
        if !self.unsent_after_cancel(call, error) || self.job.restoring.is_some() {
            return false;
        }
        self.job.unsent = Some(error.clone());
        let unchanged =
            (self.job.guard.as_ref()).is_some_and(|guard| guard.check_replacement(store).is_ok());
        if !unchanged || self.job.attachment_evidence || self.job.attachment_unconfirmed {
            return false;
        }
        let Some(step) = self.job.restore.take() else {
            return false;
        };
        self.job.restoring = Some(error.message.clone());
        self.job.steps.clear();
        self.job.steps.push_back(step);
        true
    }

    /// The result of a placement that never left after a confirmed cancel; any other error is
    /// unchanged. A put-back keeps the reason it was owed.
    pub(super) fn never_sent(&mut self, call: &Call, mut error: VenueError) -> VenueError {
        if !self.unsent_after_cancel(call, &error) {
            return error;
        }
        if let Some(first) = self.job.restoring.take() {
            error.message = format!(
                "{first}; restoring the original order couldn’t be prepared: {}",
                error.message
            );
        } else {
            self.job.unsent.get_or_insert_with(|| error.clone());
        }
        self.job.protection_error(error)
    }

    /// The result when the engine won't go on from an answered call. A placement still owed
    /// after a confirmed cancel never left; anything else is unknown.
    pub(super) fn unsettled(&mut self, reason: VenueError, words: &str) -> VenueError {
        if self.error.is_none()
            && self.owes_placement()
            && self.unsent_after_cancel(&Call::Place, &reason)
        {
            return self.never_sent(&Call::Place, reason);
        }
        unknown(words)
    }
}

/// Auth refusals of a later ordered write (the placement after a cancel): never resent.
pub(super) const LATER_WRITE_AUTH: safe_cex_engine::classify::CodeTable =
    safe_cex_engine::classify::CodeTable {
        rows: &[
            safe_cex_engine::classify::Row {
                key: safe_cex_engine::classify::Key::Int(100001),
                verdict: Verdict::Refused(ErrorKind::AuthInvalid),
                only: None,
            },
            safe_cex_engine::classify::Row {
                key: safe_cex_engine::classify::Key::Int(109400),
                verdict: Verdict::Refused(ErrorKind::InvalidInput),
                only: None,
            },
            safe_cex_engine::classify::Row {
                key: safe_cex_engine::classify::Key::Int(100421),
                verdict: Verdict::Refused(ErrorKind::InvalidInput),
                only: None,
            },
        ],
        success: &[],
        unlisted: Verdict::Unknown(None),
        status: &[],
    };

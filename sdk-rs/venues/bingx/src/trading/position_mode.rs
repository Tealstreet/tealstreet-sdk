//! The account's position mode, as writes may trust it (TEAL-1164): an unread or
//! refused mode is unknown, never one-way, and is read before a side is chosen.
use super::*;
use safe_cex_engine::model::Market;
use safe_cex_engine::request_context::plan::{CallTerms, RetryWindow};
use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy};

/// BingX names the account's real mode when a write used the other one's side.
pub(super) fn refused_for_mode(code: i64, message: &str) -> bool {
    let wrong_side =
        message.starts_with("In the Hedge mode,") || message.starts_with("In the One-way mode,");
    let non_crypto = "non-crypto symbol with one-way mode not support openapi";
    (code == 109400 && wrong_side)
        || (code != 0 && message.to_ascii_lowercase().contains(non_crypto))
}

/// The leverage change behind a job, to repeat once with the side of a re-read mode.
pub(super) struct LeverageChange {
    symbol: String,
    leverage: f64,
    side: Option<PositionSide>,
    /// BingX's refusal of the one-way side: nothing was set.
    refusal: Option<VenueError>,
    /// `Trading::mode_writes` when the re-read was sent.
    mode_writes: u64,
}
impl LeverageChange {
    pub(super) fn new(symbol: &str, leverage: f64, side: Option<PositionSide>) -> Self {
        Self {
            symbol: symbol.into(),
            leverage,
            side,
            refusal: None,
            mode_writes: 0,
        }
    }
    pub(super) fn repeats(&self) -> bool {
        self.refusal.is_some()
    }
}

/// A command held until the mode it needs is read.
pub struct ModeRead {
    entry: Entry,
    context: Context,
    command: Command,
    mode_writes: u64,
}
impl ModeRead {
    pub(crate) fn reject(&self, cx: &mut Cx<'_, Pending>, cause: &str) {
        let mut error = not_sent(format!(
            "BingX’s position mode couldn’t be read, so nothing was sent. Try again in a moment. ({cause})"
        ));
        error.presents = true;
        self.entry.reject(cx, error);
    }
}

fn answer(response: Response<'_>) -> Result<bool, String> {
    band::accepted(response)?;
    serde_json::from_str::<crate::wire::ModeEnvelope>(response.body)
        .map_err(|error| format!("invalid BingX response: {error}"))?
        .data
        .dual
        .ok_or_else(|| "BingX’s answer was blank".into())
}

impl Trading {
    pub(crate) fn set_mode_known(&mut self, known: bool) {
        self.mode_known = known;
        self.mode_change = None;
    }

    /// What this engine's own writes proved about the mode since last asked.
    pub(crate) fn take_mode_change(&mut self) -> Option<bool> {
        self.mode_change.take()
    }

    fn mode_trusted(&self) -> bool {
        self.mode_known && self.mode_change != Some(false)
    }

    /// The mode a finished read leaves in force: its own answer, unless a mode write
    /// completed after it was sent, whose result is newer.
    fn settle_mode(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mode_writes: u64,
        response: Response<'_>,
    ) -> Result<bool, String> {
        if mode_writes != self.mode_writes {
            return if self.mode_trusted() {
                Ok(cx.store.hedged())
            } else {
                Err("the mode changed while it was being read".into())
            };
        }
        let hedged = answer(response)?;
        self.learn_mode(cx, hedged);
        Ok(hedged)
    }

    pub(super) fn learn_mode(&mut self, cx: &mut Cx<'_, Pending>, hedged: bool) {
        self.mode_known = true;
        self.mode_change = Some(true);
        cx.store.set_hedged(hedged);
        cx.hold_setting(SettingKey::Hedged);
    }

    /// A data source may repeat the refused mode, so the doubt outlasts its frames.
    pub(super) fn doubt_mode(&mut self) {
        self.mode_known = false;
        self.mode_change = Some(false);
    }

    /// Whether `command` picks a side or reduce-only flag from a mode nobody has read,
    /// one the order it moves contradicts, or a one-way mode that would refuse its market.
    pub(super) fn needs_mode(&self, cx: &Cx<'_, Pending>, command: &Command) -> bool {
        let known = self.mode_trusted();
        let refuses =
            |symbol: &str| !cx.store.hedged() && cx.store.market(symbol).is_some_and(hedge_only);
        match command {
            Command::PlaceOrders { orders, .. } => {
                !known || orders.iter().any(|order| refuses(&order.symbol))
            }
            Command::SetLeverage { .. } => !known,
            Command::AmendOrder {
                id, price: Some(_), ..
            } => {
                !known
                    || self.observed.get(id).is_some_and(|seen| {
                        contradicts(&seen.position_side, cx.store.hedged())
                            || refuses(&seen.order.symbol)
                    })
            }
            _ => false,
        }
    }

    pub(super) fn read_mode(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: &Credentials,
        entry: Entry,
        command: Command,
    ) {
        let Entry::Preflight(owner, credential) = &entry else {
            return;
        };
        let context = match cx.preflight_read_context(
            owner,
            Policy {
                operation: Operation::Read,
                credential: Some(credential.clone()),
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
            CallTerms {
                wait_ms: 0,
                timeout_ms: 20_000,
                attempts: 1,
                retry_window: RetryWindow::FreshAttempt,
            },
        ) {
            Ok(context) => context,
            Err(error) => {
                entry.reject(cx, error.venue_error().outcome(Outcome::NotSent));
                return;
            }
        };
        let recipe = crate::sign::dispatch::Http::new(
            credentials.primary.clone(),
            Method::Get,
            crate::paths::POSITION_MODE,
            Params::new(),
        );
        let (url, _, body) = recipe.unsigned();
        let read = ModeRead {
            entry,
            context: context.clone(),
            command,
            mode_writes: self.mode_writes,
        };
        if let Err((Pending::PositionMode(read), error)) = cx.request_signed_managed(
            context,
            None,
            Method::Get,
            url,
            body,
            Box::new(recipe),
            Pending::PositionMode(Box::new(read)),
        ) {
            read.reject(cx, &error.venue_error().message);
        }
    }

    pub(crate) fn mode_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        read: ModeRead,
        response: Response<'_>,
    ) {
        let Entry::Preflight(owner, _) = &read.entry else {
            return;
        };
        if cx
            .validate_preflight_delivery(owner, &read.context)
            .is_err()
        {
            return;
        }
        if let Err(cause) = self.settle_mode(cx, read.mode_writes, response) {
            return read.reject(cx, &cause);
        }
        if let Err(error) = cx.finish_preflight_call(owner, &read.context) {
            read.entry
                .reject(cx, error.venue_error().outcome(Outcome::NotSent));
            return;
        }
        self.run_command(cx, credentials, read.entry, read.command, |_| {});
    }

    /// BingX refused the one-way side before setting anything: re-read the mode
    /// inside the same Plan. False when this refusal is final.
    pub(super) fn reread_mode(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        request: &Request,
        error: &VenueError,
    ) -> bool {
        if error.outcome != Some(Outcome::Rejected) || !request.call.sets_one_way_leverage() {
            return false;
        }
        let Some(run) = self
            .jobs
            .get_mut(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        else {
            return false;
        };
        let Some(change) = run.job.leverage.as_mut().filter(|c| c.refusal.is_none()) else {
            return false;
        };
        change.refusal = Some(error.clone());
        change.mode_writes = self.mode_writes;
        run.writes
            .record_failure(request.write, &request.call, error.clone());
        run.job.steps.push_back(Step {
            receipts: Vec::new(),
            method: Method::Get,
            path: crate::paths::POSITION_MODE,
            params: Params::new(),
            call: Call::ReadMode,
            role: None,
        });
        if Self::settle_call(cx, run, request).is_err() {
            run.job.steps.clear();
            return false;
        }
        self.advance(cx, credentials, request.command);
        true
    }

    fn leverage_change(&self, request: &Request) -> Option<&LeverageChange> {
        self.jobs
            .get(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
            .and_then(|run| run.job.leverage.as_ref())
    }

    /// Repeats the refused leverage change only on a hedge mode BingX just reported.
    pub(super) fn mode_reread(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        request: Request,
        response: Response<'_>,
    ) {
        let sent_at = self
            .leverage_change(&request)
            .map_or(self.mode_writes, |change| change.mode_writes);
        let hedged = self.settle_mode(cx, sent_at, response);
        let repeat = self
            .leverage_change(&request)
            .filter(|_| hedged == Ok(true))
            .map(|change| self.leverage(cx, &change.symbol, change.leverage, change.side));
        let Some(run) = self
            .jobs
            .get_mut(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        else {
            let _ = cx.finish_plan_call(&request.plan, &request.slot, &request.context);
            return;
        };
        match repeat {
            Some(Ok(job)) => {
                run.writes = Journals::new(&job.steps);
                run.job.steps = job.steps;
                run.job.sets_both_hedged_sides = job.sets_both_hedged_sides;
            }
            _ => run.error = run.job.mode_refusal(),
        }
        if Self::settle_call(cx, run, &request).is_err() {
            let error = run.failure(
                run.job
                    .mode_refusal()
                    .unwrap_or_else(|| unknown("BingX follow-up settlement refused")),
            );
            let _ = cx.fail_plan(&request.plan, error);
            return;
        }
        self.advance(cx, credentials, request.command);
    }
}

impl Call {
    fn sets_one_way_leverage(&self) -> bool {
        matches!(self, Self::Leverage { side: None, .. })
    }
}

impl Job {
    pub(super) fn mode_refusal(&self) -> Option<VenueError> {
        self.leverage.as_ref()?.refusal.clone()
    }
}

/// BingX takes API orders on a non-crypto contract (`<NAME>USD-USDT`) only in hedge mode.
fn hedge_only(market: &Market) -> bool {
    let contract = market.id.split('-').next().unwrap_or(&market.base);
    contract.to_ascii_uppercase().ends_with("USD")
}

/// Whether BingX would take any new order on this market in this mode.
pub(super) fn takes_orders(market: &Market, hedged: bool) -> Result<(), &'static str> {
    if !market.active {
        return Err("Market is not active");
    }
    if !hedged && hedge_only(market) {
        return Err("BingX OpenAPI requires Hedged position mode for non-crypto symbols");
    }
    Ok(())
}

/// An open order names BOTH exactly on a one-way account.
pub(super) fn contradicts(position_side: &str, hedged: bool) -> bool {
    match position_side {
        "BOTH" => hedged,
        "LONG" | "SHORT" => !hedged,
        _ => false,
    }
}

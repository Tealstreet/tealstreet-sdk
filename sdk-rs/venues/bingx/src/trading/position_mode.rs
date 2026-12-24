//! The account's position mode, as writes may trust it (TEAL-1164): an unread or
//! refused mode is unknown, never one-way, and is read before a side is chosen.
use super::*;
use safe_cex_engine::model::Market;
use safe_cex_engine::request_context::plan::{CallTerms, RetryWindow};
use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy};

/// BingX names the account's real mode when a write used the other one's side.
pub(super) fn refused_for_mode(code: i64, message: &str) -> bool {
    code == 109400
        && (message.starts_with("In the Hedge mode,")
            || message.starts_with("In the One-way mode,"))
}

/// The leverage change behind a job, to repeat once with the side of a re-read mode.
pub(super) struct LeverageChange {
    symbol: String,
    leverage: f64,
    side: Option<PositionSide>,
    /// BingX's refusal of the one-way side: nothing was set.
    refusal: Option<VenueError>,
}
impl LeverageChange {
    pub(super) fn new(symbol: &str, leverage: f64, side: Option<PositionSide>) -> Self {
        Self {
            symbol: symbol.into(),
            leverage,
            side,
            refusal: None,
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
        .map(|mode| mode.data.dual)
        .map_err(|error| format!("invalid BingX response: {error}"))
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

    pub(super) fn learn_mode(&mut self, cx: &mut Cx<'_, Pending>, hedged: bool) {
        self.mode_known = true;
        self.mode_change = Some(true);
        cx.store.set_hedged(hedged);
        cx.hold_setting(SettingKey::Hedged);
    }

    /// A data source may repeat the refused mode, so the doubt outlasts its frames.
    pub(super) fn doubt_mode(&mut self) {
        self.mode_change = Some(false);
    }

    /// Whether `command` picks a side or reduce-only flag from a mode nobody has read,
    /// one the order it moves contradicts, or a one-way mode that would refuse its market.
    pub(super) fn needs_mode(&self, cx: &Cx<'_, Pending>, command: &Command) -> bool {
        let known = self.mode_known && self.mode_change != Some(false);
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
        let hedged = match answer(response) {
            Ok(hedged) => hedged,
            Err(cause) => return read.reject(cx, &cause),
        };
        self.learn_mode(cx, hedged);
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

    /// Repeats the refused leverage change only on a hedge mode BingX just reported.
    pub(super) fn mode_reread(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        request: Request,
        response: Response<'_>,
    ) {
        let hedged = answer(response);
        if let Ok(hedged) = hedged {
            self.learn_mode(cx, hedged);
        }
        let change = self
            .jobs
            .get(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
            .and_then(|run| run.job.leverage.as_ref());
        let repeat = change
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
pub(super) fn hedge_only(market: &Market) -> bool {
    let contract = market.id.split('-').next().unwrap_or(&market.base);
    contract.to_ascii_uppercase().ends_with("USD")
}

/// An open order names BOTH exactly on a one-way account.
pub(super) fn contradicts(position_side: &str, hedged: bool) -> bool {
    match position_side {
        "BOTH" => hedged,
        "LONG" | "SHORT" => !hedged,
        _ => false,
    }
}

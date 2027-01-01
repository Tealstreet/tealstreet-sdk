//! A leverage or margin change that has been sent waits for its answer beside the queue. Only
//! orders that could open a position in its own coin wait with it; everything else goes on.
use super::*;
use safe_cex_engine::request_context::HttpOwnerRetirement;

/// The sent change, and the market it changes.
pub(super) struct SentSetting {
    pub(super) job: Job,
    symbol: String,
}

/// What a sent change without a proven answer leaves unknown about its market.
#[derive(Clone, Copy, Default)]
pub(super) struct Unconfirmed {
    leverage: bool,
    margin: bool,
}

impl Job {
    /// The market whose leverage or margin mode this still has to change.
    pub(super) fn setting_symbol(&self) -> Option<&str> {
        self.steps.iter().find_map(|step| match step {
            Step::Leverage { symbol, .. } => Some(symbol.as_str()),
            _ => None,
        })
    }
    pub(super) fn changes_setting(&self) -> bool {
        self.setting_symbol().is_some()
    }
    /// Whether this could open or grow a position in `symbol`, an amend of such an order too.
    /// Only what Hyperliquid is told to reduce with cannot: a sized stop without that can open.
    fn may_open(&self, symbol: &str, closes: beside::Closes<'_>) -> bool {
        let may_open = |order: &PlaceOrderOpts| order.symbol == symbol && !closes(order);
        self.steps.iter().any(|step| match step {
            Step::Place(order) => may_open(order),
            Step::Places(orders) => orders.iter().any(may_open),
            Step::Modify { opts, .. } => may_open(opts),
            _ => false,
        })
    }
}

impl Hyperliquid {
    /// The sent change leaves the queue's one active place; its answer finds it by its context.
    pub(super) fn step_aside(&mut self, cx: &mut Cx<'_, Pending>, symbol: String) {
        self.trading.setting = self
            .trading
            .active
            .take()
            .map(|job| SentSetting { job, symbol });
        self.trading.inflight = false;
        self.pump_trades(cx);
    }
    pub(super) fn takes_setting_slot(&self, request: &Request) -> bool {
        self.trading
            .setting
            .as_ref()
            .is_some_and(|setting| setting.job.sent(request))
    }
    /// Whether `job`, which has `older` queued before it, waits for a leverage or margin change:
    /// another change does, and an order that may open a position in the coin of a change that
    /// was asked for first.
    pub(super) fn setting_holds<'a>(
        &self,
        job: &Job,
        mut older: impl Iterator<Item = &'a Job>,
    ) -> bool {
        let sent = self
            .trading
            .setting
            .as_ref()
            .map(|setting| setting.symbol.as_str());
        let lost = self.trading.setting_lost.as_deref();
        let closes = |order: &PlaceOrderOpts| self.sent_reduce_only(order);
        (sent.is_some() && job.setting_symbol().is_some())
            || sent
                .into_iter()
                .chain(lost)
                .any(|symbol| job.may_open(symbol, &closes))
            || older.any(|older| {
                older
                    .setting_symbol()
                    .is_some_and(|symbol| job.may_open(symbol, &closes))
            })
    }
    /// Ends the orders that waited for a change nobody confirmed: they were asked for with
    /// that setting, and nobody knows which one is in force.
    pub(super) fn refuse_held_opens(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(symbol) = self.trading.setting_lost.take() else {
            return;
        };
        let queue = std::mem::take(&mut self.trading.queue);
        let closes = |order: &PlaceOrderOpts| self.sent_reduce_only(order);
        let (held, queue): (VecDeque<Job>, VecDeque<Job>) = queue
            .into_iter()
            .partition(|job| job.may_open(&symbol, &closes));
        self.trading.queue = queue;
        for job in held {
            let error = not_sent(SETTING_UNCONFIRMED).kind(ErrorKind::Timeout);
            self.finish_trade_owner(cx, &job, Err(error), UnknownReporter::Venue);
        }
    }
    /// The engine retired the sent change itself, without a word to the venue.
    pub(super) fn retire_setting(&mut self, retired: &HttpOwnerRetirement) {
        let Some(mut setting) = self.trading.setting.take_if(|setting| {
            setting
                .job
                .custody
                .as_ref()
                .and_then(|custody| custody.plan())
                .is_some_and(|plan| retired.matches_plan(plan))
        }) else {
            return;
        };
        let timer = setting
            .job
            .custody
            .as_mut()
            .and_then(|custody| custody.take_intent_timer());
        self.trading.retired_intent_timers.extend(timer);
        self.trading.retired_unstamped = true;
        self.trading.setting_lost = Some(setting.symbol);
    }
    /// What `retire_setting` could not do without a `Cx`.
    pub(crate) fn settle_retired_setting(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(symbol) = self.trading.setting_lost.clone() {
            self.refuse_held_opens(cx);
            self.reread_setting(cx, &symbol);
            self.pump_trades(cx);
        }
    }
    /// A page also asks its source, whose frames would otherwise put the old value back.
    pub(super) fn reread_setting(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        if cx.frame_fed() {
            ask_source_settings(cx, symbol);
        }
        self.refresh_uncertain_settings(cx, symbol);
    }
    /// Runs the ordinary settlement on the change, then gives the active place back.
    pub(super) fn settle_setting(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        settle: impl FnOnce(&mut Self, &mut Cx<'_, Pending>),
    ) {
        let active = self.trading.set_aside();
        self.trading.inflight = true;
        self.trading.active = self.trading.setting.take().map(|setting| setting.job);
        self.trading.settling = true;
        settle(self, cx);
        self.trading.settling = false;
        debug_assert!(
            self.trading.active.is_none(),
            "a settled change must have ended"
        );
        self.trading.inflight = false;
        if let Some(active) = active {
            self.trading.put_back(active);
        }
        self.refuse_held_opens(cx);
        self.pump_trades(cx);
    }
    pub(super) fn setting_sent(&mut self, symbol: &str, margin: bool) {
        let entry = self
            .trading
            .uncertain_settings
            .entry(symbol.into())
            .or_default();
        entry.leverage |= !margin;
        entry.margin |= margin;
    }
    /// The change proved to have no effect: only what was unknown before it still is.
    pub(super) fn setting_refused(&mut self, symbol: &str, before: Option<Unconfirmed>) {
        match before {
            Some(before) => {
                self.trading
                    .uncertain_settings
                    .insert(symbol.into(), before);
            }
            None => self.settings_reconciled(symbol),
        }
    }
    /// HL takes leverage and margin mode in one action, so a change needs the other value
    /// known: `refresh_uncertain_settings` reads both back. A page may have no address to read
    /// them with, so there a change that replaces the unknown value need not wait.
    pub(super) fn setting_blocked(&self, cx: &Cx<'_, Pending>, symbol: &str, margin: bool) -> bool {
        self.trading
            .uncertain_settings
            .get(symbol)
            .is_some_and(|unknown| {
                let other = if margin {
                    unknown.leverage
                } else {
                    unknown.margin
                };
                !cx.frame_fed() || other
            })
    }
}

const SETTING_UNCONFIRMED: &str = "This order wasn’t sent, because Hyperliquid hasn’t confirmed the leverage or margin mode change before it. Check the setting, then place the order again.";

/// Why a change was refused while the other half of the setting is unknown.
pub(super) fn blocked_text(page: bool, margin: bool) -> String {
    if !page {
        return "Hyperliquid’s settings update hasn’t been confirmed. Wait for the account to refresh before changing settings again.".into();
    }
    let other = if margin { "leverage" } else { "margin mode" };
    format!(
        "Hyperliquid hasn’t confirmed the last {other} change. Try again in a moment, or set the {other} again first."
    )
}

/// The host asks the data source to read its settings again on this event.
pub(super) fn ask_source_settings(cx: &mut Cx<'_, Pending>, symbol: &str) {
    cx.event(
        Level::Info,
        code::SETTINGS_HELD,
        "Asking the data source to re-read an unconfirmed setting",
        vec![("symbol", Value::Str(symbol.to_owned()))],
    );
}

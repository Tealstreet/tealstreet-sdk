//! A leverage or margin change that has been sent waits for its answer beside the queue, so
//! no order, and above all no closing order, waits behind it.
use super::*;
use safe_cex_engine::setting_holds::HOLD_MS;

/// What a sent change without a proven answer leaves unknown about its market.
#[derive(Clone, Copy, Default)]
pub(super) struct Unconfirmed {
    leverage: bool,
    margin: bool,
    at: f64,
}

impl Job {
    pub(super) fn changes_setting(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step, Step::Leverage { .. }))
    }
}

impl Hyperliquid {
    /// The sent change leaves the queue's one active place; its answer finds it by its context.
    pub(super) fn step_aside(&mut self, cx: &mut Cx<'_, Pending>) {
        self.trading.setting = self.trading.active.take();
        self.trading.inflight = false;
        self.pump_trades(cx);
    }
    pub(super) fn takes_setting_slot(&self, request: &Request) -> bool {
        self.trading
            .setting
            .as_ref()
            .is_some_and(|job| job.sent(request))
    }
    /// Runs the ordinary settlement on the change, then gives the active place back.
    pub(super) fn settle_setting(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        settle: impl FnOnce(&mut Self, &mut Cx<'_, Pending>),
    ) {
        let active = self.trading.active.take();
        let inflight = std::mem::replace(&mut self.trading.inflight, true);
        let waits = (
            self.trading.builder_wait.take(),
            self.trading.amend_wait.take(),
            self.trading.amend_retry.take(),
        );
        self.trading.active = self.trading.setting.take();
        self.trading.settling = true;
        settle(self, cx);
        self.trading.settling = false;
        self.trading.active = active;
        self.trading.inflight = inflight;
        (
            self.trading.builder_wait,
            self.trading.amend_wait,
            self.trading.amend_retry,
        ) = waits;
        self.pump_trades(cx);
    }
    pub(super) fn setting_sent(&mut self, now: f64, symbol: &str, margin: bool) {
        let entry = self
            .trading
            .uncertain_settings
            .entry(symbol.into())
            .or_default();
        entry.leverage |= !margin;
        entry.margin |= margin;
        entry.at = now;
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
    /// known. A frame-fed page never re-reads them itself: its source may report no change
    /// at all, so there the wait has an end, and a change that replaces the unknown value
    /// need not wait.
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
                !cx.frame_fed() || (other && cx.now - unknown.at < HOLD_MS)
            })
    }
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

//! Hyperliquid takes leverage and margin mode in one action, so a change of one also sends the
//! other. The other is read from the account just before, never taken from what was last heard.
//! The change waits for that read in the queue, where everything that need not wait passes it.
use super::*;
use crate::setup_problem::CHANGE_NOT_SENT;

/// For this long after a confirmed change a read that shows something else may predate it. It is
/// also how old an answer may get before it is read again.
const FRESH_MS: f64 = 2_000.;
const AGAIN_MS: f64 = 300.;

pub(super) enum SettingRead {
    /// It would be refused, or gives no half away. Judged again when its turn comes: what refuses it
    /// may be the change before it.
    Unneeded,
    /// Read once nothing before it can change the setting any more.
    Due,
    Reading {
        read: AmendRead,
        timer: TimerId,
        again: Option<TimerId>,
        /// The wait before the next try. It doubles, so it also tells that an answer was doubted.
        wait: f64,
    },
    /// The change is complete, with what the account had then.
    Known { at: f64 },
}
impl SettingRead {
    pub(super) fn waiting(&self) -> bool {
        matches!(self, Self::Due | Self::Reading { .. })
    }
    fn is(&self, asked: AmendRead) -> bool {
        matches!(self, Self::Reading { read, .. } if *read == asked)
    }
    fn times(&self, own: TimerId) -> bool {
        matches!(self, Self::Reading { timer, again, .. } if *timer == own || *again == Some(own))
    }
}

/// A leverage or margin change as asked for: exactly one of the two is given.
pub(super) fn change(symbol: String, leverage: Option<f64>, isolated: Option<bool>) -> Step {
    Step::Leverage {
        symbol,
        margin: isolated.is_some(),
        leverage,
        isolated,
    }
}

impl Hyperliquid {
    /// Whether `step` needs the account's setting. What is refused anyway, or keeps a half that
    /// cannot differ, is not read for.
    pub(super) fn setting_read_for(
        &self,
        cx: &Cx<'_, Pending>,
        step: Option<&Step>,
    ) -> Option<SettingRead> {
        let Some(Step::Leverage {
            symbol,
            margin,
            leverage,
            isolated,
        }) = step
        else {
            return None;
        };
        let unread = !margin && self.isolated_only.contains(symbol)
            || (self.setting_refusal(cx, symbol, *margin, *leverage, *isolated)).is_some();
        Some(if unread {
            SettingRead::Unneeded
        } else {
            SettingRead::Due
        })
    }
    /// The next change in the queue, if it needs a read and nothing under way or before it could
    /// still hold it back.
    fn setting_read_due(&self, cx: &Cx<'_, Pending>) -> Option<usize> {
        let trading = &self.trading;
        if trading.setting.is_some()
            || trading.settling
            || trading.active.is_some()
            || !trading.beside.is_empty()
        {
            return None;
        }
        let index = trading.queue.iter().position(Job::changes_setting)?;
        let job = &trading.queue[index];
        let due = match job.setting_read.as_ref()? {
            SettingRead::Due => true,
            SettingRead::Reading { .. } => false,
            SettingRead::Known { at } => cx.now - at > FRESH_MS,
            SettingRead::Unneeded => {
                (self.setting_read_for(cx, job.steps.front())).is_some_and(|read| read.waiting())
            }
        };
        let held = self.held_jobs();
        let first = (trading.queue.iter().zip(&held).take(index))
            .all(|(older, held)| *held || job.independent(older));
        (due && first).then_some(index)
    }
    /// Asks the account for the half of the next change that the caller did not give.
    pub(super) fn read_next_setting(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(index) = self.setting_read_due(cx) else {
            return;
        };
        let job = &mut self.trading.queue[index];
        let Some(Step::Leverage {
            symbol,
            margin,
            leverage,
            isolated,
        }) = job.steps.front_mut()
        else {
            return;
        };
        if *margin {
            *leverage = None;
        } else {
            *isolated = None;
        }
        let symbol = symbol.clone();
        let first = self.trading.queue[index].steps.front();
        let known = self.setting_read_for(cx, first);
        if !known.as_ref().is_some_and(SettingRead::waiting) {
            self.trading.queue[index].setting_read = known;
            return;
        }
        let read = AmendRead {
            owner: self.trading.queue[index].custody.as_ref().unwrap().owner(),
            deadline: cx.now + AMEND_READ_MS,
        };
        self.trading.queue[index].setting_read = Some(SettingRead::Reading {
            read,
            timer: cx.set_timer(AMEND_READ_MS),
            again: None,
            wait: AGAIN_MS,
        });
        // A read that fails here ends the change; the caller looks at the queue next.
        self.trading.setting_asking = true;
        self.read_change_setting(cx, &symbol, read);
        self.trading.setting_asking = false;
    }
    /// The account's own setting, `(leverage, isolated)`; `None` when it could not be read.
    pub(crate) fn change_setting_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        asked: AmendRead,
        row: Option<(f64, bool)>,
    ) {
        let Some(index) = self.queued_read(|own| own.is(asked)) else {
            return;
        };
        let Some(row) = row else {
            self.refuse_unread_change(cx, index, None);
            return;
        };
        let job = &mut self.trading.queue[index];
        let Some(Step::Leverage {
            symbol,
            margin,
            leverage,
            isolated,
        }) = job.steps.front_mut()
        else {
            return;
        };
        let Some(SettingRead::Reading {
            timer, again, wait, ..
        }) = job.setting_read.as_mut()
        else {
            return;
        };
        let known = cx.store.setting(symbol).and_then(|own| {
            let isolated = own.margin_type? == MarginType::Isolated;
            Some((own.leverage, isolated))
        });
        // Once doubted, only an answer that shows the confirmed change ends the doubt.
        let doubted =
            *wait > AGAIN_MS || (self.account).setting_changed_within(symbol, cx.now, FRESH_MS);
        if doubted && known != Some(row) {
            if cx.now + *wait < asked.deadline {
                *again = Some(cx.set_timer(*wait));
                *wait *= 2.;
            } else {
                self.refuse_unread_change(cx, index, Some(ErrorKind::Timeout));
            }
            return;
        }
        if *margin {
            *leverage = Some(row.0);
        } else {
            *isolated = Some(row.1);
        }
        cx.clear_timer(*timer);
        job.setting_read = Some(SettingRead::Known { at: cx.now });
        if !self.trading.setting_asking {
            self.pump_beside(cx);
        }
    }
    /// The bound of a read, or its second try. `true` when the timer was one of these.
    pub(super) fn setting_read_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some(index) = self.queued_read(|own| own.times(timer)) else {
            return false;
        };
        let job = &mut self.trading.queue[index];
        let symbol = job.setting_symbol().map(str::to_owned);
        let Some(SettingRead::Reading { read, again, .. }) = job.setting_read.as_mut() else {
            return false;
        };
        match symbol.filter(|_| again.take_if(|own| *own == timer).is_some()) {
            Some(symbol) => {
                let read = *read;
                self.read_change_setting(cx, &symbol, read);
            }
            None => self.refuse_unread_change(cx, index, Some(ErrorKind::Timeout)),
        }
        true
    }
    /// A change that is due with no turn of its own to be read in.
    pub(crate) fn resume_setting_read(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.setting_read_due(cx).is_some() {
            self.pump_beside(cx);
        }
    }
    fn queued_read(&self, wanted: impl Fn(&SettingRead) -> bool) -> Option<usize> {
        let mut queue = self.trading.queue.iter();
        queue.position(|job| job.setting_read.as_ref().is_some_and(&wanted))
    }
    /// Without the other half nothing is sent, and the setting stays as it is.
    fn refuse_unread_change(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        index: usize,
        kind: Option<ErrorKind>,
    ) {
        let Some(job) = self.trading.queue.remove(index) else {
            return;
        };
        if let Some(SettingRead::Reading { timer, again, .. }) = &job.setting_read {
            cx.clear_timer(*timer);
            if let Some(again) = again {
                cx.clear_timer(*again);
            }
        }
        let error = not_sent(CHANGE_NOT_SENT).kind(kind.unwrap_or(ErrorKind::Network));
        self.finish_trade_owner(cx, &job, Err(error), UnknownReporter::Venue);
        if !self.trading.setting_asking {
            self.pump_beside(cx);
        }
    }
    /// Why a change cannot be sent whatever the account has now.
    pub(super) fn setting_refusal(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: &str,
        margin: bool,
        leverage: Option<f64>,
        isolated: Option<bool>,
    ) -> Option<String> {
        if self.setting_blocked(cx, symbol, margin) {
            return Some(setting_slot::blocked_text(cx.frame_fed(), margin));
        }
        let Some(market) = cx.store.market(symbol) else {
            return Some("Market not found".into());
        };
        // The source lists the account's settings first; until then the account is not known here.
        if cx.frame_fed() && self.has_setting(market) && cx.store.setting(symbol).is_none() {
            return Some("Hyperliquid settings have not arrived from the data source yet".into());
        }
        if isolated == Some(false) && self.isolated_only.contains(symbol) {
            return Some(format!(
                "{symbol} supports isolated margin only on Hyperliquid"
            ));
        }
        let max = market.limits.leverage.max;
        leverage
            .is_some_and(|leverage| {
                !leverage.is_finite() || leverage < 1.0 || leverage > max || leverage.fract() != 0.0
            })
            .then(|| "Invalid Hyperliquid leverage".into())
    }
}

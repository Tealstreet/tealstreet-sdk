//! TS: the web host's `apps/web/src/order/enforcedRiskPlannedStops.ts` and `holdStopAsPlanned` (TEAL-465,
//! design §5.5 and Q8). A stop placed while the side it guards is proven flat is held as that side's planned
//! stop instead of sent; an entry whose gate-named stop the venue did not confirm latches its side. This module
//! decides; the host owns the synced planned-stop setting and the toasts, and applies the effects it returns.
//! Nothing here releases on a timer: only evidence does.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use super::maintainer::{StoreView, side_open, side_shown};
use super::state::{AutoStopState, is_loss_stop_for, is_working_leg};
use crate::types::{OrderStatus, PositionSide, StopState};

/// TS: PlannedStopSide.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlannedStopSide {
    Long,
    Short,
}

impl From<PositionSide> for PlannedStopSide {
    fn from(side: PositionSide) -> Self {
        match side {
            PositionSide::Long => PlannedStopSide::Long,
            PositionSide::Short => PlannedStopSide::Short,
        }
    }
}

impl From<PlannedStopSide> for PositionSide {
    fn from(side: PlannedStopSide) -> Self {
        match side {
            PlannedStopSide::Long => PositionSide::Long,
            PlannedStopSide::Short => PositionSide::Short,
        }
    }
}

/// One account, symbol and side. TS: `key(account, symbol, side)`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SideKey {
    pub account: String,
    pub symbol: String,
    pub side: PlannedStopSide,
}

impl SideKey {
    pub fn new(account: &str, symbol: &str, side: impl Into<PlannedStopSide>) -> Self {
        SideKey {
            account: account.to_owned(),
            symbol: symbol.to_owned(),
            side: side.into(),
        }
    }
}

/// What `holdStopAsPlanned` does with a protective stop on a governed account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HoldDecision {
    /// Send the stop to the venue as before.
    Send,
    /// Hold it as the side's planned stop; nothing is sent.
    Hold,
    /// Refuse it: its trigger is on the wrong side of its reference.
    RefuseWrongSide,
    /// Refuse it: its price is not a positive number, which no planned stop can hold.
    RefusePrice,
}

/// TS: holdStopAsPlanned's checks, in order. `side_open` is the positions read for the side the stop guards
/// (`None` when it proves nothing). Only a side PROVEN flat with nothing this device may be opening there is
/// held: holding the stop of a position that is in fact open would leave it unprotected. The host asks only for an
/// account the mode enforces, on a market that is neither spot nor an option; any other stop is sent. Its
/// `may_be_opening` is a latched side, a send as [`PlannedStopObservation::sending`] counts them, or a journal of the
/// symbol with no baseline or with fills.
pub fn decide_hold(
    side_open: Option<bool>,
    may_be_opening: bool,
    on_stop_side: bool,
    price: f64,
) -> HoldDecision {
    if side_open != Some(false) || may_be_opening {
        return HoldDecision::Send;
    }
    if !on_stop_side {
        return HoldDecision::RefuseWrongSide;
    }
    if !is_held_price(price) {
        return HoldDecision::RefusePrice;
    }
    HoldDecision::Hold
}

/// TS: setPlannedStop's check.
fn is_held_price(price: f64) -> bool {
    price.is_finite() && price > 0.0
}

/// A stop to hold came without a positive price. Nothing was held and nothing else changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldPriceRefused;

/// TS: PlannedStopObservation. What one accepted position frame proved about a side.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlannedStopObservation {
    /// `None`: the frame proved nothing about the side.
    pub open: Option<bool>,
    /// Open, the venue's own stops cover the whole position (the budget read without the planned stop).
    pub fully_stopped: bool,
    /// The venue's stops cover the position held, or shown by an out-of-date list, fully or as a sized ladder.
    pub covered: bool,
    /// The budget answered from a current order list, so `covered` is evidence either way for the held-stop
    /// warning. `fully_stopped` and `covered` do not wait for it, or a side could stay closed without limit.
    pub cover_known: bool,
    /// A reducing stop may rest on the side at the venue, whatever the budget says.
    pub reducing_stop_rests: bool,
    /// A current order list shows a loss stop at the venue for the position.
    pub loss_stop_shown: bool,
    /// This page has an opening send on the side still in its ledger: its stop may yet be attaching. The host leaves
    /// out close-only sends and the ledger's own `resting:` rows, which open nothing now.
    pub sending: bool,
    /// Auto stop loss manages the side: it places the stop, so a held stop is never handed back to the trader.
    pub auto_stop: bool,
    /// Every send the ledger still holds, unfiltered (`holdsSend`'s set).
    pub held_sends: BTreeSet<String>,
}

impl PlannedStopObservation {
    /// TS: what `reconcileEnforcedRiskPlannedStops` reads of a side. `stop_state` is the budget's, read without the
    /// planned stop. The host reads no side of an account the mode does not enforce, nor of a symbol whose market it
    /// does not know, a spot market or an option, and adds what its ledger and settings say: `sending`, `auto_stop`
    /// and `held_sends`.
    pub fn of_lists(
        view: &StoreView<'_>,
        state: &AutoStopState,
        key: &SideKey,
        stop_state: Option<StopState>,
    ) -> Self {
        let side = key.side.into();
        let open = side_open(view, &key.symbol, side);
        // on an out-of-date list `open` is unknown, but cover of the position it shows still releases a latch (TEAL-1099)
        let stop_state = stop_state.filter(|_| side_shown(view, &key.symbol, side));
        // for the held-stop warning alone: a latch or a planned stop never waits for this list (TEAL-1049)
        let orders_current = view.orders_list_read && !view.orders_stale;
        let mut stops = view
            .orders
            .iter()
            .filter(|o| is_working_leg(o) && is_loss_stop_for(o, &key.symbol, side));
        let is_open = open == Some(true);
        PlannedStopObservation {
            open,
            fully_stopped: stop_state == Some(StopState::Fully),
            covered: matches!(stop_state, Some(StopState::Fully | StopState::SizedLadder)),
            cover_known: stop_state.is_some() && orders_current,
            reducing_stop_rests: is_open && (!orders_current || stops.clone().next().is_some()),
            loss_stop_shown: is_open
                && orders_current
                && stops.any(|o| {
                    o.status != OrderStatus::Creating
                        && !state.is_resting_entry_stop(o, view.orders, &key.account)
                }),
            ..Default::default()
        }
    }
}

/// What the host applies after a reconcile or a removal. Toast ids are the host's (`heldToastId`/`latchToastId`).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PlannedStopEffect {
    /// Remove the side's planned stop from the synced setting.
    RetirePlannedStop,
    /// Warn, persistently, that the stop held at `held` never reached the venue while the side is open.
    WarnHeldNotPlaced { held: f64 },
    /// Dismiss that warning.
    DismissHeldWarning,
    /// Release the unconfirmed-attach latch and dismiss its warning.
    ReleaseLatch,
}

#[derive(Clone, Debug, Default)]
struct Latch {
    send_ids: BTreeSet<String>,
}

/// TS: the module's `latches`, `seenOpen`, `heldUnsent` and `heldWarned`. Page memory: a reload, another tab or device does not
/// hold it, which is why every release needs evidence from the venue.
#[derive(Clone, Debug, Default)]
pub struct PlannedStopTracker {
    latches: BTreeMap<SideKey, Latch>,
    seen_open: BTreeSet<SideKey>,
    held_unsent: BTreeMap<SideKey, f64>,
    held_warned: BTreeSet<SideKey>,
}

fn sides_of<'a>(
    keys: impl Iterator<Item = &'a SideKey>,
    account: &str,
) -> Vec<(String, PlannedStopSide)> {
    keys.filter(|key| key.account == account)
        .map(|key| (key.symbol.clone(), key.side))
        .collect()
}

impl PlannedStopTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// TS: noteStopHeld. This page held the stop instead of sending it, as [`decide_hold`] said.
    pub fn note_stop_held(&mut self, key: SideKey, price: f64) -> Result<(), HeldPriceRefused> {
        if !is_held_price(price) {
            return Err(HeldPriceRefused);
        }
        self.held_unsent.insert(key, price);
        Ok(())
    }

    /// TS: noteBracketConfirmed. An entry's attached stop was confirmed at the venue.
    pub fn note_bracket_confirmed(&mut self, key: &SideKey) {
        self.held_unsent.remove(key);
    }

    /// TS: clearPlannedStop's page half. The trader removed the planned stop, so its warning goes too.
    pub fn planned_stop_cleared(&mut self, key: &SideKey) -> Vec<PlannedStopEffect> {
        self.held_unsent.remove(key);
        self.held_warned.remove(key);
        vec![PlannedStopEffect::DismissHeldWarning]
    }

    /// TS: latchUnconfirmedStop. An opening sent with a gate-named stop that the venue did not confirm.
    pub fn latch_unconfirmed_stop(&mut self, key: SideKey, send_id: &str) {
        self.held_unsent.remove(&key);
        self.latches
            .entry(key)
            .or_default()
            .send_ids
            .insert(send_id.to_owned());
    }

    /// TS: unconfirmedStopRefusal's test. Reducing orders never reach it (R3).
    pub fn is_latched(&self, key: &SideKey) -> bool {
        self.latches.contains_key(key)
    }

    /// TS: latchedSides. A frame must look at these even after their planned stop is gone.
    pub fn latched_sides(&self, account: &str) -> Vec<(String, PlannedStopSide)> {
        sides_of(self.latches.keys(), account)
    }

    /// TS: heldWarnedSides. A frame must look at these too: another device may have removed the planned stop.
    pub fn held_warned_sides(&self, account: &str) -> Vec<(String, PlannedStopSide)> {
        sides_of(self.held_warned.iter(), account)
    }

    /// TS: forgetPlannedStopWarnings. The account left the host, or the mode no longer governs it, so no frame would
    /// clear them. The planned stops stay in the setting.
    pub fn forget_account(&mut self, account: &str) -> Vec<(SideKey, PlannedStopEffect)> {
        self.held_unsent.retain(|key, _| key.account != account);
        let mut effects = Vec::new();
        self.held_warned.retain(|key| {
            let mine = key.account == account;
            if mine {
                effects.push((key.clone(), PlannedStopEffect::DismissHeldWarning));
            }
            !mine
        });
        self.latches.retain(|key, _| {
            let mine = key.account == account;
            if mine {
                effects.push((key.clone(), PlannedStopEffect::ReleaseLatch));
            }
            !mine
        });
        effects
    }

    /// TS: the price this page held on the side, if any.
    pub fn held(&self, key: &SideKey) -> Option<f64> {
        self.held_unsent.get(key).copied()
    }

    /// TS: reconcilePlannedStop. The planned stop retires once venue stops fully cover the position, or when a
    /// side seen open is confirmed flat (the trade ended). A held stop warns once the side shows open with no
    /// venue cover, and the warning goes on the same evidence reversed, or when the trade ends. The latch releases
    /// once venue stops cover the position, or the side is confirmed flat and the ledger holds none of its sends.
    pub fn reconcile(
        &mut self,
        key: &SideKey,
        obs: &PlannedStopObservation,
    ) -> Vec<PlannedStopEffect> {
        let mut effects = Vec::new();
        let Some(open) = obs.open else {
            // a latch refuses orders: cover of the position an out-of-date list shows ends it, and nothing else
            if obs.covered && self.latches.remove(key).is_some() {
                effects.push(PlannedStopEffect::ReleaseLatch);
            }
            return effects;
        };
        let ended = !open && self.seen_open.remove(key);
        if open {
            self.seen_open.insert(key.clone());
        }
        if (open && obs.fully_stopped) || ended {
            // a warning already up keeps its own evidence
            self.held_unsent.remove(key);
            effects.push(PlannedStopEffect::RetirePlannedStop);
        }
        // an unreadable budget proves nothing about cover, but no reducing stop at all proves there is none
        let uncovered = if obs.cover_known {
            Some(!obs.covered)
        } else {
            (!obs.reducing_stop_rests).then_some(true)
        };
        // open: only once this page's own entry has settled (its confirm or latch resolves the record)
        if let Some(held) = self.held(key)
            && open
            && !obs.sending
            && let Some(uncovered) = uncovered
        {
            self.held_unsent.remove(key);
            if uncovered && !obs.auto_stop {
                self.held_warned.insert(key.clone());
                effects.push(PlannedStopEffect::WarnHeldNotPlaced { held });
            }
        }
        // a readable budget decides, else the orders do
        let stop_found = if obs.cover_known {
            obs.covered
        } else {
            obs.loss_stop_shown
        };
        if (!open || stop_found) && self.held_warned.remove(key) {
            effects.push(PlannedStopEffect::DismissHeldWarning);
        }
        let release = self.latches.get(key).is_some_and(|latch| {
            (open && obs.covered) || (!open && latch.send_ids.is_disjoint(&obs.held_sends))
        });
        if release {
            self.latches.remove(key);
            effects.push(PlannedStopEffect::ReleaseLatch);
        }
        effects
    }

    /// TS: forgetPlannedStopState (tests) and a login change.
    pub fn forget(&mut self) {
        self.latches.clear();
        self.seen_open.clear();
        self.held_unsent.clear();
        self.held_warned.clear();
    }
}

#[cfg(test)]
#[path = "planned_stops_tests.rs"]
mod tests;

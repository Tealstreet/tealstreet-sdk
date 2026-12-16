//! TS: the web host's `apps/web/src/order/enforcedRiskPlannedStops.ts` and `holdStopAsPlanned` (TEAL-465,
//! design §5.5 and Q8). A stop placed while the side it guards is proven flat is held as that side's planned
//! stop instead of sent; an entry whose gate-named stop the venue did not confirm latches its side. This module
//! decides; the host owns the synced planned-stop setting and the toasts, and applies the effects it returns.
//! Nothing here releases on a timer: only evidence does.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::types::PositionSide;
use crate::venues::places_real_stop_while_flat;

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
}

/// TS: holdStopAsPlanned's checks, in order. `side_open` is the positions read for the side the stop guards
/// (`None` when it proves nothing). Only a side PROVEN flat with nothing this device may be opening there is
/// held: holding the stop of a position that is in fact open would leave it unprotected. A venue proven to keep
/// a real full-position stop while flat (design Q8) gets the real order instead.
pub fn decide_hold(
    exchange_name: &str,
    side_open: Option<bool>,
    may_be_opening: bool,
    on_stop_side: bool,
) -> HoldDecision {
    if side_open != Some(false) || may_be_opening || places_real_stop_while_flat(exchange_name) {
        return HoldDecision::Send;
    }
    if !on_stop_side {
        return HoldDecision::RefuseWrongSide;
    }
    HoldDecision::Hold
}

/// TS: PlannedStopObservation. What one accepted position frame proved about a side.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlannedStopObservation {
    /// `None`: the frame proved nothing about the side.
    pub open: Option<bool>,
    /// Open, the venue's own stops cover the whole position (the budget read without the planned stop).
    pub fully_stopped: bool,
    /// Open, the venue's stops cover the position held, fully or as a sized ladder.
    pub covered: bool,
    /// The budget answered, so `covered` is evidence either way.
    pub cover_known: bool,
    /// A reducing stop rests on the side at the venue, whatever the budget says (TEAL-465 phase 2).
    pub reducing_stop_rests: bool,
    /// This page has an opening send on the side still in its ledger: its stop may yet be attaching.
    pub sending: bool,
    /// Auto stop loss manages the side: it places the stop, so a held stop is never handed back to the trader.
    pub auto_stop: bool,
    /// The opening sends the ledger still holds (`holdsSend`'s set).
    pub held_sends: BTreeSet<String>,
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

/// TS: the module's `latches`, `seenOpen` and `heldUnsent`. Page memory: a reload, another tab or device does not
/// hold it, which is why every release needs evidence from the venue.
#[derive(Clone, Debug, Default)]
pub struct PlannedStopTracker {
    latches: BTreeMap<SideKey, Latch>,
    seen_open: BTreeSet<SideKey>,
    held_unsent: BTreeMap<SideKey, f64>,
}

impl PlannedStopTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// TS: noteStopHeld. This page held the stop instead of sending it.
    pub fn note_stop_held(&mut self, key: SideKey, price: f64) {
        self.held_unsent.insert(key, price);
    }

    /// TS: noteBracketConfirmed. An entry's attached stop was confirmed at the venue.
    pub fn note_bracket_confirmed(&mut self, key: &SideKey) {
        self.held_unsent.remove(key);
    }

    /// TS: clearPlannedStop's page half. The trader removed the planned stop, or evidence retired it: the held
    /// stop is no longer this page's to warn about, so its warning goes too (TEAL-465 phase 2).
    pub fn planned_stop_cleared(&mut self, key: &SideKey) -> Vec<PlannedStopEffect> {
        self.held_unsent.remove(key);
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
        self.latches
            .keys()
            .filter(|key| key.account == account)
            .map(|key| (key.symbol.clone(), key.side))
            .collect()
    }

    /// TS: the price this page held on the side, if any.
    pub fn held(&self, key: &SideKey) -> Option<f64> {
        self.held_unsent.get(key).copied()
    }

    /// TS: reconcilePlannedStop. The planned stop retires once venue stops fully cover the position, or when a
    /// side seen open is confirmed flat (the trade ended). A held stop warns once the side shows open with no
    /// venue cover, and that warning is dismissed once the cover shows or the trade ends. The latch releases
    /// once venue stops cover the position, or the side is confirmed flat and the ledger holds none of its sends.
    pub fn reconcile(
        &mut self,
        key: &SideKey,
        obs: &PlannedStopObservation,
    ) -> Vec<PlannedStopEffect> {
        let mut effects = Vec::new();
        let Some(open) = obs.open else {
            return effects;
        };
        let ended = !open && self.seen_open.remove(key);
        if open {
            self.seen_open.insert(key.clone());
        }
        if (open && obs.fully_stopped) || ended {
            effects.push(PlannedStopEffect::RetirePlannedStop);
            effects.extend(self.planned_stop_cleared(key));
        }
        // open: only once this page's own entry has settled (its confirm or latch resolves the record)
        if let Some(held) = self.held(key)
            && open
            && !obs.sending
        {
            // an unreadable budget proves nothing about cover, but no reducing stop at all proves no cover
            let uncovered = if obs.cover_known {
                Some(!obs.covered)
            } else if !obs.reducing_stop_rests {
                Some(true)
            } else {
                None
            };
            if let Some(uncovered) = uncovered {
                self.held_unsent.remove(key);
                if uncovered && !obs.auto_stop {
                    effects.push(PlannedStopEffect::WarnHeldNotPlaced { held });
                }
            }
        }
        if open && obs.covered && !effects.contains(&PlannedStopEffect::DismissHeldWarning) {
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
    }
}

#[cfg(test)]
#[path = "planned_stops_tests.rs"]
mod tests;

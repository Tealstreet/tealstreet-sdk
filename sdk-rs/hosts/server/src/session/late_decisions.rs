//! A DELEGATED placement is answered once its venue has taken or refused every order (TEAL-1287).
use super::*;
use safe_cex_algos::decisions::{DECISION_WAIT_MS, DecisionLog, decides_after_answer};
use tokio::time::Instant;

/// An answer that waits for its orders' decisions.
struct Held {
    command: u32,
    ids: Vec<String>,
    notice: Value,
    until: Instant,
}

/// One client's placements on a venue that decides after its answer.
pub(super) struct LateDecisions {
    applies: bool,
    log: DecisionLog,
    held: Vec<Held>,
    /// Refusals heard while a placement is open: its own receipt tells them, or else they are
    /// relayed when the last one ends.
    refusals: Vec<(String, Value)>,
}

impl LateDecisions {
    pub(super) fn new(venue: &str) -> Self {
        Self {
            applies: decides_after_answer(venue),
            log: DecisionLog::default(),
            held: Vec::new(),
            refusals: Vec::new(),
        }
    }

    /// When the first waiting answer is due whatever the venue has said.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.held.iter().map(|held| held.until).min()
    }

    /// Relays `notice`, unless it answers a placement the venue has yet to decide.
    pub(super) fn receive(
        &mut self,
        out: &Out,
        name: &str,
        notice: Value,
        pending: &Arc<Mutex<HashMap<u32, Pending>>>,
    ) {
        if !self.applies {
            return notice_to_msg(out, name, &notice, pending);
        }
        if notice["type"] == "event" {
            let field = |field: &str| event_field(&notice, field);
            let code = notice["code"].as_str().unwrap_or("");
            let decided = self
                .log
                .note(code, notice["message"].as_str().unwrap_or(""), field);
            match field("orderId").filter(|_| decided && refusal_is_shown(&notice)) {
                Some(id) if self.is_open(pending) => {
                    out.send(envelope::msg(name, "engine-event", notice.clone()));
                    self.refusals.push((id, notice));
                }
                _ => notice_to_msg(out, name, &notice, pending),
            }
        } else if let Some((command, ids)) = placement_answer(&notice, pending) {
            // The venue's answer, stamped now: the decision is a later stage of its own.
            if let Some(audit) = pending
                .lock()
                .unwrap()
                .get_mut(&command)
                .and_then(|waiting| waiting.audit.as_mut())
            {
                audit.stages.responded = Some(std::time::Instant::now());
            }
            self.held.push(Held {
                command,
                ids,
                notice,
                until: Instant::now() + std::time::Duration::from_millis(DECISION_WAIT_MS),
            });
        } else {
            notice_to_msg(out, name, &notice, pending);
        }
        self.settle(out, name, pending);
    }

    /// Sends every answer that is decided or overdue.
    pub(super) fn settle(
        &mut self,
        out: &Out,
        name: &str,
        pending: &Arc<Mutex<HashMap<u32, Pending>>>,
    ) {
        let now = Instant::now();
        let mut index = 0;
        while let Some(held) = self.held.get(index) {
            let Some(result) = self.log.result(&held.ids, None, held.until <= now) else {
                index += 1;
                continue;
            };
            let held = self.held.remove(index);
            let notice = match result {
                Ok(()) => held.notice,
                Err(error) => {
                    json!({"type": "done", "command": held.command, "error": error.message, "detail": error})
                }
            };
            // Only a refusal the receipt tells is dropped: a partly filled order reads as placed.
            self.refusals
                .retain(|(id, _)| !(held.ids.contains(id) && self.log.refused(id)));
            notice_to_msg(out, name, &notice, pending);
        }
        if !self.refusals.is_empty() && !self.is_open(pending) {
            for (_, notice) in std::mem::take(&mut self.refusals) {
                relay_refusal(out, name, &notice);
            }
        }
    }

    fn is_open(&self, pending: &Mutex<HashMap<u32, Pending>>) -> bool {
        pending.lock().unwrap().values().any(is_placement)
    }
}

/// A placement whose receipt says whether the order is placed.
fn is_placement(pending: &Pending) -> bool {
    matches!(
        pending.reply,
        methods::Reply::Intent { .. }
            | methods::Reply::Action {
                kind: "place" | "close",
                ..
            }
    )
}

/// The command and order IDs of a placement the venue has answered, but not decided.
fn placement_answer(
    notice: &Value,
    pending: &Mutex<HashMap<u32, Pending>>,
) -> Option<(u32, Vec<String>)> {
    if notice["type"] != "done" {
        return None;
    }
    let command = u32::try_from(notice["command"].as_u64()?).ok()?;
    let ids: Vec<String> = serde_json::from_str(notice["result"].as_str()?).ok()?;
    let placement = pending
        .lock()
        .unwrap()
        .get(&command)
        .is_some_and(is_placement);
    (placement && !ids.is_empty()).then_some((command, ids))
}

#[cfg(test)]
#[path = "late_decisions_tests.rs"]
mod tests;

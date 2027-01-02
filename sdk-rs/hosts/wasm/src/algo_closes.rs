//! Closing orders of the browser's own chases and TWAPs that the engine holds back beside an order
//! without an answer. Nobody presses again for them: what is open is read, and each goes out once
//! more with no more than that (`close_read.rs`), as on the server (`server_closes.rs`).
use std::collections::HashMap;

use safe_cex_engine::engine::{Command, CommandId};
use safe_cex_engine::error::{ErrorCause, VenueError};

/// How long one read may take.
pub(crate) const READ_MS: u32 = 2_000;

type Answer = Result<String, VenueError>;

#[derive(Default)]
pub(crate) struct HeldCloses {
    /// Closes on their way, as they were sent.
    sent: HashMap<CommandId, Command>,
    /// Those the engine held back, until the read ends.
    waiting: Vec<Command>,
    /// A read is owed.
    owed: bool,
    /// The running read, and when it was asked for.
    read: Option<(CommandId, f64)>,
    /// What it answered, for the engine before the closes that waited go out.
    answer: Option<(f64, String)>,
}

impl HeldCloses {
    /// `command` is on its way: if it can only close, it may have to go out a second time.
    pub(crate) fn note(&mut self, command: &Command) {
        if let Command::PlaceOrders {
            command: id,
            orders,
        } = command
            && !orders.is_empty()
            && (orders.iter())
                .all(|order| order.reduce_only == Some(true) || order.close == Some(true))
        {
            self.sent.insert(*id, command.clone());
        }
    }

    /// The end of `command`, unless it was the read or now waits for one. `again` takes the closes
    /// that go out a second time.
    pub(crate) fn ended(
        &mut self,
        command: CommandId,
        result: Answer,
        again: &mut Vec<Command>,
    ) -> Option<Answer> {
        if let Some((_, asked_at)) = self.read.take_if(|(id, _)| *id == command) {
            // The engine is told of a failed read too: a stop that can only close then goes out.
            self.answer = Some((asked_at, result.unwrap_or_default()));
            again.append(&mut self.waiting);
            return None;
        }
        let close = self.sent.remove(&command);
        match (close, &result) {
            (Some(close), Err(error)) if error.cause_code == Some(ErrorCause::OrderFenced) => {
                self.waiting.push(close);
                self.owed = self.read.is_none();
                None
            }
            _ => Some(result),
        }
    }

    pub(crate) fn owes_read(&self) -> bool {
        self.owed
    }

    /// The owed read goes out as `command`.
    pub(crate) fn reading(&mut self, command: CommandId, now_ms: f64) {
        self.owed = false;
        self.read = Some((command, now_ms));
    }

    pub(crate) fn take_answer(&mut self) -> Option<(f64, String)> {
        self.answer.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use safe_cex_engine::Outcome;

    fn place(command: CommandId, reduce_only: bool) -> Command {
        let order = serde_json::from_value(serde_json::json!({
            "symbol": "BTCUSDT", "type": "limit", "side": "sell", "amount": 1, "price": 1,
            "reduceOnly": reduce_only
        }));
        Command::PlaceOrders {
            command,
            orders: vec![order.unwrap()],
        }
    }

    fn fenced() -> Answer {
        Err(VenueError::new("held")
            .outcome(Outcome::NotSent)
            .cause_code(ErrorCause::OrderFenced))
    }

    fn ids(commands: &[Command]) -> Vec<CommandId> {
        commands.iter().filter_map(Command::completion_id).collect()
    }

    #[test]
    fn a_held_close_goes_out_once_more_after_one_read() {
        let (mut closes, mut again) = (HeldCloses::default(), Vec::new());
        for id in [1, 2] {
            closes.note(&place(id, true));
            assert!(closes.ended(id, fenced(), &mut again).is_none());
        }
        assert!(closes.owes_read());
        closes.reading(3, 100.);
        assert!(!closes.owes_read());
        // held while that read runs: it waits for the same one
        closes.note(&place(4, true));
        assert!(closes.ended(4, fenced(), &mut again).is_none());
        assert!(!closes.owes_read() && again.is_empty());

        assert!(closes.ended(3, Ok("read".into()), &mut again).is_none());
        assert_eq!(ids(&again), [1, 2, 4]);
        assert_eq!(closes.take_answer(), Some((100., "read".to_owned())));
        assert!(closes.ended(1, Ok("[]".into()), &mut again).is_some());
        // held a second time, its algo hears of it
        assert!(closes.ended(2, fenced(), &mut again).is_some());
        assert!(!closes.owes_read());
    }

    #[test]
    fn a_failed_read_sends_them_back_for_their_refusal() {
        let (mut closes, mut again) = (HeldCloses::default(), Vec::new());
        closes.note(&place(1, true));
        assert!(closes.ended(1, fenced(), &mut again).is_none());
        closes.reading(2, 100.);
        let failed = Err(VenueError::new("busy"));
        assert!(closes.ended(2, failed, &mut again).is_none());
        assert_eq!(
            (ids(&again), closes.take_answer()),
            (vec![1], Some((100., String::new())))
        );
    }

    #[test]
    fn nothing_else_waits() {
        let (mut closes, mut again) = (HeldCloses::default(), Vec::new());
        closes.note(&place(1, false));
        assert!(
            closes.ended(1, fenced(), &mut again).is_some(),
            "it can open"
        );
        closes.note(&place(2, true));
        let refused = Err(VenueError::new("margin").outcome(Outcome::Rejected));
        assert!(closes.ended(2, refused, &mut again).is_some());
        assert!(!closes.owes_read() && again.is_empty());
    }
}

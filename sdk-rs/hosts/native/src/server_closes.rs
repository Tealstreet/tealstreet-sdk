//! Closes the engine holds back beside an order without an answer, on a server: nobody is there to
//! press again. The account reads what is open now, hands the answer to the engine and sends the
//! close once more; the engine then lets it out with no more than that (`close_read.rs`).
use super::*;
use safe_cex_engine::error::ErrorCause;
use safe_cex_engine::log::code as log_code;
use safe_cex_engine::model::OrderType;
use safe_cex_engine::{CommandAuthority, VenueAction};

/// How long one read may take.
const READ_MS: u32 = 2_000;
/// Reads a stop waits for. After these a position's first stop goes out with the size last listed.
const STOP_READS: u8 = 2;
/// Notices kept for the next client.
const MAX_UNTOLD: usize = 8;

/// What is sent again, as its client gave it.
pub(super) struct HeldClose {
    client: u64,
    command: Command,
    authority: Option<CommandAuthority>,
    fence: Option<CommandFence>,
}

#[derive(Default)]
pub(super) struct HeldCloses {
    /// The internal ids of the commands that wait.
    waiting: Vec<u32>,
    /// The running read's internal id, and when it was asked for.
    read: Option<(u32, f64)>,
    /// Reads that failed while the same stop waited.
    failed: u8,
    /// Refusals of orders whose client left, told to the next one.
    untold: Vec<Arc<str>>,
}

impl<V: Venue, T: Transport> Account<V, T> {
    /// A copy of `command`, if it can only close and the venue can be asked what is open.
    pub(super) fn close_to_hold(
        &self,
        client: u64,
        command: &Command,
        authority: &Option<CommandAuthority>,
        fence: &Option<CommandFence>,
    ) -> Option<Box<HeldClose>> {
        let Command::PlaceOrders { orders, .. } = command else {
            return None;
        };
        let closes = !orders.is_empty()
            && (orders.iter())
                .all(|order| order.reduce_only == Some(true) || order.close == Some(true));
        (closes && self.host.engine.capabilities().fresh_positions).then(|| {
            Box::new(HeldClose {
                client,
                command: command.clone(),
                authority: authority.clone(),
                fence: fence.clone(),
            })
        })
    }

    /// Whether `command`, refused with `error`, waits for a position read instead of ending.
    pub(super) fn hold_close(&mut self, command: u32, error: &VenueError) -> bool {
        let fenced = error.cause_code == Some(ErrorCause::OrderFenced);
        let held = |pending: &Pending| pending.close.is_some();
        if !fenced || !self.pending.get(&command).is_some_and(held) {
            return false;
        }
        self.closes.waiting.push(command);
        if self.closes.read.is_none() {
            self.closes.failed = 0;
            self.read_for_closes();
        }
        true
    }

    fn read_for_closes(&mut self) {
        let now = (self.host.clock)();
        let Some(id) = self.next_command.checked_add(1) else {
            self.host.engine.positions_read(now, "");
            return self.closes_unread();
        };
        self.next_command = id;
        self.closes.read = Some((id, now));
        let read = Command::Venue {
            command: id,
            action: VenueAction::ReadPositions,
        };
        let asked = (self.host).turn(|host| host.engine.handle_command(now, read, Some(READ_MS)));
        if !matches!(asked, Some(Ok(()))) {
            self.closes.read = None;
            self.host.engine.positions_read(now, "");
            self.closes_unread();
        }
    }

    /// Whether `command` was the read, which ended with `answer`; `None`: it failed.
    pub(super) fn closes_read(&mut self, command: u32, answer: Option<&str>) -> bool {
        let Some((_, asked_at)) = self.closes.read.take_if(|(id, _)| *id == command) else {
            return false;
        };
        // The engine is told of a failed read too: a stop that can only close then goes out.
        if (self.host.engine).positions_read(asked_at, answer.unwrap_or_default()) {
            let waiting = std::mem::take(&mut self.closes.waiting);
            self.send_closes(waiting);
        } else {
            self.closes_unread();
        }
        true
    }

    /// No read: a close is sent again only to be refused with its reason. A stop gets another read,
    /// and then goes out with the size last listed if its position has none.
    fn closes_unread(&mut self) {
        self.closes.failed += 1;
        let again = self.closes.failed < STOP_READS;
        let waiting = std::mem::take(&mut self.closes.waiting);
        let (stops, closes) = (waiting.into_iter()).partition::<Vec<_>, _>(|id| self.is_stop(*id));
        self.send_closes(closes);
        if stops.is_empty() {
            return;
        }
        if again {
            self.closes.waiting = stops;
            return self.read_for_closes();
        }
        let now = (self.host.clock)();
        self.host.engine.positions_listed(now);
        self.send_closes(stops);
        self.host.engine.forget_positions_read();
    }

    fn is_stop(&self, command: u32) -> bool {
        let close = (self.pending.get(&command)).and_then(|pending| pending.close.as_ref());
        close.is_some_and(|close| {
            matches!(&close.command, Command::PlaceOrders { orders, .. }
                if orders.iter().all(|order| order.kind == OrderType::StopLoss))
        })
    }

    /// Each goes the whole way again, its authority and limits included, and is not held twice.
    fn send_closes(&mut self, commands: Vec<u32>) {
        for id in commands {
            self.host.command_fences.remove(&id);
            self.host.engine.clear_command_authority(id);
            let Some(pending) = self.pending.remove(&id) else {
                continue;
            };
            if let Some(symbols) = &pending.own {
                crate::own_placements::lock(&self.placements).settle(
                    symbols,
                    None,
                    &[],
                    None,
                    &self.pending_joinable(),
                    &pending.join_command,
                );
            }
            let Some(close) = pending.close else {
                continue;
            };
            let HeldClose {
                client,
                command,
                authority,
                fence,
            } = *close;
            // Its client may be gone: a trader who locks the phone still wants the stop.
            if pending.client.is_some() {
                self.send_command(client, command, authority, fence, false);
                continue;
            }
            let symbols = symbols_of(&command);
            let next = self.next_command.checked_add(1);
            let ended = (authority.as_ref()).is_some_and(|authority| authority().is_none());
            if !ended && self.host.terminal.is_none() {
                self.enter_command(client, command, authority, fence, false);
            }
            let sent = next.and_then(|id| self.pending.get_mut(&id));
            match sent.filter(|sent| sent.original == pending.original) {
                Some(sent) => {
                    sent.client = None;
                    sent.left = Some(symbols);
                }
                None => self.tell_left(&symbols, "It was not sent: the account changed."),
            }
        }
    }

    /// What became of an order whose client left while it was held, if it did not go out: for the
    /// account's clients, or for the next one that joins.
    pub(super) fn tell_left(&mut self, symbols: &str, reason: &str) {
        let message = format!("Your {symbols} order from before you disconnected: {reason}");
        let message = safe_cex_engine::diagnostic::scrub(&message);
        let text = encode_notice(ServerNotice::Event {
            level: Level::Warn.as_str(),
            code: log_code::CLOSE_AFTER_LEAVE,
            message: message.as_str(),
            fields: NoticeFields(&[]),
        });
        if self.peers.is_empty() {
            self.closes.untold.truncate(MAX_UNTOLD - 1);
            self.closes.untold.push(text);
        } else {
            self.broadcast(Outgoing::Text(text));
        }
    }

    /// Notices of that kind nobody was there for.
    pub(super) fn untold_closes(&mut self) -> Vec<Arc<str>> {
        std::mem::take(&mut self.closes.untold)
    }
}

fn symbols_of(command: &Command) -> String {
    let Command::PlaceOrders { orders, .. } = command else {
        return String::new();
    };
    let mut symbols: Vec<_> = orders.iter().map(|order| order.symbol.as_str()).collect();
    symbols.dedup();
    symbols.join(", ")
}

//! Closes the engine holds back beside an order without an answer, on a server: nobody is there to
//! press again. The account reads what is open now, hands the answer to the engine and sends the
//! close once more; the engine then lets it out with no more than that (`close_read.rs`).
use super::*;
use safe_cex_engine::error::ErrorCause;
use safe_cex_engine::log::code as log_code;
use safe_cex_engine::model::{OrderSide, OrderStatus, OrderType};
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

/// Notices nobody was there for yet.
pub(super) type Untold = Arc<std::sync::Mutex<Vec<String>>>;

#[derive(Default)]
pub(super) struct HeldCloses {
    /// The internal ids of the commands that wait.
    waiting: Vec<u32>,
    /// The running read's internal id, and when it was asked for.
    read: Option<(u32, f64)>,
    /// Reads that failed while the same stop waited.
    failed: u8,
    /// First stops sent without a read, by coin and whether they buy, each with its internal id. No other
    /// one goes out that way until it is listed, refused, or the hold on its coin ends.
    first: HashMap<(String, bool), u32>,
    /// What became of orders whose client left, for the next one; the host takes it if the account ends.
    pub(super) untold: Untold,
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
            self.closes_unread();
        }
    }

    /// Whether `command` was the read, which ended with `answer`; `None`: it failed.
    pub(super) fn closes_read(&mut self, command: u32, answer: Option<&str>) -> bool {
        let Some((_, asked_at)) = self.closes.read.take_if(|(id, _)| *id == command) else {
            return false;
        };
        if answer.is_some_and(|body| self.host.engine.positions_read(asked_at, body)) {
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
        // A position gets one first stop. Another one, held beside it or pressed later, goes its usual way
        // and is refused with the reason: nobody knows yet whether the first one rests.
        self.forget_settled_first_stops();
        let mut others = Vec::new();
        for id in stops {
            let sides = self.sides_of(id);
            if sides
                .iter()
                .any(|side| self.closes.first.contains_key(side))
            {
                others.push(id);
                continue;
            }
            // Listed anew for each, as the one before it is a write on the same coin.
            let now = (self.host.clock)();
            self.host.engine.positions_listed(now);
            self.send_closes(vec![id]);
            let sent = self.next_command;
            if self.pending.contains_key(&sent) {
                (self.closes.first).extend(sides.into_iter().map(|side| (side, sent)));
            }
        }
        self.host.engine.forget_positions_read();
        self.send_closes(others);
    }

    /// Once one is listed, the list says whether a position has its stop, also after it is cancelled.
    pub(super) fn forget_settled_first_stops(&mut self) {
        if self.closes.first.is_empty() {
            return;
        }
        let engine = &self.host.engine;
        self.closes.first.retain(|(symbol, buys), _| {
            let is_listed = engine.store().orders().iter().any(|order| {
                order.kind == OrderType::StopLoss
                    && order.status == OrderStatus::Open
                    && order.symbol == *symbol
                    && (order.side == OrderSide::Buy) == *buys
            });
            !is_listed && engine.holds_orders_on(symbol)
        });
    }

    /// `command` certainly did not go out, so its position may get another first stop.
    pub(super) fn first_stop_refused(&mut self, command: u32) {
        self.closes.first.retain(|_, sent| *sent != command);
    }

    /// The coins and sides a held command closes.
    fn sides_of(&self, command: u32) -> HashSet<(String, bool)> {
        let close = (self.pending.get(&command)).and_then(|pending| pending.close.as_ref());
        let Some(Command::PlaceOrders { orders, .. }) = close.map(|close| &close.command) else {
            return HashSet::new();
        };
        (orders.iter())
            .map(|order| (order.symbol.clone(), order.side == OrderSide::Buy))
            .collect()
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
            let refused = if (authority.as_ref()).is_some_and(|authority| authority().is_none()) {
                Some("The account changed before it could be sent.".to_owned())
            } else if let Some(error) = &self.host.terminal {
                Some(error.message.clone())
            } else {
                (fence.as_ref()).and_then(|check| check().err().map(|message| message.to_string()))
            };
            if refused.is_none() {
                self.enter_command(client, command, authority, fence, false);
            }
            let sent = next.and_then(|id| self.pending.get_mut(&id));
            match sent.filter(|sent| sent.original == pending.original) {
                Some(sent) => {
                    sent.client = None;
                    sent.left = Some(symbols);
                }
                None => {
                    let reason = refused.as_deref();
                    self.tell_left(
                        &symbols,
                        reason.unwrap_or("It was not sent. Place it again."),
                    );
                }
            }
        }
    }

    /// What became of an order whose client left while it was held, if it did not go out: for the
    /// account's clients, or for the next one that joins. An algo is a client too, with nobody behind it.
    pub(super) fn tell_left(&mut self, symbols: &str, reason: &str) {
        let message = format!("Your {symbols} order from before you disconnected: {reason}");
        let message = safe_cex_engine::diagnostic::scrub(&message);
        let listeners: HashSet<u64> = (self.peers.keys().copied())
            .filter(|client| self.hearing_of(*client) != Hearing::Never)
            .collect();
        if listeners.is_empty() {
            let mut untold = untold_of(&self.closes.untold);
            // The latest ones count.
            if untold.len() == MAX_UNTOLD {
                untold.remove(0);
            }
            untold.push(message.as_str().to_owned());
            return;
        }
        let text = untold_notice(message.as_str());
        for client in listeners {
            self.send(client, Outgoing::Text(text.clone()));
        }
    }

    /// Notices of that kind nobody was there for, if somebody is behind `client`.
    pub(super) fn untold_closes(&mut self, client: u64) -> Vec<Arc<str>> {
        if self.hearing_of(client) == Hearing::Never {
            return Vec::new();
        }
        let untold = std::mem::take(&mut *untold_of(&self.closes.untold));
        (untold.iter())
            .map(|message| untold_notice(message))
            .collect()
    }
}

/// Poison-safe: it only holds notices.
pub(super) fn untold_of(untold: &Untold) -> std::sync::MutexGuard<'_, Vec<String>> {
    untold
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn untold_notice(message: &str) -> Arc<str> {
    encode_notice(ServerNotice::Event {
        level: Level::Warn.as_str(),
        code: log_code::CLOSE_AFTER_LEAVE,
        message,
        fields: NoticeFields(&[]),
    })
}

fn symbols_of(command: &Command) -> String {
    let Command::PlaceOrders { orders, .. } = command else {
        return String::new();
    };
    let mut symbols: Vec<_> = orders.iter().map(|order| order.symbol.as_str()).collect();
    symbols.sort_unstable();
    symbols.dedup();
    symbols.join(", ")
}

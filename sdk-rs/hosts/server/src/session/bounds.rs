use super::*;
use envelope::SessionRefusal;

/// Existing compatibility allowance: far above the ordinary book/candle pair.
pub(super) const EARLY_TOPICS: usize = 64;
/// Matches the socket's pending verification and handover-offer allowance.
const EARLY_NAMES: usize = 64;
/// Thousands of ordinary short topics; entry caps separately bound allocation overhead.
const EARLY_BYTES: usize = 256 * 1024;
/// Twice the pending-init allowance; a repeated label needs no new slot.
pub(super) const SESSION_LABELS: usize = 128;
/// Fits the observation contract's 128 characters even at four UTF-8 bytes each.
pub(super) const SESSION_NAME_BYTES: usize = 512;
/// Twice the ticker-selection symbol allowance, including descriptive market names.
const TOPIC_SYMBOL_BYTES: usize = 256;
/// Published SDK interval tokens use at most three bytes; descriptive forms have room.
const TOPIC_INTERVAL_BYTES: usize = 32;
/// First activity immediately, then at most two periodic summaries per minute.
const EARLY_LOG_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Default)]
pub(super) struct EarlyJournal {
    last: Option<tokio::time::Instant>,
    counts: [u64; 4],
}

impl EarlyJournal {
    pub(super) fn note(&mut self, socket: u64, counts: [usize; 4]) {
        for (count, add) in self.counts.iter_mut().zip(counts) {
            *count = count.saturating_add(add as u64);
        }
        let now = tokio::time::Instant::now();
        if self
            .last
            .is_none_or(|last| now.duration_since(last) >= EARLY_LOG_EVERY)
        {
            self.flush(socket);
            self.last = Some(now);
        }
    }

    pub(super) fn flush(&mut self, socket: u64) {
        if self.counts != [0; 4] {
            let [queued, refused, applied, dropped] = std::mem::take(&mut self.counts);
            Log::info(&format!(
                "early subscriptions socket {socket} queued={queued} refused={refused} applied={applied} dropped={dropped}"
            ));
        }
    }
}

impl Topic {
    fn bytes(&self) -> usize {
        self.op.len() + self.symbol.len() + self.interval.as_ref().map_or(0, String::len)
    }
}

impl Session {
    pub(super) fn refuse_session(&self, name: &str, reason: SessionRefusal) {
        let name = (name.len() <= SESSION_NAME_BYTES).then_some(name);
        let instance = name.and_then(|name| {
            self.pending_verifications
                .get(name)
                .map(|pending| &pending.out)
                .or_else(|| self.joined.get(name).map(|joined| &joined.out))
                .or_else(|| self.registration_outputs.get(name))
                .and_then(Out::instance_id)
        });
        // A refusal must survive retirement of the label it declines.
        self.out
            .with_instance_id(instance)
            .send(envelope::session_refused(name, reason, false));
    }

    pub(super) fn topic_refusal(msg: &AccountMsg) -> Option<SessionRefusal> {
        if !matches!(
            msg.op.as_str(),
            "subscribeOrderBook" | "unsubscribeOrderBook" | "subscribeOHLCV" | "unsubscribeOHLCV"
        ) {
            return None;
        }
        if msg
            .data
            .get("symbol")
            .and_then(Value::as_str)
            .is_some_and(|s| s.len() > TOPIC_SYMBOL_BYTES)
        {
            return Some(SessionRefusal::SymbolTooLong);
        }
        if msg
            .data
            .get("interval")
            .and_then(Value::as_str)
            .is_some_and(|s| s.len() > TOPIC_INTERVAL_BYTES)
        {
            return Some(SessionRefusal::IntervalTooLong);
        }
        None
    }

    pub(super) fn queue_early(&mut self, name: &str, topic: Topic) {
        let queue = self.early.get(name);
        let refusal = if !self.pending_verifications.contains_key(name)
            && !self.joined.get(name).is_some_and(|joined| {
                self.registry
                    .holds_label(&joined.account, self.socket, name)
            }) {
            Some(SessionRefusal::NotAdmitted)
        } else if name.len() > SESSION_NAME_BYTES {
            Some(SessionRefusal::NameTooLong)
        } else if topic.symbol.len() > TOPIC_SYMBOL_BYTES {
            Some(SessionRefusal::SymbolTooLong)
        } else if topic
            .interval
            .as_ref()
            .is_some_and(|s| s.len() > TOPIC_INTERVAL_BYTES)
        {
            Some(SessionRefusal::IntervalTooLong)
        } else if queue.is_none() && self.early.len() >= EARLY_NAMES {
            Some(SessionRefusal::EarlyNamesLimit)
        } else if queue.is_some_and(|queue| queue.len() >= EARLY_TOPICS) {
            Some(SessionRefusal::EarlyTopicsLimit)
        } else {
            let bytes: usize = self
                .early
                .iter()
                .map(|(name, topics)| name.len() + topics.iter().map(Topic::bytes).sum::<usize>())
                .sum();
            (bytes + topic.bytes() + if queue.is_none() { name.len() } else { 0 } > EARLY_BYTES)
                .then_some(SessionRefusal::EarlyBytesLimit)
        };
        if let Some(reason) = refusal {
            self.early_journal.note(self.socket, [0, 1, 0, 0]);
            self.refuse_session(name, reason);
            return;
        }
        self.early.entry(name.to_owned()).or_default().push(topic);
        self.early_journal.note(self.socket, [1, 0, 0, 0]);
    }

    pub(super) fn apply_early(&mut self, name: &str) {
        let topics = self.early.remove(name).unwrap_or_default();
        if !topics.is_empty() {
            self.early_journal
                .note(self.socket, [0, 0, topics.len(), 0]);
        }
        for topic in topics {
            self.apply_topic(name, &topic);
        }
    }

    pub(super) fn drop_early(&mut self, name: &str) {
        if let Some(topics) = self.early.remove(name) {
            self.early_journal
                .note(self.socket, [0, 0, 0, topics.len()]);
        }
    }
}

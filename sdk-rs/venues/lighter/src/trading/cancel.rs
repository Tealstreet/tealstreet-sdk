//! Plain cancels, one transaction and one outcome per order (TEAL-1303). An ACK only queues
//! the transaction: an order counts as cancelled once Lighter's rows or the stream show it.
//! `already_filled` and `closed_unconfirmed` move to TEAL-1262's shared words once merged.
use super::*;
use safe_cex_engine::ErrorCause;
use safe_cex_engine::diagnostic::scrub_text;
use safe_cex_engine::request_context::PendingCancel;
use safe_cex_engine::write_plan::{
    AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult,
};

/// How long the acknowledged cancels wait for their proof, from the last one sent.
const PROOF_BOUND_MS: u32 = 10_000;
const POLL_MS: [f64; 5] = [250.0, 500.0, 1_000.0, 1_500.0, 2_000.0];
/// `accountOrders` accepts at most 20 client order indexes per read.
const CLIENTS_PER_READ: usize = 20;
/// `accountInactiveOrders` lists at most 100 rows, newest first.
const INACTIVE_PAGES: usize = 5;
/// The engine lends one command 120 independent writes; the rest are for nonce retries.
/// A larger cancel is one plain sequence: only a lost answer still stops it.
const INDEPENDENT_CANCELS: usize = 100;
const INDEPENDENT_WRITES: usize = 120;
const INDEPENDENT_MS: u32 = 120_000;
/// Reads that may miss an order nothing was accepted for, before its ending is unknown.
const REFUSED_READS: usize = 3;
const NONCE_RETRIES: u8 = 3;
/// The pace between two transactions of one command.
const PACE_MS: u32 = 100;
/// `nextNonce` may not count an unanswered cancel yet (Lighter's own SDK waits 350 ms), so
/// its nonce is read again before another cancel may take it.
const LOST_WAIT_MS: u32 = 750;
const LOST_WAITS: u8 = 2;
/// Lighter's own refusals are short; anything longer is some proxy's page.
const REASON_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// Cancelled or expired; part of it may have filled first.
    Cancelled,
    /// Filled whole, with `(filled, size)` when Lighter's row shows it.
    Filled(Option<(f64, f64)>),
}
enum State {
    /// Its transaction was not sent yet.
    Waiting,
    /// Queued by Lighter; the receipt settles this write's journal entry.
    Acked(Option<PendingCancel>),
    Refused(VenueError),
    /// Sent without a usable answer; never sent again.
    Lost(VenueError),
    /// Refused here, before anything was sent.
    Local(VenueError),
    /// Nothing here says which market it is on, so it cannot be addressed.
    Untraced,
}
struct Row {
    /// Its places in the caller's list.
    asked: Vec<usize>,
    /// The order index its cancel names, a client index while the order has no other.
    id: String,
    client: Option<String>,
    symbol: String,
    amount: f64,
    state: State,
    end: Option<End>,
    /// Which list the next read looks in; one without the order is followed by the other.
    by_client: bool,
    /// Reads answered without it ended.
    reads: usize,
    /// Lighter's list last showed it still open.
    open: bool,
}
impl Row {
    fn undecided(&self) -> bool {
        self.end.is_none()
            && match &self.state {
                State::Acked(_) | State::Lost(_) => true,
                State::Refused(error) => order_gone(error) && self.reads < REFUSED_READS,
                State::Untraced => self.reads == 0,
                State::Waiting | State::Local(_) => false,
            }
    }
    fn error(&self, several: bool, any_sent: bool, unsent: Option<&VenueError>) -> VenueError {
        let theirs = their_order(&self.symbol);
        match (&self.end, &self.state) {
            (Some(End::Filled(amount)), _) => already_filled(&self.symbol, *amount),
            (_, State::Waiting) => {
                let cause = unsent
                    .cloned()
                    .unwrap_or_else(|| not_sent("it was not sent"));
                if !several {
                    return cause;
                }
                self.unsent(&cause)
            }
            (_, State::Acked(_)) => {
                let mut error = uncertain(format!(
                    "Lighter accepted the cancel of {theirs} but did not confirm how it ended, so it may still be open or may have filled. Check your open orders and fills before trying again."
                ));
                error.presents = true;
                error
            }
            (_, State::Refused(error)) if error.outcome == Some(Outcome::NotSent) => {
                self.unsent(error)
            }
            (_, State::Refused(error)) => {
                let gone = order_gone(error);
                let mut refused = if gone && !self.open {
                    closed_unconfirmed(&self.symbol)
                } else {
                    let why = if gone {
                        "Lighter still lists it as open".into()
                    } else {
                        reason(error)
                    };
                    let mut refused = error.clone();
                    refused.message = format!(
                        "Lighter refused the cancel of {theirs}, so it may still be open: {why}"
                    );
                    refused
                };
                refused.presents = true;
                refused.venue_code = error.venue_code.clone();
                refused.venue_message = error.venue_message.clone();
                refused
            }
            (_, State::Local(error)) => error.clone(),
            (_, State::Lost(error)) => {
                let mut error = error.clone();
                error
                    .venue_message
                    .get_or_insert_with(|| error.message.clone().into());
                error.message = if several {
                    format!(
                        "We couldn’t confirm the cancel of {theirs}, so it may still be open. Check your open orders and fills before trying again."
                    )
                } else {
                    UNKNOWN_TEXT.into()
                };
                error.presents = true;
                error
            }
            (_, State::Untraced) if any_sent => {
                let mut error = uncertain(format!(
                    "Lighter order {} not found, and whether it filled is not confirmed. Check your fills before placing it again.",
                    self.id
                ));
                error.presents = true;
                error
            }
            (_, State::Untraced) => not_sent(format!("Lighter order {} not found", self.id)),
        }
    }
    fn unsent(&self, cause: &VenueError) -> VenueError {
        let mut error = not_sent(format!(
            "The cancel of {} was not sent, so it may still be open: {}",
            their_order(&self.symbol),
            reason(cause)
        ));
        error.kind = cause.kind;
        error
    }
}

/// One plain cancel command's orders, beside the transactions its `Job` still has to send.
pub(super) struct Sweep {
    rows: Vec<Row>,
    sends: usize,
    /// The engine must first lend independent writes, from a delivered read.
    pub(super) unlent: bool,
    independent: bool,
    /// The last call failed: only a fresh read keeps the Plan for the others' proof.
    pub(super) broken: bool,
    /// Why no further cancel goes out: a rate limit, or a refusal of the whole account.
    stopped: Option<VenueError>,
    nonce_retries: u8,
    /// The nonce of the last cancel sent, and that of an unanswered one not counted yet.
    pub(super) sent_nonce: Option<u64>,
    lost_nonce: Option<u64>,
    lost_waits: u8,
    token: u64,
    polls: usize,
    pages: usize,
    reading: bool,
    /// The rows the read in flight looks for.
    reading_rows: Vec<usize>,
}
impl Sweep {
    fn new(rows: Vec<Row>) -> Self {
        let sends = rows
            .iter()
            .filter(|row| matches!(row.state, State::Waiting))
            .count();
        Self {
            rows,
            sends,
            unlent: (2..=INDEPENDENT_CANCELS).contains(&sends),
            independent: false,
            broken: false,
            stopped: None,
            nonce_retries: 0,
            sent_nonce: None,
            lost_nonce: None,
            lost_waits: 0,
            token: 0,
            polls: 0,
            pages: 0,
            reading: false,
            reading_rows: Vec::new(),
        }
    }
    fn row_mut(&mut self, id: &str) -> Option<&mut Row> {
        self.rows.iter_mut().find(|row| row.id == id)
    }
    pub(super) fn proof_token(&self) -> u64 {
        self.token
    }
    fn undecided(&self) -> bool {
        self.rows.iter().any(Row::undecided)
    }
    /// The whole command's result, each order's own beside it. `unsent` is why the orders
    /// still waiting were not sent.
    fn verdict(&self, unsent: Option<&VenueError>) -> Result<(), VenueError> {
        let unsent = self.stopped.as_ref().or(unsent);
        let several = self.rows.len() > 1;
        let errors: Vec<Option<VenueError>> = self
            .rows
            .iter()
            .map(|row| {
                (row.end != Some(End::Cancelled))
                    .then(|| row.error(several, self.sends > 0, unsent))
            })
            .collect();
        let failed: Vec<&VenueError> = errors.iter().flatten().collect();
        let unknown = |error: &&&VenueError| error.outcome == Some(Outcome::Unknown);
        let Some(first) = failed.iter().find(unknown).or(failed.first()) else {
            return Ok(());
        };
        let mut whole = (*first).clone();
        if !several {
            return Err(whole);
        }
        // Orders on one market can share a sentence: it then says how many they are.
        let mut said: Vec<(&str, &str, usize)> = Vec::new();
        for (row, error) in self.rows.iter().zip(&errors) {
            let Some(error) = error else { continue };
            let message = error.message.trim_end_matches('.');
            match said.iter_mut().find(|(own, ..)| *own == message) {
                Some((.., orders)) => *orders += 1,
                None => said.push((message, &row.symbol, 1)),
            }
        }
        let said: Vec<String> = said
            .into_iter()
            .map(|(message, symbol, orders)| counted(message, symbol, orders))
            .collect();
        whole.message = format!("{}.", said.join(". "));
        whole.presents = true;
        let filled = |row: &Row| matches!(row.end, Some(End::Filled(_)));
        if !self.rows.iter().all(filled) {
            whole.cause_code = None;
        }
        // Unknown only while one order is; some cancelled and some not is a partial result.
        if failed.len() < self.rows.len() && whole.outcome != Some(Outcome::Unknown) {
            whole.outcome = None;
        }
        let mut elements: Vec<ElementOutcome> = Vec::new();
        for (row, error) in self.rows.iter().zip(&errors) {
            for index in &row.asked {
                let result = match error {
                    Some(error) if error.outcome == Some(Outcome::Unknown) => {
                        ElementResult::Unknown {
                            error: Box::new(error.clone()),
                        }
                    }
                    Some(error) => ElementResult::NotSent {
                        error: Some(Box::new(error.clone())),
                    },
                    None => ElementResult::Applied {
                        effect: AppliedEffect::Cancel,
                        target_order_id: Some(row.id.clone()),
                        position_key: None,
                    },
                };
                elements.push(ElementOutcome {
                    element: Element {
                        index: *index,
                        client_order_id: None,
                        role: None,
                    },
                    result,
                });
            }
        }
        elements.sort_by_key(|row| row.element.index);
        whole.elements = Some(Box::new(ElementOutcomes(elements)));
        Err(whole)
    }
}

fn their_order(symbol: &str) -> String {
    if symbol.is_empty() {
        "your order".into()
    } else {
        format!("your {symbol} order")
    }
}
/// One of this file's sentences about `orders` orders on one market. The reason after ": "
/// may be Lighter's own words, so it stays as it is.
fn counted(message: &str, symbol: &str, orders: usize) -> String {
    if orders < 2 {
        return message.to_owned();
    }
    let (head, why) = message
        .split_once(": ")
        .map_or((message, String::new()), |(head, why)| {
            (head, format!(": {why}"))
        });
    let one = their_order(symbol);
    let many = format!("{orders} of {one}s");
    let head = head
        .replacen(&one, &many, 1)
        .replacen(&one.replacen('y', "Y", 1), &many, 1)
        .replace(" it was ", " they were ")
        .replace(" was already ", " were already ")
        .replace(" it ", " they ")
        .replace(" placing they ", " placing them ");
    format!("{head}{why}")
}
fn already_filled(symbol: &str, amount: Option<(f64, f64)>) -> VenueError {
    let amount = amount
        .map(|(filled, size)| format!(" ({filled} of {size})"))
        .unwrap_or_default();
    let order = their_order(symbol).replacen('y', "Y", 1);
    let mut error = VenueError::new(format!(
        "{order} had already filled{amount} before the cancel, so it was not cancelled."
    ))
    .kind(ErrorKind::Rejected)
    .outcome(Outcome::Rejected)
    .cause_code(ErrorCause::OrderGone);
    error.presents = true;
    error
}
fn closed_unconfirmed(symbol: &str) -> VenueError {
    let order = their_order(symbol).replacen('y', "Y", 1);
    let mut error = VenueError::new(format!(
        "{order} was already closed when the cancel arrived, and whether it filled is not confirmed yet. Check your fills before placing it again."
    ))
    .kind(ErrorKind::Rejected)
    .outcome(Outcome::Unknown);
    error.presents = true;
    error
}
fn code(error: &VenueError) -> Option<u64> {
    error.venue_code.as_deref()?.parse().ok()
}
/// Lighter's own codes for an order that is not active; no other refusal is about its end.
/// https://docs.lighter.xyz/developers/reference/data-structures-constants-and-errors
fn order_gone(error: &VenueError) -> bool {
    matches!(code(error), Some(21600 | 21709 | 21715))
}
fn rate_limited(error: &VenueError) -> bool {
    error.kind == Some(ErrorKind::RateLimited) || code(error) == Some(23000)
}
/// The next cancel would be refused too: a rate limit, or an account, API key, signature or
/// permission Lighter does not accept.
fn stops_the_rest(error: &VenueError) -> bool {
    rate_limited(error)
        || matches!(
            code(error),
            Some(20013 | 20558 | 21100..=21103 | 21107..=21110 | 21120 | 21136 | 23100)
        )
}
/// Why, in words fit for the user: Lighter's own text only cleaned and cut, never alone.
fn reason(error: &VenueError) -> String {
    if rate_limited(error) {
        RATE_MESSAGE.into()
    } else if error.cause_code == Some(ErrorCause::StaleNonce) {
        NONCE_REASON.into()
    } else {
        let text = scrub_text(error.venue_message.as_deref().unwrap_or(&error.message));
        match text.char_indices().nth(REASON_CHARS) {
            Some((end, _)) => format!("{}…", text[..end].trim_end()),
            None => text,
        }
    }
}

#[derive(Deserialize)]
struct Listed {
    #[serde(default)]
    code: Option<Number>,
    #[serde(default)]
    next_cursor: Option<String>,
    #[serde(default)]
    orders: Vec<ListedRow>,
}
#[derive(Deserialize)]
struct ListedRow {
    #[serde(default)]
    order_index: Option<Number>,
    #[serde(default)]
    client_order_index: Option<Number>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    filled_base_amount: Option<placement::Amount>,
    #[serde(default)]
    initial_base_amount: Option<placement::Amount>,
}
impl ListedRow {
    fn is(&self, row: &Row) -> bool {
        let named = |index: &Option<Number>, id: &str| {
            index.as_ref().and_then(Number::integer) == id.parse().ok()
        };
        named(&self.order_index, &row.id)
            || row.client.as_deref() == Some(row.id.as_str())
                && named(&self.client_order_index, &row.id)
    }
    /// Exact native statuses only: an order still listed as open, or an unlisted spelling,
    /// proves nothing.
    fn end(&self) -> Option<End> {
        let amount =
            |text: &Option<placement::Amount>| text.as_ref().map_or(0.0, placement::Amount::value);
        match self.status.as_str() {
            "filled" => Some(filled(
                amount(&self.filled_base_amount),
                amount(&self.initial_base_amount),
            )),
            "canceled" | "cancelled" | "expired" => Some(End::Cancelled),
            status if status.starts_with("canceled-") => Some(End::Cancelled),
            _ => None,
        }
    }
    fn open(&self) -> bool {
        matches!(self.status.as_str(), "open" | "pending" | "in-progress")
    }
}
/// Filled, naming the amounts only when they show the whole order filled.
fn filled(filled: f64, size: f64) -> End {
    End::Filled((size > 0.0 && filled >= size).then_some((filled, size)))
}

impl Lighter {
    /// Plans the cancels of `ids`: the orders that can be addressed get a step, every other
    /// one its own outcome. `Err` when nothing is left to send and not every order is
    /// proven cancelled already.
    pub(super) fn plan_cancels(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        ids: Vec<String>,
    ) -> Result<(VecDeque<Step>, Option<Sweep>), VenueError> {
        let mut rows: Vec<Row> = Vec::new();
        let mut steps = VecDeque::new();
        let mut unlisted = false;
        for (at, asked) in ids.into_iter().enumerate() {
            // The ID a placement returned is its client index.
            let known_client = self.account.client_orders.contains_key(&asked);
            let id = self.cancel_index(cx.store, command, asked);
            if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                row.asked.push(at);
                continue;
            }
            // Its own row, or the last one an out-of-date list dropped.
            let unnamed = self.account.unnamed_placements.get(&id);
            let order = cx
                .store
                .order(&id)
                .or(unnamed)
                .or_else(|| cx.store.lost_order(&id))
                .cloned();
            let end = match &order {
                _ if self.account.cancelled.contains(&id) => Some(End::Cancelled),
                Some(o) if o.status == OrderStatus::Canceled => Some(End::Cancelled),
                // One that ended part filled may have expired: only Lighter's rows can say.
                Some(o)
                    if o.status == OrderStatus::Closed
                        && o.filled > 0.0
                        && o.filled >= o.amount =>
                {
                    Some(filled(o.filled, o.amount))
                }
                _ => None,
            };
            let state = if self.group_pending(&id) {
                State::Local(not_sent(format!(
                    "Lighter order {id} {GROUP_PENDING_MESSAGE}"
                )))
            } else if id.parse::<u64>().is_err() {
                State::Local(not_sent(
                    "Cannot cancel Lighter order: expected a numeric order index",
                ))
            } else if end.is_some() {
                State::Untraced
            } else {
                match &order {
                    Some(order) => match market_id(cx, &order.symbol) {
                        Ok(_) => State::Waiting,
                        Err(error) => State::Local(not_sent(error)),
                    },
                    // The venue holds it before its row arrives; "not found" would be false.
                    None if known_client => {
                        unlisted = true;
                        State::Local(not_sent(format!(
                            "Lighter order {id} has no row yet; open orders are being read, try again"
                        )))
                    }
                    None => State::Untraced,
                }
            };
            let client = order
                .as_ref()
                .and_then(|order| order.client_order_id.clone())
                .or_else(|| {
                    self.account
                        .client_orders
                        .contains_key(&id)
                        .then(|| id.clone())
                });
            rows.push(Row {
                asked: vec![at],
                by_client: client.is_some(),
                client,
                symbol: order
                    .as_ref()
                    .map_or_else(String::new, |o| o.symbol.clone()),
                amount: order.as_ref().map_or(0.0, |o| o.amount),
                id: id.clone(),
                end,
                reads: 0,
                open: false,
                state,
            });
            if let (Some(order), Some(State::Waiting)) = (order, rows.last().map(|r| &r.state)) {
                steps.push_back(Step::Cancel(Box::new(Order { id, ..order })));
            }
        }
        if unlisted {
            self.refresh_orders(cx);
        }
        let sweep = Sweep::new(rows);
        if steps.is_empty() {
            sweep.verdict(None)?;
            return Ok((steps, None));
        }
        Ok((steps, Some(sweep)))
    }

    /// The orders a cancel by symbol names: its open rows, and those an out-of-date list
    /// dropped without Lighter saying they ended.
    pub(super) fn symbol_orders(
        &self,
        store: &safe_cex_engine::Store,
        symbol: &str,
    ) -> Vec<String> {
        let open = store.orders().iter().filter(|o| {
            o.symbol == symbol && matches!(o.status, OrderStatus::Open | OrderStatus::Creating)
        });
        let kept = store.lost_orders().filter(|o| {
            // A placement's own copy ends with the native order it was named as.
            let native = self.account.client_orders.get(&o.id).unwrap_or(&o.id);
            o.symbol == symbol
                && !self.account_order_terminal(&o.id)
                && !self.account_order_terminal(native)
        });
        open.chain(kept).map(|o| o.id.clone()).collect()
    }

    fn sweep_mut(&mut self) -> Option<&mut Sweep> {
        self.trading.active.as_mut()?.sweep.as_mut()
    }

    /// The head transaction is over: its order takes `state` and leaves the queue.
    fn sweep_settle_head(&mut self, state: State) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        job.effect = None;
        // The next transaction gets its own fresh-nonce retry.
        job.retried_nonce = false;
        if let Some(Step::Cancel(order)) = job.steps.pop_front()
            && let Some(row) = job.sweep.as_mut().and_then(|s| s.row_mut(&order.id))
        {
            row.state = state;
        }
    }

    /// Lighter queued the head cancel. That proves nothing about the order yet.
    pub(super) fn sweep_acked(&mut self, cx: &mut Cx<'_, Pending>, context: &Context) {
        let Some(sweep) = self.sweep_mut() else {
            return;
        };
        let recorded = if sweep.independent || sweep.sends == 1 {
            cx.http_pending_cancel(context).map(Some)
        } else {
            let accepted = WriteFact::Accepted { order_ids: vec![] };
            cx.http_write_fact(context, accepted, None).map(|_| None)
        };
        match recorded {
            Ok(receipt) if cx.validate_http_write_effects(context).is_ok() => {
                self.sweep_settle_head(State::Acked(receipt));
            }
            _ => {
                self.trade_finish(cx, uncertain("Invalid Lighter write evidence"));
                return;
            }
        }
        let job = self.trading.active.as_mut().unwrap();
        job.effective = true;
        if !job.steps.is_empty() {
            job.delay_ms = PACE_MS;
        }
        self.refresh_orders(cx);
        self.trade_kick(cx);
    }

    /// The head cancel was refused, never sent, or left unanswered. The others still go out.
    /// False when this job is no plain cancel.
    pub(super) fn sweep_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        error: &VenueError,
        delivered: bool,
    ) -> bool {
        let Some(sweep) = self.sweep_mut() else {
            return false;
        };
        let independent = sweep.independent;
        let definite = matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent));
        // Journalled as unproven, or its call failed: only a call at once may follow.
        let broken = !definite || !delivered;
        sweep.broken = broken;
        if broken {
            sweep.lost_nonce = sweep.sent_nonce;
            sweep.lost_waits = 0;
        }
        let stops = stops_the_rest(error);
        if stops {
            sweep.stopped = Some(error.clone());
        }
        self.sweep_settle_head(if definite {
            State::Refused(error.clone())
        } else {
            // A transport failure may carry no outcome of its own.
            State::Lost(error.clone().outcome(Outcome::Unknown))
        });
        if broken {
            self.trading.next_nonce.invalidate();
        }
        if broken && !independent {
            self.sweep_finish(cx, Some(error));
            return true;
        }
        let job = self.trading.active.as_mut().unwrap();
        if stops {
            job.steps.clear();
        }
        if !broken && !job.steps.is_empty() {
            job.delay_ms = PACE_MS;
        }
        self.trade_kick(cx);
        true
    }

    /// Lighter's rate limit answered a nonce read: nothing more is sent, and the cancels it
    /// accepted keep waiting for their proof. False when none was sent.
    pub(super) fn sweep_rate_limited(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        error: &VenueError,
    ) -> bool {
        let Some(job) = self.trading.active.as_mut() else {
            return false;
        };
        let Some(sweep) = job.sweep.as_mut().filter(|sweep| sweep.undecided()) else {
            return false;
        };
        if job.plan.is_none() || sweep.sent_nonce.is_none() {
            return false;
        }
        sweep.stopped.get_or_insert_with(|| error.clone());
        sweep.broken = false;
        job.steps.clear();
        self.trade_kick(cx);
        true
    }

    /// A delivered nonce read: the sweep's own writes may be lent on it, and a Plan whose
    /// last call failed has a live one again.
    pub(super) fn sweep_nonce_read(&mut self, cx: &mut Cx<'_, Pending>, context: &Context) {
        if let Some(sweep) = self.sweep_mut() {
            sweep.broken = false;
            sweep.nonce_retries = 0;
            if std::mem::take(&mut sweep.unlent) {
                sweep.independent = cx
                    .plan_independent_writes(context, INDEPENDENT_WRITES, INDEPENDENT_MS)
                    .is_ok();
            }
        }
    }

    /// `nonce` was read, but Lighter may not have counted the unanswered cancel yet: wait and
    /// read again. Past that, sharing its nonce lets only one of the two run.
    pub(super) fn sweep_waits_for_lost(&mut self, nonce: u64) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let Some(sweep) = job.sweep.as_mut() else {
            return;
        };
        let uncounted = sweep.lost_nonce.is_some_and(|lost| nonce <= lost);
        if !uncounted || job.steps.is_empty() || sweep.lost_waits >= LOST_WAITS {
            sweep.lost_nonce = None;
            return;
        }
        sweep.lost_waits += 1;
        job.delay_ms = LOST_WAIT_MS;
        self.trading.next_nonce.invalidate();
    }

    /// A failed nonce read once cancels are out: read again, a few times.
    pub(super) fn sweep_retry_nonce(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let Some(job) = self.trading.active.as_mut() else {
            return false;
        };
        let Some(sweep) = job.sweep.as_mut().filter(|_| job.plan.is_some()) else {
            return false;
        };
        if sweep.stopped.is_some() || sweep.nonce_retries >= NONCE_RETRIES {
            return false;
        }
        sweep.nonce_retries += 1;
        job.delay_ms = POLL_MS[0] as u32;
        self.trade_kick(cx);
        true
    }

    /// Every cancel is out: wait for what the venue shows of each, within the bound.
    pub(super) fn sweep_settle(&mut self, cx: &mut Cx<'_, Pending>) {
        self.trading.proof_token += 1;
        let token = self.trading.proof_token;
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let Some(sweep) = job.sweep.as_mut() else {
            return;
        };
        let (true, Some(plan), Some(slot), Some(context)) =
            (sweep.undecided(), &job.plan, &job.slot, &job.live)
        else {
            self.sweep_finish(cx, None);
            return;
        };
        let Ok(wait) = cx.serial_plan_settle_wait(plan, slot, context, PROOF_BOUND_MS) else {
            self.sweep_finish(cx, None);
            return;
        };
        sweep.token = token;
        job.condition = Some(wait);
        job.waiting_plan = true;
        job.slot = None;
        job.live = None;
        if sweep.stopped.as_ref().is_some_and(rate_limited) {
            // The reads share Lighter's limit: the first one waits too.
            sweep.polls = POLL_MS.len();
            self.sweep_schedule(cx);
        } else {
            self.sweep_poll(cx);
        }
        self.trade_give_way(cx);
    }

    /// One read of the orders not yet shown ended: by client index where they have one,
    /// else in the list of ended orders.
    pub(super) fn sweep_poll(&mut self, cx: &mut Cx<'_, Pending>) {
        let host = self.host();
        let (account, identity) = (self.account.account_index, self.account.identity.clone());
        let Some(sweep) = self.sweep_mut().filter(|sweep| !sweep.reading) else {
            return;
        };
        let undecided = |by_client: bool| {
            let rows = sweep.rows.iter().enumerate();
            rows.filter(move |(_, row)| row.undecided() && row.by_client == by_client)
                .map(|(at, _)| at)
                .collect::<Vec<_>>()
        };
        let (mut clients, ended) = (undecided(true), undecided(false));
        // Both kinds: turn about, so neither waits on the other's proof.
        let by_client = ended.is_empty() || !clients.is_empty() && sweep.polls % 2 == 0;
        sweep.polls += 1;
        sweep.pages = 1;
        let (list, query) = if by_client {
            let turn = sweep.polls / 2 * CLIENTS_PER_READ % clients.len().max(1);
            clients.rotate_left(turn);
            clients.truncate(CLIENTS_PER_READ);
            let named: Vec<&str> = clients
                .iter()
                .filter_map(|at| sweep.rows[*at].client.as_deref())
                .collect();
            (
                "accountOrders",
                format!("client_order_indexes={}", named.join(",")),
            )
        } else {
            ("accountInactiveOrders", "limit=100".to_owned())
        };
        sweep.reading_rows = if by_client { clients } else { ended };
        let token = sweep.token;
        let (Some(account), Some(identity)) = (account, identity) else {
            self.sweep_schedule(cx);
            return;
        };
        self.sweep_read(
            cx,
            format!("{host}/api/v1/{list}?account_index={account}&{query}"),
            identity,
            token,
        );
    }

    fn sweep_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        url: String,
        identity: safe_cex_engine::signing::Identity,
        token: u64,
    ) {
        let credential = Some(crate::primary_credential(&identity));
        // The query form also passes the browser CORS proxy, as the orders census does.
        let Ok(recipe) = self.auth_recipe(identity, sign::AuthPlacement::Query) else {
            self.sweep_schedule(cx);
            return;
        };
        if let Some(sweep) = self.sweep_mut() {
            sweep.reading = true;
        }
        self.proof_request(
            cx,
            url,
            credential,
            Some(recipe),
            ProofRead::Cancels { token },
        );
    }

    pub(super) fn sweep_schedule(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(sweep) = self.sweep_mut() else {
            return;
        };
        sweep.reading = false;
        let delay = POLL_MS[sweep.polls.saturating_sub(1).min(POLL_MS.len() - 1)];
        if self.trading.proof_timer.is_none() {
            self.trading.proof_timer = Some(cx.set_timer(delay));
        }
    }

    pub(super) fn sweep_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        token: u64,
        response: Option<Response<'_>>,
    ) {
        let host = self.host();
        let (account, identity) = (self.account.account_index, self.account.identity.clone());
        let Some(sweep) = self.sweep_mut().filter(|sweep| sweep.token == token) else {
            return;
        };
        sweep.reading = false;
        if response
            .as_ref()
            .is_some_and(|r| matches!(r.status, 405 | 429))
        {
            sweep.polls = sweep.polls.max(POLL_MS.len());
        }
        let listed = response
            .filter(|r| (200..300).contains(&r.status))
            .and_then(|r| serde_json::from_str::<Listed>(r.body).ok())
            .filter(|r| r.code.as_ref().and_then(Number::integer) == Some(200));
        let Some(listed) = listed else {
            self.sweep_schedule(cx);
            return;
        };
        let mut found = false;
        for at in &sweep.reading_rows {
            let row = &mut sweep.rows[*at];
            let seen = listed.orders.iter().find(|listed| listed.is(row));
            row.end = row.end.or(seen.and_then(ListedRow::end));
            row.open = seen.map_or(row.open, ListedRow::open);
            found |= row.end.is_some();
        }
        if !sweep.undecided() {
            self.sweep_proven(cx);
            return;
        }
        // A page that settled some may be followed by one that settles more.
        let inactive = sweep
            .reading_rows
            .iter()
            .any(|at| !sweep.rows[*at].by_client);
        if inactive
            && found
            && sweep.pages < INACTIVE_PAGES
            && let Some(cursor) = listed.next_cursor.filter(|cursor| !cursor.is_empty())
            && let (Some(account), Some(identity)) = (account, identity)
        {
            sweep.pages += 1;
            let cursor = safe_cex_engine::url::encode(&cursor);
            self.sweep_read(
                cx,
                format!("{host}/api/v1/accountInactiveOrders?account_index={account}&limit=100&cursor={cursor}"),
                identity,
                token,
            );
            return;
        }
        for at in std::mem::take(&mut sweep.reading_rows) {
            let row = &mut sweep.rows[at];
            if row.end.is_none() {
                row.reads += 1;
                row.by_client = !row.by_client && row.client.is_some();
            }
        }
        if sweep.undecided() {
            self.sweep_schedule(cx);
        } else {
            self.sweep_proven(cx);
        }
    }

    /// The parked Plan may finish; its ready callback does.
    fn sweep_proven(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(wait) = self
            .trading
            .active
            .as_ref()
            .and_then(|j| j.condition.as_ref())
        {
            let _ = cx.release_condition_wait(wait);
        }
    }

    /// The private stream shows how an order ended.
    pub(super) fn sweep_observed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        client: Option<&str>,
        fill: f64,
        status: OrderStatus,
    ) {
        if status == OrderStatus::Canceled {
            self.note_cancelled(id);
        }
        // An expired order is noted too: `Closed` alone does not say it filled.
        let cancelled = self.account.cancelled.contains(id);
        for row in self
            .trading
            .jobs_mut()
            .filter_map(|job| job.sweep.as_mut())
            .flat_map(|sweep| sweep.rows.iter_mut())
            .filter(|row| row.id == id || row.client.is_some() && client == Some(row.id.as_str()))
        {
            let end = match status {
                _ if cancelled => Some(End::Cancelled),
                OrderStatus::Closed if fill > 0.0 => Some(filled(fill, row.amount)),
                _ => None,
            };
            row.end = row.end.or(end);
        }
        for job in self.trading.jobs() {
            if job.sweep.as_ref().is_some_and(|sweep| !sweep.undecided())
                && let Some(wait) = &job.condition
            {
                let _ = cx.release_condition_wait(wait);
            }
        }
    }

    /// The active sweep cannot go on, or its proof's bound passed: end it with what is known.
    pub(super) fn sweep_ended(&mut self, cx: &mut Cx<'_, Pending>, error: &VenueError) -> bool {
        let Some(job) = self
            .trading
            .active
            .as_ref()
            .filter(|job| job.sweep.is_some())
        else {
            return false;
        };
        // The head transaction may have reached Lighter unless its error says otherwise.
        if job.effect.is_some() && !job.head_refused && error.outcome != Some(Outcome::NotSent) {
            self.sweep_settle_head(State::Lost(error.clone().outcome(Outcome::Unknown)));
        }
        self.sweep_finish(cx, Some(error));
        true
    }

    /// What an engine-sealed ending of the active sweep leaves of each order.
    pub(crate) fn sweep_expired(
        &self,
        owner: safe_cex_engine::request_context::Owner,
        error: VenueError,
    ) -> VenueError {
        self.trading
            .jobs()
            .find(|job| job.preflight.owner() == owner)
            .and_then(|job| job.sweep.as_ref())
            .and_then(|sweep| sweep.verdict(Some(&error)).err())
            .unwrap_or(error)
    }

    /// Ends the command with what is known of each order. `unsent` is why the ones still
    /// waiting stay unsent.
    pub(super) fn sweep_finish(&mut self, cx: &mut Cx<'_, Pending>, unsent: Option<&VenueError>) {
        if let Some(timer) = self.trading.proof_timer.take() {
            cx.clear_timer(timer);
        }
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        let Some(mut sweep) = job.sweep.take() else {
            return;
        };
        let mut unproven = job.effect.is_some();
        for row in &mut sweep.rows {
            let receipt = match &mut row.state {
                State::Acked(receipt) => receipt.take(),
                _ => None,
            };
            match row.end {
                Some(End::Cancelled) => {
                    // A receipt the engine no longer holds leaves the command Unknown by itself.
                    let _ = receipt.map(|receipt| cx.confirm_pending_cancel(receipt));
                    self.note_cancelled(&row.id);
                    self.record_cancel(&row.id, cx.now);
                    cx.store.remove_orders(&[&row.id]);
                    if let Some(client) = &row.client {
                        self.account.unnamed_placements.remove(client);
                        cx.store.forget_lost_orders(&[client]);
                    }
                }
                Some(End::Filled(amount)) => {
                    let error = already_filled(&row.symbol, amount);
                    let _ = receipt.map(|receipt| cx.reject_pending_cancel(receipt, error));
                    cx.store.forget_lost_orders(&[&row.id]);
                }
                // The unproven transaction may yet fail without consuming its nonce.
                None => unproven |= matches!(row.state, State::Acked(_) | State::Lost(_)),
            }
        }
        if unproven {
            self.trading.doubt_nonce_from(job.sent_nonce);
        }
        let verdict = sweep.verdict(unsent);
        if verdict.is_err() {
            self.refresh_orders(cx);
        }
        let result = || serde_json::to_string(&job.ids).unwrap();
        match (&job.plan, verdict) {
            (Some(plan), verdict) => {
                if let (Some(slot), Some(context)) = (&job.slot, &job.live) {
                    let _ = cx.finish_plan_call(plan, slot, context);
                }
                if let Err(error) = verdict {
                    if error.outcome == Some(Outcome::Unknown) {
                        let _ = cx.inherit_plan_uncertainty(plan);
                        let _ = cx.override_plan_failure_message(plan, error.message.clone());
                    }
                    let _ = cx.fail_plan(plan, error);
                } else if cx.done_plan(plan, result()).is_err() {
                    // The engine never lets a command with an unanswered write succeed, even
                    // with its order proven cancelled.
                    let _ = cx.fail_plan(plan, uncertain(UNKNOWN_TEXT));
                }
            }
            (None, verdict) => {
                if let Some(context) = &job.live {
                    let _ = cx.finish_http_context(context);
                }
                if let Err(error) = verdict {
                    let _ = cx.fail_preflight(&job.preflight, error);
                } else {
                    let _ = cx.done_empty_plan(&job.preflight, result());
                }
            }
        }
        self.trade_wake_next(cx);
    }
}

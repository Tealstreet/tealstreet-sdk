//! Hosted CLI routing. The account runtime owns scheduling, I/O and disposal.
use outcome::{Legs, Verb, at_least, refusal, settle, step_rank};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};

#[cfg(not(target_arch = "wasm32"))]
mod activity;
mod algo_commands;
mod capabilities;
mod chart;
mod configuration;
#[cfg(not(target_arch = "wasm32"))]
mod deadline;
mod display;
pub use algo_commands::{AlgoReply, AlgoRequest};
pub mod native;
mod order_tools;
mod outcome;
mod placement;
mod protection;
#[doc(hidden)]
pub use protection::{close_orders, is_leg_of};
mod swarm;
mod waits;

pub const MAX_COMMAND_BYTES: usize = 16 * 1024;
pub const MAX_STEPS: usize = 128;
pub const MAX_PARALLEL: usize = 32;

/// The runtime projects its engine store into the existing TS store shape.
/// `call` routes through the server's engine-backed callMethod translator.
pub trait Host {
    #[cfg(not(target_arch = "wasm32"))]
    fn activity(&mut self, _state: Value) {}
    #[cfg(not(target_arch = "wasm32"))]
    fn deadline_expired(&self) -> bool {
        false
    }
    fn snapshot(&self) -> Value;
    /// Some symbol is stale, so a step's symbols are worth working out.
    fn any_stale(&self) -> bool {
        false
    }
    /// Nothing streams this symbol, so its price is read again before an order uses it.
    fn is_stale(&self, _symbol: &str) -> bool {
        false
    }
    fn call(&mut self, token: u64, method: &str, args: Value) -> Result<(), Value>;
    fn emit(&mut self, op: &str, data: Value);
    fn algo(&mut self, _request: AlgoRequest) -> Result<AlgoReply, Value> {
        Err(
            json!({"message":"Automated orders aren’t available on this server","outcome":"notSent"}),
        )
    }
    fn random(&mut self) -> Result<f64, String> {
        Err("Random distribution unavailable".into())
    }
    fn parallel_in_flight(&self) -> usize {
        0
    }
    fn call_scoped(
        &mut self,
        token: u64,
        method: &str,
        args: Value,
        _parallel: bool,
    ) -> Result<(), Value> {
        self.call(token, method, args)
    }
}

#[derive(Default)]
pub struct Exec {
    next: u64,
    #[cfg(not(target_arch = "wasm32"))]
    activities: activity::Activities,
    chains: HashMap<u64, Chain>,
    pending: HashMap<u64, Pending>,
    disposed: bool,
    swarms: HashMap<u64, Swarm>,
    /// The [`READ_PRICES`] calls in flight and the chain each one holds.
    reads: Vec<(u64, u64)>,
}
struct Chain {
    /// The next step's prices were read, or could not be.
    priced: bool,
    wait_barrier: bool,
    /// The step running is a `close`: nothing after it may run unless it is confirmed.
    close_step: bool,
    symbol: String,
    req_id: Option<Value>,
    steps: VecDeque<String>,
    last: Option<Value>,
    /// Whether the current step makes requests that can change something.
    sends: bool,
    /// What the last step, and all steps before it, may have done (`outcome::step_rank`).
    last_rank: usize,
    earlier: usize,
}
impl Chain {
    fn finish_step(&mut self, result: Value) {
        self.earlier = self.earlier.max(self.last_rank);
        self.last_rank = if self.sends { step_rank(&result) } else { 0 };
        self.last = Some(result);
    }
    /// The last step's result, whose outcome never denies what an earlier step did.
    fn into_reply(self) -> Value {
        let mut result = self.last.unwrap_or_else(|| json!({"handled":false}));
        if let Some(error) = result.get_mut("errorDetails") {
            at_least(error, self.earlier);
        }
        result
    }
}
impl Chain {
    /// Drops the steps after a failed `close` and names them, in the CLI runner's words.
    fn stop_after_close(&mut self) -> Option<String> {
        if !self.close_step || self.steps.is_empty() {
            return None;
        }
        let steps: Vec<_> = self.steps.drain(..).collect();
        Some(format!(
            "Chain stopped after a failed step. Not run: {}",
            steps.join("; ")
        ))
    }
}
struct Pending {
    #[cfg(not(target_arch = "wasm32"))]
    activity: (u64, usize),
    chain: Option<u64>,
    req_id: Option<Value>,
    success: String,
    actions: VecDeque<Action>,
    /// Set when the command makes several requests, so its result speaks for each.
    legs: Option<Legs>,
    leg_summary: Option<String>,
    order_ids: Option<Vec<String>>,
    parallel: bool,
    succeeded: usize,
    failed: usize,
    group: Option<(u64, usize)>,
    current_place: bool,
    native_summary: bool,
    /// The method's own error speaks for every call it made.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // read only by deadline.rs
    whole_outcome: bool,
    /// A failure is also an `error` event: a macro button reads no reply.
    notify_failure: bool,
}
impl Pending {
    fn success_message(&self) -> String {
        self.success
            .replace(
                "{ids}",
                &self
                    .order_ids
                    .as_ref()
                    .map(|ids| ids.join(","))
                    .unwrap_or_default(),
            )
            .replace("{ok}", &self.succeeded.to_string())
    }
}

fn message_of(error: &Value) -> &str {
    error["message"].as_str().unwrap_or("Command failed")
}
enum Evaluation {
    Done(Value),
    Text {
        message: String,
        result: Value,
    },
    Place(VecDeque<placement::Placement>),
    Swarm {
        batch: placement::Batch,
        symbol: String,
        side: String,
    },
    Batch {
        batch: placement::Batch,
        success: String,
    },
    Sequence {
        actions: VecDeque<Action>,
        success: String,
        legs: Option<Legs>,
    },
    Call {
        method: &'static str,
        args: Value,
        success: String,
    },
}

/// A call, its arguments, and what resting orders cut from its order.
type Prepared = (&'static str, Value, Option<String>);
enum Action {
    Buy(placement::Placement),
    Order(Value),
    Amend { order: Value, price: f64 },
    Call(&'static str, Value),
}
/// `be`'s one host call: the new stop goes in before the old one goes (`protection::move_stop`).
pub(crate) const MOVE_STOP: &str = "moveStop";
/// `close`'s one host call: it sends every leg and proves the full ones gone (`native::close`).
pub(crate) const CLOSE_POSITIONS: &str = "closePositions";
/// Only a venue with a ticker interest has prices nothing streams; no other wasm links the reads.
pub(crate) const READS: bool = cfg!(feature = "ticker-interest");
/// Reads the named symbols' prices into the store. It always succeeds: a price that could not
/// be read stays stale, and whatever needs it then refuses (`priced`).
pub(crate) const READ_PRICES: &str = "readPrices";
impl Action {
    fn prepare(self, store: &Value) -> Result<Prepared, String> {
        let (order, cut) = match self {
            Self::Buy(spec) => spec.prepare(store)?,
            Self::Order(order) => placement::prepare_order_and_cut(order, store)?,
            Self::Call(method, args) => return Ok((method, args, None)),
            Self::Amend { order, price } => {
                let price = protection::amend_price(&order, price, store)?;
                let args = json!([{"update":{"price":price},"order":order}]);
                return Ok(("updateOrder", args, None));
            }
        };
        Ok(("placeOrder", json!([order]), cut))
    }
}

struct Swarm {
    #[cfg(not(target_arch = "wasm32"))]
    activity: (u64, usize),
    chain: Option<u64>,
    req_id: Option<Value>,
    symbol: String,
    side: String,
    results: Vec<Option<Result<Value, Value>>>,
}

impl Exec {
    /// Start one existing `exec` payload. No callback is replayed after dispose.
    pub fn handle(&mut self, payload: &Value, host: &mut impl Host) {
        if self.disposed {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        let id = self.id();
        #[cfg(not(target_arch = "wasm32"))]
        let total = payload["command"]
            .as_str()
            .unwrap_or("")
            .split(';')
            .filter(|s| !s.trim().is_empty())
            .count();
        #[cfg(not(target_arch = "wasm32"))]
        self.activities.start(id, total, host);
        let req_id = payload.get("reqId").cloned();
        let Some(object) = payload.as_object() else {
            log(host, &req_id, "Invalid command payload.");
            reply(
                host,
                &req_id,
                json!({"handled":false,"success":false,"error":"Invalid command payload."}),
            );
            #[cfg(not(target_arch = "wasm32"))]
            self.activities.dispatched(id, true, host);
            return;
        };
        let Some(command) = object.get("command").and_then(Value::as_str) else {
            let message = "Command failed: Invalid command payload.";
            log(host, &req_id, message);
            reply(host, &req_id, refusal(message));
            #[cfg(not(target_arch = "wasm32"))]
            self.activities.dispatched(id, true, host);
            return;
        };
        if command.len() > MAX_COMMAND_BYTES {
            resource_refusal(host, &req_id);
            #[cfg(not(target_arch = "wasm32"))]
            self.activities.dispatched(id, true, host);
            return;
        }
        let steps: VecDeque<String> = command
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let parallel = steps.iter().filter(|s| s.starts_with('@')).count();
        let in_flight = self
            .pending
            .values()
            .filter(|p| p.chain.is_none())
            .count()
            .max(host.parallel_in_flight());
        if steps.len() > MAX_STEPS || parallel + in_flight > MAX_PARALLEL {
            resource_refusal(host, &req_id);
            #[cfg(not(target_arch = "wasm32"))]
            self.activities.dispatched(id, true, host);
            return;
        }
        #[cfg(target_arch = "wasm32")]
        let id = self.id();
        self.chains.insert(
            id,
            Chain {
                priced: false,
                wait_barrier: false,
                close_step: false,
                symbol: object
                    .get("symbol")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .into(),
                req_id,
                steps,
                last: None,
                sends: false,
                last_rank: 0,
                earlier: 0,
            },
        );
        self.drive(id, host);
    }

    /// Complete exactly one dispatched command; duplicate/late replies are ignored.
    pub fn complete(&mut self, token: u64, result: Result<Value, Value>, host: &mut impl Host) {
        if self.disposed {
            return;
        }
        if READS && let Some(at) = self.reads.iter().position(|(read, _)| *read == token) {
            let (_, chain) = self.reads.swap_remove(at);
            return self.drive(chain, host);
        }
        let Some(pending) = self.pending.remove(&token) else {
            return;
        };
        let mut pending = pending;
        let mut result = result;
        if pending.native_summary
            && let Ok(value) = &result
        {
            if let Some(summary) = value["summary"].as_str() {
                pending.success = summary.into();
            } else {
                result = Err(
                    json!({"message":"The server reply didn’t confirm this action. Check your open orders before trying again.","outcome":"unknown"}),
                );
            }
        }
        if let Ok(value) = &result
            && pending.current_place
        {
            if let Some(returned) = value.as_array().filter(|a| a.iter().all(Value::is_string)) {
                if let Some(ids) = pending.order_ids.as_mut() {
                    ids.extend(returned.iter().map(|v| v.as_str().unwrap().to_string()));
                }
            } else {
                result = Err(
                    json!({"message":"The exchange reply didn’t confirm this order. Check your open orders before trying again.","outcome":"unknown"}),
                );
            }
        }
        if let Some((group, index)) = pending.group {
            self.complete_swarm(group, index, result, host);
            return;
        }
        if let Some(legs) = pending.legs.as_mut() {
            legs.record(result.clone());
        }
        #[cfg(not(target_arch = "wasm32"))]
        if host.deadline_expired() {
            self.complete_expired(pending, result, host);
            return;
        }
        if result.is_ok() {
            pending.succeeded += 1;
        } else {
            pending.failed += 1;
        }
        let attempt_all = pending.legs.as_ref().is_some_and(|legs| legs.attempt_all);
        if result.is_ok() || attempt_all {
            if let Err(error) = &result {
                log(
                    host,
                    &pending.req_id,
                    &format!(
                        "Error: Command failed: {}",
                        error["message"].as_str().unwrap_or("Command failed")
                    ),
                );
            }
            while let Some(action) = pending.actions.pop_front() {
                match action.prepare(&host.snapshot()) {
                    Ok(prepared) => {
                        self.send(pending, prepared, host);
                        return;
                    }
                    Err(message) => {
                        let error = json!({"message":message,"outcome":"notSent"});
                        if let Some(legs) = pending.legs.as_mut() {
                            legs.record(Err(error.clone()));
                        }
                        if attempt_all {
                            pending.failed += 1;
                            log(host, &pending.req_id, &format!("Error: {message}"));
                            continue;
                        }
                        result = Err(error);
                        break;
                    }
                }
            }
        }
        if let Some(legs) = pending.legs.take() {
            let (settled, message) = legs.settle(true);
            result = settled.error.map_or(Ok(Value::Null), Err);
            pending.leg_summary = result.is_err().then_some(message);
        }
        let result = match result {
            Ok(_) => {
                let message = pending.success_message();
                if pending.native_summary {
                    log(host, &pending.req_id, &message);
                } else {
                    for line in message.split('\n') {
                        log(host, &pending.req_id, line);
                    }
                }
                let mut result = json!({"handled":true,"success":true});
                if let Some(ids) = pending.order_ids {
                    result["data"] = json!({"orderIds":ids});
                }
                result
            }
            Err(mut error) => {
                let mut message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Command failed")
                    .to_string();
                if let Some(summary) = pending.leg_summary.take() {
                    message = summary;
                }
                let chain = pending.chain.and_then(|id| self.chains.get_mut(&id));
                if let Some(stopped) = chain.and_then(Chain::stop_after_close) {
                    message = format!("{message}\n{stopped}");
                    if let Some(details) = error.as_object_mut() {
                        details.insert("message".into(), json!(message));
                    }
                }
                log(
                    host,
                    &pending.req_id,
                    &format!("Error: Command failed: {message}"),
                );
                // A macro button reads no reply, so an order that may be live is also an `error` event.
                let unconfirmed = error["outcome"] == "unknown"
                    || pending.current_place && error["outcome"].is_null();
                if unconfirmed || pending.notify_failure {
                    host.emit("error", json!(message));
                }
                let mut result = json!({"handled":true,"success":false,"error":message,"errorReported":true,"errorDetails":error});
                // An accepted order stays usable when a later one failed.
                if let Some(ids) = pending.order_ids.filter(|ids| !ids.is_empty()) {
                    result["data"] = json!({"orderIds":ids});
                }
                result
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        self.activities.complete(
            pending.activity,
            result["success"] == false || pending.failed > 0,
            host,
        );
        if let Some(id) = pending.chain {
            if let Some(chain) = self.chains.get_mut(&id) {
                let mut result = result;
                if chain.wait_barrier && result["success"] == false {
                    stop_wait_chain(chain, &mut result, host);
                }
                chain.finish_step(result);
            }
            self.drive(id, host);
        }
    }

    /// Says what resting orders cut before the smaller order goes, as the TypeScript CLI does.
    fn send(&mut self, pending: Pending, (method, args, cut): Prepared, host: &mut impl Host) {
        log_cuts(host, &pending.req_id, cut);
        self.issue(pending, method, args, host);
    }

    fn issue(&mut self, mut pending: Pending, method: &str, args: Value, host: &mut impl Host) {
        #[cfg(not(target_arch = "wasm32"))]
        self.activities.context(pending.activity, &args, true, host);
        let token = self.id();
        let parallel = pending.parallel;
        pending.current_place = matches!(method, "placeOrder" | "placeOrders");
        self.pending.insert(token, pending);
        if let Err(error) = host.call_scoped(token, method, args, parallel) {
            self.complete(token, Err(error), host);
        }
    }

    fn complete_swarm(
        &mut self,
        id: u64,
        index: usize,
        result: Result<Value, Value>,
        host: &mut impl Host,
    ) {
        let Some(group) = self.swarms.get_mut(&id) else {
            return;
        };
        if group.results[index].is_some() {
            return;
        }
        group.results[index] = Some(result);
        if group.results.iter().any(Option::is_none) {
            return;
        }
        let group = self.swarms.remove(&id).unwrap();
        let settled = settle(group.results.into_iter().flatten().collect(), &[]);
        #[cfg(not(target_arch = "wasm32"))]
        if host.deadline_expired() {
            let nothing_sent =
                settled.nothing_sent() && self.only_step_begun(group.activity, group.chain);
            self.finish_expired(
                group.activity,
                group.chain,
                &group.req_id,
                deadline::ExpiredOutcome {
                    message: settled.expired_message(),
                    completed: settled.error.is_none(),
                    order_ids: settled.ids,
                    error: settled.error,
                    nothing_sent,
                },
                host,
            );
            return;
        }
        let summary = settled.summary(&group.symbol, &group.side);
        log(host, &group.req_id, &summary);
        #[cfg(not(target_arch = "wasm32"))]
        let failed = settled.error.is_some();
        // A macro button reads no reply, so an order that may be live is also an `error` event.
        let unconfirmed = settled.unconfirmed > 0;
        if unconfirmed {
            host.emit("error", json!(summary));
        }
        let mut result = if settled.placed > 0 && !unconfirmed {
            json!({"handled":true,"success":true})
        } else {
            json!({"handled":true,"success":false,"error":summary})
        };
        if unconfirmed {
            result["errorReported"] = json!(true);
        }
        if settled.placed > 0 {
            result["data"] = json!({"orderIds":settled.ids});
        }
        if let Some(error) = settled.error {
            result["errorDetails"] = error;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.activities.complete(group.activity, failed, host);
        if let Some(chain) = group.chain {
            if let Some(chain) = self.chains.get_mut(&chain) {
                chain.finish_step(result);
            }
            self.drive(chain, host);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn abandon_activity(&mut self, host: &mut impl Host) {
        self.activities.abandon(host);
    }

    /// The owning socket's close disposes its scope; issued writes are not resent.
    pub fn dispose(&mut self) {
        self.disposed = true;
        self.pending.clear();
        self.chains.clear();
        self.swarms.clear();
        self.reads.clear();
    }

    fn id(&mut self) -> u64 {
        self.next = self
            .next
            .checked_add(1)
            .expect("exec token space exhausted");
        self.next
    }

    fn drive(&mut self, id: u64, host: &mut impl Host) {
        while let Some(mut chain) = self.chains.remove(&id) {
            if READS
                && !std::mem::take(&mut chain.priced)
                && host.any_stale()
                && let Some(text) = chain.steps.front()
            {
                let mut symbols = step_symbols(&chain.symbol, text, &host.snapshot());
                symbols.retain(|symbol| host.is_stale(symbol));
                if !symbols.is_empty() {
                    chain.priced = true;
                    self.chains.insert(id, chain);
                    let token = self.id();
                    self.reads.push((token, id));
                    if host.call(token, READ_PRICES, json!(symbols)).is_err() {
                        self.complete(token, Ok(Value::Null), host);
                    }
                    return;
                }
            }
            let Some(text) = chain.steps.pop_front() else {
                #[cfg(not(target_arch = "wasm32"))]
                self.activities.dispatched(id, false, host);
                let req_id = chain.req_id.take();
                reply(host, &req_id, chain.into_reply());
                return;
            };
            let (parallel, text) = match text.strip_prefix('@') {
                Some(s) => (true, s),
                None => (false, text.as_str()),
            };
            if !parallel {
                let head = positional(text)
                    .first()
                    .and_then(|head| display::canonical(head));
                chain.wait_barrier = matches!(head, Some("wait" | "sleep"));
                chain.close_step = head == Some("close");
            }
            #[cfg(not(target_arch = "wasm32"))]
            let step = self
                .activities
                .begin(id, text, &chain.symbol, &host.snapshot(), host);
            let action = evaluate(&chain.symbol, text, &host.snapshot(), &chain.req_id, host);
            let sends = !matches!(
                action,
                Evaluation::Text { .. }
                    | Evaluation::Done(_)
                    | Evaluation::Call {
                        method: "execWait" | "fetchOHLCV",
                        ..
                    }
            );
            if !parallel {
                chain.sends = sends;
            } else if sends {
                // Nobody waits for this step, so the reply cannot say how it ended.
                chain.earlier = outcome::UNKNOWN;
            }
            match action {
                Evaluation::Text { message, result } => {
                    #[cfg(not(target_arch = "wasm32"))]
                    self.activities
                        .complete((id, step), result["success"] == false, host);
                    log(host, &chain.req_id, &message);
                    if !parallel {
                        chain.finish_step(result);
                    }
                    self.chains.insert(id, chain);
                }
                Evaluation::Done(mut result) => {
                    #[cfg(not(target_arch = "wasm32"))]
                    self.activities
                        .complete((id, step), result["success"] == false, host);
                    if !parallel {
                        if chain.wait_barrier && result["success"] == false {
                            stop_wait_chain(&mut chain, &mut result, host);
                        }
                        if result["success"] == false
                            && let Some(stopped) = chain.stop_after_close()
                        {
                            let error = result["error"].as_str().unwrap_or("Command failed");
                            result["error"] = json!(format!("{error}\n{stopped}"));
                        }
                        if chain.req_id.is_none()
                            && result["handled"] == true
                            && result["success"] == false
                            && result["errorReported"] != true
                        {
                            log(
                                host,
                                &chain.req_id,
                                result["error"].as_str().unwrap_or("Command failed"),
                            );
                        }
                        chain.finish_step(result);
                    }
                    self.chains.insert(id, chain);
                }
                Evaluation::Place(mut placements) => {
                    let legs = (placements.len() > 1).then(|| {
                        let names = placements.iter().map(|p| p.symbol.clone()).collect();
                        Legs::new(Verb::Place, names, false)
                    });
                    let first = placements
                        .pop_front()
                        .expect("placement parser returns at least one");
                    let order = first.prepare(&host.snapshot());
                    let pending = Pending {
                        #[cfg(not(target_arch = "wasm32"))]
                        activity: (id, step),
                        chain: (!parallel).then_some(id),
                        req_id: chain.req_id.clone(),
                        success: if placements.is_empty() {
                            "Order placed".into()
                        } else {
                            "Orders placed".into()
                        },
                        actions: placements.into_iter().map(Action::Buy).collect(),
                        legs,
                        leg_summary: None,
                        order_ids: Some(Vec::new()),
                        parallel,
                        succeeded: 0,
                        failed: 0,
                        group: None,
                        current_place: false,
                        native_summary: false,
                        whole_outcome: false,
                        notify_failure: false,
                    };
                    self.chains.insert(id, chain);
                    match order {
                        Ok((order, cut)) => {
                            self.send(pending, ("placeOrder", json!([order]), cut), host);
                        }
                        Err(message) => {
                            let token = self.id();
                            self.pending.insert(token, pending);
                            self.complete(
                                token,
                                Err(json!({"message":message,"outcome":"notSent"})),
                                host,
                            );
                        }
                    }
                    if !parallel {
                        return;
                    }
                }
                Evaluation::Swarm {
                    batch,
                    symbol,
                    side,
                } => {
                    let count = batch.orders.len();
                    if count + self.pending.len().max(host.parallel_in_flight()) > MAX_PARALLEL {
                        if !parallel {
                            chain.finish_step(refusal(
                                "EXEC command exceeds native resource limits",
                            ));
                        }
                        log(
                            host,
                            &chain.req_id,
                            "EXEC command exceeds native resource limits",
                        );
                        #[cfg(not(target_arch = "wasm32"))]
                        self.activities.complete((id, step), true, host);
                        self.chains.insert(id, chain);
                        continue;
                    }
                    log_cuts(host, &chain.req_id, batch.cuts);
                    log_cuts(host, &chain.req_id, batch.left_out.iter().cloned());
                    // An order not sent has its answer already, so the summary counts it.
                    let mut results = vec![None; count];
                    results.extend(
                        batch.left_out.into_iter().map(|message| {
                            Some(Err(json!({"message":message,"outcome":"notSent"})))
                        }),
                    );
                    let group = self.id();
                    let req_id = chain.req_id.clone();
                    self.swarms.insert(
                        group,
                        Swarm {
                            #[cfg(not(target_arch = "wasm32"))]
                            activity: (id, step),
                            chain: (!parallel).then_some(id),
                            req_id: req_id.clone(),
                            symbol,
                            side,
                            results,
                        },
                    );
                    self.chains.insert(id, chain);
                    for (index, order) in batch.orders.into_iter().enumerate() {
                        let pending = Pending {
                            #[cfg(not(target_arch = "wasm32"))]
                            activity: (id, step),
                            chain: None,
                            req_id: req_id.clone(),
                            success: String::new(),
                            actions: VecDeque::new(),
                            legs: None,
                            leg_summary: None,
                            order_ids: None,
                            parallel: true,
                            succeeded: 0,
                            failed: 0,
                            group: Some((group, index)),
                            current_place: false,
                            native_summary: false,
                            whole_outcome: false,
                            notify_failure: false,
                        };
                        self.issue(pending, "placeOrder", json!([order]), host);
                    }
                    if !parallel {
                        return;
                    }
                }
                Evaluation::Batch { batch, success } => {
                    log_cuts(host, &chain.req_id, batch.cuts);
                    log_cuts(host, &chain.req_id, batch.left_out);
                    let orders = batch.orders;
                    let pending = Pending {
                        #[cfg(not(target_arch = "wasm32"))]
                        activity: (id, step),
                        chain: (!parallel).then_some(id),
                        req_id: chain.req_id.clone(),
                        success,
                        actions: VecDeque::new(),
                        legs: None,
                        leg_summary: None,
                        order_ids: Some(Vec::new()),
                        parallel,
                        succeeded: 0,
                        failed: 0,
                        group: None,
                        current_place: false,
                        native_summary: false,
                        whole_outcome: false,
                        notify_failure: false,
                    };
                    self.chains.insert(id, chain);
                    self.issue(pending, "placeOrders", json!([orders]), host);
                    if !parallel {
                        return;
                    }
                }
                Evaluation::Sequence {
                    mut actions,
                    success,
                    legs,
                } => {
                    let Some(first) = actions.pop_front() else {
                        #[cfg(not(target_arch = "wasm32"))]
                        self.activities.complete((id, step), false, host);
                        log(host, &chain.req_id, &success.replace("{ok}", "0"));
                        if !parallel {
                            chain.sends = false;
                            chain.finish_step(json!({"handled":true,"success":true}));
                        }
                        self.chains.insert(id, chain);
                        continue;
                    };
                    let pending = Pending {
                        #[cfg(not(target_arch = "wasm32"))]
                        activity: (id, step),
                        chain: (!parallel).then_some(id),
                        req_id: chain.req_id.clone(),
                        success,
                        actions,
                        legs,
                        leg_summary: None,
                        order_ids: None,
                        parallel,
                        succeeded: 0,
                        failed: 0,
                        group: None,
                        current_place: false,
                        native_summary: false,
                        whole_outcome: false,
                        notify_failure: false,
                    };
                    self.chains.insert(id, chain);
                    match first.prepare(&host.snapshot()) {
                        Ok(prepared) => self.send(pending, prepared, host),
                        Err(message) => {
                            let token = self.id();
                            self.pending.insert(token, pending);
                            self.complete(
                                token,
                                Err(json!({"message":message,"outcome":"notSent"})),
                                host,
                            );
                        }
                    }
                    if !parallel {
                        return;
                    }
                }
                Evaluation::Call {
                    method,
                    args,
                    success,
                } => {
                    let token = self.id();
                    self.pending.insert(
                        token,
                        Pending {
                            #[cfg(not(target_arch = "wasm32"))]
                            activity: (id, step),
                            chain: (!parallel).then_some(id),
                            req_id: chain.req_id.clone(),
                            success,
                            actions: VecDeque::new(),
                            legs: None,
                            leg_summary: None,
                            order_ids: None,
                            parallel,
                            succeeded: 0,
                            failed: 0,
                            group: None,
                            current_place: false,
                            native_summary: matches!(
                                method,
                                "nuke" | "fetchOHLCV" | MOVE_STOP | CLOSE_POSITIONS
                            ),
                            whole_outcome: method == CLOSE_POSITIONS,
                            notify_failure: matches!(method, MOVE_STOP | CLOSE_POSITIONS),
                        },
                    );
                    self.chains.insert(id, chain);
                    #[cfg(not(target_arch = "wasm32"))]
                    self.activities.context((id, step), &args, false, host);
                    match host.call_scoped(token, method, args, parallel) {
                        Ok(()) if !parallel => return,
                        Ok(()) => {}
                        Err(error) => {
                            self.complete(token, Err(error), host);
                            if !parallel {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn stop_wait_chain(chain: &mut Chain, result: &mut Value, host: &mut impl Host) {
    chain.steps.clear();
    let error = format!(
        "chain stopped: wait did not complete: {}",
        result["error"].as_str().unwrap_or("wait failed")
    );
    log(host, &chain.req_id, &error);
    result["error"] = json!(error);
    result["errorReported"] = json!(true);
}

fn reply(host: &mut impl Host, req_id: &Option<Value>, mut result: Value) {
    if let Some(id) = req_id {
        result["reqId"] = id.clone();
        host.emit("exec-result", result);
    }
}
fn log(host: &mut impl Host, req_id: &Option<Value>, message: &str) {
    let mut data = json!({"message":message});
    if let Some(id) = req_id {
        data["reqId"] = id.clone();
    }
    host.emit("exec-log", data);
}
fn log_cuts(host: &mut impl Host, req_id: &Option<Value>, cuts: impl IntoIterator<Item = String>) {
    for cut in cuts {
        log(host, req_id, &cut);
    }
}
fn done() -> Evaluation {
    Evaluation::Done(json!({"handled":true,"success":true}))
}
fn resource_refusal(host: &mut impl Host, req_id: &Option<Value>) {
    let message = "EXEC command exceeds native resource limits";
    log(host, req_id, message);
    reply(host, req_id, refusal(message));
}
fn failed(message: String) -> Evaluation {
    Evaluation::Done(refusal(&message))
}
fn rows<'a>(store: &'a Value, key: &str) -> &'a [Value] {
    store
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}
/// The ticker an order may be priced from: absent while its price is old, so the command
/// refuses as it does before any price has arrived.
fn priced<'a>(store: &'a Value, symbol: &str) -> &'a Value {
    if READS
        && rows(store, "staleTickers")
            .iter()
            .any(|stale| stale == symbol)
    {
        return &Value::Null;
    }
    rows(store, "tickers")
        .iter()
        .find(|ticker| ticker["symbol"] == symbol)
        .unwrap_or(&Value::Null)
}
/// The symbols whose price a step uses to size or price an order.
fn step_symbols(focused: &str, text: &str, store: &Value) -> Vec<String> {
    let args = positional(text.strip_prefix('@').unwrap_or(text));
    let Some(head) = args.first().map(|head| head.to_ascii_lowercase()) else {
        return Vec::new();
    };
    let args = &args[1..];
    match display::canonical(&head).unwrap_or(&head) {
        "buy" | "sell" | "stop" | "be" | "trail" | "scale" | "swarm" | "chase" | "twap" => {}
        // Closing all of a position, or a part of it, uses no price.
        "close" | "c"
            if args
                .iter()
                .any(|arg| arg.contains('$') || arg.contains("bal")) =>
        {
            if matches!(args[0].as_str(), "longs" | "shorts" | "allpos" | "all") {
                let held = rows(store, "positions").iter();
                return held
                    .filter_map(|position| position["symbol"].as_str().map(str::to_owned))
                    .collect();
            }
        }
        _ => return Vec::new(),
    }
    let named = args
        .iter()
        .filter(|arg| !placement::KEYWORDS.contains(&arg.to_ascii_lowercase().as_str()))
        .flat_map(|arg| arg.split(','));
    let mut symbols: Vec<String> = named.filter_map(|part| resolve(store, part)).collect();
    // Always: another word (`to`, `into`) can also name a market.
    if !symbols.iter().any(|symbol| symbol == focused) {
        symbols.push(focused.to_owned());
    }
    symbols
}
fn resolve(store: &Value, symbol: &str) -> Option<String> {
    let upper = symbol.trim().to_uppercase();
    let markets = rows(store, "markets");
    if let Some(m) = markets.iter().find(|m| {
        m["symbol"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(&upper))
    }) {
        return m["symbol"].as_str().map(String::from);
    }
    let quote = if upper.ends_with("USDC") {
        "USDC"
    } else if upper.ends_with("USD") {
        "USD"
    } else {
        "USDT"
    };
    let base = markets
        .iter()
        .filter_map(|m| m["base"].as_str())
        .filter(|base| {
            !base.is_empty()
                && upper.strip_prefix(base).is_some_and(|rest| {
                    matches!(
                        rest,
                        "" | "USDT"
                            | "USDC"
                            | "USD"
                            | "PERP"
                            | "-PERP"
                            | "/USDT"
                            | "/USDC"
                            | "/USD"
                    )
                })
        })
        .max_by_key(|base| base.len())?;
    markets
        .iter()
        .find(|m| m["base"] == base && m["quote"] == quote)?
        .get("symbol")?
        .as_str()
        .map(String::from)
}

fn evaluate(
    symbol: &str,
    text: &str,
    store: &Value,
    req_id: &Option<Value>,
    host: &mut impl Host,
) -> Evaluation {
    let mut args = positional(text);
    if let Some(head) = args.first_mut() {
        *head = display::canonical(head)
            .map(str::to_string)
            .unwrap_or_else(|| head.to_ascii_lowercase());
    }
    if let Some(error) = args.first().and_then(|head| refused_token(text, head)) {
        return failed(error);
    }
    if !args.is_empty()
        && let Some(result) = configuration::evaluate(symbol, &args, store)
    {
        return result;
    }
    if !args.is_empty()
        && let Some(result) = display::evaluate(symbol, &args, store, text)
    {
        return result;
    }
    if args.len() == 1
        && rows(store, "markets").iter().any(|m| {
            m["symbol"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&args[0]))
        })
    {
        return display::evaluate(symbol, &["symbol".into(), args[0].clone()], store, text)
            .expect("symbol command");
    }
    let Some(head) = args.first().map(String::as_str) else {
        return Evaluation::Done(json!({"handled":true}));
    };
    match head {
        "echo" | "say" => {
            log(host, req_id, &args[1..].join(" "));
            done()
        }
        "last-price" | "lp" | "l" | "mark-price" | "mp" | "m" | "index-price" | "ip" | "i" => {
            let key = match head {
                "last-price" | "lp" | "l" => "last",
                "mark-price" | "mp" | "m" => "mark",
                _ => "index",
            };
            let symbols = args.get(1).map_or_else(
                || vec![symbol.to_string()],
                |list| list.split(',').filter_map(|s| resolve(store, s)).collect(),
            );
            let mut lines = Vec::new();
            for symbol in symbols {
                let price = rows(store, "tickers")
                    .iter()
                    .find(|t| t["symbol"] == symbol)
                    .and_then(|t| t[key].as_f64())
                    .filter(|p| *p != 0.);
                lines.push(match price {
                    Some(price) => format!(
                        "{}{} Price: {symbol} @ {price}",
                        key[..1].to_uppercase(),
                        &key[1..]
                    ),
                    None => format!("Ticker {symbol} was not found or is not loaded yet"),
                });
            }
            log(host, req_id, &lines.join("\n"));
            done()
        }
        "buy" | "b" | "sell" | "s" => match placement::parse(symbol, &args, store) {
            Ok(orders) => Evaluation::Place(orders),
            Err(error) => failed(error),
        },
        "sleep" | "wait" => waits::evaluate(symbol, &args),
        "chase" | "chasers" | "twap" | "tasks" | "kill" => {
            algo_commands::evaluate(symbol, &args, store, req_id, host)
        }
        "swarm" => match swarm::prepare(symbol, &args, store, host) {
            Ok((batch, symbol, side)) => Evaluation::Swarm {
                batch,
                symbol,
                side,
            },
            Err(error) => failed(error),
        },
        "scale" | "bump" => order_tools::evaluate(symbol, &args, store, text),
        "close" | "c" | "stop" | "be" | "breakeven" | "trail" | "move" | "mv" => {
            protection::evaluate(symbol, &args, store, text)
        }
        "chart" => chart::evaluate(symbol, &args, store),
        "nuke" => {
            let mode = args.get(1).map(String::as_str).unwrap_or("all");
            if !matches!(mode, "all" | "positions" | "pos" | "orders" | "ord") {
                return failed("Invalid syntax: nuke <positions|pos|orders|ord|all>".into());
            }
            Evaluation::Call {
                method: "nuke",
                args: json!([mode]),
                success: "Nuke completed".into(),
            }
        }
        "cancel" | "x" => cancel(symbol, &args, store),
        "leverage" | "lev" => {
            if let Some(tail) = args.get(2)
                && resolve(store, tail).is_none()
            {
                return failed(format!("Unknown symbol \"{tail}\""));
            }
            let target = args
                .last()
                .and_then(|s| resolve(store, s))
                .unwrap_or_else(|| symbol.into());
            let arg = args.get(1);
            if arg.is_none_or(|a| !a.chars().any(|c| c.is_ascii_digit())) {
                let position = rows(store, "positions").iter().find(|p| {
                    p["symbol"] == target && p["contracts"].as_f64().is_some_and(|n| n != 0.)
                });
                let message = position.and_then(|p|p["leverage"].as_f64()).map_or_else(|| format!("No open position on {target} — current per-symbol leverage isn't tracked in the store. Use 'lev <n>' to set."), |n|format!("{target}: {n}x"));
                log(host, req_id, &message);
                return done();
            }
            let arg = arg.unwrap();
            let leverage = arg.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.);
            if !arg.chars().all(|c| c.is_ascii_digit() || c == '.') || leverage.is_none() {
                return failed(format!(
                    "Invalid leverage: '{arg}' — must be a positive number"
                ));
            }
            Evaluation::Call {
                method: "setLeverage",
                args: json!([target, leverage]),
                success: format!("{target} leverage set to {}x", leverage.unwrap()),
            }
        }
        _ => {
            log(
                host,
                req_id,
                &format!("Unknown command: {}", text.split(' ').next().unwrap_or("")),
            );
            Evaluation::Done(json!({"handled":false}))
        }
    }
}

/// A final `anyway` also cancels an order kept because its filled part could not get a stop of its
/// own (TEAL-1267). Alone it is no filter, so it never reads as "every order".
fn cancel(symbol: &str, args: &[String], store: &Value) -> Evaluation {
    let Some((_, rest)) = args
        .split_last()
        .filter(|(last, rest)| rest.len() > 1 && last.eq_ignore_ascii_case("anyway"))
    else {
        return cancel_selected(symbol, args, store);
    };
    match cancel_selected(symbol, rest, store) {
        Evaluation::Call {
            method: "cancelOrders",
            args,
            success,
        } => Evaluation::Call {
            method: "cancelOrders",
            args: json!([args[0], null, {"withoutStop": true}]),
            success,
        },
        other => other,
    }
}

fn cancel_selected(symbol: &str, args: &[String], store: &Value) -> Evaluation {
    if let Some(result) = order_tools::advanced_cancel(symbol, args, store) {
        return result;
    }
    let target = args
        .iter()
        .skip(1)
        .rev()
        .filter(|s| {
            ![
                "buys", "sells", "buy", "sell", "limits", "stops", "ro", "xro",
            ]
            .contains(&s.as_str())
        })
        .find_map(|s| resolve(store, s))
        .unwrap_or_else(|| symbol.into());
    let head = args.get(1).map(String::as_str).unwrap_or("");
    let sub = args.get(2).map(String::as_str).unwrap_or("");
    if let Some(tail) = args.last().filter(|_| args.len() > 2)
        && !["buys", "sells", "limits", "stops", "ro", "xro"].contains(&tail.as_str())
        && resolve(store, tail).is_none()
    {
        return failed(format!("Unknown symbol \"{tail}\""));
    }
    if head.is_empty() || resolve(store, head).is_some() {
        return Evaluation::Call {
            method: "cancelSymbolOrders",
            args: json!([target]),
            success: format!("Cancelling all {target} orders"),
        };
    }
    let filters = ["buys", "sells", "limits", "stops", "ro", "xro"];
    let selected: Vec<Value> = if filters.contains(&head) {
        rows(store, "orders")
            .iter()
            .filter(|o| o["symbol"] == target)
            .filter(|o| match head {
                "buys" | "sells" => {
                    o["type"] == "limit"
                        && o["side"] == if head == "buys" { "buy" } else { "sell" }
                        && match sub {
                            "ro" => o["reduceOnly"] == true,
                            "xro" => o["reduceOnly"] != true,
                            _ => true,
                        }
                }
                "limits" => o["type"] == "limit",
                "stops" => o["type"] != "limit" && o["type"] != "market",
                "ro" | "xro" => {
                    o["type"] == "limit"
                        && o["reduceOnly"].as_bool().unwrap_or(false) == (head == "ro")
                }
                _ => false,
            })
            .cloned()
            .collect()
    } else {
        let ids: Vec<_> = head.split(',').filter(|s| !s.is_empty()).collect();
        if ids.is_empty()
            || ids.iter().any(|s| {
                s.len() < 3
                    || !s
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            })
        {
            return failed("Not implemented".into());
        }
        rows(store, "orders")
            .iter()
            .filter(|o| {
                o["status"] == "open"
                    && o["id"]
                        .as_str()
                        .is_some_and(|id| ids.iter().any(|suffix| id.ends_with(suffix)))
            })
            .cloned()
            .collect()
    };
    if selected.is_empty() && !filters.contains(&head) {
        return failed("Order not found".into());
    }
    let success = match head {
        "stops" => format!("Cancelling all {target} stops"),
        "limits" => format!("Cancelling {} {target} limit order(s)", selected.len()),
        "ro" | "xro" => format!(
            "Cancelling {} {target} {} order(s)",
            selected.len(),
            if head == "ro" {
                "reduce-only"
            } else {
                "non-reduce-only"
            }
        ),
        "buys" | "sells" => {
            let label = match sub {
                "ro" => format!("{head} reduce-only"),
                "xro" => format!("{head} non-reduce-only"),
                _ => head.into(),
            };
            format!("Cancelling {} {target} {label} order(s)", selected.len())
        }
        _ if selected.len() == 1 => format!(
            "Cancelling order {}",
            selected[0]["id"].as_str().unwrap_or("")
        ),
        _ => format!("Cancelling {} orders matching \"{head}\"", selected.len()),
    };
    Evaluation::Call {
        method: "cancelOrders",
        args: json!([selected]),
        success,
    }
}

fn tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for c in input.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                word.push(c);
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c == ' ' || c == '\t' {
            if !word.is_empty() {
                tokens.push(std::mem::take(&mut word));
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        tokens.push(word);
    }
    tokens
}

/// `positional` drops a dash token and the token after it, so a command that
/// can change an order refuses them rather than acting on what is left.
fn refused_token(text: &str, head: &str) -> Option<String> {
    if !matches!(
        head,
        "buy"
            | "b"
            | "sell"
            | "s"
            | "close"
            | "c"
            | "stop"
            | "be"
            | "breakeven"
            | "trail"
            | "move"
            | "mv"
            | "scale"
            | "bump"
            | "chase"
            | "twap"
            | "swarm"
            | "nuke"
            | "cancel"
            | "x"
            | "leverage"
            | "lev"
            | "kill"
    ) {
        return None;
    }
    let tokens = tokens(text);
    let refused = tokens.iter().enumerate().find(|(i, token)| {
        let bump_side = head == "bump"
            && i + 1 == tokens.len()
            && matches!(token.as_str(), "--buys" | "-b" | "--sells" | "-s");
        token.len() > 1 && token.starts_with('-') && !bump_side
    });
    refused.map(|(_, token)| {
        format!("{head}: refusing \"{token}\": flags and negative values are not supported, nothing was placed")
    })
}

/// Mirrors CLI parseArgs: quotes group words; flags/options are not positional.
pub fn positional(input: &str) -> Vec<String> {
    let tokens = tokens(input);
    let mut result = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if t.starts_with('-') && t.len() > 1 {
            if !t.contains('=') && tokens.get(i + 1).is_some_and(|next| !next.starts_with('-')) {
                i += 1;
            }
        } else {
            result.push(t.clone());
        }
        i += 1;
    }
    result
}

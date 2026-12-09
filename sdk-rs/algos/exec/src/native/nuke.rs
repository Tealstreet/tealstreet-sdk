use super::{Adapter, CancelAllScope, serialize_error, translate};
use crate::{Host, placement, protection, rows};
use safe_cex_engine::command::decode_command;
use serde_json::{Value, json};
use std::{cell::Cell, rc::Rc};
pub(super) struct NukeGuard(pub Rc<Cell<bool>>);
impl Drop for NukeGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}
impl Adapter {
    pub(super) async fn run_nuke(&self, mode: &str) -> Result<Value, Value> {
        let mut failures = Vec::new();
        let mut ids = Vec::new();
        let mut completed = 0;
        let mut closed = 0;
        let mut cancelled = 0;
        let mut swept = 0;
        let mut cancelled_symbols = Vec::new();
        let mut uncancelled = Vec::new();
        let mut close_failures = Vec::new();
        // Running chasers and TWAPs would place again after the cancels below, so a
        // close-all would not close all: stop them first, waiting for their cancels.
        let stopped_twaps = self
            .twap
            .as_ref()
            .map(|twap| twap.stop_for_nuke())
            .unwrap_or_default();
        let stopped_chasers = match &self.chasers {
            Some(book) => book.stop_for_nuke(NUKE_STOP_REASON).await,
            None => Vec::new(),
        };
        if let Some(twap) = &self.twap {
            twap.placements_settled().await;
        }
        let stopped = json!({"stoppedChasers": stopped_chasers, "stoppedTwaps": stopped_twaps});
        // A browser writer runs the legs itself; the host only stops its algos.
        if mode == "algos" {
            let placed = match self.cancel_all.as_ref().map(|scopes| scopes()) {
                Some(CancelAllScope::Symbols(placed)) => placed,
                _ => Vec::new(),
            };
            let mut stopped = stopped;
            stopped["placedSymbols"] = json!(placed);
            return Ok(stopped);
        }
        // Before any close: a market close otherwise fills against a resting order.
        // Every traded symbol is cancelled, whether or not the store shows its order.
        if !matches!(mode, "positions" | "pos") {
            for (target, command) in self.traded_symbol_cancels() {
                if self.cx.scope.is_disposed() {
                    return Err(
                        json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                    );
                }
                match self.run_command(command).await {
                    Ok(_) => {
                        completed += 1;
                        cancelled += 1;
                        cancelled_symbols.push(target);
                    }
                    Err(error) => {
                        failures.push(named(error, "cancel", &target));
                        uncancelled.push(target);
                    }
                }
            }
        }
        if !matches!(mode, "orders" | "ord") {
            let (option_positions, mut positions): (Vec<_>, Vec<_>) =
                open_positions(&self.snapshot())
                    .into_iter()
                    .partition(|position| self.is_option(position));
            // A close-all cancels nothing else, but an option's orders still go first.
            if matches!(mode, "positions" | "pos") {
                let mut symbols: Vec<String> = option_positions
                    .iter()
                    .filter_map(|p| p["symbol"].as_str().map(str::to_owned))
                    .collect();
                symbols.sort();
                symbols.dedup();
                for symbol in symbols {
                    let command = json!({"op":"cancelSymbolOrders","command":self.cx.port.next_command_id(),"symbol":symbol});
                    let Ok(command) = decode_command(&command.to_string()) else {
                        uncancelled.push(symbol);
                        continue;
                    };
                    match self.run_command(command).await {
                        Ok(_) => {
                            completed += 1;
                            cancelled += 1;
                        }
                        Err(error) => {
                            failures.push(named(error, "cancel", &symbol));
                            uncancelled.push(symbol);
                        }
                    }
                }
            }
            // Each option gets ONE reduce-only IOC limit at its band edge: never a
            // market order, never a retry. Whatever stays open is reported below.
            let mut option_attempts = Vec::new();
            for position in option_positions {
                if self.cx.scope.is_disposed() {
                    return Err(
                        json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                    );
                }
                let order = match self.option_close(&position, &uncancelled) {
                    Err(reason) => {
                        option_attempts.push(OptionAttempt::NotSent(position, reason));
                        continue;
                    }
                    Ok(order) => order,
                };
                match self.nuke_command("placeOrder", json!([order])).await {
                    Ok(value) if value.as_array().is_some_and(|a| a.iter().all(Value::is_string)) => {
                        ids.extend(value.as_array().into_iter().flatten().cloned());
                        completed += 1;
                        closed += 1;
                        option_attempts.push(OptionAttempt::Accepted(position));
                    }
                    Ok(_) => option_attempts.push(OptionAttempt::Failed(
                        position,
                        json!({"message":"The exchange reply didn’t confirm this order. Check your open orders before trying again.","outcome":"unknown"}),
                    )),
                    Err(error) => {
                        if let Some(partial) = error["partialOrderIds"].as_array() {
                            ids.extend(partial.iter().cloned());
                        }
                        option_attempts.push(OptionAttempt::Failed(position, error));
                    }
                }
            }
            let fresh_read = self.cx.port.capabilities().fresh_positions;
            let mut skipped = Vec::new();
            for attempt in 0..=NUKE_CLOSE_RETRIES {
                let mut failed = Vec::new();
                let close_attempted = !positions.is_empty();
                for position in positions {
                    if self.cx.scope.is_disposed() {
                        return Err(
                            json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                        );
                    }
                    let symbol = position["symbol"].as_str().unwrap_or("unknown").to_owned();
                    let result = match protection::prepare_close(&position, None, &self.snapshot())
                    {
                        Err(message) => Err(json!({"message":message,"outcome":"notSent"})),
                        Ok(order) => self.nuke_command("placeOrder", json!([order])).await,
                    };
                    let failure = match result {
                        Ok(value) => {
                            if let Some(real) =
                                value.as_array().filter(|a| a.iter().all(Value::is_string))
                            {
                                ids.extend(real.iter().cloned());
                                completed += 1;
                                closed += 1;
                                continue;
                            }
                            json!({"message":"The exchange reply didn’t confirm this order. Check your open orders before trying again.","outcome":"unknown"})
                        }
                        Err(error) => {
                            if let Some(partial) = error["partialOrderIds"].as_array() {
                                ids.extend(partial.iter().cloned());
                            }
                            error
                        }
                    };
                    failed.push((position, named(failure, "close", &symbol)));
                }
                // A venue with the read closes again only on one issued after this round.
                if fresh_read {
                    if close_attempted {
                        safe_cex_algos::executor::sleep_ms(NUKE_READ_SETTLE_MS).await;
                        let remaining = NUKE_FLAT_SETTLE_MS - NUKE_READ_SETTLE_MS;
                        for _ in 0..remaining / NUKE_CLOSE_RETRY_MS {
                            if self.open_non_options().is_empty() {
                                break;
                            }
                            safe_cex_algos::executor::sleep_ms(NUKE_CLOSE_RETRY_MS).await;
                        }
                    }
                    if self.cx.scope.is_disposed() {
                        return Err(
                            json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                        );
                    }
                    let read = self.read_fresh_positions().await;
                    let store_open = self.open_non_options();
                    let open: Vec<OpenRow> = match read {
                        Ok(answer) => {
                            skipped = answer.skipped;
                            // Options are closed once, above, and reported below.
                            let store = self.cx.port.store();
                            answer
                                .open
                                .into_iter()
                                .filter(|row| !store.is_option(&row.symbol))
                                .collect()
                        }
                        Err(error) => {
                            close_failures = still_open_failures(failed, &store_open);
                            let cause = error["message"].as_str().unwrap_or("read failed");
                            let named = describe_open(&store_open);
                            let left = if named.is_empty() {
                                String::new()
                            } else {
                                format!("These positions may still be open: {named}. ")
                            };
                            failures.push(
                                json!({"message":format!("{NUKE_NOT_CONFIRMED}: {left}{cause}")}),
                            );
                            break;
                        }
                    };
                    close_failures = failed
                        .into_iter()
                        .filter(|(position, _)| {
                            open.iter().any(|row| {
                                position["symbol"] == row.symbol.as_str()
                                    && position["side"] == row.side.as_str()
                            })
                        })
                        .map(|(_, failure)| failure)
                        .collect();
                    if open.is_empty() {
                        break;
                    }
                    if attempt == NUKE_CLOSE_RETRIES {
                        if close_failures.is_empty() {
                            let left = open
                                .iter()
                                .map(|row| format!("{} {} {}", row.symbol, row.side, row.contracts))
                                .collect::<Vec<_>>()
                                .join(", ");
                            failures.push(json!({"message":format!("Nuke did not leave the account flat: {left} still open")}));
                        }
                        break;
                    }
                    positions = store_open;
                    continue;
                }
                if failed.is_empty() {
                    close_failures.clear();
                    break;
                }
                if attempt < NUKE_CLOSE_RETRIES {
                    safe_cex_algos::executor::sleep_ms(NUKE_CLOSE_RETRY_MS).await;
                }
                // Retry only a failed close whose position still shows open; a
                // close that succeeded behind a lagging store is never resent.
                let open = self.open_non_options();
                failed.retain(|(position, _)| {
                    open.iter().any(|row| {
                        row["symbol"] == position["symbol"] && row["side"] == position["side"]
                    })
                });
                positions = open
                    .into_iter()
                    .filter(|row| {
                        failed.iter().any(|(position, _)| {
                            row["symbol"] == position["symbol"] && row["side"] == position["side"]
                        })
                    })
                    .collect();
                close_failures = failed.into_iter().map(|(_, failure)| failure).collect();
                if positions.is_empty() {
                    break;
                }
            }
            if !fresh_read && self.snapshot()["loaded"]["positionsComplete"] != true {
                failures.push(json!({"message": NUKE_NOT_CONFIRMED}));
            }
            failures.append(&mut close_failures);
            match self.options_left_open(option_attempts).await {
                Some(mut left) => failures.append(&mut left),
                None => {
                    return Err(
                        json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                    );
                }
            }
            if !skipped.is_empty() {
                failures.push(json!({"message":format!("{NUKE_NOT_CONFIRMED}: {} on no listed market", skipped.join(", "))}));
            }
        }
        // The venue's cancel-all reaches orders the store does not track, as in the browser.
        if !matches!(mode, "positions" | "pos") {
            for (target, command) in self.sweep_commands(&cancelled_symbols) {
                if self.cx.scope.is_disposed() {
                    return Err(
                        json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                    );
                }
                match self.run_command(command).await {
                    Ok(_) => swept += 1,
                    Err(error) => failures.push(named(error, "cancel-all", &target)),
                }
            }
        }
        let stopped_count = stopped_chasers.len() + stopped_twaps.len();
        let warning = (!matches!(mode, "positions" | "pos"))
            .then(|| unseen_orders_warning(&self.cx.port.capabilities()))
            .flatten();
        let warned = |text: String| match warning {
            Some(warning) => format!("{text}. {warning}"),
            None => text,
        };
        if failures.is_empty() {
            let mut result = json!({"summary":warned(format!("Nuke completed: {stopped_count} algo(s) stopped, {closed} position close(s) accepted, {cancelled} symbol cancel(s) and {swept} cancel-all sweep(s) accepted"))});
            if let Some(warning) = warning {
                result["warning"] = json!(warning);
            }
            result["stoppedChasers"] = stopped["stoppedChasers"].clone();
            result["stoppedTwaps"] = stopped["stoppedTwaps"].clone();
            Ok(result)
        } else {
            let unknown = failures.iter().any(|e| e["outcome"] == "unknown");
            let mut error = failures
                .iter()
                .find(|e| e["outcome"] == "unknown")
                .unwrap_or(&failures[0])
                .clone();
            let store = self.snapshot();
            let open = rows(&store, "orders")
                .iter()
                .map(|o| {
                    format!(
                        "{} {}",
                        o["symbol"].as_str().unwrap_or(""),
                        o["id"].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            error["message"] = json!(warned(format!(
                "Nuke completed {completed} operation(s), {} failed: {}. Open orders: {}",
                failures.len(),
                failures
                    .iter()
                    .map(|e| e["message"].as_str().unwrap_or("command failed"))
                    .collect::<Vec<_>>()
                    .join("; "),
                if open.is_empty() { "none" } else { &open }
            )));
            error["partialOrderIds"] = json!(ids);
            error["failedOperationCount"] = json!(failures.len());
            error["failedLegs"] = json!(failures);
            error["acceptedCloseCount"] = json!(closed);
            error["cancelledSymbolCount"] = json!(cancelled);
            error["stoppedChasers"] = stopped["stoppedChasers"].clone();
            error["stoppedTwaps"] = stopped["stoppedTwaps"].clone();
            if unknown {
                error["outcome"] = json!("unknown");
            } else if completed > 0
                && let Some(object) = error.as_object_mut()
            {
                object.remove("outcome");
            }
            Err(error)
        }
    }
    fn is_option(&self, position: &Value) -> bool {
        position["symbol"]
            .as_str()
            .is_some_and(|symbol| self.cx.port.store().is_option(symbol))
    }
    /// Open positions nuke closes and retries the ordinary way: every non-option.
    fn open_non_options(&self) -> Vec<Value> {
        open_positions(&self.snapshot())
            .into_iter()
            .filter(|position| !self.is_option(position))
            .collect()
    }
    /// The one close nuke sends for an option position, or why it sends none.
    /// Only a long closes: the sole band any venue publishes is a lower one
    /// (`limits.price.min`), so a short's buy has no edge to price at.
    fn option_close(&self, position: &Value, uncancelled: &[String]) -> Result<Value, String> {
        let symbol = position["symbol"].as_str().unwrap_or("unknown");
        if uncancelled
            .iter()
            .any(|target| target == symbol || target == "all symbols")
        {
            return Err(OPTION_UNCANCELLED.into());
        }
        if position["side"] != "long" {
            return Err(OPTION_NO_UPPER_BAND.into());
        }
        let ioc = self.cx.port.capabilities().options.is_some_and(|options| {
            options
                .time_in_force
                .contains(&safe_cex_engine::model::TimeInForce::ImmediateOrCancel)
        });
        if !ioc {
            return Err(OPTION_NO_IOC.into());
        }
        let store = self.snapshot();
        let market = rows(&store, "markets")
            .iter()
            .find(|m| m["symbol"] == symbol)
            .cloned()
            .ok_or_else(|| format!("its market isn’t listed. {OPTION_CLOSE_YOURSELF}"))?;
        let positive = |value: &Value| value.as_f64().filter(|p| p.is_finite() && *p > 0.);
        let price = positive(&market["limits"]["price"]["min"])
            .or_else(|| positive(&market["precision"]["price"]))
            .ok_or_else(|| {
                format!(
                    "the exchange publishes no price band or tick for it. {OPTION_CLOSE_YOURSELF}"
                )
            })?;
        let amount = placement::native_position(position, &market)
            .map_err(|message| format!("{message}. {OPTION_CLOSE_YOURSELF}"))?;
        placement::prepare_order(
            json!({"symbol":symbol,"side":"sell","type":"limit","price":price,"amount":amount,
                "reduceOnly":true,"timeInForce":"ImmediateOrCancel"}),
            &store,
        )
        .map_err(|message| format!("{message}. {OPTION_CLOSE_YOURSELF}"))
    }
    /// Every option position still open once its close settles, named with why.
    /// `None` when the account closed while waiting.
    async fn options_left_open(&self, attempts: Vec<OptionAttempt>) -> Option<Vec<Value>> {
        let sent: Vec<&Value> = attempts
            .iter()
            .filter_map(|attempt| match attempt {
                OptionAttempt::Accepted(position) | OptionAttempt::Failed(position, _) => {
                    Some(position)
                }
                OptionAttempt::NotSent(..) => None,
            })
            .collect();
        let still_open = |open: &[Value], position: &Value| {
            open.iter()
                .any(|row| row["symbol"] == position["symbol"] && row["side"] == position["side"])
        };
        if !sent.is_empty() {
            for _ in 0..NUKE_FLAT_SETTLE_MS / NUKE_CLOSE_RETRY_MS {
                let open = open_positions(&self.snapshot());
                if !sent.iter().any(|position| still_open(&open, position)) {
                    break;
                }
                safe_cex_algos::executor::sleep_ms(NUKE_CLOSE_RETRY_MS).await;
                if self.cx.scope.is_disposed() {
                    return None;
                }
            }
        }
        let open: Vec<Value> = open_positions(&self.snapshot())
            .into_iter()
            .filter(|position| self.is_option(position))
            .collect();
        Some(
            open.iter()
                .map(|row| {
                    let attempt = attempts.iter().find(|attempt| still_open(std::slice::from_ref(row), attempt.position()));
                    let (reason, outcome) = match attempt {
                        Some(OptionAttempt::NotSent(_, reason)) => (reason.clone(), Some(json!("notSent"))),
                        Some(OptionAttempt::Failed(_, error)) => (
                            format!(
                                "the immediate-or-cancel close failed, and nuke never retries an option close: {}",
                                error["message"].as_str().unwrap_or("command failed")
                            ),
                            error.get("outcome").cloned(),
                        ),
                        Some(OptionAttempt::Accepted(_)) => (OPTION_UNFILLED.into(), None),
                        None => (OPTION_APPEARED.into(), Some(json!("notSent"))),
                    };
                    let symbol = row["symbol"].as_str().unwrap_or("unknown");
                    let mut failure = json!({
                        "message": format!(
                            "{symbol} {} option position of {} was left open: {reason}",
                            row["side"].as_str().unwrap_or(""),
                            row["contracts"]
                        ),
                        "symbol": symbol,
                        "operation": "close",
                        "option": true,
                    });
                    if let Some(outcome) = outcome {
                        failure["outcome"] = outcome;
                    }
                    failure
                })
                .collect(),
        )
    }
    /// The traded symbols, each with its cancel: open orders, open positions and
    /// the host's attempted placements; on a venue-wide cancel, that cancel alone.
    fn traded_symbol_cancels(&self) -> Vec<(String, safe_cex_engine::engine::Command)> {
        let store = self.snapshot();
        let positions = open_positions(&store);
        let held = positions.iter().filter_map(|p| p["symbol"].as_str());
        self.cancels_for(held.map(str::to_owned).collect(), &[])
    }
    /// The final cancel-all, catching what appeared during the nuke: the same scope
    /// less the symbols this nuke has already cancelled.
    fn sweep_commands(
        &self,
        cancelled: &[String],
    ) -> Vec<(String, safe_cex_engine::engine::Command)> {
        self.cancels_for(Vec::new(), cancelled)
    }
    fn cancels_for(
        &self,
        also: Vec<String>,
        done: &[String],
    ) -> Vec<(String, safe_cex_engine::engine::Command)> {
        let scope = self
            .cancel_all
            .as_ref()
            .map_or(CancelAllScope::Symbols(Vec::new()), |scopes| scopes());
        let symbols = match scope {
            CancelAllScope::Native => vec![String::new()],
            CancelAllScope::Symbols(placed) => {
                let store = self.snapshot();
                let mut symbols: Vec<String> = rows(&store, "orders")
                    .iter()
                    .filter_map(|order| order["symbol"].as_str().filter(|s| !s.is_empty()))
                    .map(str::to_owned)
                    .chain(placed)
                    .chain(also)
                    .collect();
                symbols.sort();
                symbols.dedup();
                symbols.retain(|symbol| !done.contains(symbol));
                symbols
            }
        };
        let mut cancels: Vec<_> = symbols
            .into_iter()
            .filter_map(|symbol| {
                let command = json!({"op":"cancelSymbolOrders","command":self.cx.port.next_command_id(),"symbol":symbol});
                let command = decode_command(&command.to_string()).ok()?;
                let target = if symbol.is_empty() { "all symbols".into() } else { symbol };
                Some((target, command))
            })
            .collect();
        // Nuke means everything: the account-wide cancel reaches what a symbol cancel misses.
        if self.cx.port.capabilities().nuke_account_cancel {
            let command =
                json!({"op":"cancelAccountOrders","command":self.cx.port.next_command_id()});
            if let Ok(command) = decode_command(&command.to_string()) {
                cancels.push((ACCOUNT_TARGET.into(), command));
            }
        }
        cancels
    }
    async fn nuke_command(&self, method: &str, args: Value) -> Result<Value, Value> {
        let capabilities = self.cx.port.capabilities();
        let command = translate(method, &args, self.cx.port.next_command_id(), &capabilities)
            .map_err(|message| json!({"message":message,"outcome":"notSent"}))?;
        self.run_command(command).await
    }
    /// A read issued now. Malformed or old answers are errors: never confirmed flat.
    async fn read_fresh_positions(&self) -> Result<FreshRead, Value> {
        let command = json!({"op":"readPositions","command":self.cx.port.next_command_id()});
        let command = decode_command(&command.to_string())
            .map_err(|error| json!({"message":error.to_string()}))?;
        let answer = self.run_command(command).await?;
        parse_fresh_read(&answer).ok_or_else(|| json!({"message":"Invalid positions read result"}))
    }
    async fn run_command(&self, command: safe_cex_engine::engine::Command) -> Result<Value, Value> {
        self.cx
            .port
            .command(command)
            .await
            .map_err(serialize_error)
            .map(|s| serde_json::from_str(&s).unwrap_or(Value::Null))
    }
}

const NUKE_STOP_REASON: &str = "Stopped by nuke";
const NUKE_CLOSE_RETRIES: u32 = 3;
const NUKE_CLOSE_RETRY_MS: u64 = 100;
const NUKE_FLAT_SETTLE_MS: u64 = 2_000;
/// The least wait after a close round before the read that can prove flat.
const NUKE_READ_SETTLE_MS: u64 = 500;
const NUKE_NOT_CONFIRMED: &str = "Nuke couldn’t confirm all positions were closed";
/// The target an account-wide cancel is named by in a nuke's failures.
const ACCOUNT_TARGET: &str = "the account";
const NUKE_ORDERS_MAY_REMAIN: &str = "Not all orders were confirmed cancelled, including triggers and TP/SL. Check your open orders.";
/// The action every option left open ends with: nuke never closes one at market.
const OPTION_CLOSE_YOURSELF: &str = "Close it with a limit order.";
const OPTION_NO_UPPER_BAND: &str = "the exchange publishes no upper price band, and nuke never closes an option at market. Close it with a limit order.";
const OPTION_NO_IOC: &str = "the exchange accepts no immediate-or-cancel order on options, and nuke never closes an option at market. Close it with a limit order.";
const OPTION_UNCANCELLED: &str = "its orders weren’t confirmed cancelled, so nuke didn’t close it. Check your open orders, then close it with a limit order.";
const OPTION_UNFILLED: &str = "the immediate-or-cancel close at the edge of the price band didn’t fill in full, and nuke never retries an option close or closes one at market. Close it with a limit order.";
const OPTION_APPEARED: &str = "it appeared after nuke’s close round, and nuke never retries an option close. Close it with a limit order.";

/// What nuke did with one option position's single close.
enum OptionAttempt {
    NotSent(Value, String),
    Accepted(Value),
    Failed(Value, Value),
}

impl OptionAttempt {
    fn position(&self) -> &Value {
        match self {
            Self::NotSent(position, _) | Self::Accepted(position) | Self::Failed(position, _) => {
                position
            }
        }
    }
}

const NUKE_UNSEEN_ORDERS: &str =
    "Cancellation doesn’t cover every newly placed order on this exchange. Check your open orders.";

/// The one rule for when a nuke warns that unseen orders may rest.
fn unseen_orders_warning(capabilities: &safe_cex_engine::Capabilities) -> Option<&'static str> {
    (capabilities.symbol_cancel_misses_unseen && !capabilities.nuke_account_cancel)
        .then_some(NUKE_UNSEEN_ORDERS)
}

struct FreshRead {
    skipped: Vec<String>,
    open: Vec<OpenRow>,
}

struct OpenRow {
    symbol: String,
    side: String,
    contracts: f64,
}

/// The `readPositions` answer; `None` for anything but its exact object shape.
fn parse_fresh_read(answer: &Value) -> Option<FreshRead> {
    let skipped = answer["skipped"]
        .as_array()?
        .iter()
        .map(|symbol| symbol.as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    let open = answer["open"]
        .as_array()?
        .iter()
        .map(|row| {
            Some(OpenRow {
                symbol: row["symbol"].as_str()?.to_owned(),
                side: row["side"].as_str()?.to_owned(),
                contracts: row["contracts"].as_f64()?,
            })
        })
        .collect::<Option<_>>()?;
    Some(FreshRead { skipped, open })
}

/// Failures of closes whose position still shows open in `open`.
fn still_open_failures(failed: Vec<(Value, Value)>, open: &[Value]) -> Vec<Value> {
    failed
        .into_iter()
        .filter(|(position, _)| {
            open.iter()
                .any(|row| row["symbol"] == position["symbol"] && row["side"] == position["side"])
        })
        .map(|(_, failure)| failure)
        .collect()
}

fn open_positions(store: &Value) -> Vec<Value> {
    rows(store, "positions")
        .iter()
        .filter(|p| {
            p["contracts"].as_f64().is_none_or(|v| v != 0.)
                || p["notional"].as_f64().is_none_or(|v| v != 0.)
        })
        .cloned()
        .collect()
}

fn describe_open(positions: &[Value]) -> String {
    positions
        .iter()
        .map(|p| {
            format!(
                "{} {} {}",
                p["symbol"].as_str().unwrap_or("unknown"),
                p["side"].as_str().unwrap_or(""),
                p["contracts"]
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn named(mut error: Value, phase: &str, symbol: &str) -> Value {
    let cause = error["message"].as_str().unwrap_or("command failed");
    error["message"] = json!(if symbol == ACCOUNT_TARGET {
        format!("{symbol} {phase}: {cause}. {NUKE_ORDERS_MAY_REMAIN}")
    } else {
        format!("{symbol} {phase}: {cause}")
    });
    error["symbol"] = json!(symbol);
    error["operation"] = json!(phase);
    error
}

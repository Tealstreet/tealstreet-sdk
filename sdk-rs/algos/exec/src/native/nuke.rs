use super::{Adapter, CancelAllScope, serialize_error, translate};
use crate::{Host, protection, rows};
#[cfg(not(target_arch = "wasm32"))]
use safe_cex_algos::cleanup::{LeftOpen, NukeCleanup};
use safe_cex_engine::command::decode_command;
use serde_json::{Value, json};
use std::{cell::Cell, rc::Rc};
// TEAL-426: only the option families link nuke's option close.
#[cfg(feature = "options")]
mod options;
pub(super) struct NukeGuard(pub Rc<Cell<bool>>);
impl Drop for NukeGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}
/// Adds the stopped algos' IDs to a nuke's answer.
fn name_stopped(answer: &mut Value, stopped: &Value) {
    for (field, ids) in stopped.as_object().into_iter().flatten() {
        answer[field] = ids.clone();
    }
}

impl Adapter {
    /// At once, so the grids' cancels do not wait for the chases'.
    #[cfg(not(target_arch = "wasm32"))]
    async fn stop_chasers_and_grids(
        &self,
        cleanup: &Rc<NukeCleanup>,
    ) -> (Vec<String>, Vec<String>) {
        use std::{future::Future, pin::Pin};
        let (mut chasers, mut grids) = (Vec::new(), Vec::new());
        let mut stopping: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = Vec::new();
        if let Some(book) = &self.chasers {
            let stopped = &mut chasers;
            stopping.push(Box::pin(async move {
                *stopped = book.stop_for_hosted_nuke(NUKE_STOP_REASON, cleanup).await;
            }));
        }
        if let Some(stop) = &self.grids {
            let stopped = &mut grids;
            stopping.push(Box::pin(
                async move { *stopped = stop(cleanup.clone()).await },
            ));
        }
        safe_cex_algos::cleanup::run_together(stopping.into_iter()).await;
        (chasers, grids)
    }

    pub(super) async fn run_nuke(&self, mode: &str) -> Result<Value, Value> {
        let mut failures = Vec::new();
        let mut ids = Vec::new();
        let mut completed = 0;
        let mut cancelled_by_id = 0;
        let mut closed = 0;
        let mut cancelled = 0;
        let mut swept = 0;
        let mut cancelled_symbols = Vec::new();
        #[cfg(feature = "options")]
        let mut uncancelled = Vec::new();
        let mut close_failures = Vec::new();
        #[cfg(not(target_arch = "wasm32"))]
        let cleanup = Rc::new(NukeCleanup::new(self.cx.port.clone()));
        // Running chasers and TWAPs would place again after the cancels below, so a
        // close-all would not close all: stop them first, waiting for their cancels.
        let stopped_twaps = self
            .twap
            .as_ref()
            .map(|twap| {
                #[cfg(not(target_arch = "wasm32"))]
                return twap.stop_for_hosted_nuke(cleanup.clone());
                #[cfg(target_arch = "wasm32")]
                twap.stop_for_nuke()
            })
            .unwrap_or_default();
        #[cfg(not(target_arch = "wasm32"))]
        let (stopped_chasers, stopped_grids) = self.stop_chasers_and_grids(&cleanup).await;
        #[cfg(target_arch = "wasm32")]
        let stopped_chasers = match &self.chasers {
            Some(book) => book.stop_for_nuke(NUKE_STOP_REASON).await,
            None => Vec::new(),
        };
        if let Some(twap) = &self.twap {
            twap.placements_settled().await;
        }
        #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
        let mut stopped = json!({"stoppedChasers": stopped_chasers, "stoppedTwaps": stopped_twaps});
        #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
        let mut stopped_count = stopped_chasers.len() + stopped_twaps.len();
        #[cfg(not(target_arch = "wasm32"))]
        if !stopped_grids.is_empty() {
            stopped_count += stopped_grids.len();
            stopped["stoppedGrids"] = json!(stopped_grids);
        }
        // A browser writer runs the legs itself; the host only stops its algos.
        if mode == "algos" {
            let unlisted = self.unlisted_symbols();
            let placed =
                (self.cancel_all.as_ref()).map_or_else(Vec::new, |scopes| scopes().placed());
            stopped["placedSymbols"] = json!(placed);
            if unlisted {
                stopped["warning"] = json!(UNCERTAIN_AFTER_CANCEL_ALL);
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(left) = self.algo_orders_left_open(&cleanup, &[]).await {
                stopped["warning"] = json!(left);
            }
            return Ok(stopped);
        }
        let closes = !matches!(mode, "orders" | "ord");
        let traded = self.held_symbols();
        // Before any close: a market close otherwise fills against a resting order.
        // Every traded symbol is cancelled, whether or not the store shows its order.
        if !matches!(mode, "positions" | "pos") {
            // While positions are still to be closed, these take no look at the exchange's own list.
            for (target, command) in self.traded_symbol_cancels(closes) {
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
                        // A refused cancel still lets the orders the store shows be cancelled by id
                        // before any close (TEAL-1426). One without an answer is never sent again here:
                        // the look at the exchange's list at the end names what it left.
                        // Counted apart from `completed`; an accepted cancel still drops the
                        // refusal's whole-action `notSent`, since the nuke took effect.
                        if error["outcome"] != "unknown" {
                            match self.cancel_known_orders(&target).await {
                                Ok(count) => cancelled_by_id += count,
                                Err(fallback) => {
                                    cancelled_by_id += applied_elements(&fallback);
                                    failures.push(named(fallback, "cancel by id", &target))
                                }
                            }
                        }
                        failures.push(named(error, "cancel", &target));
                        #[cfg(feature = "options")]
                        uncancelled.push(target);
                    }
                }
            }
        }
        if closes {
            // Options first, apart: each closes once and is reported, never retried.
            #[cfg(feature = "options")]
            let option_attempts = match self.close_options_once(mode, uncancelled).await {
                Ok(round) => {
                    completed += round.completed;
                    cancelled += round.cancelled;
                    closed += round.closed;
                    failures.extend(round.failures);
                    ids.extend(round.ids);
                    round.attempts
                }
                Err(partial) => {
                    ids.extend(partial);
                    return Err(
                        json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                    );
                }
            };
            let fresh_read = self.cx.port.capabilities().fresh_positions;
            let mut skipped = Vec::new();
            let mut refused: Vec<Value> = Vec::new();
            let mut positions = self.open_closable();
            // Closed from the answer of the read below, never from an out-of-date list.
            let waiting: Vec<Value> = positions
                .extract_if(.., |position| self.needs_list(position))
                .collect();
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
                    let failure = match self.close_position(&position).await {
                        Ok(placed) => {
                            ids.extend(placed);
                            completed += 1;
                            closed += 1;
                            continue;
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
                            if self.open_closable().is_empty() {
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
                    let unread = attempt == 0 && !waiting.is_empty();
                    let read = if unread {
                        self.fresh_read(super::close::READ_LIMIT_MS).await
                    } else {
                        self.read_fresh_positions().await
                    };
                    let store_open = self.open_closable();
                    let open = match read {
                        Ok(answer) => {
                            skipped = answer.skipped;
                            // Options are closed once, above, and reported below.
                            #[cfg(feature = "options")]
                            let open = self.without_option_rows(answer.open);
                            #[cfg(not(feature = "options"))]
                            let open = answer.open;
                            open
                        }
                        Err(error) => {
                            close_failures = still_open_failures(failed, &store_open);
                            let cause = error["message"].as_str().unwrap_or("read failed");
                            for position in waiting.iter().filter(|_| unread) {
                                let symbol = position["symbol"].as_str().unwrap_or("unknown");
                                let error = json!({"message":format!("not sent, {cause}"),"outcome":"notSent"});
                                close_failures.push(named(error, "close", symbol));
                            }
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
                    refused.clear();
                    close_failures.clear();
                    break;
                }
                if attempt < NUKE_CLOSE_RETRIES {
                    safe_cex_algos::executor::sleep_ms(NUKE_CLOSE_RETRY_MS).await;
                }
                // Retry only a failed close whose position still shows open; a
                // close that succeeded behind a lagging store is never resent.
                let open = self.open_closable();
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
                (refused, close_failures) = failed.into_iter().unzip();
                if positions.is_empty() {
                    break;
                }
            }
            if !fresh_read {
                // A refused close is reported by its own failure.
                let left_open = || {
                    let mut open = self.open_closable();
                    open.retain(|row| {
                        !refused.iter().any(|position| {
                            row["symbol"] == position["symbol"] && row["side"] == position["side"]
                        })
                    });
                    open
                };
                // The venue may still be reading the list that the close moved.
                for _ in 0..NUKE_FLAT_SETTLE_MS / NUKE_CLOSE_RETRY_MS {
                    if self.list_complete() && left_open().is_empty() {
                        break;
                    }
                    safe_cex_algos::executor::sleep_ms(NUKE_CLOSE_RETRY_MS).await;
                }
                let left = describe_open(&left_open());
                if !left.is_empty() {
                    failures.push(json!({"message": format!("{NUKE_NOT_CONFIRMED}: These positions may still be open: {left}")}));
                } else if !self.list_complete() {
                    failures.push(json!({"message": NUKE_NOT_CONFIRMED}));
                }
            }
            failures.append(&mut close_failures);
            #[cfg(feature = "options")]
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
        let left_open = self.open_closable();
        // Last, every symbol once more with the look at the exchange's list, for what it alone shows or
        // what appeared meanwhile. Without a close, only the symbols not cancelled yet.
        if !matches!(mode, "positions" | "pos") {
            let sweeps = match closes {
                true => self.cancels_for(traded, &[], false),
                false => self.cancels_for(Vec::new(), &cancelled_symbols, false),
            };
            for (target, command) in sweeps {
                if self.cx.scope.is_disposed() {
                    return Err(
                        json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                    );
                }
                match self.run_command(command).await {
                    Ok(_) => {
                        swept += 1;
                        cancelled_symbols.push(target);
                    }
                    Err(error) => failures.push(named(error, "cancel-all", &target)),
                }
            }
        }
        let mut late = Vec::new();
        if closes && !matches!(mode, "positions" | "pos") {
            late = self
                .close_late_fills(&left_open, &mut ids, &mut failures)
                .await;
            completed += late.len();
            closed += late.len();
            if self.cx.scope.is_disposed() {
                return Err(
                    json!({"message":"Nuke was interrupted when the account closed. Check your orders and positions before trying again.","outcome":"unknown","partialOrderIds":ids}),
                );
            }
        }
        if !matches!(mode, "positions" | "pos") && self.unlisted_symbols() {
            failures.push(json!({"message":UNCERTAIN_AFTER_CANCEL_ALL,"outcome":"unknown"}));
        }
        // First, so a shortened message still names them.
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(left) = self
            .algo_orders_left_open(&cleanup, &cancelled_symbols)
            .await
        {
            failures.insert(0, json!({"message":left,"outcome":"unknown"}));
        }
        let unseen = (!matches!(mode, "positions" | "pos"))
            .then(|| unseen_orders_warning(&self.cx.port.capabilities()))
            .flatten();
        let late = (!late.is_empty()).then(|| closed_late(&late));
        let warning = match (&late, unseen) {
            (Some(late), Some(unseen)) => Some(format!("{late} {unseen}")),
            (late, unseen) => late.clone().or(unseen.map(str::to_owned)),
        };
        let warned = |text: String| match &warning {
            Some(warning) => format!("{text}. {warning}"),
            None => text,
        };
        if failures.is_empty() {
            let mut result = json!({"summary":warned(format!("Nuke completed: {stopped_count} algo(s) stopped, {closed} position close(s) accepted, {cancelled} symbol cancel(s) and {swept} cancel-all sweep(s) accepted"))});
            if let Some(warning) = &warning {
                result["warning"] = json!(warning);
            }
            name_stopped(&mut result, &stopped);
            Ok(result)
        } else {
            let unknown = failures.iter().any(|e| e["outcome"] == "unknown");
            let mut error = failures
                .iter()
                .find(|e| e["outcome"] == "unknown")
                .unwrap_or(&failures[0])
                .clone();
            // The list below must not name an order the nuke has just cancelled.
            #[cfg(not(target_arch = "wasm32"))]
            for _ in 0..NUKE_FLAT_SETTLE_MS / NUKE_CLOSE_RETRY_MS {
                if !cleanup.awaits_rows() {
                    break;
                }
                safe_cex_algos::executor::sleep_ms(NUKE_CLOSE_RETRY_MS).await;
            }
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
                "Nuke completed {completed} operation(s){}, {} failed: {}. Open orders: {}",
                if cancelled_by_id > 0 {
                    format!(" and {cancelled_by_id} order cancel(s) by id")
                } else {
                    String::new()
                },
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
            error["cancelledByIdCount"] = json!(cancelled_by_id);
            name_stopped(&mut error, &stopped);
            if unknown {
                error["outcome"] = json!("unknown");
            } else if (completed > 0 || cancelled_by_id > 0)
                && let Some(object) = error.as_object_mut()
            {
                object.remove("outcome");
            }
            Err(error)
        }
    }
    /// The stopped algos' orders not proven ended, in words. `cancelled` holds the symbol
    /// cancels the exchange accepted since, which prove it once no row shows the order open.
    #[cfg(not(target_arch = "wasm32"))]
    async fn algo_orders_left_open(
        &self,
        cleanup: &NukeCleanup,
        cancelled: &[String],
    ) -> Option<String> {
        use safe_cex_engine::model::OrderStatus;
        let mut left = cleanup.left_open();
        let covers_all = !self.cx.port.capabilities().symbol_cancel_misses_unseen;
        let covered = |order: &LeftOpen| {
            covers_all
                && cancelled
                    .iter()
                    .any(|target| *target == order.symbol || target == ALL_SYMBOLS)
        };
        for waited in 0..=NUKE_FLAT_SETTLE_MS / NUKE_CLOSE_RETRY_MS {
            if waited > 0 {
                safe_cex_algos::executor::sleep_ms(NUKE_CLOSE_RETRY_MS).await;
            }
            let store = self.cx.port.store();
            left.retain(|order| {
                let row = order.id.as_deref().and_then(|id| store.order(id));
                match row.map(|row| row.status) {
                    Some(OrderStatus::Closed | OrderStatus::Canceled) => false,
                    Some(_) => true,
                    None => !covered(order),
                }
            });
            // Only a row the exchange's accepted cancel has yet to update is worth waiting for.
            if !left.iter().any(covered) {
                break;
            }
        }
        let mut names: Vec<String> = Vec::new();
        for order in &left {
            let name = match &order.id {
                Some(id) => format!("{} order {id}", order.symbol),
                None => format!("an unconfirmed {} order", order.symbol),
            };
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return None;
        }
        let more = names.len().saturating_sub(NAMED_LEFT_OPEN);
        names.truncate(NAMED_LEFT_OPEN);
        if more > 0 {
            names.push(format!("{more} more"));
        }
        Some(format!(
            "These automated orders may still be open: {}. Check your open orders",
            names.join(", ")
        ))
    }
    /// The open positions the close rounds close and retry. Options are closed
    /// once, apart, and never retried (TEAL-426).
    /// Closes what an opening order filled before the last look ended it, and names each symbol.
    /// `open` is reported as left open already. It closes twice at most.
    async fn close_late_fills(
        &self,
        open: &[Value],
        ids: &mut Vec<Value>,
        failures: &mut Vec<Value>,
    ) -> Vec<String> {
        let mut closed = Vec::new();
        for round in 0..=NUKE_LATE_CLOSES {
            if self.cx.port.capabilities().fresh_positions
                && let Err(error) = self.fresh_read(super::close::READ_LIMIT_MS).await
            {
                let cause = error["message"].as_str().unwrap_or("read failed");
                failures.push(json!({"message":format!("{NUKE_NOT_CONFIRMED}: {cause}")}));
                break;
            }
            let mut left = self.open_closable();
            left.retain(|row| !open.iter().any(|own| own["symbol"] == row["symbol"]));
            if left.is_empty() || self.cx.scope.is_disposed() {
                break;
            }
            if round == NUKE_LATE_CLOSES {
                let left = describe_open(&left);
                failures.push(json!({"message":format!("{NUKE_NOT_CONFIRMED}: These positions may still be open: {left}")}));
                break;
            }
            for position in left {
                let symbol = position["symbol"].as_str().unwrap_or("unknown").to_owned();
                match self.close_position(&position).await {
                    Ok(placed) => {
                        ids.extend(placed);
                        if !closed.contains(&symbol) {
                            closed.push(symbol);
                        }
                    }
                    Err(error) => {
                        ids.extend(
                            error["partialOrderIds"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .cloned(),
                        );
                        failures.push(named(error, "close", &symbol));
                    }
                }
            }
            safe_cex_algos::executor::sleep_ms(NUKE_READ_SETTLE_MS).await;
        }
        closed
    }
    /// Sends the reduce-only close of `position` and answers the IDs it was accepted under.
    async fn close_position(&self, position: &Value) -> Result<Vec<Value>, Value> {
        let leg = protection::prepare_close(position, None, &self.snapshot())
            .map_err(|message| json!({"message":message,"outcome":"notSent"}))?;
        let answer = self.nuke_command("placeOrder", json!([leg.order])).await?;
        (answer.as_array().filter(|own| own.iter().all(Value::is_string)).cloned()).ok_or_else(|| {
            json!({"message":"The exchange reply didn’t confirm this order. Check your open orders before trying again.","outcome":"unknown"})
        })
    }
    fn open_closable(&self) -> Vec<Value> {
        let open = open_positions(&self.snapshot());
        #[cfg(feature = "options")]
        let open = self.without_options(open);
        open
    }
    /// Whether this nuke's cancels do not name every symbol placed on.
    fn unlisted_symbols(&self) -> bool {
        !self.cx.port.capabilities().nuke_account_cancel
            && (self.cancel_all.as_ref())
                .is_some_and(|scopes| matches!(scopes(), CancelAllScope::SomeSymbols(_)))
    }
    /// The traded symbols, each with its cancel: open orders, open positions and
    /// the host's attempted placements; on a venue-wide cancel, that cancel alone.
    fn traded_symbol_cancels(
        &self,
        known: bool,
    ) -> Vec<(String, safe_cex_engine::engine::Command)> {
        self.cancels_for(self.held_symbols(), &[], known)
    }
    /// The symbols with an open position.
    fn held_symbols(&self) -> Vec<String> {
        let store = self.snapshot();
        let positions = open_positions(&store);
        let held = positions.iter().filter_map(|p| p["symbol"].as_str());
        held.map(str::to_owned).collect()
    }
    /// The cancels of every traded symbol and of `also`, less `done`. `known`: only the orders our
    /// own list shows.
    fn cancels_for(
        &self,
        also: Vec<String>,
        done: &[String],
        known: bool,
    ) -> Vec<(String, safe_cex_engine::engine::Command)> {
        let scope = self
            .cancel_all
            .as_ref()
            .map_or(CancelAllScope::Symbols(Vec::new()), |scopes| scopes());
        let symbols = match scope {
            CancelAllScope::Native => vec![String::new()],
            scope => {
                let placed = scope.placed();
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
                let mut command = json!({"op":"cancelSymbolOrders","command":self.cx.port.next_command_id(),"symbol":symbol});
                if known {
                    command["known"] = true.into();
                }
                let command = decode_command(&command.to_string()).ok()?;
                let target = if symbol.is_empty() { ALL_SYMBOLS.into() } else { symbol };
                Some((target, command))
            })
            .collect();
        // Nuke means everything: the account-wide cancel reaches what a symbol cancel misses.
        if self.cx.port.capabilities().nuke_account_cancel {
            // Before the closes only where the exchange has its own request for it.
            let command = json!({"op":"cancelAccountOrders","command":self.cx.port.next_command_id(),"known":known});
            if let Ok(command) = decode_command(&command.to_string()) {
                cancels.push((ACCOUNT_TARGET.into(), command));
            }
        }
        cancels
    }
    /// Cancels by id the open orders the store shows for `target` (every symbol for an
    /// account-wide target) and answers how many were accepted; nothing to cancel is no failure.
    async fn cancel_known_orders(&self, target: &str) -> Result<usize, Value> {
        let every = target == ACCOUNT_TARGET || target == "all symbols";
        let store = self.snapshot();
        let orders: Vec<Value> = rows(&store, "orders")
            .iter()
            .filter(|order| every || order["symbol"] == target)
            .filter(|order| {
                matches!(
                    order["status"].as_str(),
                    Some("open" | "creating" | "updating")
                )
            })
            .map(|order| json!({"id": order["id"], "symbol": order["symbol"]}))
            .collect();
        if orders.is_empty() {
            return Ok(0);
        }
        let count = orders.len();
        self.nuke_command("cancelOrders", json!([orders]))
            .await
            .map(|_| count)
    }
    pub(super) async fn nuke_command(&self, method: &str, args: Value) -> Result<Value, Value> {
        let capabilities = self.cx.port.capabilities();
        let command = translate(method, &args, self.cx.port.next_command_id(), &capabilities)
            .map_err(|message| json!({"message":message,"outcome":"notSent"}))?;
        self.run_command(command).await
    }
    /// A read issued now. Malformed or old answers are errors: never confirmed flat.
    pub(super) async fn read_fresh_positions(&self) -> Result<FreshRead, Value> {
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

use safe_cex_engine::error::UNCERTAIN_AFTER_CANCEL_ALL;
/// The target a venue-wide symbol cancel is named by.
const ALL_SYMBOLS: &str = "all symbols";
/// The orders a nuke's own answer names; each algo's notice names its own as well.
#[cfg(not(target_arch = "wasm32"))]
const NAMED_LEFT_OPEN: usize = 5;
/// Closes of what filled while a nuke ran, after its last look at the open orders.
const NUKE_LATE_CLOSES: u32 = 2;
fn closed_late(symbols: &[String]) -> String {
    let symbols = symbols.join(", ");
    format!("An order filled while the nuke ran, so these positions were closed too: {symbols}.")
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
const NUKE_UNSEEN_ORDERS: &str =
    "Cancellation doesn’t cover every newly placed order on this exchange. Check your open orders.";

/// The one rule for when a nuke warns that unseen orders may rest.
fn unseen_orders_warning(capabilities: &safe_cex_engine::Capabilities) -> Option<&'static str> {
    (capabilities.symbol_cancel_misses_unseen && !capabilities.nuke_account_cancel)
        .then_some(NUKE_UNSEEN_ORDERS)
}

/// The account's positions as a read issued now answered. `skipped`: symbols whose rows it could not map.
pub struct FreshRead {
    pub skipped: Vec<String>,
    pub open: Vec<OpenRow>,
}

pub struct OpenRow {
    pub symbol: String,
    pub side: String,
    pub contracts: f64,
}

/// The `readPositions` answer; `None` for anything but its exact object shape.
pub fn parse_fresh_read(answer: &Value) -> Option<FreshRead> {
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

/// How many of a partly failed batch's orders the venue proved accepted.
fn applied_elements(error: &Value) -> usize {
    error["elements"].as_array().map_or(0, |elements| {
        elements.iter().filter(|e| e["status"] == "applied").count()
    })
}

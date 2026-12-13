//! TEAL-426 (Sam, 2026-12-09): nuke and close-all cancel every option order, then
//! close each option position once with a reduce-only IOC limit at the band edge.
//! Never at market, never retried; whatever stays open is reported.
use super::{
    ACCOUNT_TARGET, NUKE_CLOSE_RETRY_MS, NUKE_FLAT_SETTLE_MS, OpenRow, named, open_positions,
};
use crate::native::{Adapter, CancelAllScope};
use crate::{Host, placement, rows};
use safe_cex_engine::command::decode_command;
use serde_json::{Value, json};

/// What the option round did, for the nuke's counts and its report.
#[derive(Default)]
pub(super) struct OptionRound {
    pub attempts: Vec<OptionAttempt>,
    pub completed: usize,
    pub cancelled: usize,
    pub closed: usize,
    pub failures: Vec<Value>,
    pub ids: Vec<Value>,
}

impl Adapter {
    /// Cancels (close-all only: a nuke has already cancelled everything) and
    /// sends each option position's one close. `uncancelled` names the targets
    /// whose cancel failed. `Err` carries the placed ids when the account closed.
    pub(super) async fn close_options_once(
        &self,
        mode: &str,
        mut uncancelled: Vec<String>,
    ) -> Result<OptionRound, Vec<Value>> {
        let mut round = OptionRound::default();
        let mut option_positions = self.without_non_options(open_positions(&self.snapshot()));
        // A close-all cancels nothing else, but every option order still goes first.
        if matches!(mode, "positions" | "pos") {
            let swept = self.option_order_symbols(&option_positions);
            for symbol in swept.iter().cloned() {
                if self.cx.scope.is_disposed() {
                    return Err(round.ids);
                }
                let command = json!({"op":"cancelSymbolOrders","command":self.cx.port.next_command_id(),"symbol":symbol});
                let Ok(command) = decode_command(&command.to_string()) else {
                    uncancelled.push(symbol);
                    continue;
                };
                match self.run_command(command).await {
                    Ok(_) => {
                        round.completed += 1;
                        round.cancelled += 1;
                    }
                    Err(error) => {
                        round.failures.push(named(error, "cancel", &symbol));
                        uncancelled.push(symbol);
                    }
                }
            }
            // A buy that filled during the cancels grew or opened a position: size
            // from the store now, and never close a symbol the round didn't cancel.
            option_positions = self.without_non_options(open_positions(&self.snapshot()));
            for position in &option_positions {
                let symbol = position["symbol"].as_str().unwrap_or("unknown");
                if !swept.iter().any(|cancelled| cancelled == symbol) {
                    uncancelled.push(symbol.to_owned());
                }
            }
        }
        for position in option_positions {
            if self.cx.scope.is_disposed() {
                return Err(round.ids);
            }
            let order = match self.option_close(&position, &uncancelled) {
                Err(reason) => {
                    round
                        .attempts
                        .push(OptionAttempt::NotSent(position, reason));
                    continue;
                }
                Ok(order) => order,
            };
            match self.nuke_command("placeOrder", json!([order])).await {
                Ok(value) if value.as_array().is_some_and(|a| a.iter().all(Value::is_string)) => {
                    round.ids.extend(value.as_array().into_iter().flatten().cloned());
                    round.completed += 1;
                    round.closed += 1;
                    round.attempts.push(OptionAttempt::Accepted(position));
                }
                Ok(_) => round.attempts.push(OptionAttempt::Failed(
                    position,
                    json!({"message":"The exchange reply didn’t confirm this order. Check your open orders before trying again.","outcome":"unknown"}),
                )),
                Err(error) => {
                    if let Some(partial) = error["partialOrderIds"].as_array() {
                        round.ids.extend(partial.iter().cloned());
                    }
                    round.attempts.push(OptionAttempt::Failed(position, error));
                }
            }
        }
        Ok(round)
    }
    /// Every option symbol that may hold a resting order: the store's live orders,
    /// the option positions and the host's attempted placements, positionless or not.
    fn option_order_symbols(&self, positions: &[Value]) -> Vec<String> {
        let placed = match self.cancel_all.as_ref().map(|scopes| scopes()) {
            Some(CancelAllScope::Symbols(placed)) => placed,
            _ => Vec::new(),
        };
        let snapshot = self.snapshot();
        let store = self.cx.port.store();
        let mut symbols: Vec<String> = rows(&snapshot, "orders")
            .iter()
            .chain(positions)
            .filter_map(|row| row["symbol"].as_str().map(str::to_owned))
            .chain(placed)
            .filter(|symbol| store.is_option(symbol))
            .collect();
        symbols.sort();
        symbols.dedup();
        symbols
    }
    fn is_option(&self, position: &Value) -> bool {
        position["symbol"]
            .as_str()
            .is_some_and(|symbol| self.cx.port.store().is_option(symbol))
    }
    pub(super) fn without_options(&self, positions: Vec<Value>) -> Vec<Value> {
        positions
            .into_iter()
            .filter(|p| !self.is_option(p))
            .collect()
    }
    fn without_non_options(&self, positions: Vec<Value>) -> Vec<Value> {
        positions
            .into_iter()
            .filter(|p| self.is_option(p))
            .collect()
    }
    pub(super) fn without_option_rows(&self, rows: Vec<OpenRow>) -> Vec<OpenRow> {
        let store = self.cx.port.store();
        rows.into_iter()
            .filter(|row| !store.is_option(&row.symbol))
            .collect()
    }
    /// The one close nuke sends for an option position, or why it sends none.
    /// Only a long closes: the sole band any venue publishes is a lower one
    /// (`limits.price.min`), so a short's buy has no edge to price at.
    fn option_close(&self, position: &Value, uncancelled: &[String]) -> Result<Value, String> {
        let symbol = position["symbol"].as_str().unwrap_or("unknown");
        // A failed symbol, venue-wide or account-wide cancel may have left its orders.
        if uncancelled
            .iter()
            .any(|target| target == symbol || target == "all symbols" || target == ACCOUNT_TARGET)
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
    pub(super) async fn options_left_open(
        &self,
        attempts: Vec<OptionAttempt>,
    ) -> Option<Vec<Value>> {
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
        let open = self.without_non_options(open_positions(&self.snapshot()));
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
}

/// The action every option left open ends with: nuke never closes one at market.
const OPTION_CLOSE_YOURSELF: &str = "Close it with a limit order.";
const OPTION_NO_UPPER_BAND: &str = "the exchange publishes no upper price band, and nuke never closes an option at market. Close it with a limit order.";
const OPTION_NO_IOC: &str = "the exchange accepts no immediate-or-cancel order on options, and nuke never closes an option at market. Close it with a limit order.";
const OPTION_UNCANCELLED: &str = "its orders weren’t confirmed cancelled, so nuke didn’t close it. Check your open orders, then close it with a limit order.";
const OPTION_UNFILLED: &str = "the immediate-or-cancel close at the edge of the price band didn’t fill in full, and nuke never retries an option close or closes one at market. Close it with a limit order.";
const OPTION_APPEARED: &str = "it appeared after nuke’s close round, and nuke never retries an option close. Close it with a limit order.";

/// What nuke did with one option position's single close.
pub(super) enum OptionAttempt {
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

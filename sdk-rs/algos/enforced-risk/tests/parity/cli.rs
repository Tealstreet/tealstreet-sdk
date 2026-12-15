//! Runners for `parity/cliFamilies.ts`: the CLI's algo start gate over the store a TS CLI exchange
//! holds, projected back into the engine's [`AlgoStore`] as the Rust host holds it.

use super::leaf::obj;
use super::wire::Wire;
use safe_cex_algos::AlgoStore;
use safe_cex_enforced_risk::cli_gate::{
    AlgoStart, CliAlgoStartInput, CliExchange, CliHost, RunningChase, RunningTwap, SettingsRead,
    gate_cli_algo_start,
};
use safe_cex_enforced_risk::port::StoreExtras;
use safe_cex_enforced_risk::types::OrderSide;
use safe_cex_engine::model as engine;

/// Every family this runner answers: each must reach the suite with cases.
pub const FAMILIES: &[&str] = &["gateCliAlgoStart"];

pub fn run(family: &str, input: &Wire) -> Option<Wire> {
    Some(match family {
        "gateCliAlgoStart" => gate_case(input),
        _ => return None,
    })
}

/// `number | null` where the engine holds NaN for null.
fn nan_for_null(value: &Wire) -> f64 {
    value.maybe_number().unwrap_or(f64::NAN)
}

/// An optional `number | null` member.
fn number_at(value: &Wire, key: &str) -> Option<f64> {
    value.opt(key).and_then(Wire::maybe_number)
}

/// The TS frame store's rows back in the engine's model, and what the `AlgoStore` does not hold.
fn store_of(name: &str, spec: &Wire) -> (AlgoStore, StoreExtras) {
    let mut store = AlgoStore {
        venue: name.to_string(),
        ..Default::default()
    };
    let mut extras = StoreExtras::default();
    for market in spec.get("markets").arr() {
        let listed: engine::Market = market.read();
        if market.opt("option").is_some() {
            extras.option_symbols.push(listed.symbol.clone());
        }
        store.markets.insert(listed.symbol.clone(), listed);
    }
    for ticker in spec.get("tickers").arr() {
        let symbol = ticker.get("symbol").str().to_string();
        store.tickers.insert(
            symbol.clone(),
            engine::Ticker {
                id: symbol.clone(),
                symbol,
                last: ticker.get("last").num(),
                bid: ticker.get("bid").num(),
                ask: ticker.get("ask").num(),
                ..Default::default()
            },
        );
    }
    for position in spec.get("positions").arr() {
        store.positions.push(engine::Position {
            id: position.get("id").str().to_string(),
            symbol: position.get("symbol").str().to_string(),
            side: position.get("side").read(),
            entry_price: position.get("entryPrice").num(),
            notional: nan_for_null(position.get("notional")),
            leverage: position.get("leverage").num(),
            margin_type: None,
            position_mode: position.maybe("positionMode"),
            unrealized_pnl: position.get("unrealizedPnl").num(),
            realized_pnl: number_at(position, "realizedPnl"),
            contracts: position.get("contracts").num(),
            liquidation_price: nan_for_null(position.get("liquidationPrice")),
            margin_size: None,
            last_update: number_at(position, "lastUpdate"),
        });
        extras.contracts_native.push(
            position
                .opt("extra")
                .and_then(|extra| extra.opt("contractsNative"))
                .and_then(Wire::maybe_number),
        );
    }
    for order in spec.get("orders").arr() {
        let mut row: engine::Order = order.read();
        // the frame carries the stop scope natively, never as JSON, so the engine's serde skips it
        if let (Some(extra), Some(scope)) = (
            row.extra.as_mut(),
            order.opt("extra").and_then(|e| e.opt("stopScope")),
        ) {
            extra.stop_scope = Some(match scope.str() {
                "position" => engine::StopScope::Position,
                _ => engine::StopScope::Standalone,
            });
        }
        store.orders.push(row);
    }
    if let Some(balance) = spec.opt("balance") {
        let of = |row: &Wire| engine::Balance {
            used: row.get("used").num(),
            free: row.get("free").num(),
            total: row.get("total").num(),
            upnl: row.get("upnl").num(),
        };
        store.balance = Some(of(balance));
        extras.currency_balances = balance.members("currencies").map(|rows| {
            rows.iter()
                .map(|(currency, row)| engine::CurrencyBalance {
                    currency: currency.clone(),
                    balance: of(row),
                })
                .collect()
        });
        extras.balance_info = balance.opt("info").map(Wire::to_json);
    }
    store.loaded = Some(engine::Loaded {
        positions: spec.get("loaded").get("positions").is_true(),
        ..Default::default()
    });
    (store, extras)
}

fn gate_case(case: &Wire) -> Wire {
    let exchange = case.get("exchange");
    let (store, extras) = store_of(exchange.get("name").str(), exchange.get("store"));
    let chases: Vec<RunningChase> = case
        .get("chases")
        .arr()
        .iter()
        .map(|chase| RunningChase {
            id: chase.get("id").str().to_string(),
            symbol: chase.get("symbol").str().to_string(),
            side: chase.get("side").read::<OrderSide>(),
            reduce_only: chase.get("reduceOnly").is_true(),
            twap_id: chase.maybe("twapId"),
            is_stopped: chase.get("isStopped").is_true(),
            remaining_size: chase.get("remainingSize").num(),
        })
        .collect();
    let twaps: Vec<RunningTwap> = case
        .get("twaps")
        .arr()
        .iter()
        .map(|twap| RunningTwap {
            id: twap.get("id").str().to_string(),
            symbol: twap.get("symbol").str().to_string(),
            side: twap.get("side").read::<OrderSide>(),
            reduce_only: twap.get("reduceOnly").is_true(),
            completed: twap.get("status").str() == "completed",
            orders_sizes: twap.get("ordersSizes").read(),
            in_flight: twap
                .opt("inFlight")
                .and_then(|flight| flight.opt("size"))
                .map(Wire::num),
        })
        .collect();
    let host = case
        .opt("host")
        .filter(|host| !host.is_null())
        .map(|host| CliHost {
            settings: host.get("settings").read::<SettingsRead>(),
            account: host.maybe("account"),
        });
    let input: CliAlgoStartInput = case.get("input").read();
    let cli = CliExchange {
        store: &store,
        extras: &extras,
        fresh_positions_read: exchange.get("freshPositionsRead").is_true(),
        chases: &chases,
        twaps: &twaps,
    };
    match gate_cli_algo_start(&cli, host.as_ref(), &input, case.get("at").num()) {
        AlgoStart::Start {
            native_size,
            report,
        } => obj([
            ("size", Wire::Num(native_size)),
            (
                "reports",
                Wire::Arr(report.into_iter().map(Wire::Str).collect()),
            ),
        ]),
        AlgoStart::Refused(message) => obj([("refused", Wire::Str(message))]),
    }
}

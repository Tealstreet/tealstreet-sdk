//! The CLI gate over the wire: the `cliAdmitOrder`, `cliAlgoStart` and `cliGovernedAccount` host
//! ops, and the runners for `parity/cliFamilies.ts`, which read the store a TS CLI exchange holds
//! back into the engine's [`AlgoStore`] as the Rust host holds it and decide through those ops.

use std::rc::Rc;

use super::trade::{spec_of, trade_of};
use super::wire::{Res, Wire, obj};
use crate::cli_gate::{
    Admission, AlgoStart, AutoStopHost, CliAlgoStartInput, CliExchange, CliHost, CliLedger,
    CliOrder, CliScene, Gated, RunningChase, RunningTwap, SettingsRead, cli_algo_start,
    cli_governed_account, gate_cli_algo_start,
};
use crate::host::state::{AutoStopState, HostPosition};
use crate::port::{StoreExtras, TradeRead, read_trade};
use crate::reservations::{Reservations, no_reservations};
use crate::types::{Order, OrderSide, PerSide, Position};
use safe_cex_algos::AlgoStore;
use safe_cex_engine::model as engine;
use safe_cex_engine::order_minimum::{OrderMinimum, OrderMinimums};

/// Every family this runner answers: each must reach the suite with cases.
pub const FAMILIES: &[&str] = &["gateCliAlgoStart", "gateCliOrder"];

pub fn run(family: &str, input: &Wire) -> Option<Res<Wire>> {
    Some(match family {
        "gateCliAlgoStart" => algo_start_case(input),
        "gateCliOrder" => order_case(input),
        _ => return None,
    })
}

/// The host facts every CLI op reads: `settings` absent or null is no registered host.
struct Base {
    host: Option<CliHost>,
    fresh_positions_read: bool,
    chases: Vec<RunningChase>,
    twaps: Vec<RunningTwap>,
    ledger: Option<Reservations>,
    sent_brackets: PerSide,
    held: Vec<String>,
    at: f64,
}

fn base_of(input: &Wire) -> Res<Base> {
    let host = match input.maybe::<SettingsRead>("settings")? {
        Some(settings) => Some(CliHost {
            settings,
            account: input.maybe("account")?,
        }),
        None => None,
    };
    Ok(Base {
        host,
        fresh_positions_read: input.get("freshPositionsRead").is_true(),
        chases: input.maybe("chases")?.unwrap_or_default(),
        twaps: input.maybe("twaps")?.unwrap_or_default(),
        ledger: input.maybe("ledger")?,
        sent_brackets: input.maybe("sentBrackets")?.unwrap_or_default(),
        held: input.maybe("held")?.unwrap_or_default(),
        at: input.get("at").num()?,
    })
}

/// The venue a trade is on: `trade.exchangeName`, else the input's own.
fn exchange_name(input: &Wire) -> Res<&str> {
    match input.get("trade").opt("exchangeName") {
        Some(name) => name.str(),
        None => input.get("exchangeName").str(),
    }
}

impl Base {
    fn ledger(&self) -> CliLedger<'_> {
        CliLedger {
            state: self.ledger.as_ref(),
            sent_brackets: self.sent_brackets,
            held: &self.held,
        }
    }

    fn scene<'a>(&'a self, exchange_name: &'a str, trade: &'a TradeRead) -> CliScene<'a> {
        CliScene {
            exchange_name,
            trade,
            fresh_positions_read: self.fresh_positions_read,
            chases: &self.chases,
            twaps: &self.twaps,
        }
    }
}

fn with_ledger(mut out: Wire, ledger: Option<Reservations>) -> Wire {
    if let (Wire::Obj(members), Some(ledger)) = (&mut out, ledger) {
        members.insert("ledger".into(), Wire::of(&ledger));
    }
    out
}

fn kind(name: &str) -> (&'static str, Wire) {
    ("kind", Wire::Str(name.to_owned()))
}

/// The wire answer of one order's admission.
pub fn admission_wire(gated: Gated<Admission>) -> Wire {
    let out = match gated.outcome {
        Admission::Ungoverned => obj([kind("ungoverned")]),
        Admission::Refused(message) => obj([kind("refused"), ("message", Wire::Str(message))]),
        Admission::Admitted(admitted) => {
            let mut out = obj([
                kind("admitted"),
                ("amount", Wire::Num(admitted.amount)),
                ("reserved", Wire::Bool(admitted.reserved)),
                ("sentBrackets", Wire::of(&admitted.sent_brackets)),
            ]);
            if let Wire::Obj(members) = &mut out {
                if admitted.reduce_only {
                    members.insert("reduceOnly".into(), Wire::Bool(true));
                }
                if let Some(stop) = admitted.stop_loss {
                    members.insert("stopLoss".into(), Wire::Num(stop));
                }
                if let Some(sizing) = &admitted.sizing {
                    members.insert("sizing".into(), Wire::of(sizing));
                }
                if let Some(price) = admitted.auto_stop_price {
                    members.insert("autoStopPrice".into(), Wire::Num(price));
                }
                if let Some(leg) = &admitted.auto_stop_leg {
                    members.insert("autoStopLeg".into(), Wire::of(leg));
                }
            }
            out
        }
    };
    with_ledger(out, gated.ledger)
}

/// `cliAdmitOrder`: one opening as cli-core's `admitGated` decides it (see `engine.d.mts`).
/// `auto_stop` is the maintainer's state where the process runs one.
pub fn admit_order(input: &Wire, auto_stop: Option<&mut AutoStopHost>) -> Res<Wire> {
    let base = base_of(input)?;
    let trade = trade_of(input.get("trade"), None)?;
    let order: CliOrder = input.get("order").read()?;
    let name = exchange_name(input)?;
    let gated = crate::cli_gate::admit_cli_order(
        &base.scene(name, &trade),
        base.host.as_ref(),
        &base.ledger(),
        &order,
        input.get("sendId").str()?,
        auto_stop,
        base.at,
    );
    Ok(admission_wire(gated))
}

/// `cliAlgoStart`: an algo start as cli-core's `gateCliAlgoStart` decides it. `trade` null is an
/// unlisted market. `auto_stop` is the maintainer's state where the process runs one.
pub fn algo_start(input: &Wire, auto_stop: Option<(&AutoStopState, &[HostPosition])>) -> Res<Wire> {
    let base = base_of(input)?;
    let start: CliAlgoStartInput = input.get("input").read()?;
    let trade = match input.opt("trade").filter(|trade| !trade.is_null()) {
        Some(spec) => Some(trade_of(spec, None)?),
        None => None,
    };
    let name = if trade.is_some() {
        exchange_name(input)?
    } else {
        ""
    };
    let scene = trade.as_ref().map(|trade| base.scene(name, trade));
    let send_id = input.maybe::<String>("sendId")?;
    let gated = cli_algo_start(
        scene.as_ref(),
        base.host.as_ref(),
        &base.ledger(),
        &start,
        send_id.as_deref(),
        auto_stop,
        base.at,
    );
    let out = match gated.outcome.start {
        AlgoStart::Refused(message) => obj([kind("refused"), ("message", Wire::Str(message))]),
        AlgoStart::Start { .. } if gated.ledger.is_none() => obj([kind("ungoverned")]),
        AlgoStart::Start {
            native_size,
            report,
        } => {
            let mut out = obj([
                kind("start"),
                ("nativeSize", Wire::Num(native_size)),
                ("reserved", Wire::Bool(gated.outcome.reserved)),
            ]);
            if let (Wire::Obj(members), Some(report)) = (&mut out, report) {
                members.insert("report".into(), Wire::Str(report));
            }
            out
        }
    };
    Ok(with_ledger(out, gated.ledger))
}

/// `cliGovernedAccount`: the account a fill on this trade journals into (`noteCliEnforcedRiskFill`).
pub fn governed_account(input: &Wire) -> Res<Wire> {
    let base = base_of(input)?;
    let trade = trade_of(input.get("trade"), None)?;
    let name = exchange_name(input)?;
    Ok(
        match cli_governed_account(&base.scene(name, &trade), base.host.as_ref()) {
            Ok(None) => obj([kind("ungoverned")]),
            Ok(Some(account)) => obj([kind("governed"), ("account", Wire::Str(account))]),
            Err(message) => obj([kind("refused"), ("message", Wire::Str(message))]),
        },
    )
}

/// `number | null` where the engine holds NaN for null.
fn nan_for_null(value: &Wire) -> Res<f64> {
    Ok(value.maybe_number()?.unwrap_or(f64::NAN))
}

/// An optional `number | null` member.
fn number_at(value: &Wire, key: &str) -> Res<Option<f64>> {
    Ok(match value.opt(key) {
        Some(number) => number.maybe_number()?,
        None => None,
    })
}

/// The TS frame store's rows back in the engine's model, and what the `AlgoStore` does not hold.
fn store_of(name: &str, spec: &Wire) -> Res<(AlgoStore, StoreExtras)> {
    let mut store = AlgoStore {
        venue: name.to_string(),
        ..Default::default()
    };
    let mut extras = StoreExtras::default();
    for market in spec.get("markets").arr()? {
        let listed: engine::Market = market.read()?;
        if market.opt("option").is_some() {
            extras.option_symbols.push(listed.symbol.clone());
        }
        if let Some(amount) = number_at(market, "orderMinimum")? {
            let minimum = OrderMinimum {
                amount,
                ..OrderMinimum::of_market(&listed)
            };
            store.order_minimums.insert(
                listed.symbol.clone(),
                OrderMinimums {
                    symbol: listed.symbol.clone(),
                    limit: minimum,
                    market: minimum,
                },
            );
        }
        store.markets.insert(listed.symbol.clone(), listed);
    }
    for ticker in spec.get("tickers").arr()? {
        let symbol = ticker.get("symbol").str()?.to_string();
        store.tickers.insert(
            symbol.clone(),
            engine::Ticker {
                id: symbol.clone(),
                symbol,
                last: ticker.get("last").num()?,
                bid: ticker.get("bid").num()?,
                ask: ticker.get("ask").num()?,
                ..Default::default()
            },
        );
    }
    for position in spec.get("positions").arr()? {
        store.positions.push(engine::Position {
            id: position.get("id").str()?.to_string(),
            symbol: position.get("symbol").str()?.to_string(),
            side: position.get("side").read()?,
            entry_price: position.get("entryPrice").num()?,
            notional: nan_for_null(position.get("notional"))?,
            leverage: position.get("leverage").num()?,
            margin_type: None,
            position_mode: position.maybe("positionMode")?,
            unrealized_pnl: position.get("unrealizedPnl").num()?,
            realized_pnl: number_at(position, "realizedPnl")?,
            contracts: position.get("contracts").num()?,
            liquidation_price: nan_for_null(position.get("liquidationPrice"))?,
            margin_size: None,
            last_update: number_at(position, "lastUpdate")?,
        });
        let native = match position.opt("extra") {
            Some(extra) => number_at(extra, "contractsNative")?,
            None => None,
        };
        extras.contracts_native.push(native);
    }
    for order in spec.get("orders").arr()? {
        let mut row: engine::Order = order.read()?;
        // the frame carries the stop scope natively, never as JSON, so the engine's serde skips it
        if let (Some(extra), Some(scope)) = (
            row.extra.as_mut(),
            order.opt("extra").and_then(|e| e.opt("stopScope")),
        ) {
            extra.stop_scope = Some(match scope.str()? {
                "position" => engine::StopScope::Position,
                _ => engine::StopScope::Standalone,
            });
        }
        store.orders.push(row);
    }
    if let Some(balance) = spec.opt("balance") {
        let of = |row: &Wire| -> Res<engine::Balance> {
            Ok(engine::Balance {
                used: row.get("used").num()?,
                free: row.get("free").num()?,
                total: row.get("total").num()?,
                upnl: row.get("upnl").num()?,
            })
        };
        store.balance = Some(of(balance)?);
        extras.currency_balances = match balance.members("currencies")? {
            Some(rows) => Some(
                rows.iter()
                    .map(|(currency, row)| {
                        Ok(engine::CurrencyBalance {
                            currency: currency.clone(),
                            balance: of(row)?,
                        })
                    })
                    .collect::<Res<_>>()?,
            ),
            None => None,
        };
        extras.balance_info = balance.opt("info").map(Wire::to_json);
    }
    store.loaded = Some(engine::Loaded {
        positions: spec.get("loaded").get("positions").is_true(),
        positions_complete: spec.get("loaded").get("positionsComplete").is_true(),
        positions_stale: spec.get("loaded").get("positionsStale").is_true(),
        ..Default::default()
    });
    Ok((store, extras))
}

/// The family's chases, as the TS chaser manager holds them.
fn chases_of(case: &Wire) -> Res<Vec<RunningChase>> {
    case.get("chases")
        .arr()?
        .iter()
        .map(|chase| {
            Ok(RunningChase {
                id: chase.get("id").str()?.to_string(),
                symbol: chase.get("symbol").str()?.to_string(),
                side: chase.get("side").read::<OrderSide>()?,
                reduce_only: chase.get("reduceOnly").is_true(),
                twap_id: chase.maybe("twapId")?,
                is_stopped: chase.get("isStopped").is_true(),
                remaining_size: chase.get("remainingSize").num()?,
            })
        })
        .collect()
}

/// The family's TWAPs, as the TS TWAP manager holds them.
fn twaps_of(case: &Wire) -> Res<Vec<RunningTwap>> {
    case.get("twaps")
        .arr()?
        .iter()
        .map(|twap| {
            Ok(RunningTwap {
                id: twap.get("id").str()?.to_string(),
                symbol: twap.get("symbol").str()?.to_string(),
                side: twap.get("side").read::<OrderSide>()?,
                reduce_only: twap.get("reduceOnly").is_true(),
                completed: twap.get("status").str()? == "completed",
                orders_sizes: twap.get("ordersSizes").read()?,
                in_flight: match twap.opt("inFlight") {
                    Some(flight) => flight.opt("size").map(Wire::num).transpose()?,
                    None => None,
                },
            })
        })
        .collect()
}

fn host_of(case: &Wire) -> Res<Option<CliHost>> {
    match case.opt("host").filter(|host| !host.is_null()) {
        Some(host) => Ok(Some(CliHost {
            settings: host.get("settings").read::<SettingsRead>()?,
            account: host.maybe("account")?,
        })),
        None => Ok(None),
    }
}

fn algo_start_case(case: &Wire) -> Res<Wire> {
    let exchange = case.get("exchange");
    let (store, extras) = store_of(exchange.get("name").str()?, exchange.get("store"))?;
    let chases = chases_of(case)?;
    let twaps = twaps_of(case)?;
    let host = host_of(case)?;
    let input: CliAlgoStartInput = case.get("input").read()?;
    let cli = CliExchange {
        store: &store,
        extras: &extras,
        fresh_positions_read: exchange.get("freshPositionsRead").is_true(),
        chases: &chases,
        twaps: &twaps,
    };
    Ok(
        match gate_cli_algo_start(&cli, host.as_ref(), &input, case.get("at").num()?) {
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
        },
    )
}

/// `gateCliOrder`: the order family's store read as the Rust host reads it, handed to
/// `cliAdmitOrder` as a TS host would write it, and its answer read back as the family prints it
/// (the sent order, the lines reported, the account's ledger and sent brackets).
fn order_case(case: &Wire) -> Res<Wire> {
    let exchange = case.get("exchange");
    let name = exchange.get("name").str()?;
    let (store, extras) = store_of(name, exchange.get("store"))?;
    let order = case.get("order");
    let symbol = order.get("symbol").str()?;
    let mut trade =
        read_trade(&store, &extras, symbol).ok_or_else(|| format!("{symbol} is not listed"))?;
    trade.account_hedged = exchange
        .get("store")
        .get("options")
        .get("isHedged")
        .is_true();
    let chases = chases_of(case)?;
    let twaps = twaps_of(case)?;
    let host = case.opt("host").filter(|host| !host.is_null());
    let mut input = obj([
        ("exchangeName", Wire::Str(name.to_owned())),
        (
            "freshPositionsRead",
            Wire::Bool(exchange.get("freshPositionsRead").is_true()),
        ),
        ("trade", spec_of(&trade)),
        ("chases", Wire::of(&chases)),
        ("twaps", Wire::of(&twaps)),
        ("ledger", case.get("ledger").clone()),
        ("sentBrackets", case.get("sentBrackets").clone()),
        ("order", order.clone()),
        ("sendId", case.get("sendId").clone()),
        ("at", case.get("at").clone()),
    ]);
    if let (Wire::Obj(members), Some(host)) = (&mut input, host) {
        members.insert("settings".into(), host.get("settings").clone());
        if let Some(account) = host.opt("account") {
            members.insert("account".into(), account.clone());
        }
    }
    let answer = admit_order(&input, None)?;
    let ledger = match answer.opt("ledger") {
        Some(ledger) => ledger.clone(),
        None => match case.get("ledger") {
            Wire::Null => Wire::of(&no_reservations()),
            ledger => ledger.clone(),
        },
    };
    let brackets = answer
        .opt("sentBrackets")
        .unwrap_or(case.get("sentBrackets"))
        .clone();
    Ok(match answer.get("kind").str()? {
        "ungoverned" => obj([kind("ungoverned")]),
        "refused" => obj([
            kind("refused"),
            ("message", answer.get("message").clone()),
            ("ledger", ledger),
            ("sentBrackets", brackets),
        ]),
        _ => {
            let mut sent = order.clone();
            if let Wire::Obj(members) = &mut sent {
                members.insert("amount".into(), answer.get("amount").clone());
                for key in ["reduceOnly", "stopLoss"] {
                    if let Some(value) = answer.opt(key) {
                        members.insert(key.into(), value.clone());
                    }
                }
            }
            let reports = match answer.opt("sizing") {
                Some(sizing) => vec![sizing.get("reason").clone()],
                None => Vec::new(),
            };
            obj([
                kind("admitted"),
                ("sent", sent),
                ("reports", Wire::Arr(reports)),
                ("ledger", ledger),
                ("sentBrackets", brackets),
            ])
        }
    })
}

/// The account's rows a view carries, for a trade spec that leaves them out.
pub fn rows_of(view: &Wire) -> Res<(Vec<Position>, Vec<Rc<Order>>)> {
    let positions = view.get("positions").read::<Vec<Position>>()?;
    let orders = view
        .get("orders")
        .read::<Vec<Order>>()?
        .into_iter()
        .map(Rc::new)
        .collect();
    Ok((positions, orders))
}

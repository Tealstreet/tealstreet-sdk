//! `callMethod {method, args}` to the engine command JSON that `RustEngineExchange`
//! (safe-cex `rust.exchange.ts`) sends to `WasmEngine.command`. Every produced
//! command still passes the engine's typed decoder; an unknown method never
//! gets a guessed command.
use safe_cex_engine::capabilities::{
    AccountLookup, CancelAll, FillHistoryTime, LeverageQuery, MaxLeverage,
};
use safe_cex_engine::{Capabilities, Store};
use serde_json::{Map, Value, json};

/// Client `args` larger than this are refused before translation.
pub const MAX_ARGS_BYTES: usize = 64 * 1024;

/// What a method becomes: one engine command, or a direct reply.
#[derive(Debug, PartialEq)]
pub enum Plan {
    Command {
        command: Value,
        reply: Reply,
    },
    /// Answered without the engine (`cancelAllOrders` with nothing to cancel).
    Reply(Value),
    /// Answered from the account's engine store, as `rust.exchange.ts` reads its own.
    Read(StoreRead),
    /// `fetchUnconfirmedOrders`, answered by the engine at once.
    Unconfirmed,
    /// A command sent once the account's private sections load (`getAccount` on
    /// `afterLoad` venues, which TS sends after `start()`), or refused after `READ_WAIT`.
    AfterLoad {
        command: Value,
        reply: Reply,
    },
    /// A fresh full snapshot of the engine's state to this socket, then `result`.
    Resnapshot(Value),
    /// Exec's nuke on the account's algo host: `all`, `positions` or `orders`.
    Nuke(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
pub enum StoreRead {
    Orders(Option<Vec<String>>),
    Positions(Option<Vec<String>>),
    Balance,
    PositionMode,
    /// `findOrderByClientOrderId` where the venue has no lookup: open orders only.
    ClientOrder {
        symbol: String,
        client_order_id: String,
    },
}

/// What the method returns once its command is done.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// The engine result as is.
    Result,
    /// The TS method returns `undefined`, not the engine result.
    Unit,
    /// `placeOrderWithClientOrderId`: `{orderIds, clientOrderId}`, as base.ts.
    Placed { client_order_id: String },
    /// An order frame using the same single-order command and audit path.
    Intent {
        client_order_id: Option<String>,
        seq: u64,
        /// Separately placed bracket legs listed after the entry (AGT-111).
        protective_legs: usize,
    },
    Action {
        kind: &'static str,
        seq: u64,
        /// Preserve the existing method's native-result-to-unit mapping.
        unit: bool,
        /// Known protection writes may complete without a venue order ID.
        idless_protection: bool,
    },
    /// `updateOrder`: the worker bridge's `WorkerOrderIds`, which the main-thread
    /// mirror decodes (`decodeWorkerOrderIds`); a bare array would throw there.
    OrderIds,
}

/// The engine's amend result (`string[]` or `{orderIds, clientOrderId}`) as `WorkerOrderIds`.
pub fn worker_order_ids(result: Value) -> Value {
    match result {
        Value::Array(ids) => json!({"orderIds": ids}),
        Value::Object(mut fields) => {
            if fields.get("clientOrderId").is_some_and(Value::is_null) {
                fields.remove("clientOrderId");
            }
            Value::Object(fields)
        }
        other => json!({"orderIds": other}),
    }
}

/// `UnconfirmedOrders` in safe-cex: the coins, the whole account, or that the engine cannot tell.
pub fn unconfirmed_orders(coins: Option<safe_cex_native::UnconfirmedCoins>) -> Value {
    match coins {
        None => json!({"kind": "cannotTell"}),
        Some(coins) if coins.iter().any(|(coin, _)| coin.is_empty()) => json!({"kind": "account"}),
        Some(coins) => {
            let coins: Vec<Value> = (coins.into_iter())
                .map(|(symbol, side)| match side {
                    Some(side) => json!({"symbol": symbol, "side": side}),
                    None => json!({"symbol": symbol}),
                })
                .collect();
            json!({"kind": "coins", "coins": coins})
        }
    }
}

impl StoreRead {
    /// Orders and positions answer as `{accountFrame}`: the engine's snapshot frame,
    /// base64, so the mirror builds rows exactly as the browser worker's applier does.
    pub fn from_frame(&self) -> bool {
        matches!(self, StoreRead::Orders(_) | StoreRead::Positions(_))
    }
}

/// How long a store read waits for its sections, as `untilNativeData` in rust.exchange.ts.
pub const READ_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
const READ_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Whether `read`'s sections have loaded (markets plus the section it reads).
pub fn read_loaded(read: &StoreRead, store: &Store) -> bool {
    let loaded = store.loaded();
    loaded.markets
        && match read {
            StoreRead::Orders(_) | StoreRead::ClientOrder { .. } => loaded.orders,
            StoreRead::Positions(_) | StoreRead::PositionMode => loaded.positions,
            StoreRead::Balance => loaded.balance,
        }
}

/// Answers `read` once its sections load, or refuses after `wait` (eager warm-start
/// reads arrive before the first load).
pub async fn read_when_loaded(
    handle: &safe_cex_native::AccountHandle,
    read: StoreRead,
    wait: std::time::Duration,
) -> Result<Value, Refused> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let attempt = read.clone();
        let answer = handle
            .read(move |store| read_loaded(&attempt, store).then(|| read_store(&attempt, store)))
            .await;
        match answer {
            None => return Err(refused("Error", "account is closed")),
            Some(Some(answer)) => return answer,
            Some(None) if tokio::time::Instant::now() >= deadline => {
                let what = match read {
                    StoreRead::Orders(_) | StoreRead::ClientOrder { .. } => "orders",
                    StoreRead::Positions(_) | StoreRead::PositionMode => "positions",
                    StoreRead::Balance => "balances",
                };
                return Err(refused(
                    "Error",
                    format!("{what} did not load within {}s", wait.as_secs()),
                ));
            }
            Some(None) => tokio::time::sleep(READ_POLL).await,
        }
    }
}

/// Waits up to `wait` for the account's start: markets, balance, orders and positions.
/// Whether a nuke in `mode` can see everything it acts on; stopping algos needs nothing.
pub fn nuke_can_see(mode: &str, markets: bool, positions: bool, orders: bool) -> bool {
    match mode {
        "algos" => true,
        "orders" => orders,
        "positions" => markets && positions,
        _ => markets && positions && orders,
    }
}

/// What a nuke that never saw the account answers: acting on an empty store
/// would report success with a position open.
pub const NUKE_NOT_LOADED: &str = "Nuke did not run: positions and orders did not load within 30s. Nothing was sent; check the venue";

/// Waits for what a nuke in `mode` needs, up to `wait`.
pub async fn until_nuke_can_see(
    handle: &safe_cex_native::AccountHandle,
    mode: &'static str,
    wait: std::time::Duration,
) -> Result<(), Refused> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let loaded = handle.read(|store| store.loaded()).await;
        match loaded {
            None => return Err(refused("Error", "Nuke did not run: the account is closed")),
            Some(loaded) if nuke_can_see(mode, loaded.markets, loaded.positions, loaded.orders) => {
                return Ok(());
            }
            Some(_) if tokio::time::Instant::now() >= deadline => {
                return Err(refused("Error", NUKE_NOT_LOADED));
            }
            Some(_) => tokio::time::sleep(READ_POLL).await,
        }
    }
}

pub async fn until_account_loaded(
    handle: &safe_cex_native::AccountHandle,
    wait: std::time::Duration,
) -> Result<(), Refused> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let loaded = handle.read(|store| store.loaded()).await;
        match loaded {
            None => return Err(refused("Error", "account is closed")),
            Some(loaded)
                if loaded.markets && loaded.balance && loaded.orders && loaded.positions =>
            {
                return Ok(());
            }
            Some(_) if tokio::time::Instant::now() >= deadline => {
                return Err(refused(
                    "Error",
                    format!("the account did not load within {}s", wait.as_secs()),
                ));
            }
            Some(_) => tokio::time::sleep(READ_POLL).await,
        }
    }
}

/// Answers a store read from loaded sections; an unloaded section refuses.
pub fn read_store(read: &StoreRead, store: &Store) -> Result<Value, Refused> {
    let loaded = store.loaded();
    let ready = |section: bool, what: &str| {
        if loaded.markets && section {
            Ok(())
        } else {
            Err(refused("Error", format!("{what} are not loaded yet")))
        }
    };
    let value = match read {
        // Rows come from the account's snapshot frame (`account_frame`), which the
        // mirror decodes with the browser's FrameApplier; here only readiness.
        StoreRead::Orders(_) => {
            ready(loaded.orders, "orders")?;
            Ok(Value::Null)
        }
        StoreRead::Positions(_) => {
            ready(loaded.positions, "positions")?;
            Ok(Value::Null)
        }
        StoreRead::Balance => {
            ready(loaded.balance, "balances")?;
            serde_json::to_value(store.balance())
        }
        StoreRead::PositionMode => {
            ready(loaded.positions, "positions")?;
            Ok(store.hedged().into())
        }
        StoreRead::ClientOrder {
            symbol,
            client_order_id,
        } => {
            let order = store.orders().iter().find(|order| {
                &order.symbol == symbol && order.client_order_id.as_ref() == Some(client_order_id)
            });
            Ok(match order {
                Some(order) => json!({"found": true, "order": order}),
                None => json!({"found": false, "definitive": false}),
            })
        }
    };
    value.map_err(|error| refused("Error", error.to_string()))
}

#[derive(Debug, PartialEq)]
pub struct Refused {
    pub name: &'static str,
    pub message: String,
}

fn refused(name: &'static str, message: impl Into<String>) -> Refused {
    Refused {
        name,
        message: message.into(),
    }
}

fn arg(args: &[Value], index: usize) -> &Value {
    args.get(index).unwrap_or(&Value::Null)
}

fn text(value: &Value, what: &str) -> Result<String, Refused> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| refused("TypeError", format!("{what} must be a string")))
}

fn finite(value: &Value, what: &str) -> Result<f64, Refused> {
    value
        .as_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| refused("TypeError", format!("{what} must be a finite number")))
}

/// The order fields a client may send; account and credential fields never pass.
fn order(value: &Value) -> Result<Value, Refused> {
    let Value::Object(fields) = value else {
        return Err(refused("TypeError", "order must be an object"));
    };
    const DENIED: [&str; 6] = [
        "accountName",
        "account",
        "key",
        "secret",
        "passphrase",
        "credentials",
    ];
    if let Some(field) = DENIED.iter().find(|field| fields.contains_key(**field)) {
        return Err(refused(
            "TypeError",
            format!("order field {field} is not allowed"),
        ));
    }
    for field in [
        "amount",
        "price",
        "triggerPrice",
        "stopLoss",
        "takeProfit",
        "maxSlippagePct",
    ] {
        if let Some(number) = fields.get(field).filter(|number| !number.is_null()) {
            finite(number, field)?;
        }
    }
    if let Some(size) = fields.get("size") {
        if fields.contains_key("amount") {
            return Err(refused(
                "TypeError",
                "an order takes a size or an amount, not both",
            ));
        }
        order_size(size)?;
    }
    Ok(Value::Object(fields.clone()))
}

/// A size in coins or dollars, or the whole position, as the engine reads it (TEAL-1400).
fn order_size(value: &Value) -> Result<Value, Refused> {
    if crate::full_writes::size(value) {
        Ok(value.clone())
    } else {
        Err(refused(
            "TypeError",
            "size must be a positive base or quote value, or the position",
        ))
    }
}

fn symbols(value: &Value) -> Result<Option<Vec<String>>, Refused> {
    match value {
        Value::Null => Ok(None),
        Value::Array(symbols) => symbols
            .iter()
            .map(|symbol| text(symbol, "symbol"))
            .collect::<Result<_, _>>()
            .map(Some),
        _ => Err(refused("TypeError", "symbols must be an array")),
    }
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}

/// Whether an engine command names a size in coins or dollars, which the account has yet to turn
/// into the exchange's unit.
pub fn names_size(command: &Value) -> bool {
    command.get("size").is_some()
        || (command["orders"].as_array())
            .is_some_and(|orders| orders.iter().any(|order| order.get("size").is_some()))
}

fn command(op: &str, fields: Map<String, Value>, returns_unit: bool) -> Plan {
    let mut command = Map::new();
    command.insert("op".into(), op.into());
    command.extend(fields);
    Plan::Command {
        command: Value::Object(command),
        reply: if returns_unit {
            Reply::Unit
        } else {
            Reply::Result
        },
    }
}

fn fields(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Map<String, Value> {
    pairs
        .into_iter()
        .map(|(key, value)| (key.into(), value))
        .collect()
}

/// An optional history field the engine reads as `u32`; a JS number is accepted
/// only when it is a whole number in range, so it never reaches it as `10.0`.
fn limit(value: Option<&Value>) -> Result<Option<Value>, Refused> {
    match value.filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|limit| limit.fract() == 0.0 && *limit >= 0.0 && *limit <= f64::from(u32::MAX))
            .map(|limit| Some((limit as u32).into()))
            .ok_or_else(|| refused("TypeError", "limit must be a whole number")),
    }
}

/// An optional history bound or filter, passed through when present.
fn optional(options: &Value, field: &str) -> Option<Value> {
    options.get(field).filter(|value| !value.is_null()).cloned()
}

/// As `fetchHistoricalFills`: seconds become milliseconds where the venue's
/// history clock needs it, and a negative or non-finite bound is dropped.
fn fill_bound(value: Option<Value>, time: FillHistoryTime) -> Option<Value> {
    if time == FillHistoryTime::AsProvided {
        return value;
    }
    let value = value?.as_f64().filter(|value| value.is_finite())?;
    let nonnegative = time == FillHistoryTime::NonnegativeSecondsOrMilliseconds;
    if nonnegative && value < 0.0 {
        return None;
    }
    let milliseconds = if nonnegative {
        value >= 1e12
    } else {
        value > 1e12
    };
    let value = if milliseconds { value } else { value * 1000.0 };
    Some(value.floor().into())
}

/// DELEGATED uses the existing translation only for an enabled private venue.
pub fn translate_delegated(
    venue: &str,
    method: &str,
    args: &[Value],
    capabilities: &Capabilities,
    open_order_symbols: &[String],
    public_only: bool,
) -> Result<Vec<Plan>, Refused> {
    if public_only || !crate::delegated::enabled(venue) {
        return Err(refused(
            "UnsupportedMethod",
            "Server trading isn’t enabled for this account",
        ));
    }
    if matches!(
        method,
        "updateOrder"
            | "amendOrder"
            | "cancelOrders"
            | "cancelOrder"
            | "cancelSymbolOrders"
            | "cancelAllOrders"
            | "nuke"
            | "nukePositions"
            | "nukeOrders"
            | "scheduleCancel"
            | "cancelAccountOrders"
    ) {
        return Err(refused(
            "DelegatedActionUnavailable",
            format!(
                "{method} isn’t available here; only placing orders and reduce-only closing are supported"
            ),
        ));
    }
    crate::full_writes::placement_capabilities(method, args, capabilities)?;
    translate(method, args, capabilities, open_order_symbols, public_only)
}

/// Only a validated typed action may reach the additive internal commands.
pub fn translate_delegated_action(
    venue: &str,
    method: &str,
    args: &[Value],
    capabilities: &Capabilities,
    open_order_symbols: &[String],
    public_only: bool,
) -> Result<Vec<Plan>, Refused> {
    if public_only || !crate::delegated::enabled(venue) {
        return Err(refused(
            "UnsupportedMethod",
            "Server trading isn’t enabled for this account",
        ));
    }
    crate::full_writes::placement_capabilities(method, args, capabilities)?;
    if let Some(plan) = crate::full_writes::translate(method, args, capabilities) {
        return plan;
    }
    translate(method, args, capabilities, open_order_symbols, public_only)
}

/// Translates one hosted `callMethod`. `open_order_symbols` (engine store) answers
/// cancel-all for venues whose engine cancels one symbol at a time; a
/// `public_only` account has no private reads.
pub fn translate(
    method: &str,
    args: &[Value],
    capabilities: &Capabilities,
    open_order_symbols: &[String],
    public_only: bool,
) -> Result<Vec<Plan>, Refused> {
    let size = serde_json::to_string(args).map_or(usize::MAX, |json| json.len());
    if size > MAX_ARGS_BYTES {
        return Err(refused("RangeError", "callMethod arguments are too large"));
    }
    let one = |plan| Ok(vec![plan]);
    match method {
        "placeOrders" => {
            let Value::Array(orders) = arg(args, 0) else {
                return Err(refused("TypeError", "placeOrders takes an array of orders"));
            };
            let orders = orders.iter().map(order).collect::<Result<Vec<_>, _>>()?;
            one(command(
                "placeOrders",
                fields([("orders", Value::Array(orders))]),
                false,
            ))
        }
        "placeOrder" => {
            let order = order(arg(args, 0))?;
            one(command(
                "placeOrders",
                fields([("orders", json!([order]))]),
                false,
            ))
        }
        // As base.ts: the ID rides inside the one order argument, and a call
        // without one never places an untracked order in its name.
        "placeOrderWithClientOrderId" => {
            let order = order(arg(args, 0))?;
            let Some(id) = order["clientOrderId"].as_str().map(str::to_owned) else {
                return Err(refused(
                    "Error",
                    "placeOrderWithClientOrderId requires a clientOrderId",
                ));
            };
            one(Plan::Command {
                command: json!({"op": "placeOrders", "orders": [order]}),
                reply: Reply::Placed {
                    client_order_id: id,
                },
            })
        }
        "updateOrder" => {
            let request = arg(args, 0);
            let existing = &request["order"];
            let update = &request["update"];
            let id = text(&existing["id"], "order.id")?;
            let mut out = fields([("id", id.into())]);
            for field in ["price", "amount"] {
                if let Some(value) = update.get(field) {
                    out.insert(field.into(), finite(value, field)?.into());
                }
            }
            // A command of its own: an older engine would change the price and leave the size.
            let size = update.get("size").map(order_size).transpose()?;
            if size.is_some() && out.contains_key("amount") {
                return Err(refused(
                    "TypeError",
                    "an order takes a size or an amount, not both",
                ));
            }
            if size.is_none() && !out.contains_key("price") && !out.contains_key("amount") {
                return Err(refused(
                    "Error",
                    "Order amendment requires a price or amount",
                ));
            }
            let op = if let Some(size) = size {
                out.insert("size".into(), size);
                out.insert(
                    "symbol".into(),
                    text(&existing["symbol"], "order.symbol")?.into(),
                );
                "amendOrderSize"
            } else if capabilities.amend_with_symbol {
                out.insert(
                    "symbol".into(),
                    text(&existing["symbol"], "order.symbol")?.into(),
                );
                "amendOrderWithSymbol"
            } else {
                "amendOrder"
            };
            out.insert("op".into(), op.into());
            one(Plan::Command {
                command: Value::Object(out),
                reply: Reply::OrderIds,
            })
        }
        "cancelOrders" => {
            let Value::Array(orders) = arg(args, 0) else {
                return Err(refused(
                    "TypeError",
                    "cancelOrders takes an array of orders",
                ));
            };
            let mut descriptors = Vec::with_capacity(orders.len());
            let mut ids = Vec::with_capacity(orders.len());
            for order in orders {
                let id = text(&order["id"], "order.id")?;
                let symbol = text(&order["symbol"], "order.symbol")?;
                descriptors.push(json!({"id": id, "symbol": symbol, "type": order["type"]}));
                ids.push(Value::String(id));
            }
            if capabilities.cancel_with_symbols {
                one(command(
                    "cancelOrdersWithSymbols",
                    fields([("orders", Value::Array(descriptors))]),
                    true,
                ))
            } else {
                let mut out = fields([
                    ("ids", Value::Array(ids)),
                    ("orders", Value::Array(descriptors)),
                ]);
                // The page's own telemetry sits between them and never crosses.
                if arg(args, 2)["withoutStop"] == true {
                    out.insert("withoutStop".into(), true.into());
                }
                one(command("cancelOrders", out, true))
            }
        }
        "cancelSymbolOrders" => {
            let symbol = text(arg(args, 0), "symbol")?;
            one(command(
                "cancelSymbolOrders",
                fields([("symbol", symbol.into())]),
                true,
            ))
        }
        "cancelAllOrders" => match capabilities.cancel_all {
            CancelAll::Native => one(command(
                "cancelSymbolOrders",
                fields([("symbol", "".into())]),
                true,
            )),
            CancelAll::EachOpenSymbol | CancelAll::EachPlacedSymbol => {
                let mut symbols = open_order_symbols.to_vec();
                symbols.sort();
                symbols.dedup();
                if symbols.is_empty() {
                    return one(Plan::Reply(Value::Null));
                }
                Ok(symbols
                    .into_iter()
                    .map(|symbol| {
                        command(
                            "cancelSymbolOrders",
                            fields([("symbol", symbol.into())]),
                            true,
                        )
                    })
                    .collect())
            }
        },
        "findOrderByClientOrderId" => {
            let symbol = text(arg(args, 0), "symbol")?;
            let id = text(arg(args, 1), "clientOrderId")?;
            if !capabilities.client_order_lookup {
                return one(Plan::Read(StoreRead::ClientOrder {
                    symbol,
                    client_order_id: id,
                }));
            }
            one(command(
                "findOrderByClientOrderId",
                fields([("symbol", symbol.into()), ("clientOrderId", id.into())]),
                false,
            ))
        }
        "setLeverage" => {
            let symbol = text(arg(args, 0), "symbol")?;
            let leverage = finite(arg(args, 1), "leverage")?;
            let mut out = fields([("symbol", symbol.into()), ("leverage", leverage.into())]);
            if let Some(side) = args.get(2).filter(|side| !side.is_null()) {
                out.insert("side".into(), text(side, "side")?.into());
            }
            one(command("setLeverage", out, true))
        }
        "setAllLeverage" if capabilities.account_leverage => {
            let leverage = finite(arg(args, 0), "leverage")?;
            one(command(
                "setLeverage",
                fields([("symbol", "".into()), ("leverage", leverage.into())]),
                true,
            ))
        }
        "changeMarginType" => {
            let isolated = arg(args, 0)
                .as_bool()
                .ok_or_else(|| refused("TypeError", "isolated must be a boolean"))?;
            // As `!symbol` in rust.exchange.ts: an empty symbol is no symbol.
            let symbol = match arg(args, 1) {
                Value::Null => String::new(),
                symbol => text(symbol, "symbol")?,
            };
            if symbol.is_empty() && !capabilities.account_margin_type {
                return Err(refused("Error", "Symbol is required"));
            }
            one(command(
                "setMarginType",
                fields([("symbol", symbol.into()), ("isolated", isolated.into())]),
                true,
            ))
        }
        "changePositionMode" => {
            let hedged = arg(args, 0)
                .as_bool()
                .ok_or_else(|| refused("TypeError", "hedged must be a boolean"))?;
            let mut out = fields([("hedged", hedged.into())]);
            if let Some(symbol) = args.get(1).filter(|symbol| !symbol.is_null()) {
                out.insert("symbol".into(), text(symbol, "symbol")?.into());
            }
            one(command("setPositionMode", out, true))
        }
        // A frame-fed page engine changed a setting: re-read it so its next frame agrees.
        "refreshAccountSettings" if public_only => one(Plan::Reply(Value::Null)),
        "refreshAccountSettings" => {
            let mut out = Map::new();
            if let Some(symbol) = args.first().filter(|symbol| !symbol.is_null()) {
                out.insert("symbol".into(), text(symbol, "symbol")?.into());
            }
            one(command("refreshSettings", out, true))
        }
        // A frame-fed page engine holds uncertain writes: a bounded fresh orders read.
        "refreshAccountOrders" if public_only => one(Plan::Reply(Value::Null)),
        "refreshAccountOrders" => {
            let mut out = Map::new();
            if let Some(symbols) = args.first().filter(|symbols| !symbols.is_null()) {
                let symbols = symbols
                    .as_array()
                    .ok_or_else(|| refused("TypeError", "symbols must be an array"))?
                    .iter()
                    .map(|symbol| text(symbol, "symbol"))
                    .collect::<Result<Vec<_>, _>>()?;
                out.insert("symbols".into(), symbols.into());
            }
            if let Some(token) = args.get(2).filter(|token| !token.is_null()) {
                out.insert("readToken".into(), text(token, "readToken")?.into());
            }
            one(command("refreshOrders", out, true))
        }
        // As `RustEngineExchange.updateSymbolMetadata`: the venue's rails or maximum
        // reach the engine store, and the next frame carries them.
        "updateSymbolMetadata" => {
            let symbol = text(arg(args, 0), "symbol")?;
            if public_only {
                return one(Plan::Reply(Value::Null));
            }
            let op = if capabilities.max_leverage == MaxLeverage::Query {
                "fetchMaxLeverage"
            } else if matches!(
                capabilities.leverage_query,
                LeverageQuery::OnMetadata | LeverageQuery::OnReadAndMetadata
            ) {
                "fetchLeverage"
            } else {
                return one(Plan::Reply(Value::Null));
            };
            // A selection can beat this engine's markets: a kept page store already says loaded.
            one(Plan::AfterLoad {
                command: json!({"op": op, "symbol": symbol}),
                reply: Reply::Unit,
            })
        }
        "fetchHistoricalFills" if capabilities.fill_history => {
            let options = arg(args, 0);
            let (from, to) = (optional(options, "from"), optional(options, "to"));
            if capabilities.finite_history_bounds
                && [&from, &to]
                    .into_iter()
                    .flatten()
                    .any(|bound| !bound.as_f64().is_some_and(f64::is_finite))
            {
                return Err(refused("Error", "history bounds must be finite"));
            }
            let mut out = Map::new();
            for field in ["symbol", "orderId"] {
                if let Some(value) = optional(options, field) {
                    out.insert(field.into(), text(&value, field)?.into());
                }
            }
            let time = capabilities.fill_history_time;
            for (field, bound) in [("from", from), ("to", to)] {
                if let Some(bound) = fill_bound(bound, time) {
                    out.insert(field.into(), finite(&bound, field)?.into());
                }
            }
            if let Some(limit) = limit(options.get("limit"))? {
                out.insert("limit".into(), limit);
            }
            one(command("fetchFills", out, false))
        }
        "fetchHistoricalOrders" if capabilities.order_history => {
            let options = arg(args, 0);
            if capabilities.reject_order_history_filters
                && (optional(options, "orderId").is_some() || optional(options, "status").is_some())
            {
                return Err(refused(
                    "Error",
                    "order history does not support orderId or status filters",
                ));
            }
            let mut out = Map::new();
            if let Some(symbol) = optional(options, "symbol") {
                out.insert("symbol".into(), text(&symbol, "symbol")?.into());
            }
            for field in ["from", "to"] {
                if let Some(bound) = optional(options, field) {
                    out.insert(field.into(), finite(&bound, field)?.into());
                }
            }
            if let Some(limit) = limit(options.get("limit"))? {
                out.insert("limit".into(), limit);
            }
            one(command("fetchOrderHistory", out, false))
        }
        // A positions read issued after this call, for a second Nuke close.
        "readPositions" if capabilities.fresh_positions => {
            one(command("readPositions", Map::new(), false))
        }
        // The engine owns venue reconciliation (it has no command for it); these
        // re-baseline the caller from the engine with a fresh full snapshot.
        "fetchAndSetPrivateSnapshot" => one(Plan::Resnapshot(Value::Null)),
        // TS answers whether every socket recovered.
        "recoverAfterOffline" => one(Plan::Resnapshot(Value::Bool(true))),
        // Hyperliquid's dead-man switch, validated as rust.exchange.ts does: a safe
        // integer UTC ms at least 5s ahead, or null/absent to clear it.
        "scheduleCancel" => {
            let mut out = Map::new();
            if let Some(time) = args.first().filter(|time| !time.is_null()) {
                let time = time
                    .as_f64()
                    .filter(|time| time.fract() == 0.0 && time.abs() <= 9_007_199_254_740_991.0)
                    .ok_or_else(|| {
                        refused(
                            "Error",
                            "Hyperliquid scheduleCancel time must be a safe integer UTC timestamp in milliseconds",
                        )
                    })?;
                if !capabilities.schedule_cancel {
                    return Err(refused(
                        "Error",
                        "scheduleCancel is unavailable for this venue",
                    ));
                }
                if time < now_ms() + 5_000.0 {
                    return Err(refused(
                        "Error",
                        "Hyperliquid scheduleCancel time must be at least 5 seconds in the future",
                    ));
                }
                out.insert("time".into(), (time as i64).into());
            } else if !capabilities.schedule_cancel {
                return Err(refused(
                    "Error",
                    "scheduleCancel is unavailable for this venue",
                ));
            }
            one(command("scheduleCancel", out, true))
        }
        // The close-all button: exec's nuke, which awaits and reports every leg.
        "nuke" | "nukePositions" | "nukeOrders" | "stopAccountAlgos" if public_only => {
            Err(refused("Error", "A public account has nothing to nuke"))
        }
        "nuke" => one(Plan::Nuke("all")),
        "nukePositions" => one(Plan::Nuke("positions")),
        "nukeOrders" => one(Plan::Nuke("orders")),
        "stopAccountAlgos" => one(Plan::Nuke("algos")),
        // A main-thread mirror learns the record here (`loadWorkerCapabilities`).
        "fetchEngineCapabilities" => one(Plan::Reply(
            serde_json::to_value(capabilities)
                .map_err(|error| refused("Error", error.to_string()))?,
        )),
        "getAccount" => match capabilities.account {
            AccountLookup::Unsupported => Err(refused("Error", "Not implemented")),
            AccountLookup::Query => one(command("fetchAccount", Map::new(), false)),
            AccountLookup::AfterLoad => one(Plan::AfterLoad {
                command: json!({"op": "fetchAccount"}),
                reply: Reply::Result,
            }),
        },
        // Native account reads, answered from the engine store as rust.exchange.ts does.
        "fetchUnconfirmedOrders" => one(Plan::Unconfirmed),
        "fetchOrders" => one(Plan::Read(StoreRead::Orders(symbols(arg(args, 0))?))),
        "fetchPositions" => one(Plan::Read(StoreRead::Positions(symbols(arg(args, 0))?))),
        "fetchBalance" => one(Plan::Read(StoreRead::Balance)),
        "fetchPositionMode" => one(Plan::Read(StoreRead::PositionMode)),
        "fetchOHLCV" => {
            let options = arg(args, 0);
            let mut out = fields([
                ("symbol", text(&options["symbol"], "symbol")?.into()),
                ("interval", text(&options["interval"], "interval")?.into()),
            ]);
            for field in ["from", "to"] {
                if let Some(bound) = optional(options, field) {
                    out.insert(field.into(), finite(&bound, field)?.into());
                }
            }
            if let Some(limit) = limit(options.get("limit"))? {
                out.insert("limit".into(), limit);
            }
            one(command("fetchCandles", out, false))
        }
        // As `RustEngineExchange.fetchOrderBook`: a REST snapshot, where the venue serves one.
        "fetchOrderBook" if !capabilities.order_book_query => Err(refused(
            "Error",
            "Orderbook snapshot queries are unavailable for this venue",
        )),
        "fetchOrderBook" => {
            let mut out = fields([("symbol", text(arg(args, 0), "symbol")?.into())]);
            if let Some(limit) = limit(args.get(1))? {
                out.insert("limit".into(), limit);
            }
            one(command("fetchOrderBook", out, false))
        }
        // As `RustEngineExchange.fetchStpMode` (AsterDEX); changeStpMode stays unsupported hosted.
        "fetchStpMode" if public_only || !capabilities.stp_controls => Err(refused(
            "Error",
            "Self-trade prevention is unavailable for this venue",
        )),
        "fetchStpMode" => one(command("fetchStpMode", Map::new(), false)),
        // The venue read behind `fetchLeverageForSymbol`; a mirror answers from
        // its frame-fed rails first and asks only when they cannot.
        "fetchLeverageForSymbol" if public_only => one(Plan::Reply(Value::Null)),
        "fetchLeverageForSymbol" => one(command(
            "fetchLeverage",
            fields([("symbol", text(arg(args, 0), "symbol")?.into())]),
            false,
        )),
        "fetchPublicTrades" => {
            let mut out = fields([("symbol", text(arg(args, 0), "symbol")?.into())]);
            if let Some(limit) = limit(args.get(1))? {
                out.insert("limit".into(), limit);
            }
            one(command("fetchPublicTrades", out, false))
        }
        "fetchIncomeHistory" => {
            let options = arg(args, 0);
            let mut out = Map::new();
            for (from, to) in [("symbol", "symbol"), ("incomeType", "incomeType")] {
                if let Some(value) = optional(options, from) {
                    out.insert(to.into(), text(&value, from)?.into());
                }
            }
            for (from, to) in [("startTime", "from"), ("endTime", "to")] {
                if let Some(bound) = optional(options, from) {
                    out.insert(to.into(), finite(&bound, from)?.into());
                }
            }
            if let Some(limit) = limit(options.get("limit"))? {
                out.insert("limit".into(), limit);
            }
            one(command("fetchIncome", out, false))
        }
        "fetchIncomeHistoryRange" => {
            let mut out = fields([
                ("from", finite(arg(args, 0), "startTime")?.into()),
                ("to", finite(arg(args, 1), "endTime")?.into()),
            ]);
            if let Some(kind) = args.get(2).filter(|kind| !kind.is_null()) {
                out.insert("incomeType".into(), text(kind, "incomeType")?.into());
            }
            one(command("fetchIncome", out, false))
        }
        "fetchClosedPnl" if capabilities.closed_positions => {
            let options = arg(args, 0);
            let mut out = Map::new();
            if let Some(symbol) = optional(options, "symbol") {
                let symbol = text(&symbol, "symbol")?;
                if !symbol.is_empty()
                    || !matches!(
                        capabilities.closed_position_format,
                        safe_cex_engine::ClosedPositionFormat::Okx
                            | safe_cex_engine::ClosedPositionFormat::Blofin
                    )
                {
                    out.insert("symbol".into(), symbol.into());
                }
            }
            for field in ["from", "to"] {
                if let Some(bound) = optional(options, field) {
                    out.insert(field.into(), finite(&bound, field)?.into());
                }
            }
            let account = optional(options, "accountName")
                .map(|value| text(&value, "accountName"))
                .transpose()?
                .unwrap_or_default();
            out.insert("account".into(), account.into());
            one(command("fetchClosedPnl", out, false))
        }
        // The raw rows a mirror's journal maps; it folds the journal itself.
        "fetchClosedPositions" if capabilities.closed_positions => {
            let options = arg(args, 0);
            let mut out = Map::new();
            if let Some(symbol) = optional(options, "symbol") {
                out.insert("symbol".into(), text(&symbol, "symbol")?.into());
            }
            for field in ["from", "to"] {
                if let Some(bound) = optional(options, field) {
                    out.insert(field.into(), finite(&bound, field)?.into());
                }
            }
            one(command("fetchClosedPositions", out, false))
        }
        _ => Err(refused(
            "UnsupportedMethod",
            format!("{method} is not supported on the Rust exchange server"),
        )),
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> Capabilities {
        Capabilities::BASE
    }

    fn single(method: &str, args: Value, capabilities: &Capabilities) -> Value {
        let Value::Array(args) = args else { panic!() };
        match translate(method, &args, capabilities, &[], false)
            .unwrap()
            .as_slice()
        {
            [Plan::Command { command, .. }] | [Plan::AfterLoad { command, .. }] => command.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn typed_full_writes_use_the_shared_hosted_venue_gate() {
        crate::delegated::with_test_declaration(
            json!({"venues": {
                "bybit": {"remoteSigning":{"enabled":false}},
                "binance": {"remoteSigning":{"enabled":true}},
                "hyrotrader": {"remoteSigning":{"enabled":true}},
                "txflow": {"remoteSigning":{"enabled":true}}
            }}),
            async {
                let args = [json!("BTCUSDT"), json!(10), Value::Null];
                for venue in ["binance", "hyrotrader"] {
                    let plans = translate_delegated_action(
                        venue,
                        "setLeverage",
                        &args,
                        &caps(),
                        &[],
                        false,
                    )
                    .unwrap();
                    let [Plan::Command { command, .. }] = plans.as_slice() else {
                        panic!("expected typed leverage plan")
                    };
                    assert_eq!(command, &single("setLeverage", json!(args), &caps()));
                }
                // Hyro is now hosted; TxFlow still lacks a native origin.
                for (venue, public) in [
                    ("bybit", false),
                    ("txflow", false),
                    ("unknown", false),
                    ("binance", true),
                ] {
                    let error = translate_delegated_action(
                        venue,
                        "setLeverage",
                        &args,
                        &caps(),
                        &[],
                        public,
                    )
                    .unwrap_err();
                    assert_eq!(error.name, "UnsupportedMethod");
                }
            },
        )
        .await;
    }

    #[test]
    fn a_metadata_refresh_waits_for_the_account_to_load() {
        let rails = Capabilities {
            leverage_query: LeverageQuery::OnReadAndMetadata,
            ..caps()
        };
        let plans = translate(
            "updateSymbolMetadata",
            &[json!("LSKUSDT")],
            &rails,
            &[],
            false,
        )
        .unwrap();
        let [Plan::AfterLoad { command, reply }] = plans.as_slice() else {
            panic!("{plans:?}")
        };
        assert_eq!(command, &json!({"op":"fetchLeverage","symbol":"LSKUSDT"}));
        assert_eq!(reply, &Reply::Unit);
    }

    #[test]
    fn place_order_becomes_a_one_order_batch_like_rust_exchange_ts() {
        let order =
            json!({"symbol":"BTCUSDT","side":"buy","type":"limit","amount":0.01,"price":50000});
        assert_eq!(
            single("placeOrder", json!([order.clone()]), &caps()),
            json!({"op":"placeOrders","orders":[order]})
        );
    }

    #[test]
    fn place_order_with_client_order_id_reads_the_id_from_the_order_like_base_ts() {
        // The web's sendOrder: `placeOrderWithClientOrderId({...order, clientOrderId})`.
        let order = json!({"symbol":"BTCUSDT","side":"buy","type":"limit","amount":0.001,
            "price":60000,"postOnly":true,"clientOrderId":"1730250000000-abc"});
        for args in [json!([order.clone()]), json!([order.clone(), null])] {
            let Value::Array(args) = args else { panic!() };
            let plans =
                translate("placeOrderWithClientOrderId", &args, &caps(), &[], false).unwrap();
            assert_eq!(
                plans,
                vec![Plan::Command {
                    command: json!({"op":"placeOrders","orders":[order.clone()]}),
                    reply: Reply::Placed {
                        client_order_id: "1730250000000-abc".into()
                    },
                }]
            );
        }
        let mut without = order.clone();
        without.as_object_mut().unwrap().remove("clientOrderId");
        for args in [vec![without.clone()], vec![without, json!("abc")]] {
            let refusal =
                translate("placeOrderWithClientOrderId", &args, &caps(), &[], false).unwrap_err();
            assert!(refusal.message.contains("requires a clientOrderId"));
        }
    }

    #[test]
    fn account_and_credential_fields_never_reach_a_command() {
        for field in ["accountName", "key", "secret", "passphrase"] {
            let mut order = json!({"symbol":"BTCUSDT","amount":1});
            order[field] = "x".into();
            let refusal =
                translate("placeOrders", &[json!([order])], &caps(), &[], false).unwrap_err();
            assert!(refusal.message.contains(field), "{field}");
        }
    }

    #[test]
    fn non_finite_and_oversized_arguments_refuse_before_the_engine() {
        let order = json!({"symbol":"BTCUSDT","amount":"1e999"});
        assert!(translate("placeOrder", &[order], &caps(), &[], false).is_err());
        let huge = json!([{"symbol": "x".repeat(MAX_ARGS_BYTES)}]);
        let refusal = translate("placeOrders", &[huge], &caps(), &[], false).unwrap_err();
        assert_eq!(refusal.name, "RangeError");
    }

    #[test]
    fn amend_and_cancel_follow_engine_capabilities() {
        let request = json!([{"order":{"id":"1","symbol":"BTCUSDT"},"update":{"price":10}}]);
        assert_eq!(
            single("updateOrder", request.clone(), &caps())["op"],
            "amendOrder"
        );
        let with_symbol = Capabilities {
            amend_with_symbol: true,
            cancel_with_symbols: true,
            ..caps()
        };
        let amend = single("updateOrder", request, &with_symbol);
        assert_eq!(
            amend,
            json!({"op":"amendOrderWithSymbol","id":"1","symbol":"BTCUSDT","price":10.0})
        );
        let orders = json!([[{"id":"1","symbol":"BTCUSDT","type":"limit"}]]);
        assert_eq!(
            single("cancelOrders", orders.clone(), &caps())["ids"],
            json!(["1"])
        );
        assert_eq!(
            single("cancelOrders", orders, &with_symbol)["op"],
            "cancelOrdersWithSymbols"
        );
    }

    /// TEAL-1400
    #[test]
    fn a_sized_order_or_change_reaches_the_account_as_entered() {
        let order = json!({"symbol":"BTCUSDT","side":"buy","type":"limit","price":50000,
            "size":{"unit":"base","value":0.05}});
        let placed = single("placeOrder", json!([order.clone()]), &caps());
        assert_eq!(placed, json!({"op":"placeOrders","orders":[order]}));
        assert!(names_size(&placed));
        for with_symbol in [false, true] {
            let capabilities = Capabilities {
                amend_with_symbol: with_symbol,
                ..caps()
            };
            let request = json!([{"order":{"id":"1","symbol":"BTCUSDT"},
                "update":{"price":10,"size":{"unit":"quote","value":500}}}]);
            let change = single("updateOrder", request, &capabilities);
            assert_eq!(
                change,
                json!({"op":"amendOrderSize","id":"1","symbol":"BTCUSDT","price":10.0,
                    "size":{"unit":"quote","value":500}})
            );
            assert!(names_size(&change));
        }
        let plain = json!([{"order":{"id":"1","symbol":"BTCUSDT"},"update":{"amount":2}}]);
        assert!(!names_size(&single("updateOrder", plain, &caps())));
    }

    /// TEAL-1400
    #[test]
    fn a_size_that_is_not_one_or_comes_with_an_amount_is_refused() {
        for size in [
            json!(null),
            json!(5),
            json!({"unit":"base","value":0}),
            json!({"unit":"base","value":-1}),
            json!({"unit":"base"}),
            json!({"unit":"contracts","value":1}),
            json!({"unit":"position","value":1}),
        ] {
            let order = json!({"symbol":"BTCUSDT","size":size});
            assert!(
                translate("placeOrder", &[order], &caps(), &[], false).is_err(),
                "{size}"
            );
            let change = json!({"order":{"id":"1","symbol":"BTCUSDT"},"update":{"size":size}});
            assert!(
                translate("updateOrder", &[change], &caps(), &[], false).is_err(),
                "{size}"
            );
        }
        let size = json!({"unit":"base","value":1});
        let order = json!({"symbol":"BTCUSDT","amount":1,"size":size});
        assert!(translate("placeOrder", &[order], &caps(), &[], false).is_err());
        let change =
            json!({"order":{"id":"1","symbol":"BTCUSDT"},"update":{"amount":1,"size":size}});
        assert!(translate("updateOrder", &[change], &caps(), &[], false).is_err());
    }

    #[test]
    fn cancel_all_is_native_or_one_command_per_open_symbol() {
        let native = Capabilities {
            cancel_all: CancelAll::Native,
            ..caps()
        };
        assert_eq!(
            single("cancelAllOrders", json!([]), &native),
            json!({"op":"cancelSymbolOrders","symbol":""})
        );
        let each = Capabilities {
            cancel_all: CancelAll::EachOpenSymbol,
            ..caps()
        };
        let symbols = ["ETH".to_owned(), "BTC".to_owned(), "ETH".to_owned()];
        let plans = translate("cancelAllOrders", &[], &each, &symbols, false).unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(
            translate("cancelAllOrders", &[], &each, &[], false).unwrap(),
            vec![Plan::Reply(Value::Null)]
        );
    }

    /// Translates the web's real `args` and proves the engine's typed decoder takes the command.
    fn web(method: &str, args: Value, capabilities: &Capabilities) -> (Value, Reply) {
        let Value::Array(args) = args else { panic!() };
        let plans = translate(method, &args, capabilities, &[], false).unwrap();
        let [Plan::Command { command, reply }] = plans.as_slice() else {
            panic!("{method}: {plans:?}")
        };
        let mut wire = command.clone();
        wire["command"] = 1.into();
        safe_cex_engine::command::decode_host_input(&wire.to_string())
            .unwrap_or_else(|error| panic!("{method}: {wire} -> {error}"));
        (command.clone(), reply.clone())
    }

    fn read(method: &str, args: Value, capabilities: &Capabilities) -> StoreRead {
        let Value::Array(args) = args else { panic!() };
        match translate(method, &args, capabilities, &[], false)
            .unwrap()
            .pop()
        {
            Some(Plan::Read(read)) => read,
            other => panic!("{method}: {other:?}"),
        }
    }

    // Web: order form / ladder / hotkeys `sendOrder` -> placeOrderWithClientOrderId({...order, clientOrderId}).
    #[test]
    fn web_read_positions_needs_the_capability() {
        let fresh = Capabilities {
            fresh_positions: true,
            ..caps()
        };
        let (command, reply) = web("readPositions", json!([]), &fresh);
        assert_eq!(command, json!({"op":"readPositions"}));
        assert!(matches!(reply, Reply::Result));
        assert!(translate("readPositions", &[], &caps(), &[], false).is_err());
    }

    #[test]
    fn web_place_order_with_client_order_id_decodes() {
        let order = json!({"symbol":"BTCUSDT","side":"buy","type":"limit","amount":0.001,"price":60000,
            "reduceOnly":false,"timeInForce":"PostOnly","clientOrderId":"ts-1730250000000-abc"});
        let (command, reply) = web(
            "placeOrderWithClientOrderId",
            json!([order.clone()]),
            &caps(),
        );
        assert_eq!(command, json!({"op":"placeOrders","orders":[order]}));
        assert_eq!(
            reply,
            Reply::Placed {
                client_order_id: "ts-1730250000000-abc".into()
            }
        );
    }

    // Web: createScaledOrder / TP-SL protective orders -> placeOrders(orders).
    #[test]
    fn web_place_orders_with_tp_sl_decodes() {
        let orders = json!([
            {"symbol":"BTCUSDT","side":"buy","type":"limit","amount":0.001,"price":60000,"reduceOnly":false},
            {"symbol":"BTCUSDT","side":"sell","type":"stop_market","amount":0.001,"price":55000,"reduceOnly":true},
            {"symbol":"BTCUSDT","side":"sell","type":"take_profit_market","amount":0.001,"price":70000,"reduceOnly":true},
        ]);
        let (command, reply) = web("placeOrders", json!([orders.clone()]), &caps());
        assert_eq!(command, json!({"op":"placeOrders","orders":orders}));
        assert_eq!(reply, Reply::Result);
        let market = json!({"symbol":"BTCUSDT","side":"sell","type":"market","amount":0.001,"reduceOnly":true});
        let (command, _) = web("placeOrder", json!([market.clone()]), &caps());
        assert_eq!(command, json!({"op":"placeOrders","orders":[market]}));
    }

    // Web: updateOrder.ts sends the whole order (with info) and a price or amount update.
    #[test]
    fn web_update_order_decodes_and_replies_worker_order_ids() {
        let request = json!([{"order":{"id":"o-1","symbol":"BTCUSDT","type":"limit","side":"buy","price":60000,
            "amount":0.001,"remaining":0.001,"filled":0,"status":"open","reduceOnly":false,"info":{"x":1}},
            "update":{"price":59000}}]);
        let (command, reply) = web("updateOrder", request.clone(), &caps());
        assert_eq!(
            command,
            json!({"op":"amendOrder","id":"o-1","price":59000.0})
        );
        assert_eq!(reply, Reply::OrderIds);
        let with_symbol = Capabilities {
            amend_with_symbol: true,
            ..caps()
        };
        let (command, _) = web("updateOrder", request, &with_symbol);
        assert_eq!(command["symbol"], "BTCUSDT");
        assert_eq!(
            worker_order_ids(json!(["o-2"])),
            json!({"orderIds":["o-2"]})
        );
        assert_eq!(
            worker_order_ids(json!({"orderIds":["o-2"],"clientOrderId":"c"})),
            json!({"orderIds":["o-2"],"clientOrderId":"c"})
        );
        assert_eq!(
            worker_order_ids(json!({"orderIds":["o-2"],"clientOrderId":null})),
            json!({"orderIds":["o-2"]})
        );
    }

    // Web: cancelOrders.ts / cancel hotkeys pass store orders, some without a type.
    #[test]
    fn web_cancel_orders_decodes_with_and_without_type() {
        let orders = json!([[{"id":"o-1","symbol":"BTCUSDT","type":"limit","side":"buy","price":1,"amount":1},
            {"id":"o-2","symbol":"ETHUSDT","side":"sell","price":1,"amount":1}]]);
        let (command, reply) = web("cancelOrders", orders.clone(), &caps());
        assert_eq!(command["ids"], json!(["o-1", "o-2"]));
        assert_eq!(reply, Reply::Unit);
        let with_symbols = Capabilities {
            cancel_with_symbols: true,
            ..caps()
        };
        web("cancelOrders", orders.clone(), &with_symbols);
        web("cancelSymbolOrders", json!(["BTCUSDT"]), &caps());
        // Only the trader's own "cancel anyway" reaches the engine as one (TEAL-1267).
        assert!(command.get("withoutStop").is_none());
        let anyway = json!([orders[0], null, {"withoutStop": true}]);
        assert_eq!(web("cancelOrders", anyway, &caps()).0["withoutStop"], true);
    }

    #[test]
    fn web_cancel_all_orders_decodes() {
        let native = Capabilities {
            cancel_all: CancelAll::Native,
            ..caps()
        };
        web("cancelAllOrders", json!([]), &native);
    }

    // Web: lostSendResolver -> findOrderByClientOrderId(symbol, clientOrderId).
    #[test]
    fn web_find_order_by_client_order_id_asks_the_venue_or_the_store() {
        let lookup = Capabilities {
            client_order_lookup: true,
            ..caps()
        };
        let (command, _) = web(
            "findOrderByClientOrderId",
            json!(["BTCUSDT", "c-1"]),
            &lookup,
        );
        assert_eq!(command["clientOrderId"], "c-1");
        assert_eq!(
            read(
                "findOrderByClientOrderId",
                json!(["BTCUSDT", "c-1"]),
                &caps()
            ),
            StoreRead::ClientOrder {
                symbol: "BTCUSDT".into(),
                client_order_id: "c-1".into()
            }
        );
    }

    // Web: setLeverage.ts -> setLeverage(symbol, leverage, side); `side` undefined arrives as null.
    #[test]
    fn web_set_leverage_decodes_with_and_without_side() {
        let (command, reply) = web("setLeverage", json!(["BTCUSDT", 10, null]), &caps());
        assert_eq!(
            command,
            json!({"op":"setLeverage","symbol":"BTCUSDT","leverage":10.0})
        );
        assert_eq!(reply, Reply::Unit);
        let (command, _) = web("setLeverage", json!(["BTCUSDT", 10, "long"]), &caps());
        assert_eq!(command["side"], "long");
        let account = Capabilities {
            account_leverage: true,
            ..caps()
        };
        web("setAllLeverage", json!([5]), &account);
    }

    // Web: useMarginType -> changeMarginType(isolated, symbol).
    #[test]
    fn web_change_margin_type_decodes_and_an_empty_symbol_needs_account_scope() {
        let (command, _) = web("changeMarginType", json!([true, "BTCUSDT"]), &caps());
        assert_eq!(
            command,
            json!({"op":"setMarginType","symbol":"BTCUSDT","isolated":true})
        );
        for symbol in [json!(null), json!("")] {
            let refusal = translate(
                "changeMarginType",
                &[json!(false), symbol.clone()],
                &caps(),
                &[],
                false,
            )
            .unwrap_err();
            assert_eq!(refusal.message, "Symbol is required");
            let account = Capabilities {
                account_margin_type: true,
                ..caps()
            };
            web("changeMarginType", json!([false, symbol]), &account);
        }
    }

    // Web: usePositionMode -> changePositionMode(hedged, symbol).
    #[test]
    fn web_change_position_mode_decodes() {
        let (command, _) = web("changePositionMode", json!([true, "BTCUSDT"]), &caps());
        assert_eq!(
            command,
            json!({"op":"setPositionMode","hedged":true,"symbol":"BTCUSDT"})
        );
        let (command, _) = web("changePositionMode", json!([false, null]), &caps());
        assert_eq!(command, json!({"op":"setPositionMode","hedged":false}));
    }

    // Mirror `loadCapabilities` and `getAccount`.
    #[test]
    fn web_capabilities_and_account_reads() {
        let Plan::Reply(record) = translate("fetchEngineCapabilities", &[], &caps(), &[], false)
            .unwrap()
            .remove(0)
        else {
            panic!()
        };
        assert_eq!(record, serde_json::to_value(caps()).unwrap());
        let query = Capabilities {
            account: AccountLookup::Query,
            ..caps()
        };
        web("getAccount", json!([]), &query);
        let after_load = Capabilities {
            account: AccountLookup::AfterLoad,
            ..caps()
        };
        let plans = translate("getAccount", &[], &after_load, &[], false).unwrap();
        let [Plan::AfterLoad { command, reply }] = plans.as_slice() else {
            panic!("{plans:?}")
        };
        assert_eq!(
            (command, reply),
            (&json!({"op":"fetchAccount"}), &Reply::Result)
        );
        let mut wire = command.clone();
        wire["command"] = 1.into();
        safe_cex_engine::command::decode_host_input(&wire.to_string()).unwrap();
        let none = Capabilities {
            account: AccountLookup::Unsupported,
            ..caps()
        };
        assert!(translate("getAccount", &[], &none, &[], false).is_err());
    }

    // eagerExchangeWarmStart -> fetchOrders() / fetchPositions(); nuke and the mirror read the rest.
    #[test]
    fn web_account_reads_answer_from_the_store() {
        assert_eq!(
            read("fetchOrders", json!([]), &caps()),
            StoreRead::Orders(None)
        );
        assert_eq!(
            read("fetchPositions", json!([["BTCUSDT"]]), &caps()),
            StoreRead::Positions(Some(vec!["BTCUSDT".into()]))
        );
        assert_eq!(read("fetchBalance", json!([]), &caps()), StoreRead::Balance);
        assert_eq!(
            read("fetchPositionMode", json!([]), &caps()),
            StoreRead::PositionMode
        );
        let store = Store::default();
        let refusal = read_store(&StoreRead::Orders(None), &store).unwrap_err();
        assert!(refusal.message.contains("not loaded"));
        // Rows come from the snapshot frame the mirror applies, never a second mapping.
        assert!(StoreRead::Orders(None).from_frame() && StoreRead::Positions(None).from_frame());
        assert!(!StoreRead::Balance.from_frame() && !StoreRead::PositionMode.from_frame());
        assert_eq!(
            read_store(
                &StoreRead::ClientOrder {
                    symbol: "BTCUSDT".into(),
                    client_order_id: "c".into()
                },
                &store
            )
            .unwrap(),
            json!({"found":false,"definitive":false})
        );
    }

    // Web: Dom.tsx / SafeCexKLinesChart -> fetchOHLCV({symbol, interval, limit?, from?, to?}).
    #[test]
    fn web_fetch_ohlcv_and_public_trades_decode() {
        let (command, _) = web(
            "fetchOHLCV",
            json!([{"symbol":"BTCUSDT","interval":"1m","limit":200}]),
            &caps(),
        );
        assert_eq!(
            command,
            json!({"op":"fetchCandles","symbol":"BTCUSDT","interval":"1m","limit":200})
        );
        web(
            "fetchOHLCV",
            json!([{"symbol":"BTCUSDT","interval":"1h","from":1_700_000_000_000u64,"to":1_700_003_600_000u64}]),
            &caps(),
        );
        let (command, _) = web("fetchPublicTrades", json!(["BTCUSDT", null]), &caps());
        assert_eq!(
            command,
            json!({"op":"fetchPublicTrades","symbol":"BTCUSDT"})
        );
        web("fetchPublicTrades", json!(["BTCUSDT", 50]), &caps());
    }

    // Web: collectAccountAxes -> fetchHistoricalFills({symbol?, from, to}) / fetchHistoricalOrders({from, to});
    // income reads from the PnL views.
    #[test]
    fn web_history_reads_decode() {
        let history = Capabilities {
            fill_history: true,
            order_history: true,
            ..caps()
        };
        let (command, _) = web(
            "fetchHistoricalFills",
            json!([{"symbol":"BTCUSDT","from":1_700_000_000_000u64,"to":1_700_000_100_000u64}]),
            &history,
        );
        assert_eq!(command["from"], json!(1_700_000_000_000.0));
        web("fetchHistoricalFills", json!([null]), &history);
        let (command, _) = web(
            "fetchHistoricalOrders",
            json!([{"from":1,"to":2}]),
            &history,
        );
        assert_eq!(
            command,
            json!({"op":"fetchOrderHistory","from":1.0,"to":2.0})
        );
        web("fetchHistoricalOrders", json!([]), &history);
        let (command, _) = web(
            "fetchIncomeHistory",
            json!([{"symbol":"BTCUSDT","startTime":1,"endTime":2,"limit":100.0}]),
            &caps(),
        );
        assert_eq!(
            command,
            json!({"op":"fetchIncome","symbol":"BTCUSDT","from":1.0,"to":2.0,"limit":100})
        );
        let (command, _) = web("fetchIncomeHistoryRange", json!([1, 2, null]), &caps());
        assert_eq!(command, json!({"op":"fetchIncome","from":1.0,"to":2.0}));
        web(
            "fetchIncomeHistoryRange",
            json!([1, 2, "FUNDING_FEE"]),
            &caps(),
        );
    }

    // Web: useNuke -> nuke(); the mirror also forwards nukePositions / nukeOrders.
    #[test]
    fn web_nuke_runs_exec_nuke_and_never_on_a_public_account() {
        for (method, mode) in [
            ("nuke", "all"),
            ("nukePositions", "positions"),
            ("nukeOrders", "orders"),
            ("stopAccountAlgos", "algos"),
        ] {
            assert_eq!(
                translate(method, &[json!(0)], &caps(), &[], false).unwrap(),
                vec![Plan::Nuke(mode)]
            );
            assert!(translate(method, &[], &caps(), &[], true).is_err());
        }
    }

    // A frame-fed page engine after a settings write (RustEngineExchange.refreshSourceSettings).
    #[test]
    fn web_refresh_account_settings_asks_the_engine_to_re_read() {
        web("refreshAccountSettings", json!(["BTCUSDT"]), &caps());
        assert_eq!(
            translate("refreshAccountSettings", &[], &caps(), &[], false).unwrap(),
            vec![command("refreshSettings", Map::new(), true)]
        );
        assert_eq!(
            translate(
                "refreshAccountSettings",
                &[json!("BTCUSDT")],
                &caps(),
                &[],
                true
            )
            .unwrap(),
            vec![Plan::Reply(Value::Null)]
        );
    }

    #[test]
    fn web_refresh_account_orders_forwards_the_page_read_token() {
        let token = "01234567-89ab-4def-8123-456789abcdef-000000000002";
        let (wire, _) = web("refreshAccountOrders", json!([null, null, token]), &caps());
        assert_eq!(wire["readToken"], token);
    }

    // A frame-fed page engine holding uncertain writes (`orders.held`): the source
    // reads its orders, bounded (docs/plans/RUST_FRAME_FED_READ_COVER.md §5).
    #[test]
    fn web_refresh_account_orders_asks_the_engine_for_a_bounded_read() {
        let (wire, _) = web(
            "refreshAccountOrders",
            json!([["BTCUSDT", "ETHUSDT"]]),
            &caps(),
        );
        assert_eq!(wire["op"], "refreshOrders");
        assert_eq!(wire["symbols"], json!(["BTCUSDT", "ETHUSDT"]));
        assert_eq!(
            translate("refreshAccountOrders", &[], &caps(), &[], false).unwrap(),
            vec![command("refreshOrders", Map::new(), true)],
            "no symbols: the account"
        );
        assert_eq!(
            translate("refreshAccountOrders", &[Value::Null], &caps(), &[], false).unwrap(),
            vec![command("refreshOrders", Map::new(), true)]
        );
        assert!(
            translate(
                "refreshAccountOrders",
                &[json!("BTCUSDT")],
                &caps(),
                &[],
                false
            )
            .is_err()
        );
        assert!(translate("refreshAccountOrders", &[json!([7])], &caps(), &[], false).is_err());
        assert_eq!(
            translate("refreshAccountOrders", &[], &caps(), &[], true).unwrap(),
            vec![Plan::Reply(Value::Null)]
        );
    }

    // Web: sendOutcome / cancelOrders / updateOrder resync, ConnectionStateWorker / desktopRecovery.
    #[test]
    fn web_resync_methods_re_snapshot_and_answer_like_ts() {
        assert_eq!(
            translate("fetchAndSetPrivateSnapshot", &[], &caps(), &[], false).unwrap(),
            vec![Plan::Resnapshot(Value::Null)]
        );
        assert_eq!(
            translate("recoverAfterOffline", &[], &caps(), &[], false).unwrap(),
            vec![Plan::Resnapshot(Value::Bool(true))]
        );
    }

    // Hyperliquid dead-man switch: scheduleCancel(time) / scheduleCancel(null).
    #[test]
    fn web_schedule_cancel_decodes_and_validates_like_rust_exchange_ts() {
        let hyperliquid = Capabilities {
            schedule_cancel: true,
            ..caps()
        };
        let at = (now_ms() + 60_000.0).floor();
        let (command, reply) = web("scheduleCancel", json!([at]), &hyperliquid);
        assert_eq!(command, json!({"op":"scheduleCancel","time":at as i64}));
        assert_eq!(reply, Reply::Unit);
        let (command, _) = web("scheduleCancel", json!([null]), &hyperliquid);
        assert_eq!(command, json!({"op":"scheduleCancel"}));
        let soon = now_ms() + 1_000.0;
        for (args, capabilities, message) in [
            (json!([soon.floor()]), &hyperliquid, "at least 5 seconds"),
            (json!([at + 0.5]), &hyperliquid, "safe integer"),
            (json!([at]), &caps(), "unavailable"),
            (json!([]), &caps(), "unavailable"),
        ] {
            let Value::Array(args) = args else { panic!() };
            let refusal = translate("scheduleCancel", &args, capabilities, &[], false).unwrap_err();
            assert!(refusal.message.contains(message), "{}", refusal.message);
        }
    }

    // A COSIGNED mirror forwards these reads (SDK #2506); the server answers them.
    #[test]
    fn hosted_order_book_stp_and_leverage_reads_reach_the_engine() {
        let reads = Capabilities {
            order_book_query: true,
            stp_controls: true,
            ..caps()
        };
        assert_eq!(
            web("fetchOrderBook", json!(["BTCUSDT", 5]), &reads),
            (
                json!({"op":"fetchOrderBook","symbol":"BTCUSDT","limit":5}),
                Reply::Result
            )
        );
        assert_eq!(
            web("fetchStpMode", json!([]), &reads),
            (json!({"op":"fetchStpMode"}), Reply::Result)
        );
        assert_eq!(
            web("fetchLeverageForSymbol", json!(["BTCUSDT"]), &reads),
            (
                json!({"op":"fetchLeverage","symbol":"BTCUSDT"}),
                Reply::Result
            )
        );
        // Venues without the axis refuse as the browser engine does.
        for (method, message) in [
            (
                "fetchOrderBook",
                "Orderbook snapshot queries are unavailable for this venue",
            ),
            (
                "fetchStpMode",
                "Self-trade prevention is unavailable for this venue",
            ),
        ] {
            let refusal = translate(method, &[json!("BTCUSDT")], &caps(), &[], false).unwrap_err();
            assert_eq!(refusal.message, message, "{method}");
        }
        // A public account has no leverage rails to read, and no STP setting.
        assert_eq!(
            translate(
                "fetchLeverageForSymbol",
                &[json!("BTCUSDT")],
                &reads,
                &[],
                true
            )
            .unwrap(),
            vec![Plan::Reply(Value::Null)]
        );
        assert!(translate("fetchStpMode", &[], &reads, &[], true).is_err());
    }

    // Out of hosted scope (README "Unsupported on hosted"): visible refusals, never guessed.
    #[test]
    fn options_stp_writes_and_rails_max_leverage_stay_unsupported_hosted() {
        let all = Capabilities {
            options: Some(safe_cex_engine::OptionCapabilities {
                chain: true,
                account_greeks: safe_cex_engine::OptionGreeksSource::Venue,
                iv_orders: true,
                market_orders: true,
                trigger_orders: true,
                resting_reduce_only: true,
                native_amend: true,
                time_in_force: &safe_cex_engine::OptionCapabilities::EVERY_TIME_IN_FORCE,
                rfq: safe_cex_engine::OptionRfq::None,
            }),
            stp_controls: true,
            ..caps()
        };
        for method in [
            "fetchOptionChain",
            "fetchOptionChains",
            "fetchAccountGreeks",
            "changeStpMode",
            "fetchSymbolMaxLeverage",
        ] {
            assert!(
                translate(method, &[json!("BTCUSDT")], &all, &[], false).is_err(),
                "{method}"
            );
        }
    }

    /// An older server refuses the method by name, which every caller takes for "cannot tell".
    #[test]
    fn unconfirmed_orders_answer_by_coin_account_or_cannot_tell() {
        let plans = translate("fetchUnconfirmedOrders", &[], &caps(), &[], false).unwrap();
        assert_eq!(plans, [Plan::Unconfirmed]);
        use safe_cex_engine::model::OrderSide::{Buy, Sell};
        let held = |rows: &[(&str, Option<_>)]| {
            unconfirmed_orders(Some(
                (rows.iter().map(|(coin, side)| ((*coin).to_owned(), *side))).collect(),
            ))
        };
        assert_eq!(unconfirmed_orders(None), json!({"kind": "cannotTell"}));
        assert_eq!(held(&[]), json!({"kind": "coins", "coins": []}));
        assert_eq!(
            held(&[("BTC", Some(Buy)), ("ETH", Some(Sell)), ("SOL", None)]),
            json!({"kind": "coins", "coins": [
                {"symbol": "BTC", "side": "buy"},
                {"symbol": "ETH", "side": "sell"},
                {"symbol": "SOL"},
            ]})
        );
        assert_eq!(
            held(&[("", None), ("BTC", None)]),
            json!({"kind": "account"})
        );
    }

    #[test]
    fn unknown_methods_are_refused_not_guessed() {
        let refusal = translate("withdraw", &[], &caps(), &[], false).unwrap_err();
        assert_eq!(refusal.name, "UnsupportedMethod");
    }

    #[test]
    fn symbol_metadata_reads_what_the_browser_engine_reads() {
        let symbol = json!(["BTCUSDT"]);
        let quiet = translate(
            "updateSymbolMetadata",
            &[json!("BTCUSDT")],
            &caps(),
            &[],
            false,
        );
        assert_eq!(quiet.unwrap(), vec![Plan::Reply(Value::Null)]);
        let query = Capabilities {
            max_leverage: MaxLeverage::Query,
            ..caps()
        };
        assert_eq!(
            single("updateSymbolMetadata", symbol.clone(), &query),
            json!({"op":"fetchMaxLeverage","symbol":"BTCUSDT"})
        );
        for leverage_query in [LeverageQuery::OnMetadata, LeverageQuery::OnReadAndMetadata] {
            let rails = Capabilities {
                leverage_query,
                ..caps()
            };
            assert_eq!(
                single("updateSymbolMetadata", symbol.clone(), &rails),
                json!({"op":"fetchLeverage","symbol":"BTCUSDT"})
            );
            let public = translate(
                "updateSymbolMetadata",
                &[json!("BTCUSDT")],
                &rails,
                &[],
                true,
            );
            assert_eq!(public.unwrap(), vec![Plan::Reply(Value::Null)]);
        }
    }

    #[test]
    fn history_reads_become_engine_queries_with_integer_limits() {
        let history = Capabilities {
            fill_history: true,
            order_history: true,
            fill_history_time: FillHistoryTime::SecondsOrMilliseconds,
            ..caps()
        };
        assert_eq!(
            single(
                "fetchHistoricalFills",
                json!([{"symbol":"BTCUSDT","from":1_700_000_000,"to":1_700_000_100_000_u64,"limit":100}]),
                &history,
            ),
            json!({"op":"fetchFills","symbol":"BTCUSDT","from":1_700_000_000_000.0,
                "to":1_700_000_100_000.0,"limit":100})
        );
        let command = single(
            "fetchHistoricalOrders",
            json!([{"from":1.0,"to":2.0,"limit":50.0}]),
            &history,
        );
        // The engine reads `limit` as u32: it must go out as 50, never 50.0.
        assert_eq!(
            command,
            json!({"op":"fetchOrderHistory","from":1.0,"to":2.0,"limit":50})
        );
        assert_eq!(command["limit"].to_string(), "50");
        for limit in [json!(1.5), json!(-1), json!("10")] {
            let refused = translate(
                "fetchHistoricalOrders",
                &[json!({ "limit": limit })],
                &history,
                &[],
                false,
            );
            assert_eq!(refused.unwrap_err().name, "TypeError", "{limit}");
        }
        let without = Capabilities {
            fill_history: false,
            ..caps()
        };
        let without = translate("fetchHistoricalFills", &[json!({})], &without, &[], false);
        assert_eq!(without.unwrap_err().name, "UnsupportedMethod");
        let strict = Capabilities {
            reject_order_history_filters: true,
            ..history
        };
        let filtered = translate(
            "fetchHistoricalOrders",
            &[json!({"orderId":"1"})],
            &strict,
            &[],
            false,
        );
        assert_eq!(filtered.unwrap_err().name, "Error");
    }

    #[test]
    fn reported_closed_pnl_forwards_account_and_normalizes_account_wide_symbols() {
        let closed = Capabilities {
            closed_positions: true,
            closed_position_format: safe_cex_engine::ClosedPositionFormat::Okx,
            ..caps()
        };
        assert_eq!(
            single(
                "fetchClosedPnl",
                json!([{"symbol":"", "from":1,"to":2,"accountName":"fixture-account"}]),
                &closed
            ),
            json!({"op":"fetchClosedPnl","from":1.0,"to":2.0,"account":"fixture-account"})
        );
        assert_eq!(
            translate("fetchClosedPnl", &[json!({})], &caps(), &[], false)
                .unwrap_err()
                .name,
            "UnsupportedMethod"
        );
    }

    #[test]
    fn journal_reads_reach_the_engine_and_capabilities_answer_directly() {
        let journal = Capabilities {
            closed_positions: true,
            income_history: true,
            ..caps()
        };
        assert_eq!(
            single(
                "fetchClosedPositions",
                json!([{"symbol":"BTCUSDT","from":1000,"to":2000}]),
                &journal
            ),
            json!({"op":"fetchClosedPositions","symbol":"BTCUSDT","from":1000.0,"to":2000.0})
        );
        assert_eq!(
            single("fetchIncomeHistoryRange", json!([1000, 2000]), &journal),
            json!({"op":"fetchIncome","from":1000.0,"to":2000.0})
        );
        let income = single(
            "fetchIncomeHistory",
            json!([{"startTime":1,"endTime":2,"incomeType":"FUNDING","limit":10}]),
            &journal,
        );
        assert_eq!(
            income,
            json!({"op":"fetchIncome","from":1.0,"to":2.0,"incomeType":"FUNDING","limit":10})
        );
        assert_eq!(income["limit"].to_string(), "10");
        let refused = translate(
            "fetchClosedPositions",
            &[json!({"from":"soon"})],
            &journal,
            &[],
            false,
        );
        assert_eq!(refused.unwrap_err().name, "TypeError");
        let closed = Capabilities {
            closed_positions: false,
            ..caps()
        };
        let unsupported = translate("fetchClosedPositions", &[json!({})], &closed, &[], false);
        assert_eq!(unsupported.unwrap_err().name, "UnsupportedMethod");
        let plans = translate("fetchEngineCapabilities", &[], &journal, &[], false).unwrap();
        let [Plan::Reply(record)] = plans.as_slice() else {
            panic!("a direct reply")
        };
        let record = record.clone();
        assert_eq!(record, serde_json::to_value(journal).unwrap());
        assert_eq!(record["closedPositions"], true);
    }
}

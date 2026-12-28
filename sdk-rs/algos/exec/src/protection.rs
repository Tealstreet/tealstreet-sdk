//! Close, native protective orders and price-only amendments.
use crate::placement::{
    Placement, n, native_position, nearest, number, prepare_order, prepare_order_and_cut, price,
};
use crate::{Action, Evaluation, done, failed, priced, resolve, rows};
use safe_cex_algos::{AlgoCx, AlgoStore, amend_command, cancel_command};
use safe_cex_engine::model::{
    CancelOrderRef, Order, OrderSide, OrderStatus, OrderType, PositionSide,
};
use serde_json::{Value, json};
fn target(symbol: &str, args: &[String], store: &Value, skip: &[&str]) -> String {
    args.iter()
        .skip(1)
        .rev()
        .filter(|s| !skip.contains(&s.as_str()))
        .find_map(|s| resolve(store, s))
        .unwrap_or_else(|| symbol.into())
}
fn sequence(actions: Vec<Action>, success: impl Into<String>) -> Evaluation {
    Evaluation::Sequence {
        actions: actions.into(),
        success: success.into(),
        legs: None,
    }
}
fn positions<'a>(store: &'a Value, symbol: &str) -> Vec<&'a Value> {
    rows(store, "positions")
        .iter()
        .filter(|p| p["symbol"] == symbol && n(p, "contracts") != 0.)
        .collect()
}
fn protective(symbol: &str, side: &str, mark: f64, trigger: f64, limit: f64, amount: f64) -> Value {
    let tp = if side == "sell" {
        trigger > mark
    } else {
        trigger <= mark
    };
    json!({"symbol":symbol,"side":side,"type":if tp{"take_profit_market"}else{"stop_market"},"price":limit,"triggerPrice":trigger,"amount":amount,"reduceOnly":true,"timeInForce":"GoodTillCancel"})
}
/// TEAL-1255: Spot holds no short, so a buy there is an ordinary buy, never a reduce-only one.
fn spot_buy(store: &Value, symbol: &str, side: &str) -> bool {
    side == "buy"
        && rows(store, "markets")
            .iter()
            .any(|m| m["symbol"] == symbol && m["isSpot"] == true)
}
pub(crate) fn evaluate(symbol: &str, args: &[String], store: &Value, raw: &str) -> Evaluation {
    if !matches!(args[0].as_str(), "move" | "mv" | "bump") {
        for (i, token) in args.iter().enumerate().skip(1) {
            if [
                "long", "short", "buy", "sell", "at", "trigger", "all", "longs", "shorts", "allpos",
            ]
            .contains(&token.as_str())
                || token.contains('$')
                || token.contains('%')
                || price(token, 1.).is_ok()
                || i > 1 && matches!(args[i - 1].as_str(), "at" | "trigger")
            {
                continue;
            }
            if token.split(',').any(|part| resolve(store, part).is_none()) {
                return failed(format!("Unknown symbol \"{token}\""));
            }
        }
    }
    let result = match args[0].as_str() {
        "close" | "c" => close(symbol, args, store),
        "stop" => stop(symbol, args, store, raw),
        "be" | "breakeven" => breakeven(symbol, args, store),
        "trail" => trail(symbol, args, store, raw),
        "move" | "mv" => move_order(args, store),
        "bump" => Err("Not implemented".into()),
        _ => unreachable!(),
    };
    result.unwrap_or_else(failed)
}
fn close(symbol: &str, args: &[String], store: &Value) -> Result<Evaluation, String> {
    let head = args.get(1).map(String::as_str).unwrap_or("");
    let global = matches!(head, "longs" | "shorts" | "allpos" | "all");
    let long = args.iter().any(|a| a == "long");
    let short = args.iter().any(|a| a == "short");
    if long && short {
        return Err("Cannot have both long and short closing requests".into());
    }
    let size = args
        .iter()
        .skip(1)
        .find(|s| s.starts_with('$') || s.ends_with('$') || s.contains('%'))
        .cloned();
    let mut symbols: Vec<String> = args
        .iter()
        .skip(1)
        .take(3)
        .filter(|a| Some(*a) != size.as_ref() && !matches!(a.as_str(), "long" | "short"))
        .flat_map(|a| a.split(',').filter_map(|s| resolve(store, s)))
        .collect();
    if symbols.is_empty() {
        symbols.push(symbol.into());
    }
    let side = match head {
        "longs" => "long",
        "shorts" => "short",
        _ if long => "long",
        _ if short => "short",
        _ => "",
    };
    let mut seen = std::collections::HashSet::new();
    symbols.retain(|symbol| seen.insert(symbol.clone()));
    let scope = json!({"symbols":(!global).then_some(symbols), "side":side, "size":size});
    // Refused before anything is sent, as every other command is.
    if !global {
        let listed = close_targets(&scope, store);
        if let Some(message) = ambiguous_close(&scope, &listed) {
            return Err(message);
        }
        if let Some(Err(message)) = listed
            .first()
            .map(|position| prepare_close(position, size.as_deref(), store))
        {
            return Ok(Evaluation::Done(json!({
                "handled":true, "success":false, "error":message,
                "errorDetails":{"message":message,"outcome":"notSent"}
            })));
        }
    }
    Ok(Evaluation::Call {
        method: crate::CLOSE_POSITIONS,
        args: json!([scope]),
        success: String::new(),
    })
}
/// Whether a close of `scope` (`{symbols, side, size}`, null `symbols` for all) covers this leg.
pub(crate) fn close_covers(scope: &Value, symbol: &str, side: &str) -> bool {
    (scope["side"] == "" || scope["side"] == side)
        && scope["symbols"]
            .as_array()
            .is_none_or(|symbols| symbols.iter().any(|named| named == symbol))
}
/// The listed positions a close covers, in the order the symbols were named.
pub(crate) fn close_targets(scope: &Value, store: &Value) -> Vec<Value> {
    let mut targets: Vec<_> = rows(store, "positions")
        .iter()
        .filter(|p| {
            let text = |field: &str| p[field].as_str().unwrap_or_default();
            n(p, "contracts") != 0. && close_covers(scope, text("symbol"), text("side"))
        })
        .cloned()
        .collect();
    if let Some(symbols) = scope["symbols"].as_array() {
        targets.sort_by_key(|p| symbols.iter().position(|named| *named == p["symbol"]));
    }
    targets
}
/// A partial close can't choose between two legs of one symbol.
pub(crate) fn ambiguous_close(scope: &Value, listed: &[Value]) -> Option<String> {
    if scope["size"].is_null() || scope["symbols"].is_null() {
        return None;
    }
    let twice = listed
        .windows(2)
        .find(|p| p[0]["symbol"] == p[1]["symbol"])?;
    Some(format!(
        "Multiple positions on {} — use 'close long <size>' or 'close short <size>' to disambiguate",
        twice[0]["symbol"].as_str().unwrap_or_default()
    ))
}
/// One leg of a close, sized from the store as it is now.
pub(crate) struct CloseLeg {
    pub order: Value,
    /// It asks for the whole position, so it is only done once the position is gone.
    pub full: bool,
    pub cut: Option<String>,
}
/// What `closePositions` sends for its `args` from this store, leg by leg.
pub fn close_orders(args: &Value, store: &Value) -> Vec<Result<Value, String>> {
    let size = args[0]["size"].as_str();
    close_targets(&args[0], store)
        .iter()
        .map(|position| prepare_close(position, size, store).map(|leg| leg.order))
        .collect()
}
pub(crate) fn prepare_close(
    position: &Value,
    size: Option<&str>,
    store: &Value,
) -> Result<CloseLeg, String> {
    let symbol = position["symbol"]
        .as_str()
        .ok_or("Missing position symbol")?;
    let market = rows(store, "markets")
        .iter()
        .find(|m| m["symbol"] == symbol)
        .ok_or_else(|| format!("Market not found for {symbol}"))?;
    let full = native_position(position, market)?;
    let side = if position["side"] == "long" {
        "sell"
    } else {
        "buy"
    };
    // All of it is the position's own size: rounding a percentage first would leave the rest unsaid.
    let amount = if let Some(size) = size.filter(|size| !whole_position(size)) {
        Placement::sized(symbol, side, size, true)
            .size(
                store,
                market,
                n(priced(store, symbol), "last"),
                market["precision"]["amount"]
                    .as_f64()
                    .filter(|n| *n != 0.)
                    .unwrap_or(1e-8),
            )?
            .abs()
            .min(full)
    } else {
        full
    };
    let (order, cut) = prepare_order_and_cut(
        json!({"symbol":symbol,"side":side,"type":"market","amount":amount,"reduceOnly":true}),
        store,
    )?;
    let full = amount >= full;
    Ok(CloseLeg { order, full, cut })
}
/// `100%` of a position, or more.
pub(crate) fn whole_position(size: &str) -> bool {
    let size = size.trim();
    let percent = size.strip_suffix("%pos").or_else(|| size.strip_suffix('%'));
    percent
        .and_then(|percent| number(percent.trim_start_matches('+')))
        .is_some_and(|percent| percent >= 100.)
}
fn stop(symbol: &str, args: &[String], store: &Value, raw: &str) -> Result<Evaluation, String> {
    let target = target(symbol, args, store, &["buy", "sell", "at", "trigger"]);
    let size_index = if args
        .get(1)
        .is_some_and(|s| s.starts_with('$') || s.ends_with('$'))
    {
        Some(1)
    } else if args
        .get(1)
        .is_some_and(|s| matches!(s.as_str(), "buy" | "sell"))
        && args
            .get(2)
            .is_some_and(|s| s.starts_with('$') || s.ends_with('$'))
    {
        Some(2)
    } else {
        None
    };
    let index = args
        .iter()
        .position(|s| s == "at")
        .map(|i| i + 1)
        .or_else(|| {
            args.iter()
                .enumerate()
                .skip(1)
                .find(|(i, s)| Some(*i) != size_index && price(s, 1.).is_ok())
                .map(|(i, _)| i)
        });
    // Only `$` sizes count, and an ignored size would stop the whole position.
    let trigger_operand = args.iter().position(|s| s == "trigger").map(|i| i + 1);
    if let Some((_, stray)) = args.iter().enumerate().skip(1).find(|(i, s)| {
        ![size_index, index, trigger_operand].contains(&Some(*i))
            && (s.ends_with('$') || price(s, 1.).is_ok())
    }) {
        return Err(format!(
            "stop: refusing \"{stray}\": it would be ignored and the stop would cover the whole position. A stop size needs a $, e.g. `stop sell $500 at 18500`; nothing was placed"
        ));
    }
    let text=index.and_then(|i|args.get(i)).ok_or_else(||format!("stop: could not find a trigger price in \"{raw}\". Expected e.g. `stop 18500`, `stop sell $500 at 18500`."))?;
    let t = priced(store, &target);
    let last = n(t, "last");
    if last == 0. {
        return Err(format!(
            "Current price is not available for ticker {target}, try again."
        ));
    }
    let limit = price(text, last)?;
    let trigger = if let Some(i) = args.iter().position(|s| s == "trigger") {
        let text = args
            .get(i + 1)
            .ok_or("trigger: missing absolute price argument")?;
        number(text).filter(|p| *p > 0.).ok_or_else(|| {
            format!("Invalid price: trigger '{text}' must be an absolute positive price")
        })?
    } else {
        limit
    };
    let side = if args.iter().any(|s| s == "buy") {
        "buy"
    } else if args.iter().any(|s| s == "sell") {
        "sell"
    } else {
        let selected = positions(store, &target);
        if selected.len() > 1 {
            return Err(
                "More than one position are opened, specify <buy|sell> in a command.".into(),
            );
        }
        if selected.is_empty() {
            return Err(format!("No position found for {target}"));
        }
        if selected[0]["side"] == "long" {
            "sell"
        } else {
            "buy"
        }
    };
    let spot_buy = spot_buy(store, &target, side);
    if spot_buy && size_index.is_none() {
        return Err(format!(
            "stop: {target} is a spot market, so there is no position for a stop buy to close. Give it a size, e.g. `stop buy $500 at 1%`; nothing was placed"
        ));
    }
    crate::algo_commands::health(store, !spot_buy)?;
    let amount = if let Some(i) = size_index {
        let market = rows(store, "markets")
            .iter()
            .find(|m| m["symbol"] == target)
            .unwrap_or(&Value::Null);
        Placement::sized(&target, side, &args[i], false).size(
            store,
            market,
            last,
            market["precision"]["amount"]
                .as_f64()
                .filter(|n| *n != 0.)
                .unwrap_or(1e-8),
        )?
    } else {
        0.
    };
    if side == "sell"
        && size_index.is_none()
        && rows(store, "markets")
            .iter()
            .any(|m| m["symbol"] == target.as_str() && m["isSpot"] == true)
    {
        // The trader's own prices and market: a made-up `1%` is above the market, so it would be a take profit.
        let trigger = trigger_operand
            .and_then(|i| args.get(i))
            .map_or(String::new(), |s| format!(" trigger {s}"));
        let elsewhere = if target == symbol {
            String::new()
        } else {
            format!(" {target}")
        };
        return Err(format!(
            "stop: {target} is a spot market, so a stop sell needs a size, e.g. `stop sell $500 at {text}{trigger}{elsewhere}`; nothing was placed"
        ));
    }
    let mark = t.get("mark").and_then(Value::as_f64).unwrap_or(last);
    let mut order = protective(&target, side, mark, trigger, limit, amount);
    order["reduceOnly"] = json!(!spot_buy);
    Ok(sequence(
        vec![Action::Order(order)],
        if args.iter().any(|s| s == "trigger") {
            "Placing a limit stop order"
        } else {
            "Placing a stop order"
        },
    ))
}
fn breakeven(symbol: &str, args: &[String], store: &Value) -> Result<Evaluation, String> {
    let target = target(symbol, args, store, &[]);
    let selected = positions(store, &target);
    if selected.is_empty() {
        return Err(format!("No position found for {target}"));
    }
    if selected.len() > 1 {
        return Err(format!(
            "More than one position is open on {target}; close one or use `stop` directly."
        ));
    }
    let p = selected[0];
    let t = priced(store, &target);
    let mark = t
        .get("mark")
        .and_then(Value::as_f64)
        .unwrap_or(n(t, "last"));
    if mark == 0. {
        return Err(format!(
            "Current price is not available for ticker {target}, try again."
        ));
    }
    let base = n(p, "entryPrice");
    let offset = args.iter().skip(1).find(|s| price(s, base).is_ok());
    let value = offset.map(|s| price(s, base)).transpose()?.unwrap_or(base);
    if value <= 0. || !value.is_finite() {
        return Err(format!(
            "Break-even price for {target} is not a usable price ({value})."
        ));
    }
    let side = if p["side"] == "long" { "sell" } else { "buy" };
    let order = prepare_order(protective(&target, side, mark, value, value, 0.), store)?;
    let suffix = offset
        .map(|s| format!(" (break-even {base}, offset {s})"))
        .unwrap_or_default();
    // Without a known size only a whole-position stop counts as covering the position.
    let size = rows(store, "markets")
        .iter()
        .find(|m| m["symbol"] == target)
        .and_then(|market| native_position(p, market).ok());
    Ok(Evaluation::Call {
        method: crate::MOVE_STOP,
        args: json!([order, {"size":size,"suffix":suffix}]),
        success: String::new(),
    })
}
fn trail(symbol: &str, args: &[String], store: &Value, raw: &str) -> Result<Evaluation, String> {
    let venue = store["venue"].as_str().unwrap_or("");
    if !crate::capabilities::trailing(venue) {
        return Err(format!("{venue} does not support trailing stops."));
    }
    let target = target(symbol, args, store, &[]);
    let distance = args
        .iter()
        .skip(1)
        .find(|s| price(s, 1.).is_ok())
        .ok_or_else(|| {
            format!("trail: no distance in \"{raw}\". Expected e.g. `trail 20%` or `trail 500`.")
        })?;
    let selected = positions(store, &target);
    if selected.is_empty() {
        return Err(format!("No position found for {target}"));
    }
    if selected.len() > 1 {
        return Err(format!(
            "More than one position is open on {target}; close one first."
        ));
    }
    let long = selected[0]["side"] == "long";
    let side = if long { "sell" } else { "buy" };
    if spot_buy(store, &target, side) {
        return Err(format!(
            "trail: {target} is a spot market, so there is no position for a trailing buy to close; nothing was placed"
        ));
    }
    let last = n(priced(store, &target), "last");
    if last == 0. {
        return Err(format!(
            "Current price is not available for ticker {target}, try again."
        ));
    }
    let d = number(
        distance
            .trim_end_matches('%')
            .trim_start_matches(['+', '-']),
    )
    .unwrap_or(0.)
        * if distance.ends_with('%') {
            last / 100.
        } else {
            1.
        };
    if d <= 0. || !d.is_finite() {
        return Err(format!("trail: \"{distance}\" is not a usable distance."));
    }
    let price = if long { last - d } else { last + d };
    if price <= 0. {
        return Err(format!(
            "trail: a distance of {distance} puts the stop at {price}, below zero."
        ));
    }
    Ok(sequence(
        vec![Action::Order(
            json!({"symbol":target,"side":side,"type":"trailing_stop_market","timeInForce":"GoodTillCancel","reduceOnly":true,"price":price,"amount":0}),
        )],
        format!("Trailing stop {distance} behind {last} (currently {price})"),
    ))
}

fn move_order(args: &[String], store: &Value) -> Result<Evaluation, String> {
    let (Some(id), Some(text)) = (args.get(1), args.get(2)) else {
        return Err("Missing arguments".into());
    };
    let selected: Vec<_> = rows(store, "orders")
        .iter()
        .filter(|o| {
            o["id"].as_str().is_some_and(|s| s.starts_with(id))
                && o["status"] == "open"
                && o["type"] == "limit"
        })
        .collect();
    if selected.is_empty() {
        return Err("Order not found".into());
    }
    if selected.len() > 1 {
        return Err("Ambiguous order ID".into());
    }
    let order = selected[0];
    let numeric = text
        .strip_prefix('+')
        .or_else(|| text.strip_prefix('-'))
        .unwrap_or(text);
    let raw = number(numeric)
        .map(|n| if text.starts_with('-') { -n } else { n })
        .ok_or("Invalid price")?;
    let price = if text.starts_with(['+', '-']) {
        n(order, "price") + raw
    } else {
        raw
    };
    if price <= 0. {
        return Err("Invalid price".into());
    }
    if price == n(order, "price") {
        return Ok(done());
    }
    let rounded = amend_price(order, price, store)?;
    Ok(sequence(
        vec![Action::Call(
            "updateOrder",
            json!([{"order":order,"update":{"price":rounded}}]),
        )],
        format!("Order moved to {price}"),
    ))
}

pub(crate) fn amend_price(order: &Value, price: f64, store: &Value) -> Result<f64, String> {
    let symbol = order["symbol"].as_str().unwrap_or("");
    let market = rows(store, "markets")
        .iter()
        .find(|m| m["symbol"] == symbol)
        .ok_or_else(|| format!("Market not found for {symbol}"))?;
    let step = market["precision"]["price"]
        .as_f64()
        .filter(|p| *p != 0.)
        .unwrap_or(0.01);
    let rounded = nearest(price, step);
    if rounded <= 0. || !rounded.is_finite() {
        return Err(format!(
            "price {price} rounds to {rounded} for '{symbol}' — below the venue tick"
        ));
    }
    if market["limits"]["price"]["min"]
        .as_f64()
        .is_some_and(|min| rounded < min)
    {
        return Err(format!(
            "price {rounded} is below the minimum {} for '{symbol}'",
            market["limits"]["price"]["min"]
        ));
    }
    Ok(rounded)
}

/// How long an accepted order may take to appear among the open orders.
const LISTED_WAIT_MS: f64 = 10_000.;
const LISTED_POLL_MS: u64 = 100;

/// The break-even order `be` wants in place, and the position it closes.
struct Target {
    order: Value,
    symbol: String,
    price: f64,
    side: OrderSide,
    kind: OrderType,
    size: Option<f64>,
}
/// What `be` reads from a live order that closes the position.
struct Row {
    id: String,
    price: f64,
    open: bool,
    /// Closes the whole position whatever its size.
    whole: bool,
    /// Closes all of it as it stands, at the market.
    covers: bool,
}
enum Listing {
    /// The id of the accepted order.
    Listed(String),
    PositionClosed,
    Missing,
}
impl Target {
    fn new(args: &Value) -> Self {
        let order = args[0].clone();
        Self {
            symbol: order["symbol"].as_str().unwrap_or_default().into(),
            price: n(&order, "price"),
            side: if order["side"] == "sell" {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            },
            kind: if order["type"] == "take_profit_market" {
                OrderType::TakeProfit
            } else {
                OrderType::StopLoss
            },
            size: args[1]["size"].as_f64(),
            order,
        }
    }
    /// Live orders of `kind` that close this position. One attached to an entry that is still
    /// open protects that entry's fill, so it is not the position's.
    fn closing(&self, store: &AlgoStore, kind: OrderType) -> Vec<Row> {
        let live = |o: &&Order| !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled);
        store
            .orders
            .iter()
            .filter(live)
            .filter(|o| o.symbol == self.symbol && o.side == self.side && o.kind == kind)
            .filter(|o| {
                !store
                    .orders
                    .iter()
                    .filter(live)
                    .any(|entry| is_leg_of(o, entry) || is_resting_entry_leg(o, entry))
            })
            .map(|o| {
                // A stop with a limit price can miss a fast move. OKX lists -1 for none.
                let limit = o.extra.as_ref().and_then(|e| e.conditional_order_price);
                let whole = o.amount == 0. || o.close == Some(true);
                let sized = self.size.is_some_and(|size| o.amount >= size * (1. - 1e-9));
                Row {
                    id: o.id.clone(),
                    price: o.price,
                    open: o.status == OrderStatus::Open,
                    whole,
                    covers: limit.is_none_or(|price| price <= 0.) && (whole || sized),
                }
            })
            .collect()
    }
    fn stops(&self, cx: &AlgoCx) -> Vec<Row> {
        self.closing(&cx.port.store(), OrderType::StopLoss)
    }
    fn in_place(&self, store: &AlgoStore) -> Option<String> {
        let tick = store
            .markets
            .get(&self.symbol)
            .map_or(0., |m| m.precision.price);
        self.closing(store, self.kind)
            .into_iter()
            .find(|o| o.open && o.covers && (o.price - self.price).abs() <= tick / 2.)
            .map(|o| o.id)
    }
    /// False only on a loaded position list: an account still loading shows none.
    fn position_open(&self, store: &AlgoStore) -> bool {
        let closes = match self.side {
            OrderSide::Sell => PositionSide::Long,
            OrderSide::Buy => PositionSide::Short,
        };
        store
            .loaded
            .as_ref()
            .is_some_and(|loaded| !loaded.positions)
            || store
                .positions
                .iter()
                .any(|p| p.symbol == self.symbol && p.side == closes && p.contracts != 0.)
    }
    async fn wait_until_listed(
        &self,
        cx: &AlgoCx,
        may_send: &impl Fn() -> Result<(), Value>,
    ) -> Listing {
        let start = safe_cex_algos::executor::Instant::now();
        loop {
            {
                let store = cx.port.store();
                if let Some(id) = self.in_place(&store) {
                    return Listing::Listed(id);
                }
                if !self.position_open(&store) {
                    return Listing::PositionClosed;
                }
            }
            if may_send().is_err() || start.elapsed().as_secs_f64() * 1000. >= LISTED_WAIT_MS {
                return Listing::Missing;
            }
            cx.sleep_ms(LISTED_POLL_MS).await;
        }
    }
    /// What protects the position after a refused or unanswered move, read from the order list.
    fn refused(&self, cx: &AlgoCx, edited: Option<&str>, error: Value) -> Value {
        let price = self.price;
        let mut left = self.stops(cx);
        let lost = error["protection"] == "unprotected";
        if lost {
            // The order list can trail the engine, which knows the edited stop is gone.
            left.retain(|o| Some(o.id.as_str()) != edited);
        }
        let restored = error["protection"] == "restored";
        let definite = restored || definitely_refused(&error);
        let summary = if lost && left.is_empty() {
            "position unprotected; no stop is in place".into()
        } else if lost {
            let now = listed_now(&left);
            format!(
                "your old stop was lost, and the one at {price} is not in place. {now}. Check your open orders"
            )
        } else if !definite {
            let now = listed_now(&left);
            format!("moving the stop to {price} was not confirmed. {now}. Check your open orders")
        } else if left.is_empty() {
            let now = if edited.is_some() {
                NO_STOP_LISTED
            } else {
                "The position has no stop loss"
            };
            format!("the stop at {price} was refused. {now}")
        } else {
            let kept = if restored {
                "Your old stop was put back"
            } else {
                "Your stop is unchanged"
            };
            let left = named(&left);
            format!("the stop was not moved to {price}. {kept}: {left}")
        };
        self.explained(error, &summary)
    }
    /// Keeps the venue details of `error` and puts what it means for the position first.
    fn explained(&self, mut error: Value, summary: &str) -> Value {
        let (symbol, why) = (&self.symbol, crate::message_of(&error));
        error["message"] = json!(format!("{symbol}: {summary}: {why}"));
        error
    }
}
fn definitely_refused(error: &Value) -> bool {
    matches!(error["outcome"].as_str(), Some("notSent" | "rejected"))
}
const NO_STOP_LISTED: &str = "No stop is listed, so the position may be unprotected";
fn listed_now(stops: &[Row]) -> String {
    if stops.is_empty() {
        return NO_STOP_LISTED.into();
    }
    format!("Stops listed now: {}", named(stops))
}
/// Whether `leg` is `entry`'s attached stop or take profit: the rule of enforced-risk's
/// `attached_leg_entry`, which a test pins. That crate would put ICU in every venue's wasm.
#[doc(hidden)]
pub fn is_leg_of(leg: &Order, entry: &Order) -> bool {
    let child = |o: &Order| o.parent_id.as_ref().is_some_and(|parent| *parent != o.id);
    child(leg)
        && !leg.reduce_only
        && leg.close != Some(true)
        && matches!(leg.kind, OrderType::StopLoss | OrderType::TakeProfit)
        && leg.parent_id.as_ref() == Some(&entry.id)
        && !child(entry)
        && entry.symbol == leg.symbol
        && entry.side != leg.side
        && (leg.amount - entry.amount).abs() <= leg.amount.max(entry.amount) * 1e-9
}
/// TS: isRestingEntryLeg. The stop or take profit of an entry still waiting protects that entry,
/// not the position. Bitunix and KuCoin name the entry only in the leg's id, and on Bitunix
/// cancelling the leg cancels the entry (TEAL-1183).
fn is_resting_entry_leg(leg: &Order, entry: &Order) -> bool {
    let child = |o: &Order| o.parent_id.as_ref().is_some_and(|parent| *parent != o.id);
    let attached = if child(leg) {
        leg.parent_id.as_ref() == Some(&entry.id)
    } else {
        !entry.id.is_empty()
            && (leg.id.rsplit_once("__")).is_some_and(|(id, _)| id == entry.id.as_str())
    };
    let copy = matches!(
        leg.id.strip_prefix(entry.id.as_str()),
        Some("__stop_loss" | "__take_profit")
    );
    attached
        && (leg.reduce_only || copy)
        && !child(entry)
        && matches!(
            entry.status,
            OrderStatus::Open | OrderStatus::Creating | OrderStatus::Updating
        )
        && entry.symbol == leg.symbol
        && entry.side != leg.side
        && !entry.reduce_only
        && entry.close != Some(true)
}
fn named(stops: &[Row]) -> String {
    let names: Vec<_> = stops
        .iter()
        .map(|o| format!("{} ({})", o.price, o.id))
        .collect();
    names.join(", ")
}

/// Break-even without ever leaving the position bare (TEAL-1179), as cli-core's `moveStop` does.
///
/// A stop that covers the position is edited: many venues hold one such stop, and their engine
/// edits it in place or puts it back when the new one is refused. Otherwise the new stop goes
/// first, and the old ones are cancelled only once the venue lists it. Nothing is ever resent.
pub(crate) async fn move_stop(
    args: &Value,
    cx: &AlgoCx,
    may_send: impl Fn() -> Result<(), Value>,
) -> Result<Value, Value> {
    let target = Target::new(args);
    let Target { symbol, price, .. } = &target;
    let suffix = args[1]["suffix"].as_str().unwrap_or_default();
    let stop = target.kind == OrderType::StopLoss;
    let old = target.stops(cx);
    // BingX edits a stop by cancelling it, and never puts it back (#3828).
    let edits = stop && cx.port.store().venue != "bingx";
    let edited = old
        .iter()
        .filter(|o| edits && o.covers)
        .max_by_key(|o| o.whole);
    let already = target.in_place(&cx.port.store()).is_some();
    if !already {
        let (id, capabilities) = (cx.port.next_command_id(), cx.port.capabilities());
        let command = match edited {
            Some(order) => Ok(amend_command(
                &capabilities,
                id,
                order.id.clone(),
                symbol.clone(),
                Some(*price),
                None,
            )),
            None => {
                let args = json!([target.order]);
                crate::native::translate("placeOrder", &args, id, &capabilities)
            }
        };
        let command = command.map_err(|message| json!({"message":message,"outcome":"notSent"}))?;
        if let Err(error) = send(cx, command).await {
            if stop {
                return Err(target.refused(cx, edited.map(|o| o.id.as_str()), error));
            }
            let kept = kept_stops(&target.stops(cx));
            let ended = if definitely_refused(&error) {
                "refused"
            } else {
                "not confirmed"
            };
            let summary = format!(
                "break-even is beyond the market, and the take profit at {price} was {ended}. {kept}"
            );
            return Err(target.explained(error, &summary));
        }
    }
    let new = match target.wait_until_listed(cx, &may_send).await {
        Listing::Listed(id) => id,
        Listing::PositionClosed => {
            return Ok(json!({"summary":format!(
                "The {symbol} position has closed, so there is nothing left to protect"
            )}));
        }
        Listing::Missing => {
            let now = if stop {
                listed_now(&target.stops(cx))
            } else {
                format!(
                    "It is a take profit, not a stop. {}",
                    kept_stops(&target.stops(cx))
                )
            };
            let message = format!(
                "{symbol}: the exchange took the order at {price} but doesn't list it yet. {now}. Check your open orders and positions"
            );
            return Err(json!({"message":message,"outcome":"unknown"}));
        }
    };
    if !stop {
        // A take profit protects nothing, so every stop stays.
        let kept = kept_stops(&target.stops(cx));
        return Ok(json!({"summary":format!(
            "Take profit placed at {price}{suffix}\nBreak-even for {symbol} is on the far side of the market, so it can't be a stop. {kept}."
        )}));
    }
    // Only stops that were there at the start: one the trader added meanwhile stays.
    let still_open = || -> Vec<Row> {
        let mut open = target.stops(cx);
        open.retain(|o| o.id != new && old.iter().any(|was| was.id == o.id));
        open
    };
    let refs: Vec<_> = still_open()
        .into_iter()
        .map(|o| CancelOrderRef {
            id: o.id,
            symbol: symbol.clone(),
        })
        .collect();
    if !refs.is_empty() {
        let cancelled = match may_send() {
            Ok(()) => {
                let id = cx.port.next_command_id();
                send(cx, cancel_command(&cx.port.capabilities(), id, refs)).await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = cancelled {
            let now = listed_now(&target.stops(cx));
            let summary = format!(
                "the new stop at {price} is in place, but old stops may still be open. {now}"
            );
            let mut error = target.explained(error, &summary);
            error["outcome"] = json!("unknown");
            return Err(error);
        }
    }
    Ok(json!({"summary":format!("Stop moved to {price}{suffix}")}))
}
async fn send(cx: &AlgoCx, command: safe_cex_engine::engine::Command) -> Result<(), Value> {
    let reply = cx.port.command(command).await;
    reply.map(drop).map_err(|error| {
        let mut error = crate::native::serialize_error(error);
        // Hosts send an error that names accepted orders as JSON text (`legacy_text`).
        if let Ok(Value::Object(fields)) = serde_json::from_str(crate::message_of(&error))
            && fields.get("message").is_some_and(Value::is_string)
        {
            for (key, value) in fields {
                error[key] = value;
            }
        }
        error
    })
}
fn kept_stops(stops: &[Row]) -> String {
    if stops.is_empty() {
        return "The position has no stop loss".into();
    }
    let prices: Vec<_> = stops.iter().map(|o| o.price.to_string()).collect();
    format!("Your stop stays at {}", prices.join(", "))
}

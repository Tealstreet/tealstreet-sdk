//! Close, native protective orders and price-only amendments.
use crate::placement::{Placement, n, native_position, nearest, number, prepare_order, price};
use crate::{Action, Evaluation, done, failed, resolve, rows};
use safe_cex_algos::{AlgoCx, AlgoStore, amend_command, cancel_command};
use safe_cex_enforced_risk::attached_legs::attached_leg_entry;
use safe_cex_enforced_risk::port::order_of;
use safe_cex_enforced_risk::types::{Order, OrderSide, OrderStatus, OrderType};
use safe_cex_engine::model::{CancelOrderRef, PositionSide};
use serde_json::{Value, json};
use std::rc::Rc;
fn target(symbol: &str, args: &[String], store: &Value, skip: &[&str]) -> String {
    args.iter()
        .skip(1)
        .rev()
        .filter(|s| !skip.contains(&s.as_str()))
        .find_map(|s| resolve(store, s))
        .unwrap_or_else(|| symbol.into())
}
fn sequence(actions: Vec<Action>, success: impl Into<String>, attempt_all: bool) -> Evaluation {
    Evaluation::Sequence {
        actions: actions.into(),
        success: success.into(),
        attempt_all,
        failure_summary: None,
    }
}
fn ticker<'a>(store: &'a Value, symbol: &str) -> &'a Value {
    rows(store, "tickers")
        .iter()
        .find(|t| t["symbol"] == symbol)
        .unwrap_or(&Value::Null)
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
    let mut actions = Vec::new();
    if global {
        for position in rows(store, "positions").iter().filter(|p| {
            n(p, "contracts") != 0.
                && (head != "longs" || p["side"] == "long")
                && (head != "shorts" || p["side"] == "short")
        }) {
            actions.push(Action::Close {
                position: position.clone(),
                size: size.clone(),
            });
        }
    } else {
        for symbol in symbols {
            let selected: Vec<_> = positions(store, &symbol)
                .into_iter()
                .filter(|p| {
                    (!long && !short)
                        || (long && p["side"] == "long")
                        || (short && p["side"] == "short")
                })
                .collect();
            if size.is_some() && selected.len() > 1 {
                return Err(format!(
                    "Multiple positions on {symbol} — use 'close long <size>' or 'close short <size>' to disambiguate"
                ));
            }
            for position in selected {
                actions.push(Action::Close {
                    position: position.clone(),
                    size: size.clone(),
                });
            }
        }
    }
    let success = if global {
        let label = if head == "longs" {
            "long"
        } else if head == "shorts" {
            "short"
        } else {
            "open"
        };
        if size.is_some() {
            format!("Partial close placed on {{ok}} {label} position(s)")
        } else {
            format!("Closing {{ok}} {label} position(s)")
        }
    } else if size.is_some() {
        "Partial close placed".into()
    } else {
        "Positions closed".into()
    };
    Ok(sequence(actions, success, global))
}
pub(crate) fn prepare_close(
    position: &Value,
    size: Option<&str>,
    store: &Value,
) -> Result<Value, String> {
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
    let amount = if let Some(size) = size {
        Placement::sized(symbol, side, size, true)
            .size(
                store,
                market,
                n(ticker(store, symbol), "last"),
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
    prepare_order(
        json!({"symbol":symbol,"side":side,"type":"market","amount":amount,"reduceOnly":true}),
        store,
    )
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
            "stop: refusing \"{stray}\": it would be ignored and the stop would cover the whole position. A stop size needs a $, e.g. `stop sell $500 at 1%`; nothing was placed"
        ));
    }
    let text=index.and_then(|i|args.get(i)).ok_or_else(||format!("stop: could not find a trigger price in \"{raw}\". Expected e.g. `stop 18500`, `stop at 1%`, `stop sell $500 at 1%`."))?;
    let t = ticker(store, &target);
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
    let mark = t.get("mark").and_then(Value::as_f64).unwrap_or(last);
    Ok(sequence(
        vec![Action::Order(protective(
            &target, side, mark, trigger, limit, amount,
        ))],
        if args.iter().any(|s| s == "trigger") {
            "Placing a limit stop order"
        } else {
            "Placing a stop order"
        },
        false,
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
    let t = ticker(store, &target);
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
    let last = n(ticker(store, &target), "last");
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
    let long = selected[0]["side"] == "long";
    let price = if long { last - d } else { last + d };
    if price <= 0. {
        return Err(format!(
            "trail: a distance of {distance} puts the stop at {price}, below zero."
        ));
    }
    Ok(sequence(
        vec![Action::Order(
            json!({"symbol":target,"side":if long{"sell"}else{"buy"},"type":"trailing_stop_market","timeInForce":"GoodTillCancel","reduceOnly":true,"price":price,"amount":0}),
        )],
        format!("Trailing stop {distance} behind {last} (currently {price})"),
        false,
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
        false,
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
enum Listing {
    Listed(Rc<Order>),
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
    fn closing(&self, store: &AlgoStore, kind: OrderType) -> Vec<Rc<Order>> {
        let live: Vec<_> = store
            .orders
            .iter()
            .map(|order| Rc::new(order_of(order)))
            .filter(|o| !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled))
            .collect();
        live.iter()
            .filter(|o| o.symbol == self.symbol && o.side == self.side && o.order_type == kind)
            .filter(|o| attached_leg_entry(o, &live).is_none())
            .cloned()
            .collect()
    }
    fn stops(&self, cx: &AlgoCx) -> Vec<Rc<Order>> {
        self.closing(&cx.port.store(), OrderType::StopLoss)
    }
    /// A stop with a limit price can miss a fast move, so it doesn't count. OKX lists -1 for none.
    fn covers(&self, order: &Order) -> bool {
        let limit = order.extra.as_ref().and_then(|e| e.conditional_order_price);
        limit.is_none_or(|price| price <= 0.)
            && (is_whole(order)
                || self
                    .size
                    .is_some_and(|size| order.amount >= size * (1. - 1e-9)))
    }
    fn in_place(&self, store: &AlgoStore) -> Option<Rc<Order>> {
        let tick = store
            .markets
            .get(&self.symbol)
            .map_or(0., |m| m.precision.price);
        self.closing(store, self.kind).into_iter().find(|o| {
            o.status == OrderStatus::Open
                && (o.price - self.price).abs() <= tick / 2.
                && self.covers(o)
        })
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
                if let Some(order) = self.in_place(&store) {
                    return Listing::Listed(order);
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
    fn refused(&self, cx: &AlgoCx, edited: bool, error: Value) -> Value {
        let Self { symbol, price, .. } = self;
        let left = self.stops(cx);
        let restored = error["protection"] == "restored";
        let definite =
            restored || matches!(error["outcome"].as_str(), Some("notSent" | "rejected"));
        let unlisted = "No stop is listed, so the position may be unprotected";
        let summary = if error["protection"] == "unprotected" && left.is_empty() {
            format!("{symbol}: position unprotected; no stop is in place")
        } else if !definite {
            let now = if left.is_empty() {
                unlisted.into()
            } else {
                format!("Stops listed now: {}", named(&left))
            };
            format!(
                "{symbol}: moving the stop to {price} was not confirmed. {now}. Check your open orders"
            )
        } else if left.is_empty() {
            let now = if edited {
                unlisted
            } else {
                "The position has no stop loss"
            };
            format!("{symbol}: the stop at {price} was refused. {now}")
        } else {
            let kept = if restored {
                "Your old stop was put back"
            } else {
                "Your stop is unchanged"
            };
            format!(
                "{symbol}: the stop was not moved to {price}. {kept}: {}",
                named(&left)
            )
        };
        explained(error, &summary)
    }
}
fn is_whole(order: &Order) -> bool {
    order.amount == 0. || order.close == Some(true)
}
fn named(stops: &[Rc<Order>]) -> String {
    let names: Vec<_> = stops
        .iter()
        .map(|o| format!("{} ({})", o.price, o.id))
        .collect();
    names.join(", ")
}
/// Keeps the venue details of `error` and puts what it means for the position first.
fn explained(mut error: Value, summary: &str) -> Value {
    if !error.is_object() {
        error = json!({});
    }
    error["message"] = json!(format!("{summary}: {}", crate::message_of(&error)));
    error
}
fn unconfirmed(message: String) -> Value {
    json!({"message":message,"outcome":"unknown"})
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
    let edited = old
        .iter()
        .filter(|o| stop && cx.port.store().venue != "bingx" && target.covers(o))
        .max_by_key(|o| is_whole(o));
    let already = target.in_place(&cx.port.store()).is_some();
    if !already {
        let sent = match edited {
            Some(order) => {
                let command = amend_command(
                    &cx.port.capabilities(),
                    cx.port.next_command_id(),
                    order.id.clone(),
                    symbol.clone(),
                    Some(*price),
                    None,
                );
                send(cx, command).await
            }
            None => {
                let command = crate::native::translate(
                    "placeOrder",
                    &json!([target.order]),
                    cx.port.next_command_id(),
                    &cx.port.capabilities(),
                )
                .map_err(|message| json!({"message":message,"outcome":"notSent"}))?;
                send(cx, command).await
            }
        };
        if let Err(error) = sent {
            return Err(if stop {
                target.refused(cx, edited.is_some(), error)
            } else {
                let kept = kept_stops(&target.stops(cx));
                explained(
                    error,
                    &format!(
                        "{symbol}: break-even is beyond the market, and the take profit at {price} was not confirmed. {kept}"
                    ),
                )
            });
        }
    }
    let listing = target.wait_until_listed(cx, &may_send).await;
    if let Listing::PositionClosed = listing {
        return Ok(
            json!({"summary":format!("The {symbol} position has closed, so there is nothing left to protect")}),
        );
    }
    if !stop {
        // A take profit protects nothing, so every stop stays.
        let beyond = format!(
            "Break-even for {symbol} is on the far side of the market, so it can't be a stop. {}",
            kept_stops(&target.stops(cx))
        );
        return match listing {
            Listing::Listed(_) => {
                Ok(json!({"summary":format!("Take profit placed at {price}{suffix}\n{beyond}")}))
            }
            _ => Err(unconfirmed(format!(
                "{symbol}: the exchange took a take profit at {price} but doesn't list it yet. {beyond} Check your open orders"
            ))),
        };
    }
    let Listing::Listed(new) = listing else {
        let left = target.stops(cx);
        return Err(unconfirmed(if left.is_empty() {
            format!(
                "{symbol}: the exchange took the stop at {price} but lists no stop, so the position may be unprotected. Check your open orders and positions"
            )
        } else {
            format!(
                "{symbol}: the exchange took the stop at {price} but doesn't list it yet. Stops listed now: {}. Check your open orders",
                named(&left)
            )
        }));
    };
    // Only stops that were there at the start: one the trader added meanwhile stays.
    let still_open = || -> Vec<Rc<Order>> {
        let mut open = target.stops(cx);
        open.retain(|o| o.id != new.id && old.iter().any(|was| was.id == o.id));
        open
    };
    let extras = still_open();
    if !extras.is_empty() {
        let refs = extras
            .iter()
            .map(|o| CancelOrderRef {
                id: o.id.clone(),
                symbol: symbol.clone(),
            })
            .collect();
        let cancelled = match may_send() {
            Ok(()) => {
                let command =
                    cancel_command(&cx.port.capabilities(), cx.port.next_command_id(), refs);
                send(cx, command).await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = cancelled {
            let open = still_open();
            let open = if open.is_empty() {
                String::new()
            } else {
                format!(": {}", named(&open))
            };
            let mut error = explained(
                error,
                &format!(
                    "{symbol}: the new stop at {price} is in place, but old stops may still be open{open}"
                ),
            );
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
fn kept_stops(stops: &[Rc<Order>]) -> String {
    if stops.is_empty() {
        return "The position has no stop loss.".into();
    }
    let prices: Vec<_> = stops.iter().map(|o| o.price.to_string()).collect();
    format!("Your stop stays at {}.", prices.join(", "))
}

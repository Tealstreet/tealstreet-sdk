//! CLI buy/sell grammar and the shared TS order preparation policy.
use crate::{priced, resolve, rows};
use serde_json::{Value, json};
use std::collections::VecDeque;

#[derive(Clone)]
pub(crate) struct Placement {
    pub(crate) symbol: String,
    side: &'static str,
    size: String,
    price: Option<String>,
    best: bool,
    stop: Option<String>,
    reduce: bool,
    /// A stop loss or take profit.
    exit: bool,
    post_only: bool,
}
pub(crate) fn number(text: &str) -> Option<f64> {
    let mut dots = 0;
    if text.is_empty()
        || !text.chars().all(|c| {
            c.is_ascii_digit()
                || (c == '.' && {
                    dots += 1;
                    dots == 1
                })
        })
    {
        return None;
    }
    text.parse::<f64>().ok().filter(|n| n.is_finite())
}
fn numeric_token(text: &str) -> bool {
    let text = text.trim_start_matches(['+', '-']);
    number(text.trim_matches('$').split('%').next().unwrap_or("")).is_some()
}
/// Words of a placement that never name a market, though one may be listed as `AT`.
pub(crate) const KEYWORDS: [&str; 5] = ["reduce", "po", "at", "best", "stop"];

pub(crate) fn parse(
    symbol: &str,
    args: &[String],
    store: &Value,
) -> Result<VecDeque<Placement>, String> {
    let side = if matches!(args[0].as_str(), "buy" | "b") {
        "buy"
    } else {
        "sell"
    };
    for (i, tok) in args.iter().enumerate().skip(1) {
        if KEYWORDS.contains(&tok.to_lowercase().as_str())
            || i > 1 && matches!(args[i - 1].as_str(), "at" | "stop")
            || numeric_token(tok)
        {
            continue;
        }
        for part in tok.split(',').filter(|s| !s.is_empty()) {
            if resolve(store, part).is_none() {
                return Err(format!(
                    "Unknown symbol \"{part}\". Use a valid market symbol, or omit it to trade the focused symbol ({symbol})."
                ));
            }
        }
    }
    let symbols = |s: &str| {
        s.split(',')
            .filter_map(|part| resolve(store, part))
            .collect::<Vec<_>>()
    };
    let leading = args.get(1).map(|s| symbols(s)).unwrap_or_default();
    let size_index = if leading.is_empty() { 1 } else { 2 };
    let size = args.get(size_index).ok_or("Size argument missing")?.clone();
    let mut targets = leading;
    if targets.is_empty() {
        for (i, tok) in args.iter().enumerate().rev().filter(|(i, _)| *i >= 2) {
            if KEYWORDS.contains(&tok.as_str()) || matches!(args[i - 1].as_str(), "at" | "stop") {
                continue;
            }
            targets = symbols(tok);
            if !targets.is_empty() {
                break;
            }
        }
    }
    if targets.is_empty() {
        targets.push(symbol.into());
    }
    let operand = |key: &str| -> Result<Option<String>, String> {
        args.iter()
            .position(|a| a.eq_ignore_ascii_case(key))
            .map(|i| {
                args.get(i + 1)
                    .cloned()
                    .ok_or_else(|| format!("'{key}' must be followed by a price"))
            })
            .transpose()
    };
    let price = operand("at")?;
    let stop = operand("stop")?;
    let reduce = args.iter().any(|a| a == "reduce");
    // AGT-135: the engine refuses a reduce-only order with a stop-loss (AGT-120); say so here.
    if reduce && stop.is_some() {
        return Err(safe_cex_engine::model::REDUCE_ONLY_LEGS_REFUSAL.into());
    }
    let best = args.iter().any(|a| a.eq_ignore_ascii_case("best"));
    if price.is_none() && !best && stop.is_none() {
        for tok in args.iter().skip(size_index + 1) {
            if number(tok).is_some() {
                return Err("Invalid syntax: use \"at\" keyword for limit orders".into());
            }
        }
    }
    Ok(targets
        .into_iter()
        .map(|symbol| Placement {
            symbol,
            side,
            size: size.clone(),
            price: price.clone(),
            best,
            stop: stop.clone(),
            reduce,
            exit: false,
            post_only: args.iter().any(|a| a == "po"),
        })
        .collect())
}
pub(crate) fn n(value: &Value, key: &str) -> f64 {
    value[key].as_f64().unwrap_or(0.)
}
fn positive(value: f64, default: f64) -> f64 {
    if value > 0. && value.is_finite() {
        value
    } else {
        default
    }
}
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}
fn clean(value: f64) -> f64 {
    format!("{value:.10}").parse().unwrap_or(0.)
}
pub(crate) fn nearest(value: f64, step: f64) -> f64 {
    clean(js_round(value / step) * step)
}
pub(crate) fn adjust(value: f64, step: f64) -> f64 {
    let rounded = js_round(value * (1. / step)) / (1. / step);
    // TS adjust rounds once more to the number of decimals in the lot step.
    let mut decimals = 0;
    let mut scaled = step;
    while decimals < 20 && (scaled.abs() < 1. || (scaled - scaled.round()).abs() > 1e-8) {
        scaled *= 10.;
        decimals += 1;
    }
    let factor = 10f64.powi(decimals);
    js_round(rounded * factor) / factor
}
/// `value` rounded down to a multiple of `step`, as every opening order is (TEAL-1400).
pub(crate) fn floor(value: f64, step: f64) -> f64 {
    safe_cex_num::order::floor_to_step(value, step)
}
/// The step of an order's amount. MEXC states it in coins while its orders count contracts.
pub(crate) fn lot_step(store: &Value, market: &Value) -> f64 {
    let step = positive(n(&market["precision"], "amount"), 1e-8);
    if store["venue"] == "mexc" {
        step / positive(n(market, "contractSize"), 1.)
    } else {
        step
    }
}
pub(crate) fn native_position(position: &Value, market: &Value) -> Result<f64, String> {
    safe_cex_position_math::native_position_size(
        &safe_cex_position_math::NativeSizeInputs {
            contracts: position["contracts"].as_f64(),
            notional: position["notional"].as_f64(),
            contracts_native: position["extra"]
                .get("contractsNative")
                .map(|value| value.as_f64().unwrap_or(f64::NAN)),
        },
        &safe_cex_position_math::NativeSizeMarket {
            contract_size: market
                .get("contractSize")
                .map(|value| value.as_f64().unwrap_or(f64::NAN)),
            is_inverse: market["isInverse"].as_bool(),
        },
    )
    .ok_or_else(|| "Position size is unknown".into())
}
/// Whether `amount` is all of a position the order's side closes. An unknown size proves nothing.
fn covers_position(amount: f64, order: &Value, store: &Value, market: &Value) -> bool {
    let closes = if order["side"] == "sell" {
        "long"
    } else {
        "short"
    };
    rows(store, "positions").iter().any(|p| {
        p["symbol"] == order["symbol"]
            && p["side"] == closes
            && native_position(p, market)
                .is_ok_and(|full| full > 0. && amount >= full * (1. - 1e-9))
    })
}
pub(crate) fn price(text: &str, last: f64) -> Result<f64, String> {
    let text = text.strip_prefix('$').unwrap_or(text);
    let unsigned = text.trim_start_matches(['+', '-']);
    let value = number(unsigned.trim_end_matches('%'))
        .ok_or_else(|| format!("Price {text} does not look like a price"))?;
    let value = if text.starts_with('-') { -value } else { value };
    Ok(if text.ends_with('%') {
        last + last * value / 100.
    } else if text.starts_with(['+', '-']) {
        last + value
    } else {
        value
    })
}
impl Placement {
    pub(crate) fn sized(symbol: &str, side: &'static str, size: &str, reduce: bool) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            size: size.into(),
            price: None,
            best: false,
            stop: None,
            reduce,
            exit: false,
            post_only: false,
        }
    }
    pub(crate) fn for_exit(self) -> Self {
        Self { exit: true, ..self }
    }
    /// The order, and the cut `prepare_order_and_cut` names.
    pub(crate) fn prepare(&self, store: &Value) -> Result<(Value, Option<String>), String> {
        let symbol = &self.symbol;
        let market = rows(store, "markets")
            .iter()
            .find(|m| m["symbol"] == *symbol)
            .ok_or_else(|| format!("Market not found for {symbol}"))?;
        let ticker = priced(store, symbol);
        let last = n(ticker, "last");
        let limit_price = if self.best {
            let best = n(ticker, if self.side == "buy" { "bid" } else { "ask" });
            let p = if best != 0. { best } else { last };
            if p == 0. {
                return Err(format!("No bid/ask available for {symbol}"));
            }
            Some(p)
        } else if let Some(text) = &self.price {
            if last == 0. {
                return Err(format!(
                    "Current price is not available for ticker {symbol}, try again."
                ));
            }
            Some(price(text, last)?)
        } else {
            None
        };
        let stop = if let Some(text) = &self.stop {
            if last == 0. {
                return Err(format!("Current price not available for {symbol}"));
            }
            Some(price(text, last)?)
        } else {
            None
        };
        if !self.reduce
            && store["socketHealth"]["privateInitialized"] == true
            && store["socketHealth"]["privateHealthy"] == false
        {
            return Err("Account connection is degraded (private data stream is stale) — refusing to open or increase exposure. Wait for reconnect (run `health`); close / cancel / reduce-only orders stay allowed.".into());
        }
        let lot = lot_step(store, market);
        let amount = self.size(store, market, last, lot)?;
        if amount <= 0. || !amount.is_finite() {
            return Err(format!(
                "Size \"{}\" rounds to 0 {symbol} at this market's precision — order not placed.",
                self.size
            ));
        }
        let mut order = json!({"symbol":symbol,"side":self.side,"type":if limit_price.is_some(){"limit"}else{"market"},"amount":amount,"reduceOnly":self.reduce,"timeInForce":if limit_price.is_some()&&self.post_only{"PostOnly"}else{"GoodTillCancel"}});
        if let Some(price) = limit_price {
            order["price"] = json!(price);
        }
        if let Some(stop) = stop {
            order["stopLoss"] = json!(stop);
        }
        prepare_order_and_cut(order, store)
    }

    pub(crate) fn size(
        &self,
        store: &Value,
        market: &Value,
        last: f64,
        lot: f64,
    ) -> Result<f64, String> {
        let size = self.size.trim();
        let inverse = market["isInverse"] == true;
        let contract = positive(n(market, "contractSize"), 1.);
        // An opening size rounds down, one that reduces to the nearest lot (TEAL-1400).
        let reduces = safe_cex_position_math::can_only_reduce(
            self.reduce,
            self.exit,
            market["isSpot"] == true,
            self.side == "sell",
        );
        let round = if reduces { adjust } else { floor };
        let from_notional = |notional: f64| -> Result<f64, String> {
            if inverse {
                Ok(round(notional / contract, lot))
            } else if last != 0. {
                Ok(round(notional / last / contract, lot))
            } else {
                Err("Price data is not available yet for a symbol".into())
            }
        };
        if let Some(usd) = size
            .strip_prefix('$')
            .or_else(|| size.strip_suffix('$'))
            .and_then(number)
        {
            return from_notional(usd);
        }
        let (scope, pct) = if let Some(p) = size.strip_suffix("%bal") {
            ("balance", p)
        } else if let Some(p) = size.strip_suffix("%pos") {
            ("position", p)
        } else if let Some(p) = size.strip_suffix('%') {
            (if self.reduce { "position" } else { "balance" }, p)
        } else {
            return Err(format!(
                "Invalid size \"{size}\". Use $1000, 1000$, or NN% (or NN%bal / NN%pos)."
            ));
        };
        let pct = number(pct.trim_start_matches('+'))
            .filter(|p| *p > 0.)
            .ok_or_else(|| format!("Invalid percentage: {size}"))?;
        if scope == "position" {
            let side = if self.side == "buy" { "short" } else { "long" };
            let p = rows(store, "positions")
                .iter()
                .find(|p| p["symbol"] == self.symbol && (!self.reduce || p["side"] == side))
                .ok_or_else(|| {
                    format!(
                        "No {}position found for symbol {}",
                        if self.reduce {
                            format!("{side} ")
                        } else {
                            String::new()
                        },
                        self.symbol
                    )
                })?;
            Ok(round(native_position(p, market)? * pct / 100., lot))
        } else {
            let balance = store
                .get("balance")
                .filter(|b| !b.is_null())
                .ok_or("Balance not available yet, try again")?;
            let lev = rows(store, "positions")
                .iter()
                .find(|p| p["symbol"] == self.symbol && n(p, "contracts") != 0.)
                .and_then(|p| p["leverage"].as_f64())
                .unwrap_or(1.);
            from_notional(n(balance, "free") * lev * pct / 100.)
        }
    }
}
/// What is said about an order's size: nothing, that it was cut, or that it is not sent at all.
enum Cut {
    None,
    Reduced(String),
    LeftOut(String),
}
/// Cuts a reduce-only order to what resting orders and the `earlier` ones of its own batch leave, and says so when
/// they were the cause.
fn clamp(
    order: &mut Value,
    store: &Value,
    market: &Value,
    ticker: &Value,
    earlier: &[Value],
) -> Cut {
    if order["reduceOnly"] != true
        || !crate::capabilities::clamp(store["venue"].as_str().unwrap_or(""))
    {
        return Cut::None;
    }
    let price = positive(
        n(order, "price"),
        positive(n(ticker, "mark"), n(ticker, "last")),
    );
    if price == 0. {
        return Cut::None;
    }
    let side = if order["side"] == "buy" {
        "short"
    } else {
        "long"
    };
    let Some(position) = rows(store, "positions")
        .iter()
        .find(|p| p["symbol"] == order["symbol"] && p["side"] == side && n(p, "contracts") > 0.)
    else {
        return Cut::None;
    };
    let contract = positive(n(market, "contractSize"), 1.);
    let conversion = if market["isInverse"] != true && contract < 1. {
        contract
    } else {
        1.
    };
    let requested = n(order, "amount") * conversion;
    let total = n(position, "contracts");
    let lot = positive(n(&market["precision"], "amount"), 1e-8);
    // Half a step absorbs float noise between the position and its rounded native size.
    // Venues that fill a full market close whatever rests (`fullCloseIgnoresResting`, TEAL-1174, TEAL-1520).
    let ignores_resting = order["type"] == "market"
        && requested > total - lot / 2.
        && crate::capabilities::full_close_ignores_resting(
            store["venue"].as_str().unwrap_or(""),
            store["unifiedAccount"] == true,
            position["positionMode"] == "hedged",
        );
    // They are in no order list yet (TEAL-1534). Beside them no order closes the whole position.
    let batch: Vec<f64> = earlier
        .iter()
        .filter(|o| {
            o["reduceOnly"] == true && o["symbol"] == order["symbol"] && o["side"] == order["side"]
        })
        .map(|o| n(o, "amount") * conversion)
        .collect();
    let skips_resting = ignores_resting && batch.is_empty();
    let (mut reserved, mut ahead) = (batch.iter().sum::<f64>(), 0);
    for o in rows(store, "orders").iter().filter(|o| {
        !skips_resting
            && o["symbol"] == order["symbol"]
            && o["side"] == order["side"]
            && o["type"] == "limit"
            && matches!(o["status"].as_str(), Some("open" | "creating"))
            && (position["positionMode"] != "hedged" || o["reduceOnly"] == true)
            && if order["side"] == "buy" {
                n(o, "price") >= price
            } else {
                n(o, "price") <= price
            }
    }) {
        reserved += n(o, "amount");
        ahead += 1;
    }
    // A close that fits what they leave keeps its size (TEAL-1534).
    let reduced = requested.min(total - reserved);
    let rounded = nearest(reduced.max(0.), lot);
    let reserved_text = || {
        let counted = |count: usize, one: &str, many: &str| {
            format!("{count} {}", if count == 1 { one } else { many })
        };
        let mut by = Vec::new();
        if ahead > 0 {
            by.push(counted(ahead, "open close order", "open close orders"));
        }
        if !batch.is_empty() {
            by.push(counted(
                batch.len(),
                "earlier order of this batch",
                "earlier orders of this batch",
            ));
        }
        format!(
            "{} of your {} position is reserved by {}",
            nearest(reserved.min(total), lot),
            order["symbol"].as_str().unwrap_or_default(),
            by.join(" and ")
        )
    };
    // A zero size is never an order. Alone it is kept as placed, for the exchange to decide.
    if rounded <= 0. {
        return if batch.is_empty() {
            Cut::None
        } else {
            Cut::LeftOut(format!(
                "Order of {} not sent: {}",
                nearest(requested, lot),
                reserved_text()
            ))
        };
    }
    let wanted = nearest(requested.min(total), lot);
    let cut = if (ahead > 0 || !batch.is_empty()) && rounded < wanted {
        Cut::Reduced(format!(
            "Reduced from {wanted} to {rounded}: {}",
            reserved_text()
        ))
    } else {
        Cut::None
    };
    order["amount"] = json!(rounded / conversion);
    cut
}
pub(crate) fn tradfi_preflight(store: &Value, market: &Value) -> Result<(), String> {
    if !matches!(
        store["venue"].as_str(),
        Some("bybit" | "bybitdemo" | "bybitinverse" | "bybitspot")
    ) {
        return Ok(());
    }
    if store["instrumentClassificationsReady"] == false {
        return Err("Instrument classification is not loaded yet — order not placed".into());
    }
    let label = market["info"]["symbolType"]
        .as_str()
        .or_else(|| market["instrumentClassification"]["symbolType"].as_str())
        .unwrap_or("")
        .trim();
    let asset = match label {
        "stock" => "tokenized equity",
        "ETF" => "tokenized ETF",
        "commodity" => "tokenized commodity",
        "forex" => "tokenized FX pair",
        _ => return Ok(()),
    };
    let underlying = market["info"]["underlyingTicker"]
        .as_str()
        .or_else(|| market["instrumentClassification"]["underlyingTicker"].as_str())
        .filter(|s| !s.is_empty())
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    Err(format!(
        "{} on {} is a {asset}{underlying}. Opening a position may require an agreement you have not signed with the venue — place the order through the venue's own UI first to accept it.",
        market["symbol"].as_str().unwrap_or(""),
        store["venue"].as_str().unwrap_or("")
    ))
}

pub(crate) fn prepare_order(order: Value, store: &Value) -> Result<Value, String> {
    prepare_order_and_cut(order, store).map(|(order, _)| order)
}
/// The order, and what to tell the trader when resting orders made it smaller.
pub(crate) fn prepare_order_and_cut(
    order: Value,
    store: &Value,
) -> Result<(Value, Option<String>), String> {
    let (order, cut) = prepare_beside(order, store, &[])?;
    Ok(match cut {
        Cut::None => (order, None),
        Cut::Reduced(text) | Cut::LeftOut(text) => (order, Some(text)),
    })
}
/// The orders one command sends at once: each reduce-only one counts as reserved for the next.
#[derive(Default)]
pub(crate) struct Batch {
    pub(crate) orders: Vec<Value>,
    /// What to tell the trader about the orders sent smaller.
    pub(crate) cuts: Vec<String>,
    /// And about each one not sent, because the ones before it left nothing.
    pub(crate) left_out: Vec<String>,
}
impl Batch {
    pub(crate) fn add(&mut self, order: Value, store: &Value) -> Result<(), String> {
        let (order, cut) = prepare_beside(order, store, &self.orders)?;
        match cut {
            Cut::None => self.orders.push(order),
            Cut::Reduced(text) => {
                self.orders.push(order);
                self.cuts.push(text);
            }
            Cut::LeftOut(text) => self.left_out.push(text),
        }
        Ok(())
    }
}
fn prepare_beside(
    mut order: Value,
    store: &Value,
    earlier: &[Value],
) -> Result<(Value, Cut), String> {
    let symbol = order["symbol"].as_str().unwrap_or("").to_string();
    let market = rows(store, "markets")
        .iter()
        .find(|m| m["symbol"] == symbol)
        .ok_or_else(|| format!("Market not found for {symbol}"))?;
    let ticker = priced(store, &symbol);
    tradfi_preflight(store, market)?;
    let lot = lot_step(store, market);
    let tick = positive(n(&market["precision"], "price"), 0.01);
    let amount = n(&order, "amount");
    let infinity = amount == 0.
        && matches!(
            order["type"].as_str(),
            Some("stop_market" | "take_profit_market" | "trailing_stop_market")
        );
    if infinity && !crate::capabilities::infinity(store["venue"].as_str().unwrap_or("")) {
        return Err(format!(
            "'{}' does not support Full (Infinity) TP/SL orders",
            store["venue"].as_str().unwrap_or("this venue")
        ));
    }
    let spot = market["isSpot"] == true;
    let reduce_market = order["reduceOnly"] == true && order["type"] == "market" && !spot;
    let down =
        spot && matches!(
            store["venue"].as_str(),
            Some("hyperliquid" | "hyperliquidspot")
        ) && !reduce_market;
    let reduces = safe_cex_position_math::can_only_reduce(
        order["reduceOnly"] == true || order["close"] == true,
        matches!(
            order["type"].as_str(),
            Some("stop_market" | "take_profit_market" | "trailing_stop_market")
        ),
        spot,
        order["side"] == "sell",
    );
    let mut rounded = safe_cex_num::order::sendable_size(amount, lot, reduces, down);
    if rounded <= 0. && reduce_market {
        // Raw only to close a whole leftover, and only a current list proves it is whole (TEAL-1044).
        if amount > 0. && store["loaded"]["positionsStale"] == true {
            return Err(format!(
                "Your {symbol} position is out of date, so this close under one lot wasn’t sent. Try again in a moment."
            ));
        }
        if covers_position(amount, &order, store, market) {
            rounded = amount;
        }
    }
    if !infinity && (!rounded.is_finite() || rounded <= 0.) {
        return Err(format!(
            "order size {amount} rounds to {rounded} for '{symbol}' — below the venue lot step"
        ));
    }
    order["amount"] = json!(rounded);
    for field in ["price", "stopLoss", "takeProfit", "triggerPrice"] {
        if let Some(value) = order[field].as_f64() {
            let rounded = nearest(value, tick);
            if !rounded.is_finite() || rounded <= 0. {
                return Err(format!("invalid {field} for '{symbol}': {value}"));
            }
            if field == "price"
                && market["limits"]["price"]["min"]
                    .as_f64()
                    .is_some_and(|min| rounded < min)
            {
                return Err(format!(
                    "price {rounded} is below the minimum {} for '{symbol}'",
                    market["limits"]["price"]["min"]
                ));
            }
            order[field] = json!(rounded);
        }
    }
    let cut = clamp(&mut order, store, market, ticker, earlier);
    Ok((order, cut))
}

#[cfg(test)]
mod tests {
    use super::{Batch, prepare_order};
    use serde_json::{Value, json};
    use std::slice::from_ref;

    fn row(symbol: &str, side: &str, contracts: f64) -> Value {
        json!({"symbol":symbol,"side":side,"contracts":contracts})
    }
    fn close(
        venue: &str,
        side: &str,
        amount: f64,
        rows: &[Value],
        stale: bool,
    ) -> Result<Value, String> {
        let store = json!({"venue":venue,"positions":rows,"loaded":{"positionsStale":stale},"orders":[],
            "markets":[{"symbol":"BTCUSDT","precision":{"amount":0.001,"price":0.5}}],
            "tickers":[{"symbol":"BTCUSDT","last":50000}]});
        let order = json!({"symbol":"BTCUSDT","side":side,"type":"market","amount":amount,"reduceOnly":true});
        prepare_order(order, &store).map(|order| order["amount"].clone())
    }

    #[test]
    fn a_batch_counts_only_closes_of_the_same_coin_and_side() {
        let mut store = json!({"venue":"hyperliquid","orders":[],"loaded":{},
            "positions":[row("BTCUSDT", "long", 0.01), row("BTCUSDT", "short", 0.01), row("ETHUSDT", "long", 0.01)],
            "tickers":[{"symbol":"BTCUSDT","last":50000},{"symbol":"ETHUSDT","last":3000}]});
        store["markets"] = ["BTCUSDT", "ETHUSDT"]
            .map(|symbol| json!({"symbol":symbol,"precision":{"amount":0.001,"price":0.5}}))
            .into();
        let order = |symbol: &str, side: &str| json!({"symbol":symbol,"side":side,"type":"market","amount":0.01,"reduceOnly":true});
        let mut batch = Batch::default();
        for (symbol, side) in [("BTCUSDT", "sell"), ("BTCUSDT", "buy"), ("ETHUSDT", "sell")] {
            batch.add(order(symbol, side), &store).unwrap();
        }
        assert!(batch.orders.iter().all(|order| order["amount"] == 0.01));
        assert!(batch.cuts.is_empty() && batch.left_out.is_empty());
        batch.add(order("BTCUSDT", "buy"), &store).unwrap();
        assert_eq!((batch.orders.len(), batch.left_out.len()), (3, 1));
    }

    #[test]
    fn a_close_under_one_lot_needs_the_whole_position_on_a_current_list() {
        let small = "order size 0.0004 rounds to 0 for 'BTCUSDT' — below the venue lot step";
        let old = "Your BTCUSDT position is out of date, so this close under one lot wasn’t sent. Try again in a moment.";
        let long = row("BTCUSDT", "long", 0.0004);
        let short = row("BTCUSDT", "short", 0.0004);
        let mut unknown = long.clone();
        unknown["extra"] = json!({"contractsNative":0.0002});
        // Bitget's sizes pass the reduce-only clamp, which rounds again.
        for venue in ["binance", "bitget"] {
            let sent = |side, rows: &[Value], stale| close(venue, side, 0.0004, rows, stale);
            assert_eq!(sent("sell", from_ref(&long), false).unwrap(), 0.0004);
            assert_eq!(sent("buy", from_ref(&short), false).unwrap(), 0.0004);
            assert_eq!(
                sent("sell", &[short.clone(), long.clone()], false).unwrap(),
                0.0004
            );
            for rows in [
                vec![],
                vec![row("BTCUSDT", "long", 0.0008)],
                vec![row("BTCUSDT", "long", 2.)],
                vec![row("ETHUSDT", "long", 0.0004)],
                vec![short.clone()],
                vec![unknown.clone()],
            ] {
                assert_eq!(sent("sell", &rows, false).unwrap_err(), small, "{rows:?}");
                assert_eq!(sent("sell", &rows, true).unwrap_err(), old, "{rows:?}");
            }
            assert_eq!(sent("sell", from_ref(&long), true).unwrap_err(), old);
            // One lot or more never depends on the list.
            assert_eq!(close(venue, "sell", 0.002, &[], true).unwrap(), 0.002);
            let nothing = close(venue, "sell", 0., from_ref(&long), true).unwrap_err();
            assert!(nothing.contains("below the venue lot step"), "{nothing}");
        }
    }
}

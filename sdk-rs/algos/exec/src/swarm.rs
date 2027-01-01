//! Concurrent one-shot market slices; account credits are checked before release.
#[cfg(not(target_arch = "wasm32"))]
use crate::message_of;
use crate::outcome::Settled;
use crate::placement::{Placement, n, prepare_order_and_cut};
use crate::{Host, priced, resolve, rows};
use safe_cex_engine::error::UNCONFIRMED_ORDER;
use serde_json::{Value, json};
pub(crate) fn prepare(
    symbol: &str,
    args: &[String],
    store: &Value,
    host: &mut impl Host,
) -> Result<(Vec<Value>, Vec<String>, String, String), String> {
    let side = args
        .get(1)
        .filter(|s| matches!(s.as_str(), "buy" | "sell"))
        .ok_or("swarm: first argument must be 'buy' or 'sell'")?;
    let side = if side == "buy" { "buy" } else { "sell" };
    let mut index = 2;
    let mut target = symbol.to_string();
    if let Some(token) = args.get(index)
        && let Some(s) = resolve(store, token)
    {
        target = s;
        index += 1;
    }
    let size = args.get(index).ok_or("swarm: missing size")?;
    index += 1;
    if args.get(index).map(String::as_str) != Some("into") {
        return Err("swarm: expected 'into <count>' after size".into());
    }
    let count = args
        .get(index + 1)
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0 && *n <= crate::MAX_PARALLEL)
        .ok_or("swarm: native slice count must be from 1 to 32")?;
    index += 2;
    let mut reduce = false;
    let mut irregular = false;
    for token in args.iter().skip(index) {
        match token.as_str() {
            "reduce" => reduce = true,
            "irregular" => irregular = true,
            _ => {
                target = resolve(store, token)
                    .ok_or_else(|| format!("swarm: unexpected token \"{token}\""))?;
            }
        }
    }
    if !reduce
        && store["socketHealth"]["privateInitialized"] == true
        && store["socketHealth"]["privateHealthy"] == false
    {
        return Err("Account connection is degraded (private data stream is stale) — refusing to open or increase exposure. Wait for reconnect (run `health`); close / cancel / reduce-only orders stay allowed.".into());
    }
    let market = rows(store, "markets")
        .iter()
        .find(|m| m["symbol"] == target)
        .ok_or_else(|| format!("Market not found for {target}"))?;
    #[cfg(feature = "options")]
    if market["isOption"] == true {
        return Err(safe_cex_algos::option_refusal("Swarm", &target));
    }
    let last = n(priced(store, &target), "last");
    let lot = crate::placement::lot_step(store, market);
    let sized = if reduce && size.ends_with('%') {
        format!("{size}pos")
    } else {
        size.clone()
    };
    let total = Placement::sized(&target, side, &sized, false).size(store, market, last, lot)?;
    if total <= 0. || !total.is_finite() {
        return Err("swarm: total size resolved to zero contracts".into());
    }
    let mut weights = Vec::with_capacity(count);
    for _ in 0..count {
        weights.push(if irregular {
            let r = host.random()?;
            if !(0.0..1.0).contains(&r) {
                return Err("Invalid random distribution".into());
            }
            0.5 + r
        } else {
            1.
        });
    }
    let sum = weights.iter().sum::<f64>();
    // Whole lots that never add up to more than the total (TEAL-1400), as `SwarmCommand.distribute`:
    // the lots left over go one each to the first slices.
    let lots = (crate::placement::floor(total, lot) / lot).round();
    let shares: Vec<f64> = weights.iter().map(|w| (w / sum * lots).floor()).collect();
    let left = lots - shares.iter().sum::<f64>();
    let slices: Vec<_> = shares
        .iter()
        .enumerate()
        .map(|(index, share)| {
            let extra = f64::from(u8::from((index as f64) < left));
            crate::placement::adjust((share + extra) * lot, lot)
        })
        .collect();
    if slices.iter().any(|n| *n <= 0.) {
        return Err(format!(
            "swarm: total size too small to split into {count} (precision {lot})"
        ));
    }
    let mut orders = Vec::with_capacity(slices.len());
    let mut cuts = Vec::new();
    for amount in slices {
        let (order, cut) = prepare_order_and_cut(
            json!({"symbol":target,"side":side,"type":"market","amount":amount,"reduceOnly":reduce,"timeInForce":"GoodTillCancel"}),
            store,
        )?;
        orders.push(order);
        cuts.extend(cut);
    }
    Ok((orders, cuts, target, side.into()))
}

#[inline(never)]
fn order_ids(ids: &[Value]) -> String {
    let ids: Vec<_> = ids.iter().filter_map(Value::as_str).collect();
    if ids.is_empty() {
        return String::new();
    }
    format!(" (order IDs {})", ids.join(", "))
}

impl Settled {
    pub fn summary(&self, symbol: &str, side: &str) -> String {
        let Self {
            placed,
            refused,
            unconfirmed,
            ..
        } = self;
        if *unconfirmed == 0 {
            return match (placed, refused) {
                (_, 0) => format!("Swarm placed: {placed} {symbol} {side} order(s)"),
                (0, _) => "Swarm: all orders failed to place".into(),
                _ => format!("Swarm partial: {placed} placed, {refused} failed"),
            };
        }
        let head = if *placed > 0 {
            format!("Swarm partial: {placed} placed{}, ", order_ids(&self.ids))
        } else {
            "Swarm: ".into()
        };
        let refused = if *refused > 0 {
            format!("{refused} failed, ")
        } else {
            String::new()
        };
        let named = order_ids(&self.named);
        format!(
            "{head}{refused}{unconfirmed} {symbol} {side} order(s) not confirmed{named}. {UNCONFIRMED_ORDER}"
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn expired_message(&self) -> String {
        let reason = self.error.as_ref().map(message_of).unwrap_or_default();
        if self.nothing_sent() {
            return format!("The swarm orders were not sent. {reason}");
        }
        let mut message = format!("The exchange confirmed {} swarm order(s).", self.placed);
        if self.refused > 0 {
            message.push_str(&format!(" {} order(s) failed.", self.refused));
        }
        if self.unconfirmed > 0 {
            message.push_str(&format!(
                " {} order(s) were not confirmed. {UNCONFIRMED_ORDER}",
                self.unconfirmed
            ));
        } else if self.refused > 0 {
            message.push(' ');
            message.push_str(reason);
        }
        message
    }
}

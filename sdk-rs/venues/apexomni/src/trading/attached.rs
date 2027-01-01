//! ApeX keeps the stop loss and take profit of a waiting order on that order, so cancelling one of them cancels them
//! all. A cancel that names only such a leg is not sent; the trader's own "cancel anyway" is. README "Cancelling only
//! the stop of a waiting order".
use super::*;
use safe_cex_engine::error::CANCEL_LINKED;

fn leg_name(id: &str) -> &'static str {
    if id.ends_with("__take_profit") {
        "take profit"
    } else {
        "stop loss"
    }
}
fn open(order: &&Order) -> bool {
    !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
}
fn entry_text(order: &Order) -> String {
    let side = match order.side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    };
    let price = num::format(order.price);
    format!("{} {side} order at {price}", order.symbol)
}
/// Whether the trader gave up the stop of `entry` too: they named it or the whole order, not just the take profit.
pub(super) fn gives_up_stop(entry: &str, named: &[String]) -> bool {
    (named.iter()).any(|id| id == entry || id.strip_suffix("__stop_loss") == Some(entry))
}
/// What of the order has filled, as a sentence of its own; empty when nothing has.
fn filled_text(store: &safe_cex_engine::Store, order: &Order, tail: &str) -> String {
    if order.filled <= 0.0 {
        return String::new();
    }
    let base = store
        .market(&order.symbol)
        .map_or("", |market| &market.base);
    let filled = num::format(order.filled);
    format!(". {} {tail}", format!("{filled} {base}").trim_end())
}
/// The legs named without the order they are part of, one for each order.
fn lone_legs(ids: &[String]) -> impl Iterator<Item = (&str, &str)> {
    let mut seen = HashSet::new();
    ids.iter().filter_map(move |id| {
        let entry = parent_id(id);
        (entry != id && !ids.iter().any(|other| other == entry) && seen.insert(entry))
            .then_some((id.as_str(), entry))
    })
}

/// Why a cancel that names a leg but not its order is not sent, with everything that would go.
pub(super) fn order_kept(store: &safe_cex_engine::Store, ids: &[String]) -> Option<String> {
    let (leg, entry) = lone_legs(ids).next()?;
    let name = leg_name(leg);
    let what = if ids.len() > 1 {
        "Nothing was cancelled".to_owned()
    } else {
        format!("This {name} was not cancelled")
    };
    let Some(order) = store.order(entry).filter(open) else {
        return Some(format!(
            "{what}. ApeX keeps the {name} in one order with its entry, {CANCEL_LINKED} both. To cancel both, cancel the entry"
        ));
    };
    let other = ["__stop_loss", "__take_profit"]
        .map(|end| format!("{entry}{end}"))
        .into_iter()
        .filter(|id| !ids.contains(id))
        .find_map(|id| store.order(&id).filter(open));
    let legs = ids.iter().filter(|id| parent_id(id) == entry).count();
    let all = if legs > 1 { "all of them" } else { "both" };
    let (beside, all) = other.map_or((String::new(), all), |other| {
        let price = num::format(other.price);
        (
            format!(" and its {} at {price}", leg_name(&other.id)),
            "all of them",
        )
    });
    let has_stop = store
        .order(&format!("{entry}__stop_loss"))
        .is_some_and(|stop| open(&stop));
    let filled = match (gives_up_stop(entry, ids), has_stop) {
        (true, _) => "of it has filled and would get no new stop",
        (false, true) => "of it has filled and would get a stop of its own first",
        (false, false) => "of it has filled",
    };
    let filled = filled_text(store, order, filled);
    // The trader's "cancel anyway" ends every order here, so none goes unnamed.
    let more: Vec<_> = (lone_legs(ids).skip(1))
        .map(|(_, entry)| match store.order(entry).filter(open) {
            Some(order) => format!("your {}", entry_text(order)),
            None => "another entry".to_owned(),
        })
        .collect();
    let more = match more.is_empty() {
        true => String::new(),
        false => format!(". The same goes for {}", more.join(" and ")),
    };
    Some(format!(
        "{what}. ApeX keeps the {name} in one order with your {}{beside}, {CANCEL_LINKED} {all}{filled}{more}. To cancel {all}, cancel the entry",
        entry_text(order)
    ))
}

/// What the trader is told once ApeX takes the cancel of an order of which only a leg was named, by order.
pub(super) fn ended_texts(store: &safe_cex_engine::Store, ids: &[String]) -> Vec<(String, String)> {
    lone_legs(ids)
        .filter_map(|(leg, entry)| {
            let order = store.order(entry).filter(open)?;
            let tail = match gives_up_stop(entry, ids) {
                true => "of it had filled and got no new stop",
                false => "of it had filled",
            };
            let filled = filled_text(store, order, tail);
            let text = format!(
                "ApeX also cancelled your {}: the {} you cancelled was part of it{filled}",
                entry_text(order),
                leg_name(leg)
            );
            Some((entry.to_owned(), text))
        })
        .collect()
}

impl ApexOmni {
    /// ApeX took the cancel of these orders: the trader hears of each of which they named only a leg.
    pub(super) fn tell_also_ended(&mut self, cx: &mut Cx<'_, Pending>, ids: &[String]) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        for (_, text) in (job.also_ends).extract_if(.., |(entry, _)| ids.contains(entry)) {
            // The code every host shows as a warning when more ended than was asked.
            cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
        }
    }
}

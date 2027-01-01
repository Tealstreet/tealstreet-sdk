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
    let (beside, all) = other.map_or((String::new(), "both"), |other| {
        let price = num::format(other.price);
        (
            format!(" and its {} at {price}", leg_name(&other.id)),
            "all of them",
        )
    });
    let filled = filled_text(store, order, "of it has filled and would get no new stop");
    Some(format!(
        "{what}. ApeX keeps the {name} in one order with your {}{beside}, {CANCEL_LINKED} {all}{filled}. To cancel {all}, cancel the entry",
        entry_text(order)
    ))
}

/// What the trader is told once ApeX takes the cancel of an order of which only a leg was named, by order.
pub(super) fn ended_texts(store: &safe_cex_engine::Store, ids: &[String]) -> Vec<(String, String)> {
    lone_legs(ids)
        .filter_map(|(leg, entry)| {
            let order = store.order(entry).filter(open)?;
            let filled = filled_text(store, order, "of it had filled and got no new stop");
            let text = format!(
                "ApeX also cancelled your {}: the {} you cancelled was part of it{filled}",
                entry_text(order),
                leg_name(leg)
            );
            Some((entry.to_owned(), text))
        })
        .collect()
}

//! `parity/book.ts` in Rust: a book built from its data and id-keyed hook tables, with the same miss
//! rules, and a book written out the same way, each present hook evaluated over its own rows.

use super::wire::{Res, Wire, obj};
use crate::currency::RiskCurrencyContext;
use crate::settings::AccountPolicy;
use crate::types::{
    Book, EntryStopReplacement, Fill, Order, PerSide, Position, PositionSide, ReservationRef,
    WorkingEntry,
};
use std::collections::BTreeMap;
use std::rc::Rc;

type Table<T> = Rc<BTreeMap<String, T>>;

fn table<T: serde::de::DeserializeOwned>(hooks: &Wire, key: &str) -> Res<Option<Table<T>>> {
    hooks
        .members(key)?
        .map(|rows| {
            Ok(Rc::new(
                rows.iter()
                    .map(|(id, value)| Ok((id.clone(), value.read()?)))
                    .collect::<Res<_>>()?,
            ))
        })
        .transpose()
}

/// The book a spec describes (`parity/book.ts` `bookOf`).
pub fn build(spec: &Wire) -> Res<Book> {
    let hooks = spec.get("hooks");
    let native: BTreeMap<String, f64> = match hooks.opt("nativeRemaining") {
        Some(rows) if !rows.is_null() => rows.read()?,
        _ => BTreeMap::new(),
    };
    let orders: Vec<Rc<Order>> = spec
        .get("orders")
        .read::<Vec<Order>>()?
        .into_iter()
        .map(Rc::new)
        .collect();
    let extra_entries: Option<Vec<Rc<WorkingEntry>>> = spec
        .maybe::<Vec<WorkingEntry>>("extraEntries")?
        .map(|entries| entries.into_iter().map(Rc::new).collect());

    // a `null` bracket stop is an answer, not a miss
    let bracket_stop_of = hooks
        .members("bracketStopOf")?
        .map(|rows| {
            let rows: Table<Option<f64>> = Rc::new(
                rows.iter()
                    .map(|(id, value)| Ok((id.clone(), value.maybe_number()?)))
                    .collect::<Res<_>>()?,
            );
            Ok::<_, String>(
                Rc::new(move |order: &Rc<Order>| rows.get(&order.id).copied())
                    as Rc<dyn Fn(&Rc<Order>) -> Option<Option<f64>>>,
            )
        })
        .transpose()?;
    let known_stops_of = table::<Vec<f64>>(hooks, "knownStopsOf")?.map(|rows| {
        Rc::new(move |order: &Rc<Order>| rows.get(&order.id).cloned())
            as Rc<dyn Fn(&Rc<Order>) -> _>
    });
    let bracket_unread_of = table::<bool>(hooks, "bracketUnreadOf")?.map(|rows| {
        Rc::new(move |order: &Rc<Order>| rows.get(&order.id).copied().unwrap_or(false))
            as Rc<dyn Fn(&Rc<Order>) -> _>
    });
    let leg_of = table::<PositionSide>(hooks, "legOf")?.map(|rows| {
        Rc::new(move |order: &Rc<Order>| rows.get(&order.id).copied())
            as Rc<dyn Fn(&Rc<Order>) -> _>
    });
    let worst_fill_of = table::<Fill>(hooks, "worstFillOf")?.map(|rows| {
        Rc::new(move |order: &Rc<Order>| rows.get(&order.id).cloned())
            as Rc<dyn Fn(&Rc<Order>) -> _>
    });
    let entry_stop_replacement_of = table::<EntryStopReplacement>(hooks, "entryStopReplacementOf")?
        .map(|rows| {
            Rc::new(move |order: &Rc<Order>| rows.get(&order.id).cloned())
                as Rc<dyn Fn(&Rc<Order>) -> _>
        });
    let reservation_of = hooks
        .opt("reservationOf")
        .filter(|rows| !rows.is_null())
        .map(|rows| {
            // looked up by the entry itself, as hosts do; a later row for the same entry replaces it, as `Map.set` does
            let mut by_entry: Vec<(Rc<WorkingEntry>, ReservationRef)> = Vec::new();
            for row in rows.arr()? {
                let index = row.get("index").num()? as usize;
                let Some(entry) = extra_entries
                    .as_ref()
                    .and_then(|entries| entries.get(index))
                else {
                    continue;
                };
                let reservation = ReservationRef {
                    send_id: row.get("sendId").str()?.to_string(),
                    order_id: row.maybe("orderId")?,
                };
                match by_entry
                    .iter_mut()
                    .find(|(known, _)| Rc::ptr_eq(known, entry))
                {
                    Some(slot) => slot.1 = reservation,
                    None => by_entry.push((entry.clone(), reservation)),
                }
            }
            Ok::<_, String>(Rc::new(move |entry: &Rc<WorkingEntry>| {
                by_entry
                    .iter()
                    .find(|(known, _)| Rc::ptr_eq(known, entry))
                    .map(|(_, reservation)| reservation.clone())
            })
                as Rc<dyn Fn(&Rc<WorkingEntry>) -> Option<ReservationRef>>)
        })
        .transpose()?;

    Ok(Book {
        ctx: spec.get("ctx").read::<RiskCurrencyContext>()?,
        policy: spec.get("policy").read::<AccountPolicy>()?,
        adjusted_balance: spec.get("adjustedBalance").num()?,
        positions: spec.get("positions").read::<Vec<Position>>()?,
        positions_loaded: spec.get("positionsLoaded").is_true(),
        orders,
        native_remaining: Rc::new(move |order: &Rc<Order>| {
            native.get(&order.id).copied().unwrap_or(order.remaining)
        }),
        reference_price: spec.maybe("referencePrice")?,
        lot_step: spec.maybe("lotStep")?,
        planned_stops: spec.maybe::<PerSide>("plannedStops")?,
        farthest_brackets: spec
            .maybe::<PerSide>("farthestBrackets")?
            .unwrap_or_default(),
        reduce_only_market: spec.get("reduceOnlyMarket").is_true(),
        attached_stop_on_resting: spec.get("attachedStopOnResting").is_true(),
        entry_stop_refused: spec.maybe("entryStopRefused")?,
        partial_stop_minimum: spec.maybe("partialStopMinimum")?,
        entry_stop_replacement_of,
        bracket_stop_of,
        known_stops_of,
        bracket_unread_of,
        leg_of,
        worst_fill_of,
        extra_entries,
        reservation_of,
        frozen_max_loss: spec.maybe::<PerSide>("frozenMaxLoss")?,
        auto_stop_max_adverse_move_bps: spec.maybe::<PerSide>("autoStopMaxAdverseMoveBps")?,
        auto_stop_loss: spec.get("autoStopLoss").is_true(),
    })
}

/// `bookOut`: `{ value }` per row, with `value` left out where the hook answered undefined.
fn over<T, F: Fn(&Rc<Order>) -> Option<T>>(
    orders: &[Rc<Order>],
    hook: F,
    out: impl Fn(T) -> Wire,
) -> Wire {
    Wire::Arr(
        orders
            .iter()
            .map(|order| match hook(order) {
                Some(value) => obj([("value", out(value))]),
                None => obj([]),
            })
            .collect(),
    )
}

/// `parity/book.ts` `bookOut`: the book's data, and each present hook over its own rows.
pub fn out(book: &Book) -> Wire {
    let orders = &book.orders;
    let mut hooks = BTreeMap::new();
    hooks.insert(
        "nativeRemaining".to_string(),
        Wire::Arr(
            orders
                .iter()
                .map(|order| Wire::Num((book.native_remaining)(order)))
                .collect(),
        ),
    );
    let mut add = |key: &str, value: Option<Wire>| {
        if let Some(value) = value {
            hooks.insert(key.to_string(), value);
        }
    };
    add(
        "bracketStopOf",
        book.bracket_stop_of.as_ref().map(|hook| {
            over(
                orders,
                |o| hook(o),
                |stop| stop.map_or(Wire::Null, Wire::Num),
            )
        }),
    );
    add(
        "knownStopsOf",
        book.known_stops_of
            .as_ref()
            .map(|hook| over(orders, |o| hook(o), |stops| Wire::of(&stops))),
    );
    add(
        "bracketUnreadOf",
        book.bracket_unread_of
            .as_ref()
            .map(|hook| over(orders, |o| Some(hook(o)), Wire::Bool)),
    );
    add(
        "legOf",
        book.leg_of
            .as_ref()
            .map(|hook| over(orders, |o| hook(o), |side| Wire::of(&side))),
    );
    add(
        "worstFillOf",
        book.worst_fill_of
            .as_ref()
            .map(|hook| over(orders, |o| hook(o), |fill| Wire::of(&fill))),
    );
    add(
        "entryStopReplacementOf",
        book.entry_stop_replacement_of
            .as_ref()
            .map(|hook| over(orders, |o| hook(o), |r| Wire::of(&r))),
    );
    add(
        "reservationOf",
        book.reservation_of.as_ref().map(|hook| {
            Wire::Arr(
                book.extra_entries
                    .iter()
                    .flatten()
                    .map(|entry| match hook(entry) {
                        Some(reservation) => obj([("value", Wire::of(&reservation))]),
                        None => obj([]),
                    })
                    .collect(),
            )
        }),
    );

    let mut data = BTreeMap::new();
    let mut put = |key: &str, value: Option<Wire>| {
        if let Some(value) = value {
            data.insert(key.to_string(), value);
        }
    };
    put("ctx", Some(Wire::of(&book.ctx)));
    put("policy", Some(Wire::of(&book.policy)));
    put("adjustedBalance", Some(Wire::Num(book.adjusted_balance)));
    put("positions", Some(Wire::of(&book.positions)));
    put("positionsLoaded", Some(Wire::Bool(book.positions_loaded)));
    put(
        "orders",
        Some(Wire::Arr(
            orders.iter().map(|order| Wire::of(&**order)).collect(),
        )),
    );
    put("referencePrice", book.reference_price.map(Wire::Num));
    put("lotStep", book.lot_step.map(Wire::Num));
    put("plannedStops", book.planned_stops.as_ref().map(Wire::of));
    put("farthestBrackets", Some(Wire::of(&book.farthest_brackets)));
    put(
        "reduceOnlyMarket",
        Some(Wire::Bool(book.reduce_only_market)),
    );
    put(
        "attachedStopOnResting",
        Some(Wire::Bool(book.attached_stop_on_resting)),
    );
    put(
        "entryStopRefused",
        book.entry_stop_refused.as_ref().map(Wire::of),
    );
    put(
        "partialStopMinimum",
        book.partial_stop_minimum.as_ref().map(Wire::of),
    );
    put(
        "extraEntries",
        book.extra_entries
            .as_ref()
            .map(|entries| Wire::Arr(entries.iter().map(|entry| Wire::of(&**entry)).collect())),
    );
    put("frozenMaxLoss", book.frozen_max_loss.as_ref().map(Wire::of));
    put(
        "autoStopMaxAdverseMoveBps",
        book.auto_stop_max_adverse_move_bps.as_ref().map(Wire::of),
    );
    put(
        "autoStopLoss",
        book.auto_stop_loss.then_some(Wire::Bool(true)),
    );
    data.insert("hooks".to_string(), Wire::Obj(hooks));
    Wire::Obj(data)
}

//! A stop or take-profit edit that cannot stand is refused before anything is
//! canceled. Most venues amend these by cancel-then-place, so a replacement the
//! venue refuses would leave the position without its protection.
use crate::model::{OrderSide, OrderStatus, OrderType, PlaceOrderOpts, StopTriggerType};
use crate::store::Store;

/// A ticker older than this does not count as the price the venue will check.
pub const FRESH_TICKER_MS: f64 = 5_000.0;
/// A stop this many times above or below the symbol's own price protects nothing. Far but real
/// stops (30-90% away on an alt) stay allowed, and so does any take profit still waiting for its
/// price: for a short it may lie 90% below (TEAL-1509).
const IMPLAUSIBLE_RATIO: f64 = 10.0;

/// A leg named after the order it belongs to (`{id}__tp`, `{id}_sl`, as in
/// `order_locks`), or one naming the order it is part of.
pub(crate) fn attached(store: &Store, order: &crate::model::Order) -> bool {
    const LEG_SUFFIXES: [&str; 8] = [
        "__stop_loss",
        "__take_profit",
        "__trailing_stop_loss",
        "__tp",
        "__sl",
        "_tsl",
        "_sl",
        "_tp",
    ];
    order.attached_to().is_some()
        || LEG_SUFFIXES.iter().any(|suffix| {
            order
                .id
                .strip_suffix(suffix)
                .is_some_and(|parent| store.order(parent).is_some())
        })
}

/// The refusal as the caller sees it: invalid input, and nothing was sent.
pub fn refused(reason: Option<String>) -> crate::error::VenueError {
    crate::error::VenueError {
        kind: Some(crate::error::ErrorKind::InvalidInput),
        outcome: Some(crate::error::Outcome::NotSent),
        cause_code: Some(crate::error::ErrorCause::ProtectiveAmendRefused),
        ..crate::error::VenueError::new(reason.unwrap_or_default())
    }
}

/// The symbol's `reference` price, if observed recently enough to stand for the venue's.
pub fn fresh_reference(
    store: &Store,
    symbol: &str,
    reference: StopTriggerType,
    now: f64,
) -> Option<f64> {
    let ticker = store.ticker(symbol)?;
    let price = match reference {
        StopTriggerType::MarkPrice => ticker.mark,
        StopTriggerType::LastPrice => ticker.last,
        StopTriggerType::IndexPrice => ticker.index,
    };
    let seen = store.reference_seen_at(symbol, reference)?;
    (price.is_finite() && price > 0.0 && now - seen <= FRESH_TICKER_MS).then_some(price)
}

/// A sell closes a long: its stop fires at or below the price, its take profit at or above.
fn fires(side: OrderSide, kind: OrderType, trigger: f64, reference: f64) -> bool {
    match (side, kind) {
        (OrderSide::Sell, OrderType::StopLoss) | (OrderSide::Buy, OrderType::TakeProfit) => {
            trigger >= reference
        }
        _ => trigger <= reference,
    }
}

/// Why an entry must not be sent with its attached stop-loss or take-profit: the leg would
/// fire at once (TEAL-1173). For a venue that places the legs after the entry, where a
/// refused leg leaves the position without it. `stop` and `profit` are the venue's default
/// trigger sources. A leg must hold at the price now, where the venue judges it, and at a
/// resting limit entry's own price. `reference` gives a source's price only while it is the
/// venue's own and current ([`fresh_reference`]); without it only a limit entry's stop is judged.
/// `order` carries the prices as they will be sent, rounded.
pub fn attached_leg_refusal(
    order: &PlaceOrderOpts,
    (stop, profit): (StopTriggerType, StopTriggerType),
    reference: impl Fn(StopTriggerType) -> Option<f64>,
) -> Option<String> {
    let limit = order
        .price
        .filter(|price| order.kind == OrderType::Limit && *price > 0.0);
    [
        (
            "stop loss",
            OrderType::StopLoss,
            order.stop_loss,
            order.sl_trigger_type.unwrap_or(stop),
        ),
        (
            "take profit",
            OrderType::TakeProfit,
            order.take_profit,
            order.tp_trigger_type.unwrap_or(profit),
        ),
    ]
    .into_iter()
    .find_map(|(name, kind, trigger, source)| {
        let trigger = trigger.filter(|trigger| *trigger != 0.0)?;
        let market = reference(source);
        let resting = limit.filter(|limit| {
            // The limit bounds the fill, so a stop past it is wrong wherever the entry fills. A
            // target is judged there only when a price shows the entry rests.
            market.map_or(kind == OrderType::StopLoss, |market| match order.side {
                OrderSide::Buy => *limit <= market,
                OrderSide::Sell => *limit >= market,
            })
        });
        let fired = |reference: &f64| fires(order.side.opposite(), kind, trigger, *reference);
        let (label, reference) = market
            .filter(fired)
            .map(|market| (source_label(source), market))
            .or(resting.filter(fired).map(|limit| ("entry", limit)))?;
        Some({
            let (relation, side) = match (order.side, kind) {
                (OrderSide::Buy, OrderType::StopLoss) => ("below", "buy"),
                (OrderSide::Buy, _) => ("above", "buy"),
                (OrderSide::Sell, OrderType::StopLoss) => ("above", "sell"),
                (OrderSide::Sell, _) => ("below", "sell"),
            };
            format!(
                "The {name} at {trigger} must be {relation} the {label} price {reference} for a {side} order"
            )
        })
    })
}

fn source_label(source: StopTriggerType) -> &'static str {
    match source {
        StopTriggerType::MarkPrice => "mark",
        StopTriggerType::LastPrice => "last",
        StopTriggerType::IndexPrice => "index",
    }
}

/// Why an amend of order `id` to `price` must not be sent, if it must not.
/// Where the venue judges the trigger itself (`Venue::judges_protective_amend`),
/// only the distance guard applies here.
pub fn refusal(
    store: &Store,
    id: &str,
    price: Option<f64>,
    now: f64,
    reclassifies: impl FnOnce(&Store, &crate::model::Order) -> bool,
) -> Option<String> {
    let order = store.order(id)?;
    // An attached or virtual leg is a field of its parent order, amended in place.
    if attached(store, order) {
        return None;
    }
    replacement_refusal(store, order, price, now, reclassifies)
}

/// The same for any replacement of `order` at `price`, moved or placed anew. `order`
/// carries the replacement's own trigger type.
pub fn replacement_refusal(
    store: &Store,
    order: &crate::model::Order,
    price: Option<f64>,
    now: f64,
    reclassifies: impl FnOnce(&Store, &crate::model::Order) -> bool,
) -> Option<String> {
    let name = match order.kind {
        OrderType::StopLoss => "stop",
        OrderType::TakeProfit => "take profit",
        _ => return None,
    };
    let trigger = price.filter(|price| price.is_finite() && *price > 0.0)?;
    if order.status != OrderStatus::Open || trigger == order.price {
        return None;
    }
    // Only a freshly observed price stands for the venue's; a stale one refuses nothing.
    let fresh = |reference| fresh_reference(store, &order.symbol, reference, now);
    let unchanged = format!("your {} {name} is unchanged", order.symbol);
    if let Some(own) = fresh(StopTriggerType::MarkPrice).or(fresh(StopTriggerType::LastPrice)) {
        let distance = (trigger / own).max(own / trigger);
        let waits =
            order.kind == OrderType::TakeProfit && !fires(order.side, order.kind, trigger, own);
        if distance > IMPLAUSIBLE_RATIO && !waits {
            return Some(format!(
                "A {name} at {trigger} is {distance:.1}x away from the {} price {own}; {unchanged}",
                order.symbol,
            ));
        }
    }
    if reclassifies(store, order) {
        return None;
    }
    use StopTriggerType::{IndexPrice, LastPrice, MarkPrice};
    let references: &[(&str, StopTriggerType)] = match order.trigger_type {
        Some(MarkPrice) => &[("mark", MarkPrice)],
        Some(LastPrice) => &[("last", LastPrice)],
        Some(IndexPrice) => &[("index", IndexPrice)],
        None => &[("mark", MarkPrice), ("last", LastPrice)],
    };
    references.iter().find_map(|(label, reference)| {
        let reference = fresh(*reference)?;
        fires(order.side, order.kind, trigger, reference).then(|| {
            format!("A {name} at {trigger} would trigger at once against the {label} price {reference}; {unchanged}")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Order, Ticker};

    #[test]
    fn expected_guard_refusal_never_survives_effects_or_uncertainty() {
        use crate::error::{ErrorCause, Outcome, Protection};
        let original = refused(Some("the last price reference is stale".into()));
        let mut unchanged = original.clone();
        unchanged.clear_unsafe_protective_refusal();
        assert_eq!(
            unchanged.cause_code,
            Some(ErrorCause::ProtectiveAmendRefused)
        );
        for outcome in [None, Some(Outcome::Rejected), Some(Outcome::Unknown)] {
            let mut error = original.clone();
            error.outcome = outcome;
            error.clear_unsafe_protective_refusal();
            assert_eq!(error.cause_code, None);
        }
        for protection in [Protection::Unprotected, Protection::Restored] {
            let mut error = original.clone();
            error.protection = Some(protection);
            error.clear_unsafe_protective_refusal();
            assert_eq!(error.cause_code, None);
        }
        let mut partial = original.clone().partial_ids(&["accepted".into()]);
        partial.clear_unsafe_protective_refusal();
        assert_eq!(partial.cause_code, None);
    }

    #[test]
    fn only_unsent_effect_free_elements_keep_the_warning_cause() {
        use crate::write_plan::{
            AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult,
        };
        let refusal = || refused(Some("position changed".into()));
        for (result, eligible) in [
            (ElementResult::NotSent { error: None }, true),
            (
                ElementResult::NotSent {
                    error: Some(Box::new(refusal())),
                },
                true,
            ),
            (
                ElementResult::NotSent {
                    error: Some(Box::new(refusal().outcome(crate::Outcome::Rejected))),
                },
                false,
            ),
            (
                ElementResult::NotSent {
                    error: Some(Box::new(refusal().partial_ids(&["accepted".into()]))),
                },
                false,
            ),
            (ElementResult::Placed { order_ids: vec![] }, false),
            (
                ElementResult::Applied {
                    effect: AppliedEffect::PositionTrigger,
                    target_order_id: None,
                    position_key: None,
                },
                false,
            ),
            (
                ElementResult::Unknown {
                    error: Box::new(refusal().outcome(crate::Outcome::Unknown)),
                },
                false,
            ),
        ] {
            let mut error = refusal();
            error.elements = Some(Box::new(ElementOutcomes(vec![ElementOutcome {
                element: Element {
                    index: 0,
                    client_order_id: None,
                    role: None,
                },
                result,
            }])));
            error.clear_unsafe_protective_refusal();
            assert_eq!(error.cause_code.is_some(), eligible, "{error:?}");
        }
    }

    fn fixture(kind: OrderType, side: OrderSide, trigger: Option<StopTriggerType>) -> Store {
        let mut store = Store::default();
        store.set_clock(1_000.0);
        store.set_tickers(vec![Ticker {
            symbol: "X".into(),
            mark: 100.0,
            last: 101.0,
            index: 99.0,
            ..Ticker::default()
        }]);
        store.upsert_order(Order {
            id: "o".into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "X".into(),
            kind,
            side,
            price: 90.0,
            amount: 1.0,
            filled: 0.0,
            remaining: 1.0,
            reduce_only: true,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.0,
            trigger_type: trigger,
            take_profit: None,
            stop_loss: None,
            extra: None,
        });
        store
    }

    #[test]
    fn refuses_a_trigger_on_the_firing_side_of_its_own_reference() {
        use OrderSide::*;
        use OrderType::*;
        use StopTriggerType::*;
        // (kind, side, trigger type, new trigger, refused)
        let cases = [
            (StopLoss, Sell, MarkPrice, 100.0, true),
            (StopLoss, Sell, MarkPrice, 99.0, false),
            (StopLoss, Sell, LastPrice, 100.5, false),
            (TakeProfit, Sell, LastPrice, 101.0, true),
            (TakeProfit, Sell, LastPrice, 102.0, false),
            (StopLoss, Buy, MarkPrice, 100.0, true),
            (StopLoss, Buy, MarkPrice, 101.0, false),
            (TakeProfit, Buy, LastPrice, 101.0, true),
            (TakeProfit, Buy, LastPrice, 100.0, false),
            (StopLoss, Sell, IndexPrice, 99.0, true),
        ];
        for (kind, side, trigger, price, refused) in cases {
            let store = fixture(kind, side, Some(trigger));
            assert_eq!(
                refusal(&store, "o", Some(price), 1_000.0, |_, _| false).is_some(),
                refused,
                "{kind:?} {side:?} {trigger:?} at {price}"
            );
        }
    }

    #[test]
    fn a_standalone_stop_naming_its_entry_is_checked_and_an_attached_leg_is_not() {
        use crate::model::{OrderExtra, StopScope};
        for (scope, checked) in [
            (Some(StopScope::Standalone), true),
            (Some(StopScope::Position), false),
            (None, false),
        ] {
            let mut store = fixture(
                OrderType::StopLoss,
                OrderSide::Sell,
                Some(StopTriggerType::MarkPrice),
            );
            store.update_order("o", |order| {
                order.parent_id = Some("entry".into());
                order.extra = Some(OrderExtra {
                    stop_scope: scope,
                    ..OrderExtra::default()
                });
            });
            let refused = |price| refusal(&store, "o", Some(price), 1_000.0, |_, _| false);
            assert_eq!(refused(100.0).is_some(), checked, "at the mark, {scope:?}");
            assert_eq!(refused(9.0).is_some(), checked, "over 10x away, {scope:?}");
            assert!(refused(99.0).is_none(), "{scope:?}");
        }
    }

    #[test]
    fn an_unknown_trigger_type_must_pass_both_mark_and_last() {
        let store = fixture(OrderType::StopLoss, OrderSide::Sell, None);
        assert!(refusal(&store, "o", Some(100.5), 1_000.0, |_, _| false).is_some());
        assert!(refusal(&store, "o", Some(99.0), 1_000.0, |_, _| false).is_none());
    }

    #[test]
    fn a_future_local_receipt_remains_fresh_for_every_reference() {
        let now = 999.0;
        let store = fixture(OrderType::StopLoss, OrderSide::Sell, None);
        for (reference, price) in [
            (StopTriggerType::MarkPrice, 100.0),
            (StopTriggerType::LastPrice, 101.0),
            (StopTriggerType::IndexPrice, 99.0),
        ] {
            assert_eq!(store.reference_seen_at("X", reference), Some(now + 1.0));
            assert_eq!(fresh_reference(&store, "X", reference, now), Some(price));
        }
    }

    #[test]
    fn a_stale_ticker_refuses_nothing() {
        let store = fixture(
            OrderType::StopLoss,
            OrderSide::Sell,
            Some(StopTriggerType::MarkPrice),
        );
        let later = 1_000.0 + FRESH_TICKER_MS + 1.0;
        assert!(refusal(&store, "o", Some(100.0), later, |_, _| false).is_none());
        assert!(refusal(&store, "o", Some(18_800.0), later, |_, _| false).is_none());
    }

    /// Mark 100: moved or placed over an old order, only a stop is refused for its distance, and a
    /// take profit only on the side where it would fire.
    #[test]
    fn a_take_profit_may_wait_at_any_distance_and_a_stop_may_not() {
        use OrderSide::*;
        use OrderType::*;
        // (position, kind, closing side, trigger, refused)
        let cases = [
            ("long", StopLoss, Sell, 40.0, false),
            ("long", StopLoss, Sell, 9.0, true),
            ("long", StopLoss, Sell, 1_880.0, true),
            ("long", TakeProfit, Sell, 250.0, false),
            ("long", TakeProfit, Sell, 1_880.0, false),
            ("long", TakeProfit, Sell, 9.0, true),
            ("short", StopLoss, Buy, 250.0, false),
            ("short", StopLoss, Buy, 1_880.0, true),
            ("short", StopLoss, Buy, 9.0, true),
            ("short", TakeProfit, Buy, 40.0, false),
            ("short", TakeProfit, Buy, 9.0, false),
            ("short", TakeProfit, Buy, 0.01, false),
            ("short", TakeProfit, Buy, 1_880.0, true),
        ];
        for (position, kind, side, trigger, refused) in cases {
            for source in [
                None,
                Some(StopTriggerType::MarkPrice),
                Some(StopTriggerType::LastPrice),
            ] {
                // A venue that turns one kind into the other keeps the distance guard too.
                for reclassifies in [false, true] {
                    let store = fixture(kind, side, source);
                    let case = format!("{position} {kind:?} {trigger} {source:?} {reclassifies}");
                    let moved = refusal(&store, "o", Some(trigger), 1_000.0, |_, _| reclassifies);
                    let order = store.order("o").unwrap();
                    let placed =
                        replacement_refusal(&store, order, Some(trigger), 1_000.0, |_, _| {
                            reclassifies
                        });
                    assert_eq!(moved, placed, "{case}");
                    assert_eq!(moved.is_some(), refused, "{case}");
                }
            }
        }
    }

    #[test]
    fn a_far_stop_refusal_names_the_distance_and_no_other_symbol() {
        let store = fixture(OrderType::StopLoss, OrderSide::Sell, None);
        assert_eq!(
            refusal(&store, "o", Some(5.0), 1_000.0, |_, _| false).as_deref(),
            Some("A stop at 5 is 20.0x away from the X price 100; your X stop is unchanged")
        );
    }

    #[test]
    fn a_reclassifying_venue_keeps_only_the_distance_guard() {
        let store = fixture(
            OrderType::StopLoss,
            OrderSide::Sell,
            Some(StopTriggerType::MarkPrice),
        );
        assert!(refusal(&store, "o", Some(100.0), 1_000.0, |_, _| true).is_none());
        assert!(refusal(&store, "o", Some(18_800.0), 1_000.0, |_, _| true).is_some());
    }

    /// codex-mxb4mq: freshness belongs to the trigger's own reference. A bid change
    /// does not refresh a stale mark; a venue reporting the mark unchanged does.
    #[test]
    fn only_the_triggers_own_reference_observation_counts_as_fresh() {
        let mut store = fixture(
            OrderType::StopLoss,
            OrderSide::Sell,
            Some(StopTriggerType::MarkPrice),
        );
        let later = 1_000.0 + FRESH_TICKER_MS + 1.0;
        store.set_clock(later);
        store.update_ticker("X", |ticker| ticker.bid = 50.0);
        assert!(
            refusal(&store, "o", Some(100.0), later, |_, _| false).is_none(),
            "a stale mark"
        );
        store.observe_ticker_fields("X", 1 << 3);
        assert!(
            refusal(&store, "o", Some(100.0), later, |_, _| false).is_some(),
            "the mark, observed unchanged"
        );
    }

    #[test]
    fn leaves_other_orders_and_missing_prices_alone() {
        let store = fixture(OrderType::Limit, OrderSide::Sell, None);
        assert!(refusal(&store, "o", Some(1.0), 1_000.0, |_, _| false).is_none());
        let store = fixture(OrderType::StopLoss, OrderSide::Sell, None);
        assert!(refusal(&store, "o", None, 1_000.0, |_, _| false).is_none());
        assert!(refusal(&store, "missing", Some(100.0), 1_000.0, |_, _| false).is_none());
    }

    #[test]
    fn an_attached_leg_that_would_fire_at_once_is_refused_before_its_entry() {
        use StopTriggerType::{LastPrice, MarkPrice};
        // Mark 100, last 101, seen at 1000 ms.
        let store = fixture(OrderType::StopLoss, OrderSide::Sell, None);
        let judge = |row: &str, now| {
            let order: PlaceOrderOpts =
                serde_json::from_str(&format!(r#"{{"symbol":"X","amount":1,{row}}}"#)).unwrap();
            attached_leg_refusal(&order, (MarkPrice, LastPrice), |source| {
                fresh_reference(&store, &order.symbol, source, now)
            })
        };
        for (row, refused) in [
            (r#""type":"market","side":"buy","stopLoss":100"#, true),
            (r#""type":"market","side":"buy","stopLoss":99"#, false),
            (r#""type":"market","side":"buy","takeProfit":101"#, true),
            (r#""type":"market","side":"buy","takeProfit":102"#, false),
            (r#""type":"market","side":"sell","stopLoss":100"#, true),
            (r#""type":"market","side":"sell","stopLoss":101"#, false),
            (r#""type":"market","side":"sell","takeProfit":101"#, true),
            (r#""type":"market","side":"sell","takeProfit":100"#, false),
            // The order's own trigger source wins over the venue's default.
            (
                r#""type":"market","side":"buy","stopLoss":100,"slTriggerType":"last_price""#,
                false,
            ),
            // A resting limit is judged at its own price and the market, one that fills at once
            // only at the market.
            (
                r#""type":"limit","side":"buy","price":90,"stopLoss":95"#,
                true,
            ),
            (
                r#""type":"limit","side":"buy","price":90,"stopLoss":89"#,
                false,
            ),
            (
                r#""type":"limit","side":"buy","price":90,"takeProfit":95"#,
                true,
            ),
            (
                r#""type":"limit","side":"buy","price":90,"takeProfit":102"#,
                false,
            ),
            (
                r#""type":"limit","side":"buy","price":110,"takeProfit":105"#,
                false,
            ),
            (
                r#""type":"limit","side":"sell","price":110,"stopLoss":105"#,
                true,
            ),
            (
                r#""type":"limit","side":"sell","price":110,"stopLoss":111"#,
                false,
            ),
            (
                r#""type":"market","side":"buy","stopLoss":0,"takeProfit":0"#,
                false,
            ),
        ] {
            assert_eq!(judge(row, 1_000.0).is_some(), refused, "{row}");
        }
        assert_eq!(
            judge(r#""type":"market","side":"buy","stopLoss":100"#, 1_000.0).unwrap(),
            "The stop loss at 100 must be below the mark price 100 for a buy order"
        );
        // A stale price refuses nothing; a limit entry's stop still has its own price.
        let later = 1_000.0 + FRESH_TICKER_MS + 1.0;
        assert!(judge(r#""type":"market","side":"buy","stopLoss":100"#, later).is_none());
        assert!(
            judge(
                r#""type":"limit","side":"buy","price":90,"stopLoss":95"#,
                later
            )
            .is_some()
        );
    }

    #[test]
    fn without_a_fresh_price_a_limit_entry_is_judged_for_its_stop_only() {
        use StopTriggerType::{LastPrice, MarkPrice};
        // Mark 100, last 101, index 99, seen at 1000 ms.
        let store = fixture(OrderType::StopLoss, OrderSide::Sell, None);
        let fresh = 1_000.0;
        let stale = fresh + FRESH_TICKER_MS + 1.0;
        let judge = |row: &str, now: Option<f64>| {
            let order: PlaceOrderOpts = serde_json::from_str(&format!(
                r#"{{"symbol":"X","type":"limit","amount":1,{row}}}"#
            ))
            .unwrap();
            attached_leg_refusal(&order, (MarkPrice, LastPrice), |source| {
                fresh_reference(&store, "X", source, now?)
            })
            .is_some()
        };
        for source in ["last_price", "mark_price", "index_price"] {
            // These entries fill at the market, so the target is on its right side.
            for row in [
                r#""side":"buy","price":110,"takeProfit":105"#,
                r#""side":"sell","price":90,"takeProfit":95"#,
            ] {
                let row = format!(r#"{row},"tpTriggerType":"{source}""#);
                for now in [None, Some(stale), Some(fresh)] {
                    assert!(!judge(&row, now), "{row} at {now:?}");
                }
            }
            // These rest, but only a price can say so.
            for row in [
                r#""side":"buy","price":90,"takeProfit":85"#,
                r#""side":"sell","price":110,"takeProfit":115"#,
            ] {
                let row = format!(r#"{row},"tpTriggerType":"{source}""#);
                assert!(judge(&row, Some(fresh)), "{row}");
                for now in [None, Some(stale)] {
                    assert!(!judge(&row, now), "{row} at {now:?}");
                }
            }
            // A buy fills at its limit or lower: a stop past the limit is always wrong.
            for row in [
                r#""side":"buy","price":90,"stopLoss":95"#,
                r#""side":"sell","price":110,"stopLoss":105"#,
            ] {
                let row = format!(r#"{row},"slTriggerType":"{source}""#);
                for now in [None, Some(stale), Some(fresh)] {
                    assert!(judge(&row, now), "{row} at {now:?}");
                }
            }
        }
    }
}

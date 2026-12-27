//! A stop or take-profit edit that cannot stand is refused before anything is
//! canceled. Most venues amend these by cancel-then-place, so a replacement the
//! venue refuses would leave the position without its protection.
use crate::model::{OrderSide, OrderStatus, OrderType, StopScope, StopTriggerType};
use crate::store::Store;

/// A ticker older than this does not count as the price the venue will check.
pub const FRESH_TICKER_MS: f64 = 5_000.0;
/// A trigger this many times above or below the symbol's own price is a price meant
/// for another symbol. Far but real stops (30-90% away on an alt) stay allowed.
const IMPLAUSIBLE_RATIO: f64 = 10.0;

/// A leg named after the order it belongs to (`{id}__tp`, `{id}_sl`, as in
/// `order_locks`), or one naming its parent. A standalone stop names its entry or
/// group too, but is an order of its own, with its own edit (TEAL-1252).
fn attached(store: &Store, order: &crate::model::Order) -> bool {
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
    let standalone =
        order.extra.as_ref().and_then(|extra| extra.stop_scope) == Some(StopScope::Standalone);
    (order.parent_id.is_some() && !standalone)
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

/// Why an amend of order `id` to `price` must not be sent, if it must not.
/// Where the venue judges the trigger itself (`Venue::judges_protective_amend`),
/// only the implausible-price guard applies here.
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
    if let Some(own) = fresh(StopTriggerType::MarkPrice).or(fresh(StopTriggerType::LastPrice))
        && (trigger / own > IMPLAUSIBLE_RATIO || own / trigger > IMPLAUSIBLE_RATIO)
    {
        return Some(format!(
            "A {name} at {trigger} is over {IMPLAUSIBLE_RATIO}x away from the {} price {own}, a price for another symbol; {unchanged}",
            order.symbol,
        ));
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
    // A sell closes a long: its stop fires at or below the price, its take profit at or above.
    let fires = |reference: f64| match (order.side, order.kind) {
        (OrderSide::Sell, OrderType::StopLoss) | (OrderSide::Buy, OrderType::TakeProfit) => {
            trigger >= reference
        }
        _ => trigger <= reference,
    };
    references.iter().find_map(|(label, reference)| {
        let reference = fresh(*reference)?;
        fires(reference).then(|| {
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
            assert_eq!(
                refused(9.0).is_some(),
                checked,
                "another symbol's, {scope:?}"
            );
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

    #[test]
    fn a_far_but_real_stop_stands_and_another_symbols_price_does_not() {
        let store = fixture(
            OrderType::StopLoss,
            OrderSide::Sell,
            Some(StopTriggerType::MarkPrice),
        );
        // 60% below a volatile alt's price is a real stop.
        assert!(refusal(&store, "o", Some(40.0), 1_000.0, |_, _| false).is_none());
        assert!(refusal(&store, "o", Some(9.0), 1_000.0, |_, _| false).is_some());
        let store = fixture(
            OrderType::TakeProfit,
            OrderSide::Sell,
            Some(StopTriggerType::LastPrice),
        );
        assert!(refusal(&store, "o", Some(250.0), 1_000.0, |_, _| false).is_none());
        assert!(refusal(&store, "o", Some(1_880.0), 1_000.0, |_, _| false).is_some());
    }

    #[test]
    fn a_reclassifying_venue_keeps_only_the_implausible_guard() {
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
}

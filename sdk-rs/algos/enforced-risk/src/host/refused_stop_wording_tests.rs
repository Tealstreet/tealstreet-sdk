//! What a refused stop's warning says the position is left with (TEAL-626; TS `stopRefusedMessage`).

use super::fixtures::*;
use super::maintainer::{Action, CONSOLIDATE_SETTLE_MS, SendResult, says_stop_gone};
use super::telemetry::FailureFields;
use crate::types::{Order, OrderStatus};

/// The key and text of the one warning a pass over `orders` gives when the venue answers every write with `answer`.
fn warned(exchange: &str, orders: Vec<Order>, answer: SendResult) -> (String, String) {
    let mut world = World::new();
    world.exchange = exchange.into();
    world.set_orders(orders);
    world.venue = Box::new(move |_, _| answer.clone());
    world.pass();
    assert!(!world.sent.is_empty(), "nothing was refused");
    let warnings = world.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let key = warnings[0].key;
    let key = key.strip_prefix("trade.enforced-risk-runtime-");
    (key.unwrap().into(), warnings[0].text.clone())
}

fn failed(message: &str, unknown: bool, unprotected: bool) -> SendResult {
    SendResult::Failed {
        message: message.into(),
        may_have_taken_effect: unknown,
        fields: FailureFields {
            unprotected,
            ..FailureFields::default()
        },
    }
}

#[test]
fn a_refused_first_stop_says_the_position_has_none() {
    let (key, text) = warned("bybit", Vec::new(), failed("Invalid price.", false, false));
    assert_eq!(key, "auto-part-uncovered");
    assert!(
        text.contains("1 BTC of 1 BTC has no stop loss (Invalid price). Auto"),
        "{text}"
    );
}

#[test]
fn a_position_held_in_contracts_is_told_in_coins() {
    let mut world = World::new();
    world.exchange = "bybit".into();
    world.set_orders(Vec::new());
    world.market.contract_size = Some(0.001);
    world.venue = Box::new(|_, _| failed("Invalid price.", false, false));
    world.pass();
    let text = &world.warnings()[0].text;
    // 1 BTC, which the exchange lists as 1,000 contracts
    assert!(text.contains("1 BTC of 1 BTC has no stop loss"), "{text}");
}

#[test]
fn a_first_stop_of_unknown_outcome_says_only_that_none_is_confirmed() {
    let (key, text) = warned("bybit", Vec::new(), failed("timed out", true, false));
    assert_eq!(key, "side-message");
    assert!(
        text.contains("could not confirm a new stop at 58000 (timed out)."),
        "{text}"
    );
}

#[test]
fn a_refused_move_keeps_the_stop_the_exchange_still_lists() {
    for status in [OrderStatus::Open, OrderStatus::Updating] {
        let mut world = World::new();
        world.set_orders(vec![stop("a", 57_000.0)]);
        world.venue = Box::new(move |action, orders| {
            if let (Action::Amend { .. }, Some(row)) = (action, orders.first_mut()) {
                std::rc::Rc::make_mut(row).status = status;
            }
            failed("refused", false, false)
        });
        world.pass();
        assert_eq!(
            world.warnings()[0].key,
            "trade.enforced-risk-runtime-auto-move-failed"
        );
    }
}

#[test]
fn a_refusal_that_took_the_only_stop_never_says_it_is_kept() {
    let own = || vec![stop("a", 57_000.0)];
    let by_fact = failed("Qty too small", false, true);
    let by_words = failed(
        "Qty too small: the previous stop was cancelled",
        false,
        false,
    );
    // the outcome of the new one does not matter: the old one is gone
    let unknown = failed("Qty too small", true, true);
    for answer in [by_fact, by_words, unknown] {
        assert_eq!(warned("bybit", own(), answer).0, "auto-part-uncovered");
    }
    // the trader's own stop beside it still guards the position
    let beside = vec![stop("a", 57_000.0), untagged(stop("trader", 56_000.0))];
    let (key, _) = warned("bybit", beside, failed("Qty too small", false, true));
    assert_eq!(key, "auto-move-failed");
}

#[test]
fn a_waiting_move_repeats_the_words_it_was_refused_with() {
    let mut world = World::new();
    world.set_orders(vec![stop("a", 57_000.0)]);
    world.venue = Box::new(|_, _| failed("Qty too small", false, true));
    world.pass();
    let sent = world.sent.len();
    world.advance(500.0);
    world.pass();
    assert_eq!(world.sent.len(), sent, "the move waits");
    assert_eq!(world.warnings().len(), 1, "{:?}", world.warnings());
}

#[test]
fn extra_stops_not_cancelled_are_told_as_extras() {
    let mut world = World::new();
    world.set_orders(vec![full("f", 58_000.0), partial("p1", 0.5, 58_000.0)]);
    world.venue = Box::new(|_, _| failed("cancel refused.", false, false));
    world.pass();
    world.advance(CONSOLIDATE_SETTLE_MS + 500.0);
    world.pass();
    assert_eq!(world.cancelled(), ["p1"]);
    let warnings = world.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .text
            .contains("could not cancel its extra stops (cancel refused). Some may"),
        "{}",
        warnings[0].text
    );
}

// TS: protectionLoss.test.ts
#[test]
fn reads_the_sdks_wordings_for_a_stop_that_is_gone() {
    for gone in [
        "Order size too small; re-place your protection",
        "Qty will be truncated to zero; re-place protection on Bybit",
        "amount below minimum; protection is not in place",
        "Your BTC_USDT protection must be re-placed: order quantity is below the minimum",
        "Your original BTC protection could not be restored after replacement failed",
        "Qty will be truncated to zero: the previous stop was cancelled",
        "Qty will be truncated to zero: the old take profit was canceled",
        "Your BTCUSDT short position has no take profit",
        "Your BTCUSDT long position’s take profit was cancelled, but its replacement is pending",
        "Your BTCUSDT long position’s stop was already closed (filled or canceled), but its replacement is pending",
        "Your BTC-PERP stop was already closed (filled or cancelled) and its replacement is pending",
        "The original stop was canceled and its replacement refused",
        "the put-back could not be sent; please re-place it",
        "Your BTC stop was removed and its replacement was declined",
        "Your BTCUSDT stop was removed: its replacement was refused",
        "Qty will be truncated to zero; putting it back failed too: timeout",
        "Check your open orders before adding protection.",
        "UNPROTECTED: BTCUSDT",
    ] {
        assert!(says_stop_gone(gone), "{gone}");
    }
    for kept in [
        "Qty will be truncated to zero",
        "The stop price is invalid",
        "the stop was cancelled",
    ] {
        assert!(!says_stop_gone(kept), "{kept}");
    }
}

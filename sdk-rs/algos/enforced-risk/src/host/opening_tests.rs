//! Ports of `enforcedRiskAutoStopExclusion.test.ts` and the opening decision's cases in
//! `enforcedRiskGate.autoStop*.test.ts`, against the real core. Where TS reads a value off the core,
//! these assert the relation to the core's own answer.

use super::*;
use crate::currency::RiskCurrencyContext;
use crate::host::fixtures::{ACCOUNT, T0, state};
use crate::settings::{AccountPolicy, EnforcedPolicy, MaxLoss};
use crate::types::{
    AutoStopNone, Leg, Market, Order, OrderExtra, OrderStatus, OrderType, PerSide, Position,
    PositionExtra, PositionMode, Precision, RefuseDecision, UnknownBracketEntry, Warning,
};

/// TS: LINEAR_BTCUSDT.
fn linear() -> Market {
    Market {
        symbol: "BTCUSDT".into(),
        base: "BTC".into(),
        quote: "USDT".into(),
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        contract_size: Some(1.0),
        is_inverse: Some(false),
        is_spot: None,
        option: None,
        info: None,
        taker_fee: Some(0.0005),
    }
}

/// TS: openPosition(side, nativeSize, entryPrice).
fn open_position(side: PositionSide, native_size: f64, entry_price: f64) -> Position {
    Position {
        symbol: "BTCUSDT".into(),
        side,
        entry_price,
        notional: Some(native_size * entry_price),
        contracts: native_size,
        position_mode: Some(PositionMode::OneWay),
        extra: Some(PositionExtra {
            contracts_native: Some(native_size),
        }),
    }
}

fn base_order(id: &str) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        order_type: OrderType::Limit,
        side: OrderSide::Buy,
        price: 0.0,
        amount: 0.0,
        filled: 0.0,
        remaining: 0.0,
        reduce_only: false,
        close: None,
        client_order_id: None,
        last_update: 0.0,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

/// TS: stopOrder(side, price, size).
fn stop_order(id: &str, side: PositionSide, price: f64, size: f64) -> Order {
    Order {
        order_type: OrderType::StopLoss,
        side: match side {
            PositionSide::Long => OrderSide::Sell,
            PositionSide::Short => OrderSide::Buy,
        },
        price,
        amount: size,
        remaining: size,
        reduce_only: true,
        ..base_order(id)
    }
}

/// TS: limitEntry(side, price, size).
fn limit_entry(id: &str, side: PositionSide, price: f64, size: f64) -> Order {
    Order {
        side: match side {
            PositionSide::Long => OrderSide::Buy,
            PositionSide::Short => OrderSide::Sell,
        },
        price,
        amount: size,
        remaining: size,
        ..base_order(id)
    }
}

/// TS: enforcedRiskBook({ positions, orders }): 1% of 10,000, market 60,000, 5 bps buffer.
fn core_book(positions: Vec<Position>, orders: Vec<Order>) -> Book {
    let mut book = crate::host::fixtures::book(
        &orders.into_iter().map(Rc::new).collect::<Vec<_>>(),
        MaxLoss::PercentOfAdjustedBalance { value: 1.0 },
    );
    book.ctx = RiskCurrencyContext {
        market: linear(),
        balance_in_quote: true,
        btc_price: None,
    };
    book.policy = AccountPolicy::Enforced(EnforcedPolicy {
        max_loss: MaxLoss::PercentOfAdjustedBalance { value: 1.0 },
        buffer_bps: 5.0,
    });
    book.positions = positions;
    book.lot_step = Some(0.001);
    book.farthest_brackets = PerSide::default();
    book.reduce_only_market = true;
    book.attached_stop_on_resting = true;
    book
}

fn market_buy(price: f64, native_size: f64) -> Candidate {
    Candidate {
        side: OrderSide::Buy,
        legs: vec![Leg {
            price,
            native_size,
            market_filled: true,
            trigger: None,
        }],
        reduce_only: None,
        closes_position: None,
        position_side: None,
        attached_stop: None,
    }
}

fn options() -> OpeningOptions<'static> {
    OpeningOptions {
        preview: false,
        account: ACCOUNT,
        exchange_name: Some("bybit"),
    }
}

fn refused(reason: Refusal, warning: Option<Warning>) -> Outcome {
    Outcome::NotSent(NotSentOutcome {
        send: Literal,
        decision: Decision::Refuse(RefuseDecision {
            reason,
            reducing_size: 0.0,
            opening_size: 0.1,
            committed_loss: None,
            max_loss: None,
            warning,
            unknown_bracket_entries: None,
        }),
        message: "core".into(),
        message_info: None,
    })
}

fn message_of(outcome: &Outcome) -> Option<&str> {
    match outcome {
        Outcome::NotSent(not_sent) => Some(&not_sent.message),
        Outcome::Sent(_) => None,
    }
}

// TS: "%s 0.1 @ %d against a market of 60,000: past %s"
#[test]
fn past_max_loss_alone_reads_the_position_only() {
    for (side, entry, past) in [
        (PositionSide::Long, 61_200.0, true),
        (PositionSide::Long, 60_100.0, false),
        (PositionSide::Short, 58_800.0, true),
        (PositionSide::Short, 59_900.0, false),
    ] {
        let book = core_book(vec![open_position(side, 0.1, entry)], Vec::new());
        assert_eq!(past_max_loss_alone(&book, side), past, "{side:?} @ {entry}");
    }
}

// TS: "a deep resting entry never makes a position within its max loss read past it"
#[test]
fn a_deep_resting_entry_is_set_aside() {
    let book = core_book(
        vec![open_position(PositionSide::Long, 0.1, 60_100.0)],
        vec![limit_entry("deep", PositionSide::Long, 50_000.0, 1.0)],
    );
    assert!(matches!(
        auto_stop_price(&book, PositionSide::Long, &AutoStopOptions::default()),
        AutoStopOrRefused::None(AutoStopNone {
            reason: AutoStopNoneReason::NoFit | AutoStopNoneReason::PastMaxLoss,
            ..
        })
    ));
    assert!(!past_max_loss_alone(&book, PositionSide::Long));
}

// TS: "a stop-limit on the side does not hide a position past its max loss"
#[test]
fn a_stop_limit_does_not_hide_a_position_past_its_max_loss() {
    let stop_limit = Order {
        extra: Some(OrderExtra {
            stop_scope: None,
            conditional_order_price: Some(58_900.0),
        }),
        ..stop_order("sl", PositionSide::Long, 59_000.0, 0.0)
    };
    let book = core_book(
        vec![open_position(PositionSide::Long, 0.1, 61_200.0)],
        vec![stop_limit],
    );
    assert!(matches!(
        auto_stop_price(&book, PositionSide::Long, &AutoStopOptions::default()),
        AutoStopOrRefused::None(AutoStopNone {
            reason: AutoStopNoneReason::Unknown | AutoStopNoneReason::PastMaxLoss,
            ..
        })
    ));
    assert!(past_max_loss_alone(&book, PositionSide::Long));
}

// TS: "an unreadable book is not past: auto stop loss takes the position over as before"
#[test]
fn an_unreadable_book_is_not_past() {
    let mut book = core_book(
        vec![open_position(PositionSide::Long, 0.1, 61_200.0)],
        Vec::new(),
    );
    book.positions_loaded = false;
    assert!(!past_max_loss_alone(&book, PositionSide::Long));
}

// TS (enforcedRiskGate.autoStopOwnStop): "is refused in auto stop loss wording, as an add without its own stop is"
#[test]
fn words_a_no_stop_refusal_as_auto_stop_loss_not_there_yet() {
    let worded = |reason| auto_stop_worded(refused(reason, None));
    assert_eq!(
        message_of(&worded(Refusal::NoStop)),
        Some(messages::auto_no_stop_yet().text.as_str())
    );
    assert_eq!(
        message_of(&worded(Refusal::NotFullyStopped)),
        Some(messages::auto_covering_rest().text.as_str())
    );
    assert_eq!(
        message_of(&worded(Refusal::RestingNeedsStop)),
        Some(messages::auto_resting_unsupported().text.as_str())
    );
    assert_eq!(message_of(&worded(Refusal::OverRisked)), Some("core"));
    let entries = vec![
        UnknownBracketEntry {
            order_id: None,
            side: OrderSide::Buy,
            price: 60_000.0,
            native_size: 0.1,
            filled: false,
            add_stop_at: None,
            pending: false,
            cancelling: false,
        },
        UnknownBracketEntry {
            order_id: None,
            side: OrderSide::Sell,
            price: 61_000.5,
            native_size: 0.25,
            filled: false,
            add_stop_at: None,
            pending: false,
            cancelling: false,
        },
    ];
    let warning = Warning {
        message: "w".into(),
        message_info: None,
        entries,
    };
    let outcome = auto_stop_worded(refused(Refusal::UnknownBracket, Some(warning)));
    assert_eq!(
        message_of(&outcome),
        Some(
            messages::auto_unstopped_entries("buy 0.1 at 60000, sell 0.25 at 61000.5")
                .text
                .as_str()
        )
    );
}

// TS: AUTO_STOP_REFUSALS
#[test]
fn maps_every_auto_stop_refusal_to_its_text() {
    let cases = [
        (AutoStopRefusalReason::NotEnforced, messages::auto_market()),
        (AutoStopRefusalReason::Flat, messages::auto_flat()),
        (AutoStopRefusalReason::Unknown, messages::auto_data()),
        (
            AutoStopRefusalReason::PastMaxLoss,
            messages::auto_past_max_loss(),
        ),
        (AutoStopRefusalReason::NoFit, messages::auto_no_fit()),
        (
            AutoStopRefusalReason::Liquidation,
            messages::auto_liquidation(),
        ),
        (
            AutoStopRefusalReason::StopLimit,
            messages::not_sent(messages::auto_stop_limit_cancel(
                "BTCUSDT",
                PositionSide::Short,
            )),
        ),
    ];
    for (reason, text) in cases {
        assert_eq!(
            auto_stop_refusal(reason, "BTCUSDT", PositionSide::Short, None),
            text
        );
    }
}

// TS (enforcedRiskGate.autoStopOwnStop): "keeps the core wording with auto stop loss off"
#[test]
fn decides_as_the_core_does_with_auto_stop_loss_off() {
    let state = state();
    let book = core_book(Vec::new(), Vec::new());
    let candidate = market_buy(60_000.0, 0.1);
    let decided = decide_enforced_risk_opening(
        &state,
        &book,
        &candidate,
        GateMode::Cap,
        false,
        options(),
        &[],
        T0,
    );
    let OpeningDecision::Decision {
        outcome,
        worded: None,
        candidate: admitted,
        auto_stop,
        auto_sized,
    } = decided
    else {
        panic!("decided");
    };
    assert_eq!(
        outcome,
        enforce_opening_risk(&book, &candidate, GateMode::Cap)
    );
    assert_eq!(admitted, candidate);
    assert!(auto_stop.is_none() && !auto_sized);
}

// TS (enforcedRiskGate.autoStopLimit): "keeps a market add on an open position sent: the re-check prices the
// auto stop" — on a flat side and on an open one the core refuses unstopped (`refused` decides at its price)
#[test]
fn admits_an_opening_at_the_auto_stop_the_core_prices() {
    for positions in [
        Vec::new(),
        vec![open_position(PositionSide::Long, 0.05, 60_000.0)],
    ] {
        admits_at_the_core_price(core_book(positions, Vec::new()));
    }
}

fn admits_at_the_core_price(book: Book) {
    let state = state();
    let candidate = market_buy(60_000.0, 0.01);
    let decided = decide_enforced_risk_opening(
        &state,
        &book,
        &candidate,
        GateMode::Cap,
        true,
        options(),
        &[],
        T0,
    );
    let opening = auto_stop_opening(
        &book,
        PositionSide::Long,
        &candidate.legs,
        &AutoStopOpeningOptions {
            candidate: Some(CandidateHead {
                side: OrderSide::Buy,
                reduce_only: None,
                closes_position: None,
                position_side: None,
            }),
            ..AutoStopOpeningOptions::default()
        },
    );
    match (decided, opening) {
        (
            OpeningDecision::Decision {
                outcome,
                candidate: admitted,
                auto_stop: Some(at),
                auto_sized,
                ..
            },
            AutoStopOpening::Price(expected),
        ) => {
            assert_eq!(at, expected);
            assert_eq!(admitted.attached_stop, Some(expected.price));
            assert_eq!(admitted.legs, expected.legs);
            assert_eq!(
                auto_sized,
                expected.sent_size < expected.requested_size * (1.0 - 1e-9)
            );
            assert_eq!(
                outcome,
                auto_stop_worded(enforce_opening_risk(&book, &admitted, GateMode::Cap))
            );
        }
        (
            OpeningDecision::Decision {
                outcome,
                candidate: admitted,
                auto_stop: None,
                auto_sized: false,
                ..
            },
            AutoStopOpening::Refused(refused),
        ) => {
            assert_eq!(admitted.attached_stop, Some(refused.price));
            let tightened = tightened_book(
                &state,
                &book,
                ACCOUNT,
                PositionSide::Long,
                refused.price,
                T0,
            );
            assert_eq!(
                outcome,
                auto_stop_worded(enforce_opening_risk(&tightened, &admitted, GateMode::Cap))
            );
        }
        (OpeningDecision::Refuse { reason, .. }, AutoStopOpening::None(none)) => {
            assert_eq!(reason, AutoStopRefusalReason::from(none.reason));
        }
        (decided, opening) => panic!("{decided:?} against {opening:?}"),
    }
}

// TS (enforcedRiskGate.autoStopExcluded): "lets a reduce-only order through, untouched and with no auto stop"
#[test]
fn a_reduce_only_order_gets_no_auto_stop() {
    let state = state();
    let book = core_book(
        vec![open_position(PositionSide::Long, 0.05, 60_000.0)],
        Vec::new(),
    );
    let candidate = Candidate {
        side: OrderSide::Sell,
        reduce_only: Some(true),
        ..market_buy(60_000.0, 0.01)
    };
    let OpeningDecision::Decision {
        candidate: admitted,
        auto_stop,
        ..
    } = decide_enforced_risk_opening(
        &state,
        &book,
        &candidate,
        GateMode::Cap,
        true,
        options(),
        &[],
        T0,
    )
    else {
        panic!("decided");
    };
    assert_eq!(admitted, candidate);
    assert!(auto_stop.is_none());
}

// TS: tightenedBook — "never moves the trader's stop": the core's tightened book with each
// order auto stop loss does not own put back where it rests (TEAL-645)
#[test]
fn a_tightened_book_puts_the_traders_stops_back() {
    let state = state();
    let ours = Order {
        client_order_id: Some("tsaslownaaaaaaaaaaaaaa".into()),
        ..stop_order("ours", PositionSide::Long, 50_000.0, 0.0)
    };
    let theirs = stop_order("theirs", PositionSide::Long, 49_000.0, 0.0);
    let book = core_book(
        vec![open_position(PositionSide::Long, 0.05, 60_000.0)],
        vec![ours, theirs],
    );
    let price = 59_000.0;
    let core = auto_stop_book(&book, PositionSide::Long, price, None);
    let tightened = tightened_book(&state, &book, ACCOUNT, PositionSide::Long, price, T0);
    // the core moves both looser stops; only its own keeps the move
    assert!(
        core.orders
            .iter()
            .zip(&book.orders)
            .all(|(moved, before)| !Rc::ptr_eq(moved, before))
    );
    assert_eq!(tightened.orders[0], core.orders[0]);
    assert!(Rc::ptr_eq(&tightened.orders[1], &book.orders[1]));
}

// TS (enforcedRiskAutoStop.gateParity): "moves auto stop loss's own entry brackets with its stops
// (TEAL-736)" and "keeps a trader's entry bracket": the core moves a resting entry's looser attached
// stop to the auto price, and the host puts back the trader's own.
#[test]
fn the_tighten_moves_an_own_entry_bracket_and_keeps_the_traders() {
    let state = state();
    let entry = Order {
        stop_loss: Some(58_000.0),
        ..limit_entry("entry", PositionSide::Long, 59_500.0, 0.01)
    };
    let book = core_book(
        vec![open_position(PositionSide::Long, 0.05, 60_000.0)],
        vec![entry],
    );
    let price = 59_000.0;
    let core = auto_stop_book(&book, PositionSide::Long, price, None);
    assert_eq!(core.orders[0].stop_loss, Some(price));
    let bracket = core
        .bracket_stop_of
        .as_ref()
        .expect("a moved entry answers its bracket");
    assert_eq!(bracket(&core.orders[0]), Some(Some(price)));
    let kept: OwnsEntryBracket = crate::types::HostFn(Rc::new(|_: BracketEntry<'_>| false));
    let unowned = auto_stop_book(&book, PositionSide::Long, price, Some(&kept));
    assert!(Rc::ptr_eq(&unowned.orders[0], &book.orders[0]));
    // the entry carries a stop no rule names, so it is the trader's bracketed row
    let tightened = tightened_book(&state, &book, ACCOUNT, PositionSide::Long, price, T0);
    assert!(Rc::ptr_eq(&tightened.orders[0], &book.orders[0]));
}

// TS: AUTO_STOP_REFUSALS — what keeps the stop from sitting nearer (TEAL-736)
#[test]
fn names_what_keeps_the_stop_from_sitting_nearer() {
    let at = |kind, price| AutoStopBlock { kind, price };
    let refusal = |reason, block: &AutoStopBlock| {
        auto_stop_refusal(reason, "BTCUSDT", PositionSide::Long, Some(block))
    };
    assert_eq!(
        refusal(
            AutoStopRefusalReason::NoFit,
            &at(AutoStopBlockKind::Entry, 49_000.0)
        ),
        messages::auto_no_fit_past_entry(49_000.0)
    );
    assert_eq!(
        refusal(
            AutoStopRefusalReason::NoFit,
            &at(AutoStopBlockKind::Market, 50_000.0)
        ),
        messages::auto_no_fit_at_market(50_000.0)
    );
    assert_eq!(
        refusal(
            AutoStopRefusalReason::PastMaxLoss,
            &at(AutoStopBlockKind::Entry, 49_000.0)
        ),
        messages::auto_past_max_loss_past_entry(49_000.0)
    );
    // past the market the trade itself is out of room, which the general sentence says
    assert_eq!(
        refusal(
            AutoStopRefusalReason::PastMaxLoss,
            &at(AutoStopBlockKind::Market, 45_000.0)
        ),
        messages::auto_past_max_loss()
    );
}

//! Ports of `enforcedRiskAutoStopExclusion.test.ts` and the opening decision's cases in
//! `enforcedRiskGate.autoStop*.test.ts`, against the real core. Where TS reads a value off the core,
//! these assert the relation to the core's own answer.

use super::*;
use crate::auto_stop_entry_bracket_movable;
use crate::auto_stop_price;
use crate::core::auto_stop::TRADE_ROOM_REFUSALS;
use crate::currency::RiskCurrencyContext;
use crate::host::fixtures::{ACCOUNT, T0, state};
use crate::settings::{AccountPolicy, EnforcedPolicy, MaxLoss};
use crate::types::{
    AutoStopNone, CapDecision, Leg, Market, Order, OrderExtra, OrderStatus, OrderType, PerSide,
    Position, PositionExtra, PositionMode, Precision, RefuseDecision, UnknownBracketEntry, Warning,
    WorkingEntry,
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
        min_stop_distance_percent: None,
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
        account: ACCOUNT,
        exchange_name: Some("bybit"),
        lists_current: true,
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
            filled_in_placement_units: None,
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
            reason: AutoStopNoneReason::PastMaxLoss,
            ..
        })
    ));
    assert!(past_max_loss_alone(&book, PositionSide::Long));
}

// TS (enforcedRiskAutoStop): "reports a stop-limit on the side as its own reason, ..." and "names the
// stop-limit for an order too big whole when a smaller one fits once it is cancelled"
#[test]
fn a_stop_limit_a_market_stop_would_replace_is_its_own_reason() {
    for (side, trigger, limit) in [
        (PositionSide::Long, 59_500.0, 59_400.0),
        (PositionSide::Short, 60_500.0, 60_600.0),
    ] {
        let resting = |limit| {
            let stop = Order {
                extra: Some(OrderExtra {
                    stop_scope: None,
                    conditional_order_price: limit,
                    filled_in_placement_units: None,
                }),
                ..stop_order("sl", side, trigger, 0.0)
            };
            core_book(vec![open_position(side, 0.1, 60_000.0)], vec![stop])
        };
        let (book, market) = (resting(Some(limit)), resting(None));
        let options = AutoStopOptions::default();
        assert!(matches!(
            auto_stop_price(&market, side, &options),
            AutoStopOrRefused::Price(_)
        ));
        let stop_limit = AutoStopNone {
            reason: AutoStopNoneReason::StopLimit,
            blocked_by: None,
            min_stop_distance_percent: None,
        };
        assert_eq!(
            auto_stop_price(&book, side, &options),
            AutoStopOrRefused::None(stop_limit.clone()),
            "{side:?}"
        );
        for native_size in [0.01, 10.0] {
            let legs = [Leg {
                price: 60_000.0,
                native_size,
                market_filled: true,
                trigger: None,
            }];
            assert_eq!(
                auto_stop_opening(&book, side, &legs, &AutoStopOpeningOptions::default()),
                AutoStopOpening::None(stop_limit.clone()),
                "{side:?} {native_size}"
            );
        }
    }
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
    let mut state = state();
    let book = core_book(Vec::new(), Vec::new());
    let candidate = market_buy(60_000.0, 0.1);
    let decided = decide_enforced_risk_opening(
        &mut state,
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
    let mut state = state();
    let candidate = market_buy(60_000.0, 0.01);
    let decided = decide_enforced_risk_opening(
        &mut state,
        &book,
        &candidate,
        GateMode::Cap,
        true,
        // no venue named: no stop is counted on as still to come (TEAL-1049)
        OpeningOptions {
            exchange_name: None,
            ..options()
        },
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
    let mut state = state();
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
        &mut state,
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

// TS (enforcedRiskAutoStop.bracketProjection): "lists exact worlds with known stops equal to the
// resolved bracket, but rejects alternatives". The one change here that admits more.
#[test]
fn known_stops_repeating_the_bracket_keep_the_exact_walk_and_an_alternative_ends_it() {
    let loss = |known: Option<Vec<f64>>| {
        let mut book = core_book(
            vec![open_position(PositionSide::Long, 0.06, 60_000.0)],
            vec![
                stop_order("whole", PositionSide::Long, 58_542.0, 0.0),
                Order {
                    stop_loss: Some(58_931.75),
                    ..limit_entry("entry", PositionSide::Long, 59_190.5, 0.023)
                },
            ],
        );
        book.farthest_brackets.long = Some(58_931.75);
        book.known_stops_of = Some(Rc::new(move |order: &Rc<Order>| {
            (order.id == "entry").then(|| known.clone()).flatten()
        }));
        crate::read_enforced_risk_budget(&book, PositionSide::Long, None, None)
            .expect("a readable budget")
            .committed_loss
    };
    let exact = loss(None);
    assert!(exact < 100.0, "{exact}");
    assert_eq!(loss(Some(vec![58_931.75])), exact);
    assert_eq!(loss(Some(vec![58_931.75, 58_931.75])), exact);
    assert!(loss(Some(vec![58_931.75, 58_000.0])) > 100.0);
}

// TS (bracketProjection): "moves an entry by its row's stop only: a child stop row does not make its
// bracket movable"
#[test]
fn a_child_stop_row_does_not_make_its_entrys_bracket_movable() {
    let entry = limit_entry("entry", PositionSide::Long, 59_500.0, 0.01);
    let child = Order {
        parent_id: Some("entry".into()),
        ..stop_order("child", PositionSide::Long, 58_000.0, 0.01)
    };
    for leg in [
        child.clone(),
        Order {
            status: OrderStatus::Canceling,
            ..child.clone()
        },
        Order {
            order_type: OrderType::TakeProfit,
            price: 61_000.0,
            ..child.clone()
        },
        Order {
            symbol: "OTHER".into(),
            ..child.clone()
        },
        Order {
            price: f64::NAN,
            ..child.clone()
        },
    ] {
        let mut book = core_book(vec![], vec![entry.clone(), leg]);
        book.bracket_stop_of = Some(Rc::new(|order: &Rc<Order>| {
            (order.id == "entry").then_some(Some(58_000.0))
        }));
        let row = &book.orders[0];
        assert!(!auto_stop_entry_bracket_movable(
            &book,
            PositionSide::Long,
            row
        ));
        let moved = auto_stop_book(&book, PositionSide::Long, 59_000.0, None);
        assert!(Rc::ptr_eq(&moved.orders[0], row));
    }
    let shown = core_book(
        vec![],
        vec![
            Order {
                stop_loss: Some(58_000.0),
                ..entry
            },
            child,
        ],
    );
    let moved = auto_stop_book(&shown, PositionSide::Long, 59_000.0, None);
    assert_eq!(moved.orders[0].stop_loss, Some(59_000.0));
    assert_eq!(moved.orders[1].price, 59_000.0);
}

const OLD_STOP: f64 = 43_463.1;
const OWN_ENTRIES: [&str; 2] = ["e1", "e2"];

/// NX enforcedRiskAutoStop.addTightensEntries.test.ts `bookAt`: a 0.919 long with 1.038 resting in auto stop
/// loss's own entries. The rows show their stops at `shown`; the reservations still name `reserved`.
fn own_entries_book(shown: f64, reserved: &[f64]) -> Book {
    let entry = |id: &str, price, size| Order {
        stop_loss: Some(shown),
        client_order_id: Some(format!("tsaslentry1234567890{id}")),
        ..limit_entry(id, PositionSide::Long, price, size)
    };
    let mut book = core_book(
        vec![open_position(PositionSide::Long, 0.919, 44_512.0)],
        vec![
            Order {
                close: Some(true),
                client_order_id: Some("tsasl1234567890123456".into()),
                ..stop_order("whole", PositionSide::Long, shown, 0.0)
            },
            entry("e1", 44_200.0, 0.5),
            entry("e2", 44_000.0, 0.538),
        ],
    );
    book.reference_price = Some(44_535.0);
    let AccountPolicy::Enforced(policy) = &mut book.policy else {
        panic!("expected an enforced policy");
    };
    policy.max_loss = MaxLoss::Amount { value: 1_729.2 };
    book.farthest_brackets = PerSide {
        long: Some(OLD_STOP),
        short: None,
    };
    let own = |order: &Order| OWN_ENTRIES.contains(&order.id.as_str());
    let farthest = reserved.iter().copied().fold(f64::INFINITY, f64::min);
    book.bracket_stop_of = Some(Rc::new(move |order: &Rc<Order>| {
        own(order).then_some(Some(farthest))
    }));
    let reserved = reserved.to_vec();
    book.known_stops_of = Some(Rc::new(move |order: &Rc<Order>| {
        own(order).then(|| reserved.clone())
    }));
    book
}

fn decide_reported_add(book: &Book) -> OpeningDecision {
    decide_enforced_risk_opening(
        &mut state(),
        book,
        &market_buy(44_535.0, 0.136),
        GateMode::Cap,
        true,
        options(),
        &[],
        T0,
    )
}

fn sent_size(decision: &OpeningDecision) -> Option<f64> {
    match decision {
        OpeningDecision::Decision {
            outcome: Outcome::Sent(sent),
            ..
        } => Some(sent.native_size),
        _ => None,
    }
}

// TEAL-1049: the add is sent whole while its own stops still rest where they were, and once they moved
#[test]
fn an_add_is_sent_whole_before_and_after_the_stop_moves_for_it() {
    let sent = decide_reported_add(&own_entries_book(OLD_STOP, &[OLD_STOP]));
    let OpeningDecision::Decision {
        auto_stop: Some(at),
        ..
    } = &sent
    else {
        panic!("expected a priced add: {sent:?}");
    };
    assert!(at.price > OLD_STOP && at.price < 43_600.0);
    assert!((sent_size(&sent).expect("sent") - 0.136).abs() < 1e-9);
    let landed = decide_reported_add(&own_entries_book(at.price, &[OLD_STOP]));
    assert!((sent_size(&landed).expect("sent") - 0.136).abs() < 1e-9);
}

/// A 0.05 long nothing stops yet, and what an add to it answers on `venue` with `orders` resting.
fn add_beside(venue: &'static str, orders: Vec<Order>) -> OpeningDecision {
    let book = core_book(
        vec![open_position(PositionSide::Long, 0.05, 60_000.0)],
        orders,
    );
    decide_enforced_risk_opening(
        &mut state(),
        &book,
        &market_buy(60_000.0, 0.01),
        GateMode::Cap,
        true,
        OpeningOptions {
            exchange_name: Some(venue),
            ..options()
        },
        &[],
        T0,
    )
}

// TEAL-1049: a quick second add, sent before the first one's stop shows, is not refused for having none
#[test]
fn an_add_to_a_side_whose_first_stop_is_still_to_come_is_sent() {
    assert!(sent_size(&add_beside("bybit", vec![])).is_some());
    // a stop covering part of the side: the rest is still to come
    let part = Order {
        client_order_id: Some("tsasl1234567890123456".into()),
        ..stop_order("part", PositionSide::Long, 58_500.0, 0.02)
    };
    assert!(sent_size(&add_beside("bybit", vec![part])).is_some());
    // Orderly places none by itself, so none is counted on
    assert_eq!(sent_size(&add_beside("woofi", vec![])), None);
}

// the trader's Full stop holds the side's one slot: auto stop loss places none beside it, wherever it rests
#[test]
fn no_stop_is_counted_on_beside_the_traders_full_one() {
    let trader = Order {
        close: Some(true),
        ..stop_order("mine", PositionSide::Long, 50_000.0, 0.0)
    };
    assert_eq!(sent_size(&add_beside("okx", vec![trader])), None);
}

// TS (NX): "refuses, preview and send alike, while a hand edit leaves an entry two brackets it may carry"
#[test]
fn an_entry_that_may_carry_two_brackets_keeps_the_farther_one() {
    let nearer = 43_538.6;
    // the same brackets repeated are one bracket
    let one = own_entries_book(nearer, &[OLD_STOP, OLD_STOP]);
    let two = own_entries_book(nearer, &[OLD_STOP, nearer]);
    assert!(sent_size(&decide_reported_add(&one)).is_some());
    assert_eq!(sent_size(&decide_reported_add(&two)), None);
    let tightened = tightened_book(&state(), &two, ACCOUNT, PositionSide::Long, 43_600.0, T0);
    for i in [1, 2] {
        assert!(Rc::ptr_eq(&tightened.orders[i], &two.orders[i]));
    }
}

/// NX enforcedRiskAutoStop.attachedMove.test.ts: how an own entry's attached stop reaches the store.
#[derive(Clone, Copy, Debug)]
enum AttachedShape {
    /// A row attached to the entry, beside the entry's own `stop_loss`.
    Row,
    /// Only the entry's own row.
    EntryOnly,
    /// A row of its own with no parent, as the engine reports Hyperliquid: only the reservation knows.
    Separate,
}

fn attached_book(shape: AttachedShape) -> Book {
    let mut book = own_entries_book(OLD_STOP, &[OLD_STOP]);
    let child = |id: &str, size| Order {
        client_order_id: Some(format!("tsaslchild1234567890{id}")),
        ..stop_order(&format!("{id}-stop"), PositionSide::Long, OLD_STOP, size)
    };
    for (id, size) in [("e1", 0.5), ("e2", 0.538)] {
        match shape {
            AttachedShape::Row => book.orders.push(Rc::new(Order {
                parent_id: Some(id.into()),
                client_order_id: None,
                ..child(id, size)
            })),
            AttachedShape::EntryOnly => {}
            AttachedShape::Separate => book.orders.push(Rc::new(child(id, size))),
        }
    }
    if matches!(shape, AttachedShape::Separate) {
        for order in &mut book.orders {
            if OWN_ENTRIES.contains(&order.id.as_str()) {
                *order = Rc::new(Order {
                    stop_loss: None,
                    ..(**order).clone()
                });
            }
        }
    }
    book
}

fn decide_on(book: &Book, venue: &'static str) -> OpeningDecision {
    decide_enforced_risk_opening(
        &mut state(),
        book,
        &market_buy(44_535.0, 0.136),
        GateMode::Cap,
        true,
        OpeningOptions {
            exchange_name: Some(venue),
            // on current lists BloFin's unfilled entries hold nothing (TEAL-1075), tested apart below
            lists_current: venue != "blofin",
            ..options()
        },
        &[],
        T0,
    )
}

const HELD: [(&str, AutoStopRefusalReason); 8] = [
    ("hyperliquid", AutoStopRefusalReason::AttachedStop),
    ("bitrue", AutoStopRefusalReason::AttachedStop),
    ("coinbase", AutoStopRefusalReason::AttachedStop),
    ("lighter", AutoStopRefusalReason::AttachedStop),
    ("mexc", AutoStopRefusalReason::AttachedStopUnread),
    ("bitunix", AutoStopRefusalReason::AttachedStopUnread),
    ("blofin", AutoStopRefusalReason::AttachedStopUnread),
    ("kucoin", AutoStopRefusalReason::AttachedStopUnread),
];

// TS (NX): "refuses the add before anything is sent, as the ticket says"
#[test]
fn an_add_is_refused_where_an_entrys_attached_stop_cannot_follow() {
    for shape in [
        AttachedShape::Row,
        AttachedShape::EntryOnly,
        AttachedShape::Separate,
    ] {
        let book = attached_book(shape);
        for (venue, held_by) in HELD {
            let decided = decide_on(&book, venue);
            let OpeningDecision::Refuse { reason, message } = &decided else {
                panic!("{shape:?} on {venue}: {decided:?}");
            };
            assert_eq!(*reason, held_by, "{venue}");
            assert_eq!(
                message.text,
                match held_by {
                    AutoStopRefusalReason::AttachedStop =>
                        "Not sent. Auto stop loss could not tighten the stop for this order first (this venue \
                         cannot move an attached stop without cancelling it first). The stop is unchanged.",
                    _ =>
                        "Not sent. Your stop couldn’t be moved, so this add would risk more than your max loss.",
                }
            );
        }
    }
    // the control: a venue that moves it admits the same add
    let movable = decide_on(&attached_book(AttachedShape::EntryOnly), "bybit");
    assert!(sent_size(&movable).is_some());
}

/// [`attached_book`] as BloFin's engine lists it: each entry's stop only on a reduce-only
/// `<entry>__stop_loss` row, folded into its entry as a host does; the side's own whole stop has size 0.
fn blofin_book(change: impl Fn(&mut Order)) -> Book {
    let mut book = attached_book(AttachedShape::Separate);
    let rows: Vec<Rc<Order>> = book
        .orders
        .iter()
        .map(|order| {
            let mut row = (**order).clone();
            if let Some(entry) = OWN_ENTRIES
                .iter()
                .find(|entry| row.id == format!("{entry}-stop"))
            {
                row.id = format!("{entry}__stop_loss");
                row.parent_id = Some((*entry).into());
                row.client_order_id = None;
            }
            if row.id == "whole" {
                row.close = None;
            }
            change(&mut row);
            Rc::new(row)
        })
        .collect();
    book.orders = crate::attached_legs::fold_attached_legs(&rows);
    book
}

fn decide_on_blofin(book: &Book, lists_current: bool) -> OpeningDecision {
    decide_enforced_risk_opening(
        &mut state(),
        book,
        &market_buy(44_535.0, 0.136),
        GateMode::Cap,
        true,
        OpeningOptions {
            exchange_name: Some("blofin"),
            lists_current,
            ..options()
        },
        &[],
        T0,
    )
}

fn held_unread(decision: &OpeningDecision) -> bool {
    matches!(
        decision,
        OpeningDecision::Refuse {
            reason: AutoStopRefusalReason::AttachedStopUnread,
            ..
        }
    )
}

// TEAL-1075: BloFin edits the stop of an entry nothing has filled in place, so it follows the add as on Bybit
#[test]
fn an_add_beside_an_unfilled_blofin_entry_is_sent() {
    let decided = decide_on_blofin(&blofin_book(|_| {}), true);
    let sent = sent_size(&decided).unwrap_or_else(|| panic!("{decided:?}"));
    assert!((sent - 0.136).abs() < 1e-9);
}

#[test]
fn an_add_on_blofin_is_refused_where_a_stop_may_not_follow() {
    let unfilled = blofin_book(|_| {});
    assert!(held_unread(&decide_on_blofin(&unfilled, false)), "lists");

    // BloFin moves a part-filled entry's stop only by cancelling the entry
    let part_filled = blofin_book(|row| {
        if row.id == "e1" {
            (row.filled, row.remaining) = (0.1, 0.4);
        }
    });
    let decided = decide_on_blofin(&part_filled, true);
    assert_eq!(sent_size(&decided), None, "{decided:?}");
    assert!(held_unread(&decided), "{decided:?}");

    for status in [
        OrderStatus::Creating,
        OrderStatus::Updating,
        OrderStatus::Canceling,
    ] {
        let unsettled = blofin_book(|row| {
            if row.id == "e1" {
                row.status = status;
            }
        });
        let decided = decide_on_blofin(&unsettled, true);
        assert_eq!(sent_size(&decided), None, "{status:?}: {decided:?}");
    }

    // the engine lists no stop row for the entry: only the reservation names it
    let mut unlisted = blofin_book(|_| {});
    for order in &mut unlisted.orders {
        if order.id == "e1" {
            *order = Rc::new(Order {
                stop_loss: None,
                ..(**order).clone()
            });
        }
    }
    let decided = decide_on_blofin(&unlisted, true);
    assert!(held_unread(&decided), "{decided:?}");
}

// a part fill has no working stop of its own there, so only the side's whole stop covers it
#[test]
fn an_add_on_blofin_needs_the_sides_own_whole_stop() {
    let sized = blofin_book(|row| {
        if row.id == "whole" {
            (row.amount, row.remaining) = (0.919, 0.919);
        }
    });
    let decided = decide_on_blofin(&sized, true);
    assert!(held_unread(&decided), "a sized stop: {decided:?}");

    let mut none = blofin_book(|_| {});
    none.orders.retain(|order| order.id != "whole");
    let decided = decide_on_blofin(&none, true);
    assert!(held_unread(&decided), "none yet: {decided:?}");

    let mut flat = blofin_book(|_| {});
    flat.positions = Vec::new();
    let AccountPolicy::Enforced(policy) = &mut flat.policy else {
        panic!("expected an enforced policy");
    };
    policy.max_loss = MaxLoss::Amount { value: 700.0 };
    let decided = decide_on_blofin(&flat, true);
    assert!(held_unread(&decided), "no position: {decided:?}");
}

// TS (NX): "sends a second market add" / "still refuses it once a limit entry rests beside that row".
// A market entry's stop is the position's once it fills, so its row before the fill holds nothing.
#[test]
fn a_market_order_listed_before_it_fills_holds_no_attached_stop() {
    let as_market = |book: &mut Book, ids: &[&str]| {
        for order in &mut book.orders {
            if ids.contains(&order.id.as_str()) {
                *order = Rc::new(Order {
                    order_type: OrderType::Market,
                    ..(**order).clone()
                });
            }
        }
    };
    for shape in [AttachedShape::Row, AttachedShape::EntryOnly] {
        for (venue, held_by) in HELD {
            let mut book = attached_book(shape);
            as_market(&mut book, &OWN_ENTRIES);
            assert!(
                own_attached_stops(&state(), &book, options().account, PositionSide::Long, T0)
                    .is_empty(),
                "{shape:?} on {venue}"
            );
            assert!(
                !matches!(decide_on(&book, venue), OpeningDecision::Refuse { reason, .. } if reason == held_by),
                "{shape:?} on {venue}"
            );
            // the limit entry left beside it still holds its own
            let mut mixed = attached_book(shape);
            as_market(&mut mixed, &OWN_ENTRIES[..1]);
            assert!(
                matches!(decide_on(&mixed, venue), OpeningDecision::Refuse { reason, .. } if reason == held_by),
                "{shape:?} on {venue}"
            );
        }
    }
}

// TS (NX): "gives the trader's own stop as the reason where a trader's entry is what blocks"
#[test]
fn the_venue_is_not_named_where_the_order_is_refused_with_the_stops_moved_too() {
    for shape in [
        AttachedShape::Row,
        AttachedShape::EntryOnly,
        AttachedShape::Separate,
    ] {
        let mut book = attached_book(shape);
        // the trader's own entry, whose far stop no tighten moves
        book.orders.push(Rc::new(Order {
            stop_loss: Some(30_000.0),
            ..limit_entry("theirs", PositionSide::Long, 44_100.0, 0.2)
        }));
        for (venue, held_by) in HELD {
            let decided = decide_on(&book, venue);
            assert_eq!(sent_size(&decided), None);
            assert!(
                !matches!(decided, OpeningDecision::Refuse { reason, .. } if reason == held_by),
                "{shape:?} on {venue}"
            );
        }
    }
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
fn add_book(side: PositionSide) -> Book {
    core_book(
        vec![open_position(side, 0.05, 60_000.0)],
        vec![stop_order(
            "stop",
            side,
            if side == PositionSide::Long {
                59_000.0
            } else {
                61_000.0
            },
            0.05,
        )],
    )
}

fn price_add(book: &Book, side: PositionSide, size: f64) -> AutoStopOpening {
    auto_stop_opening(
        book,
        side,
        &market_buy(60_000.0, size).legs,
        &AutoStopOpeningOptions::default(),
    )
}

#[test]
fn caps_long_and_short_adds_at_default_distance() {
    for (side, floor) in [
        (PositionSide::Long, 59_700.0),
        (PositionSide::Short, 60_300.0),
    ] {
        let AutoStopOpening::Price(at) = price_add(&add_book(side), side, 0.8) else {
            panic!("a smaller add fits");
        };
        assert!(at.sent_size > 0.0 && at.sent_size < at.requested_size);
        assert_eq!(at.price, floor);
        assert_eq!(at.min_stop_distance_percent, Some(0.5));
    }
}

#[test]
fn admitted_adds_respect_default_distance() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let book = add_book(side);
        for lots in 1..=1_000 {
            if let AutoStopOpening::Price(at) = price_add(&book, side, f64::from(lots) / 1_000.0) {
                let distance = match side {
                    PositionSide::Long => 60_000.0 - at.price,
                    PositionSide::Short => at.price - 60_000.0,
                };
                assert!(distance >= 300.0, "{side:?} {lots} lots: {at:?}");
            }
        }
    }
}

#[test]
fn host_names_the_distance_when_it_caps_an_add() {
    let side = PositionSide::Long;
    let book = core_book(
        vec![open_position(side, 0.05, 60_000.0)],
        vec![stop_order("stop", side, 59_000.0, 0.05)],
    );
    let decision = decide_enforced_risk_opening(
        &mut state(),
        &book,
        &market_buy(60_000.0, 0.8),
        GateMode::Cap,
        true,
        OpeningOptions { ..options() },
        &[],
        T0,
    );
    let OpeningDecision::Decision {
        outcome: Outcome::Sent(_),
        worded: Some(message),
        ..
    } = decision
    else {
        panic!("expected an admitted cap with wording: {decision:?}");
    };
    assert_eq!(
        message.text,
        "Size capped: the stop would be closer than 0.5% from price."
    );
}

fn with_floor(mut book: Book, percent: f64) -> Book {
    let AccountPolicy::Enforced(policy) = &mut book.policy else {
        panic!("expected an enforced policy");
    };
    policy.min_stop_distance_percent = Some(percent);
    book
}

// TEAL-844: where no lot fits at the floor and the smallest fits without it, the no-fit names the floor
#[test]
fn a_floor_that_leaves_no_lot_names_itself_on_the_no_fit() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let result = price_add(&with_floor(add_book(side), 50.0), side, 0.8);
        assert_eq!(
            result,
            AutoStopOpening::None(AutoStopNone {
                reason: AutoStopNoneReason::NoFit,
                blocked_by: None,
                min_stop_distance_percent: Some(50.0),
            }),
            "{side:?}"
        );
        assert!(matches!(
            price_add(&with_floor(add_book(side), 1e-9), side, 0.001),
            AutoStopOpening::Price(_)
        ));
    }
}

/// A long 0.4 @ 60,000 under auto stop loss's own stop: at the 0.5% floor (59,700) it alone loses
/// 120, past the max loss of 100; one lot fits nearer.
fn floor_over_max_loss_book(trader_stop: Option<f64>) -> Book {
    let side = PositionSide::Long;
    let mut orders = vec![Order {
        client_order_id: Some("tsaslownaaaaaaaaaaaaaa".into()),
        ..stop_order("ours", side, 59_000.0, 0.0)
    }];
    orders.extend(trader_stop.map(|price| stop_order("theirs", side, price, 0.0)));
    core_book(vec![open_position(side, 0.4, 60_000.0)], orders)
}

fn decide_floor_add(book: &Book) -> OpeningDecision {
    decide_enforced_risk_opening(
        &mut state(),
        book,
        &market_buy(60_000.0, 0.001),
        GateMode::Cap,
        true,
        options(),
        &[],
        T0,
    )
}

// TEAL-844 (TS: maxLoss 1.9 at a 2% floor): the floor's own price puts the trade over its max loss.
// The search keeps the gate's refusal there, naming the floor, since the smallest add fits without it.
#[test]
fn a_trade_over_its_max_loss_at_the_floor_keeps_the_refusal_and_names_the_floor() {
    let book = floor_over_max_loss_book(None);
    let legs = market_buy(60_000.0, 0.001).legs;
    let result = auto_stop_opening(
        &book,
        PositionSide::Long,
        &legs,
        &AutoStopOpeningOptions::default(),
    );
    let AutoStopOpening::Refused(refused) = &result else {
        panic!("expected the gate's refusal at the floor: {result:?}");
    };
    assert_eq!(refused.price, 59_700.0);
    assert!(TRADE_ROOM_REFUSALS.contains(&refused.reason), "{result:?}");
    assert_eq!(refused.min_stop_distance_percent, Some(0.5));
    // autoStopPrice returns the same refusal without the floor
    let priced = auto_stop_price(
        &book,
        PositionSide::Long,
        &AutoStopOptions {
            candidate_legs: Some(legs),
            ..AutoStopOptions::default()
        },
    );
    let AutoStopOrRefused::Refused(priced) = priced else {
        panic!("expected the same refusal from autoStopPrice: {priced:?}");
    };
    assert_eq!(priced.min_stop_distance_percent, None);
}

// B-F1 of #4414: the host still decides a floor refusal on the real book; it names the floor only
// where the gate refuses there
#[test]
fn host_names_the_distance_only_where_the_gate_refuses_at_it() {
    let decision = decide_floor_add(&floor_over_max_loss_book(None));
    let OpeningDecision::Decision {
        outcome: Outcome::NotSent(_),
        worded: Some(message),
        ..
    } = &decision
    else {
        panic!("expected the gate's refusal, worded: {decision:?}");
    };
    assert_eq!(
        message.key,
        "trade.enforced-risk-runtime-auto-no-fit-distance"
    );
    assert_eq!(
        message.text,
        "Not sent. Even the smallest size of this order would put the stop closer than 0.5% from price."
    );
}

// Review B of #4414: a refuse-mode cap found a size that fits, and the gate's own reasons keep
// their wording; only a plain refusal at the floor is worded as the floor's
#[test]
fn a_floor_refusal_is_worded_as_the_floors_only_where_the_gate_refuses() {
    let cap = Outcome::NotSent(NotSentOutcome {
        send: Literal,
        decision: Decision::Cap(CapDecision {
            reducing_size: 0.0,
            opening_size: 0.1,
            available_size: 0.05,
            committed_loss: 90.0,
            max_loss: 100.0,
        }),
        message: "core".into(),
        message_info: None,
    });
    assert_eq!(refused_wording(&cap, Some(0.5)), None);
    assert_eq!(
        refused_wording(&refused(Refusal::NoStop, None), Some(0.5)),
        auto_stop_wording(&refused(Refusal::NoStop, None))
    );
    assert!(auto_stop_wording(&refused(Refusal::NoStop, None)).is_some());
    assert_eq!(
        refused_wording(&refused(Refusal::ExceedsMaxLoss, None), Some(0.5)),
        Some(messages::auto_no_fit_distance(0.5))
    );
    assert_eq!(
        refused_wording(&refused(Refusal::ExceedsMaxLoss, None), None),
        None
    );
    assert_eq!(
        refused_wording(&refused(Refusal::OverRisked, None), Some(0.5)),
        Some(messages::auto_no_fit_distance(0.5))
    );
    // auto stop loss's own reasons keep their words
    for reason in [Refusal::NotFullyStopped, Refusal::RestingNeedsStop] {
        let worded = auto_stop_wording(&refused(reason, None));
        assert!(worded.is_some(), "{reason:?}");
        assert_eq!(refused_wording(&refused(reason, None), Some(0.5)), worded);
    }
    // review A of #4414: the gate's other refusals on the real book are not the floor's
    for reason in [
        Refusal::PastMarket,
        Refusal::UnknownBracket,
        Refusal::BeyondLastStop,
        Refusal::UnknownSize,
        Refusal::NoPrice,
    ] {
        assert_eq!(
            refused_wording(&refused(reason, None), Some(0.5)),
            None,
            "{reason:?}"
        );
    }
}

// Review A of #4414: the core refuses at the floor over the max loss, but on the real book the
// trader's stop sits past the market; the gate's own message and its metadata stand
#[test]
fn a_traders_stop_past_the_market_keeps_the_gates_refusal() {
    for mode in [GateMode::Cap, GateMode::Refuse] {
        let book = floor_over_max_loss_book(Some(60_500.0));
        let decision = decide_enforced_risk_opening(
            &mut state(),
            &book,
            &market_buy(60_000.0, 0.001),
            mode,
            true,
            options(),
            &[],
            T0,
        );
        let OpeningDecision::Decision {
            outcome: Outcome::NotSent(not_sent),
            worded,
            ..
        } = &decision
        else {
            panic!("{mode:?}: expected the gate's refusal: {decision:?}");
        };
        assert!(
            matches!(&not_sent.decision, Decision::Refuse(refuse) if refuse.reason == Refusal::PastMarket),
            "{mode:?}: {decision:?}"
        );
        assert_eq!(worded, &None, "{mode:?}");
        assert!(not_sent.message_info.is_some(), "{mode:?}: {decision:?}");
        assert!(!not_sent.message.contains("closer than"), "{mode:?}");
    }
}

#[test]
fn a_floor_refusal_is_decided_again_with_the_traders_stops() {
    // the trader's whole stop at 0.3% (59,820) is back in the book the gate decides on
    let refused_loss = |decision: &OpeningDecision| match decision {
        OpeningDecision::Decision {
            outcome: Outcome::NotSent(not_sent),
            candidate,
            ..
        } => {
            assert_eq!(candidate.attached_stop, Some(59_700.0));
            let Decision::Refuse(refuse) = &not_sent.decision else {
                panic!("expected the gate's refusal: {decision:?}");
            };
            refuse.committed_loss
        }
        _ => panic!("expected the gate's own decision at the floor: {decision:?}"),
    };
    let with_trader = refused_loss(&decide_floor_add(&floor_over_max_loss_book(Some(59_820.0))));
    let without = refused_loss(&decide_floor_add(&floor_over_max_loss_book(None)));
    assert!(
        with_trader < without,
        "the trader's stop was not read: {with_trader:?} against {without:?}"
    );
}

// Codex review of #4414 (CX-F1): the trader's Full stop at 59,000 is put back on the real book,
// where the position alone loses 400: no nearer stop helps, so the gate's own refusal stands
#[test]
fn a_traders_full_stop_keeps_the_gates_refusal_at_the_floor() {
    let book = core_book(
        vec![open_position(PositionSide::Long, 0.4, 60_000.0)],
        vec![crate::host::fixtures::full("f", 59_000.0)],
    );
    let candidate = Candidate {
        legs: vec![Leg {
            price: 59_999.0,
            native_size: 0.001,
            market_filled: false,
            trigger: None,
        }],
        ..market_buy(60_000.0, 0.001)
    };
    let decision = decide_enforced_risk_opening(
        &mut state(),
        &book,
        &candidate,
        GateMode::Cap,
        true,
        options(),
        &[],
        T0,
    );
    let OpeningDecision::Decision {
        outcome: Outcome::NotSent(not_sent),
        worded,
        ..
    } = &decision
    else {
        panic!("expected the gate's refusal: {decision:?}");
    };
    assert!(
        !worded.as_ref().is_some_and(
            |message| message.key == "trade.enforced-risk-runtime-auto-no-fit-distance"
        ),
        "{decision:?}"
    );
    assert!(!not_sent.message.contains("closer than"), "{decision:?}");
}

// Codex review of #4414 (CX-F3): a search cut short by its probe cap does not blame the floor
// while one lot fits under it
#[test]
fn the_probe_cap_does_not_blame_the_floor() {
    // lots of 0.1: at the floor (59,700) one lot adds 30 to the position's 15, two add 60
    let mut book = add_book(PositionSide::Long);
    book.lot_step = Some(0.1);
    let AccountPolicy::Enforced(policy) = &mut book.policy else {
        panic!("expected an enforced policy");
    };
    policy.max_loss = MaxLoss::Amount { value: 60.0 };
    assert!(matches!(
        price_add(&book, PositionSide::Long, 0.1),
        AutoStopOpening::Price(_)
    ));
    assert!(!matches!(
        price_add(&book, PositionSide::Long, 0.2),
        AutoStopOpening::Price(at) if at.sent_size > 0.15
    ));
    assert_eq!(
        price_add(&book, PositionSide::Long, 2f64.powi(33) * 0.1),
        AutoStopOpening::None(AutoStopNone {
            reason: AutoStopNoneReason::NoFit,
            blocked_by: None,
            min_stop_distance_percent: None,
        })
    );
}

/// A long 0.05 @ 60,000 whose 74% floor rounds to no price: 26% of 60,000 is 15,600, below one
/// 20,000 tick.
fn rounds_away_book() -> Book {
    let mut book = with_floor(add_book(PositionSide::Long), 74.0);
    book.ctx.market.precision.price = 20_000.0;
    let AccountPolicy::Enforced(policy) = &mut book.policy else {
        panic!("expected an enforced policy");
    };
    policy.max_loss = MaxLoss::Amount { value: 10_000.0 };
    book
}

// Review of #4414 at 7480589: the floor that rounds to no price gives the search no tick, so no
// caller can refuse at price 0
#[test]
fn a_floor_that_rounds_to_no_price_gives_no_nearest_tick() {
    let book = rounds_away_book();
    assert_eq!(
        crate::core::auto_stop::search_auto_stop(
            &book,
            PositionSide::Long,
            &AutoStopOptions {
                candidate_legs: Some(market_buy(60_000.0, 0.8).legs),
                ..AutoStopOptions::default()
            },
            false,
            false,
            true,
        ),
        crate::core::auto_stop::SearchedAutoStop::None {
            reason: AutoStopNoneReason::NoFit,
            blocked_by: None,
            nearest: None,
            min_stop_distance_percent: Some(74.0),
        }
    );
    // a direct caller whose order closes part of the side first: its close-only answer has no tick
    let result = auto_stop_opening(
        &book,
        PositionSide::Long,
        &market_buy(60_000.0, 0.8).legs,
        &AutoStopOpeningOptions {
            candidate: Some(CandidateHead {
                side: OrderSide::Sell,
                reduce_only: None,
                closes_position: None,
                position_side: None,
            }),
            ..AutoStopOpeningOptions::default()
        },
    );
    assert_eq!(
        result,
        AutoStopOpening::None(AutoStopNone {
            reason: AutoStopNoneReason::NoFit,
            blocked_by: None,
            min_stop_distance_percent: None,
        })
    );
}

// Codex review of #4414 (CX-F2): a binding floor that rounds to no price still names itself
#[test]
fn a_floor_that_rounds_to_no_price_names_itself() {
    let book = rounds_away_book();
    assert_eq!(
        price_add(&book, PositionSide::Long, 0.8),
        AutoStopOpening::None(AutoStopNone {
            reason: AutoStopNoneReason::NoFit,
            blocked_by: None,
            min_stop_distance_percent: Some(74.0),
        })
    );
}

// the host words a floor no-fit as the floor's, as a final refusal
#[test]
fn host_words_a_floor_no_fit() {
    let side = PositionSide::Long;
    let ours = Order {
        client_order_id: Some("tsaslownaaaaaaaaaaaaaa".into()),
        ..stop_order("ours", side, 59_000.0, 0.0)
    };
    let book = with_floor(
        core_book(vec![open_position(side, 0.05, 60_000.0)], vec![ours]),
        50.0,
    );
    let decision = decide_enforced_risk_opening(
        &mut state(),
        &book,
        &market_buy(60_000.0, 0.8),
        GateMode::Cap,
        true,
        options(),
        &[],
        T0,
    );
    let OpeningDecision::Refuse { reason, message } = &decision else {
        panic!("expected a final no-fit: {decision:?}");
    };
    assert_eq!(*reason, AutoStopRefusalReason::NoFit);
    assert_eq!(message, &messages::auto_no_fit_distance(50.0));
}

// Codex review of #4414 (CX-F4): a 74% floor that rounds to no price, beside the trader's Full stop
// at 1 where the position alone loses 4 of 3.5: the core names the floor on its own book, but no
// nearer stop helps on the real one, so the no-fit keeps its own words
#[test]
fn a_traders_full_stop_keeps_the_no_fit_generic_where_the_floor_rounds_away() {
    let mut book = with_floor(
        core_book(
            vec![open_position(PositionSide::Long, 2.0, 3.0)],
            vec![crate::host::fixtures::full("f", 1.0)],
        ),
        74.0,
    );
    book.ctx.market.precision = Precision {
        amount: 1.0,
        price: 1.0,
    };
    book.ctx.market.taker_fee = Some(0.0);
    book.reference_price = Some(3.0);
    book.lot_step = Some(1.0);
    let AccountPolicy::Enforced(policy) = &mut book.policy else {
        panic!("expected an enforced policy");
    };
    policy.max_loss = MaxLoss::Amount { value: 3.5 };
    policy.buffer_bps = 0.0;
    let decision = decide_enforced_risk_opening(
        &mut state(),
        &book,
        &market_buy(3.0, 1.0),
        GateMode::Cap,
        true,
        options(),
        &[],
        T0,
    );
    let OpeningDecision::Refuse { reason, message } = &decision else {
        panic!("expected a final no-fit: {decision:?}");
    };
    assert_eq!(*reason, AutoStopRefusalReason::NoFit);
    assert_eq!(message, &messages::auto_no_fit());
}

#[test]
fn configured_floor_rounds_away_from_market_on_both_sides() {
    for (side, expected) in [
        (PositionSide::Long, 59_668.0),
        (PositionSide::Short, 60_333.0),
    ] {
        let mut book = add_book(side);
        book.ctx.market.precision.price = 7.0;
        let AccountPolicy::Enforced(policy) = &mut book.policy else {
            panic!("expected an enforced policy");
        };
        policy.min_stop_distance_percent = Some(0.55);
        let AutoStopOpening::Price(at) = price_add(&book, side, 0.8) else {
            panic!("a smaller add fits");
        };
        assert_eq!(at.price, expected);
        assert_eq!(at.min_stop_distance_percent, Some(0.55));
    }
}

#[test]
fn an_add_whose_floor_is_inside_liquidation_is_not_sized_down() {
    // TS autoStopOpening sizes only a `noFit`: an add that fits its max loss at the floor but moves
    // liquidation past the floor's buffer is refused as `liquidation`, though a smaller add would fit
    let side = PositionSide::Long;
    let liquidation_price = Some(59_400.0);
    let book = add_book(side);
    let legs = market_buy(60_150.0, 0.1).legs;
    let fits = auto_stop_opening(&book, side, &legs, &AutoStopOpeningOptions::default());
    assert!(
        matches!(&fits, AutoStopOpening::Price(at) if at.sent_size == at.requested_size),
        "{fits:?}"
    );
    let result = auto_stop_opening(
        &book,
        side,
        &legs,
        &AutoStopOpeningOptions {
            liquidation_price,
            ..AutoStopOpeningOptions::default()
        },
    );
    assert_eq!(
        result,
        AutoStopOpening::None(AutoStopNone {
            reason: AutoStopNoneReason::Liquidation,
            blocked_by: None,
            min_stop_distance_percent: None,
        })
    );
}

#[test]
fn a_floor_past_the_venue_band_is_the_stop() {
    // TS searchAutoStop clamps to the floor, as to an entry resting past the band; the venue answers it
    let side = PositionSide::Long;
    let mut book = add_book(side);
    book.auto_stop_max_adverse_move_bps = Some(PerSide {
        long: Some(10.0),
        short: None,
    });
    let AutoStopOpening::Price(at) = price_add(&book, side, 0.8) else {
        panic!("a smaller add fits at the floor");
    };
    assert_eq!(at.price, 59_700.0);
    assert!(at.sent_size > 0.0 && at.sent_size < at.requested_size);
    let decision = decide_enforced_risk_opening(
        &mut state(),
        &book,
        &market_buy(60_000.0, 0.8),
        GateMode::Cap,
        true,
        OpeningOptions { ..options() },
        &[],
        T0,
    );
    let OpeningDecision::Decision {
        outcome: Outcome::Sent(_),
        candidate,
        ..
    } = decision
    else {
        panic!("expected the capped add to be sent with its floor stop: {decision:?}");
    };
    assert_eq!(candidate.attached_stop, Some(59_700.0));
}

#[test]
fn a_floor_on_the_tick_is_not_pushed_a_tick_out() {
    // TEAL-828: 0.5% of 2.2 is a whole 11 ticks, which floating point lands just off the grid
    for (side, floor) in [(PositionSide::Short, 2.211), (PositionSide::Long, 2.189)] {
        let mut book = add_book(side);
        book.reference_price = Some(2.2);
        book.ctx.market.precision.price = 0.001;
        assert_eq!(auto_stop_add_floor(&book, side), Some((floor, 0.5)));
    }
}

// TEAL-858: one lot is probed past every entry the core's search walks past, not the order's legs
// alone. A long 2 @ 100 under its own whole stop, max loss 13, a 10% floor (90), a buy of 1 at 97
// already working and a new one at 99: at 96 everything fits (8 + 1 + 3), where a probe at 98
// strands the buy at 97 and the floor's refusal reads as generic. The buy at 97 rests as an order
// row or as a reserved entry, its bracket unread either way (the record puts it at 96).
#[test]
fn the_floor_probe_walks_past_resting_entries() {
    let side = PositionSide::Long;
    let ours = Order {
        client_order_id: Some("tsaslownaaaaaaaaaaaaaa".into()),
        ..stop_order("ours", side, 89.0, 0.0)
    };
    let floor_book = |orders: Vec<Order>| {
        let mut book = with_floor(
            core_book(vec![open_position(side, 2.0, 100.0)], orders),
            10.0,
        );
        book.ctx.market.precision = Precision {
            amount: 1.0,
            price: 1.0,
        };
        book.ctx.market.taker_fee = Some(0.0);
        book.reference_price = Some(100.0);
        book.lot_step = Some(1.0);
        book.farthest_brackets.long = Some(96.0);
        let AccountPolicy::Enforced(policy) = &mut book.policy else {
            panic!("expected an enforced policy");
        };
        policy.max_loss = MaxLoss::Amount { value: 13.0 };
        policy.buffer_bps = 0.0;
        book
    };
    let resting_row = floor_book(vec![ours.clone(), limit_entry("resting", side, 97.0, 1.0)]);
    let mut reserved = floor_book(vec![ours]);
    reserved.extra_entries = Some(vec![Rc::new(WorkingEntry {
        price: 97.0,
        native_size: 1.0,
        market_filled: false,
        trigger: None,
        side: OrderSide::Buy,
        id: None,
        stop: None,
        known_stops: None,
        bracket_unread: true,
        close_only: false,
        filled: false,
        worst_fill: None,
        latest_rest: None,
        alternate_terms: false,
    })]);
    let candidate = Candidate {
        legs: vec![Leg {
            price: 99.0,
            native_size: 1.0,
            market_filled: false,
            trigger: None,
        }],
        ..market_buy(99.0, 1.0)
    };
    for (name, book) in [("resting row", resting_row), ("reserved entry", reserved)] {
        let decision = decide_enforced_risk_opening(
            &mut state(),
            &book,
            &candidate,
            GateMode::Cap,
            true,
            options(),
            &[],
            T0,
        );
        let message = match &decision {
            OpeningDecision::Refuse { message, .. } => Some(message),
            OpeningDecision::Decision { worded, .. } => worded.as_ref(),
        };
        assert_eq!(
            message,
            Some(&messages::auto_no_fit_distance(10.0)),
            "{name}: {decision:?}"
        );
    }
}

// TEAL-1043: TS answers "not past" for a book that cannot say; the verdict keeps the two apart
#[test]
fn a_book_that_cannot_say_gives_no_verdict() {
    let mut known = crate::host::fixtures::book(&[], MaxLoss::Amount { value: 100.0 });
    known.ctx.market.taker_fee = Some(0.0005);
    let positioned = |change: fn(&mut Book)| {
        let mut book = known.clone();
        book.positions = vec![crate::host::fixtures::long(0.1).position];
        change(&mut book);
        book
    };
    let judge = |book: &Book| judge_max_loss_alone(&CorePricing, book, PositionSide::Long);
    assert_eq!(judge(&positioned(|_| {})), Some(false));
    assert_eq!(
        judge(&positioned(|book| book.reference_price = Some(55_000.0))),
        Some(true)
    );
    let unknowns: [fn(&mut Book); 3] = [
        |book| book.reference_price = None,
        |book| book.positions_loaded = false,
        |book| book.positions = Vec::new(),
    ];
    for unknown in unknowns {
        let book = positioned(unknown);
        assert_eq!(judge(&book), None);
        assert!(!past_max_loss_alone(&book, PositionSide::Long), "as TS");
    }
}

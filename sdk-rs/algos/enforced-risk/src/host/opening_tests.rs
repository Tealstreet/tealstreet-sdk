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
        min_stop_distance_pct: crate::settings::DEFAULT_MIN_STOP_DISTANCE_PCT,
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
            reason: AutoStopNoneReason::NoFit | AutoStopNoneReason::PastMaxLoss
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
            reason: AutoStopNoneReason::Unknown | AutoStopNoneReason::PastMaxLoss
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
            auto_stop_refusal(reason, "BTCUSDT", PositionSide::Short, 0.5),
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
    let core = auto_stop_book(&book, PositionSide::Long, price);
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

#[test]
fn minimum_distance_caps_adds_across_tick_sizes_and_rounding_edges() {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../parity/minimumStopDistanceCases.json")).unwrap();
    for tick in fixtures["ticks"].as_array().unwrap() {
        let tick = tick.as_f64().unwrap();
        for offset in fixtures["offsets"].as_array().unwrap() {
            let reference = f64::max(100.0, tick * 20_000.0) + offset.as_f64().unwrap() * tick;
            for side in [PositionSide::Long, PositionSide::Short] {
                for scene in fixtures["scenes"].as_array().unwrap() {
                    let name = scene["name"].as_str().unwrap();
                    let requested = scene["requestedSize"].as_f64().unwrap();
                    let lot = scene["lot"].as_f64().unwrap();
                    let mut book = core_book(
                        vec![open_position(side, 1.0, reference)],
                        vec![stop_order(
                            "auto",
                            side,
                            reference
                                * if side == PositionSide::Long {
                                    0.95
                                } else {
                                    1.05
                                },
                            0.0,
                        )],
                    );
                    book.reference_price = Some(reference);
                    book.ctx.market.precision = Precision {
                        price: tick,
                        amount: lot,
                    };
                    book.ctx.market.taker_fee = Some(0.0);
                    book.lot_step = Some(lot);
                    book.policy = AccountPolicy::Enforced(EnforcedPolicy {
                        max_loss: MaxLoss::Amount {
                            value: reference * 0.05,
                        },
                        buffer_bps: 0.0,
                        min_stop_distance_pct: 0.5,
                    });
                    let legs = vec![Leg {
                        price: reference,
                        native_size: requested,
                        market_filled: true,
                        trigger: None,
                    }];
                    let options = AutoStopOpeningOptions {
                        stop_order_id: Some("auto".into()),
                        ..Default::default()
                    };
                    let result = auto_stop_opening(&book, side, &legs, &options);
                    if name == "minimum-refuses-one-lot" {
                        assert!(
                            matches!(
                                result,
                                AutoStopOpening::None(AutoStopNone {
                                    reason: AutoStopNoneReason::MinimumStopDistance
                                })
                            ),
                            "{name}, {side:?}, tick={tick}, reference={reference}, {result:?}"
                        );
                        continue;
                    }
                    let AutoStopOpening::Price(at) = result else {
                        panic!("{name}, {side:?}, tick={tick}: {result:?}");
                    };
                    let boundary = reference
                        + if side == PositionSide::Long {
                            -reference * 0.005
                        } else {
                            reference * 0.005
                        };
                    assert!(
                        if side == PositionSide::Long {
                            at.price <= boundary
                        } else {
                            at.price >= boundary
                        },
                        "{side:?} tick={tick}, {at:?}"
                    );
                    assert_eq!((at.sent_size / lot).fract(), 0.0);
                    if name == "far-stop-add" {
                        assert_eq!(at.sent_size, requested);
                        assert!((at.price - reference).abs() > reference * 0.005);
                    } else {
                        assert!(at.sent_size > 0.0 && at.sent_size < requested, "{at:?}");
                        let mut next = legs.clone();
                        next[0].native_size = at.sent_size + lot;
                        assert!(
                            !matches!(auto_stop_opening(&book, side, &next, &options), AutoStopOpening::Price(next) if next.sent_size > at.sent_size),
                            "a larger lot must not fit"
                        );
                    }
                    let candidate = Candidate {
                        side: if side == PositionSide::Long {
                            OrderSide::Buy
                        } else {
                            OrderSide::Sell
                        },
                        legs: at.legs.clone(),
                        attached_stop: Some(at.price),
                        ..market_buy(reference, requested)
                    };
                    assert!(matches!(
                        crate::decide_enforced_risk(
                            &auto_stop_book(&book, side, at.price),
                            &candidate
                        ),
                        Decision::Fits(_) | Decision::Allow { .. }
                    ));
                }
            }
        }
    }
}

#[test]
fn minimum_distance_refusal_names_the_account_floor() {
    let stop = Order {
        client_order_id: Some("tsaslownaaaaaaaaaaaaaa".into()),
        ..stop_order("auto", PositionSide::Long, 95.0, 0.0)
    };
    let mut book = core_book(
        vec![open_position(PositionSide::Long, 1.0, 100.0)],
        vec![stop],
    );
    book.reference_price = Some(100.0);
    book.ctx.market.precision = Precision {
        price: 0.01,
        amount: 10.0,
    };
    book.ctx.market.taker_fee = Some(0.0);
    book.lot_step = Some(10.0);
    book.policy = AccountPolicy::Enforced(EnforcedPolicy {
        max_loss: MaxLoss::Amount { value: 5.0 },
        buffer_bps: 0.0,
        min_stop_distance_pct: 0.75,
    });
    let result = decide_enforced_risk_opening(
        &state(),
        &book,
        &market_buy(100.0, 1000.0),
        GateMode::Cap,
        true,
        options(),
        &[],
        T0,
    );
    let OpeningDecision::Refuse { reason, message } = result else {
        panic!("{result:?}");
    };
    assert_eq!(reason, AutoStopRefusalReason::MinimumStopDistance);
    assert!(
        message.text.contains("minimum stop distance of 0.75%"),
        "{}",
        message.text
    );
    assert_eq!(message.params["percent"], messages::Param::Number(0.75));
    assert!(!past_max_loss_alone(&book, PositionSide::Long));
}

#[test]
fn liquidation_cannot_pull_a_stop_inside_the_minimum() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let mut book = core_book(vec![open_position(side, 1.0, 100.0)], vec![]);
        book.reference_price = Some(100.0);
        book.ctx.market.precision.price = 0.01;
        let options = AutoStopOptions {
            liquidation_price: Some(if side == PositionSide::Long {
                99.9
            } else {
                100.1
            }),
            liquidation_buffer_bps: Some(0.0),
            ..Default::default()
        };
        assert!(matches!(
            auto_stop_price(&book, side, &options),
            AutoStopOrRefused::None(AutoStopNone {
                reason: AutoStopNoneReason::Liquidation
            })
        ));
    }
}

use safe_cex_algo_grid::*;

fn context() -> PlanContext {
    PlanContext {
        market: MarketRules {
            price_tick: 0.1,
            price_digits: None,
            amount_step: 0.001,
            min_amount: 0.0,
            min_notional: 10.0,
            contract_size: 1.0,
        },
        fees: Fees {
            maker: 0.0002,
            taker: 0.0005,
        },
        margin: Margin::Cross { equity: 100_000.0 },
        maintenance_rate: 0.01,
        open_orders_left: None,
    }
}

fn long() -> GridParams {
    GridParams {
        side: GridSide::Long,
        lower: 900.0,
        upper: 1_000.0,
        levels: 5,
        spacing: Spacing::Arithmetic,
        size: 5.0,
        max_loss: 1_000.0,
    }
}

fn short() -> GridParams {
    GridParams {
        side: GridSide::Short,
        ..long()
    }
}

fn opens(plan: &GridPlan) -> Vec<f64> {
    plan.levels.iter().map(|level| level.open).collect()
}

fn closes(plan: &GridPlan) -> Vec<f64> {
    plan.levels.iter().map(|level| level.close).collect()
}

/// Entry and exit fees included, with every level filled.
fn loss_at(plan: &GridPlan, price: f64, context: &PlanContext) -> f64 {
    let size = plan.level_size * context.market.contract_size;
    plan.levels
        .iter()
        .map(|level| {
            let gross = match plan.side {
                GridSide::Long => level.open - price,
                GridSide::Short => price - level.open,
            };
            size * (gross + level.open * context.fees.maker + price * context.fees.taker)
        })
        .sum()
}

#[test]
fn both_ends_hold_a_level_and_each_closes_one_spacing_in_profit() {
    let plan = safe_cex_algo_grid::plan(&long(), &context()).unwrap();
    assert_eq!(opens(&plan), [900.0, 925.0, 950.0, 975.0, 1_000.0]);
    assert_eq!(closes(&plan), [925.0, 950.0, 975.0, 1_000.0, 1_025.0]);
    assert_eq!((plan.level_size, plan.total_size()), (1.0, 5.0));
    assert_eq!(plan.notional, 4_750.0);

    let plan = safe_cex_algo_grid::plan(&short(), &context()).unwrap();
    assert_eq!(opens(&plan), [900.0, 925.0, 950.0, 975.0, 1_000.0]);
    assert_eq!(closes(&plan), [875.0, 900.0, 925.0, 950.0, 975.0]);
}

#[test]
fn geometric_levels_keep_one_ratio() {
    let params = GridParams {
        lower: 100.0,
        upper: 1_600.0,
        spacing: Spacing::Geometric,
        max_loss: 2_800.0,
        ..long()
    };
    let plan = plan(&params, &context()).unwrap();
    assert_eq!(opens(&plan), [100.0, 200.0, 400.0, 800.0, 1_600.0]);
    assert_eq!(plan.levels[4].close, 3_200.0);
}

#[test]
fn the_loss_at_the_stop_is_just_within_the_limit() {
    let context = context();
    for params in [long(), short()] {
        let plan = plan(&params, &context).unwrap();
        let loss = loss_at(&plan, plan.stop_price, &context);
        assert!(loss <= params.max_loss, "{loss}");
        let past = match params.side {
            GridSide::Long => plan.stop_price - 0.1,
            GridSide::Short => plan.stop_price + 0.1,
        };
        assert!(loss_at(&plan, past, &context) > params.max_loss);
    }
}

#[test]
fn contract_size_scales_the_loss_and_the_minimum() {
    let mut context = context();
    context.market.contract_size = 0.01;
    let params = GridParams {
        size: 500.0,
        ..long()
    };
    let plan = plan(&params, &context).unwrap();
    assert_eq!((plan.level_size, plan.notional), (100.0, 4_750.0));
    assert!(loss_at(&plan, plan.stop_price, &context) <= params.max_loss);
}

#[test]
fn size_splits_equally_and_rounds_down() {
    let params = GridParams {
        size: 5.0049,
        ..long()
    };
    assert_eq!(plan(&params, &context()).unwrap().level_size, 1.0);
}

#[test]
fn the_cheapest_planned_order_decides_the_minimum() {
    // The stop is near 750 and may fill 10% lower, where $10 needs 0.015: three levels of 0.05, not four or five.
    let params = GridParams {
        size: 0.05,
        max_loss: 10.0,
        ..long()
    };
    assert_eq!(
        plan(&params, &context()),
        Err(StartRefusal::BelowMinimum {
            level_minimum: 0.012,
            most_levels: 3,
        })
    );
    let four = GridParams {
        levels: 4,
        ..params
    };
    assert!(
        matches!(
            plan(&four, &context()),
            Err(StartRefusal::BelowMinimum { level_minimum, most_levels: 3 })
                if level_minimum > 0.012
        ),
        "enough for the lowest open, too little for the stop"
    );
    let three = GridParams {
        levels: 3,
        ..params
    };
    assert_eq!(plan(&three, &context()).unwrap().level_size, 0.016);
    let tiny = GridParams {
        size: 0.02,
        ..params
    };
    assert!(matches!(
        plan(&tiny, &context()),
        Err(StartRefusal::BelowMinimum { most_levels: 0, .. })
    ));

    // A short's lowest close, 875, is cheaper than its lowest open.
    let mut fine = context();
    fine.market.amount_step = 0.0001;
    let params = GridParams {
        size: 0.056,
        max_loss: 10.0,
        ..short()
    };
    assert!(matches!(
        plan(&params, &fine),
        Err(StartRefusal::BelowMinimum { level_minimum, .. }) if level_minimum == 0.0115
    ));

    let mut by_amount = context();
    by_amount.market.min_amount = 2.0;
    assert_eq!(
        plan(&long(), &by_amount),
        Err(StartRefusal::BelowMinimum {
            level_minimum: 2.0,
            most_levels: 2,
        })
    );
}

/// A long's stop is a sell and can fill 10% below its trigger, where the venue checks it.
#[test]
fn a_levels_stop_must_still_be_worth_the_minimum_where_it_can_fill() {
    for (base, slippage) in [(long(), 0.9), (short(), 1.0)] {
        let stop = plan(&base, &context()).unwrap().stop_price;
        let cheapest = if slippage < 1.0 {
            stop * slippage
        } else {
            875.0
        };
        // The level is one unit, so this is its value at the worst price.
        for (min_notional, starts) in [(cheapest - 0.01, true), (cheapest + 0.01, false)] {
            let mut context = context();
            context.market.min_notional = min_notional;
            assert_eq!(plan(&base, &context).is_ok(), starts, "{min_notional}");
        }
    }
}

#[test]
fn the_open_order_limit_allows_three_orders_per_level_and_the_shared_stop() {
    let mut context = context();
    context.open_orders_left = Some(19);
    assert!(plan(&long(), &context).is_ok());
    context.open_orders_left = Some(18);
    assert_eq!(
        plan(&long(), &context),
        Err(StartRefusal::LevelCount { most: 4 })
    );
    for levels in [0, 1, 51] {
        let params = GridParams { levels, ..long() };
        assert_eq!(
            plan(&params, &self::context()),
            Err(StartRefusal::LevelCount { most: 50 })
        );
    }
}

#[test]
fn a_stop_inside_the_range_or_past_liquidation_is_refused() {
    let tight = GridParams {
        max_loss: 100.0,
        ..long()
    };
    assert!(matches!(
        plan(&tight, &context()),
        Err(StartRefusal::StopInsideRange { stop_price }) if stop_price > 900.0
    ));
    let tight = GridParams {
        max_loss: 100.0,
        ..short()
    };
    assert!(matches!(
        plan(&tight, &context()),
        Err(StartRefusal::StopInsideRange { stop_price }) if stop_price < 1_000.0
    ));
    for params in [long(), short()] {
        for margin in [
            Margin::Cross { equity: 900.0 },
            Margin::Isolated { leverage: 10.0 },
        ] {
            let mut context = context();
            context.margin = margin;
            assert!(matches!(
                plan(&params, &context),
                Err(StartRefusal::StopTooCloseToLiquidation { .. })
            ));
        }
    }
    let mut context = context();
    context.margin = Margin::Isolated { leverage: 2.0 };
    let liquidation = plan(&long(), &context).unwrap().liquidation_price.unwrap();
    // Only the 1,000 level filled: (1000 - 500 + 0.2) / 0.99.
    assert!((liquidation - 505.25).abs() < 0.01, "{liquidation}");
}

/// Maintenance reached with exactly these entries filled, one unit each.
fn liquidated_at(side: GridSide, entries: &[f64], leverage: f64, context: &PlanContext) -> f64 {
    let value: f64 = entries.iter().sum();
    let margin = value / leverage - context.fees.maker * value;
    let count = entries.len() as f64;
    match side {
        GridSide::Long => (value - margin) / (count * (1.0 - context.maintenance_rate)),
        GridSide::Short => (value + margin) / (count * (1.0 + context.maintenance_rate)),
    }
}

#[test]
fn an_isolated_grid_is_never_liquidated_before_its_stop_however_much_has_filled() {
    let mut context = context();
    context.maintenance_rate = 0.005;
    context.margin = Margin::Isolated { leverage: 10.0 };
    // Stop 88.1. Full, it liquidates near 86; with only the 100 level filled, near 90.5.
    let params = GridParams {
        lower: 90.0,
        upper: 100.0,
        levels: 2,
        size: 2.0,
        max_loss: 14.0,
        ..long()
    };
    assert!(matches!(
        plan(&params, &context),
        Err(StartRefusal::StopTooCloseToLiquidation { stop_price, liquidation_price })
            if stop_price == 88.1 && (liquidation_price - 90.47).abs() < 0.01
    ));

    let mut accepted = 0;
    for side in [GridSide::Long, GridSide::Short] {
        for leverage in [2.0, 3.0, 4.0, 5.0, 8.0] {
            for max_loss in [500.0, 800.0, 1_000.0, 1_500.0] {
                context.margin = Margin::Isolated { leverage };
                let params = GridParams {
                    side,
                    max_loss,
                    ..long()
                };
                let Ok(plan) = plan(&params, &context) else {
                    continue;
                };
                accepted += 1;
                let mut entries = opens(&plan);
                if side == GridSide::Long {
                    entries.reverse();
                }
                for filled in 1..=entries.len() {
                    let at = liquidated_at(side, &entries[..filled], leverage, &context);
                    match side {
                        GridSide::Long => assert!(plan.stop_price - at >= 0.005 * plan.stop_price),
                        GridSide::Short => assert!(at - plan.stop_price >= 0.005 * plan.stop_price),
                    }
                }
            }
        }
    }
    assert!(accepted > 10, "{accepted}");
}

#[test]
fn a_long_that_cannot_lose_the_limit_is_refused() {
    let params = GridParams {
        max_loss: 5_000.0,
        ..long()
    };
    assert_eq!(
        plan(&params, &context()),
        Err(StartRefusal::MaxLossUnreachable)
    );
}

#[test]
fn spacing_must_beat_a_round_trip_of_fees() {
    let mut context = context();
    // 25 of spacing against 2 x 1.3% of about 1,000.
    context.fees.maker = 0.013;
    assert_eq!(plan(&long(), &context), Err(StartRefusal::SpacingBelowFees));
    context.fees.maker = -0.0001;
    assert!(plan(&long(), &context).is_ok(), "a rebate is no fee");
}

#[test]
fn a_range_whose_last_close_overflows_is_refused() {
    let params = GridParams {
        lower: 1.0,
        upper: 1e200,
        levels: 2,
        spacing: Spacing::Geometric,
        ..long()
    };
    assert_eq!(plan(&params, &context()), Err(StartRefusal::InvalidRange));
}

#[test]
fn levels_that_round_together_are_refused() {
    let params = GridParams {
        lower: 900.0,
        upper: 900.2,
        ..long()
    };
    assert_eq!(plan(&params, &context()), Err(StartRefusal::LevelsTooClose));
}

#[test]
fn a_short_needs_room_to_close_its_lowest_level() {
    let params = GridParams {
        lower: 10.0,
        ..short()
    };
    assert_eq!(plan(&params, &context()), Err(StartRefusal::NoRoomToClose));
}

#[test]
fn prices_keep_the_significant_digits_the_venue_accepts() {
    let mut context = context();
    context.market.price_tick = 0.0001;
    context.market.price_digits = Some(5);
    let params = GridParams {
        lower: 9.111_1,
        upper: 10.999_9,
        size: 500.0,
        max_loss: 1_500.0,
        ..long()
    };
    let plan = plan(&params, &context).unwrap();
    assert_eq!(opens(&plan), [9.1111, 9.5833, 10.056, 10.528, 11.0]);
    assert!(plan.stop_price > 0.0);
    // A whole number passes with more digits.
    context.market.price_tick = 1.0;
    let params = GridParams {
        lower: 99_990.0,
        upper: 123_456.0,
        max_loss: 200_000.0,
        ..long()
    };
    context.margin = Margin::Cross { equity: 1e9 };
    let plan = safe_cex_algo_grid::plan(&params, &context).unwrap();
    assert_eq!(plan.levels[4].open, 123_456.0);
}

#[test]
fn unusable_numbers_are_refused() {
    let base = long();
    for (params, refusal) in [
        (
            GridParams {
                lower: f64::NAN,
                ..base
            },
            StartRefusal::InvalidRange,
        ),
        (
            GridParams {
                lower: 1_000.0,
                ..base
            },
            StartRefusal::InvalidRange,
        ),
        (GridParams { size: 0.0, ..base }, StartRefusal::InvalidSize),
        (
            GridParams {
                max_loss: f64::INFINITY,
                ..base
            },
            StartRefusal::InvalidMaxLoss,
        ),
    ] {
        assert_eq!(plan(&params, &context()), Err(refusal));
    }
    let mut unknown_step = context();
    unknown_step.market.amount_step = 0.0;
    let mut unknown_fee = context();
    unknown_fee.fees.taker = f64::NAN;
    let mut no_equity = context();
    no_equity.margin = Margin::Cross { equity: 0.0 };
    // 0 would switch every minimum check off.
    let mut unknown_minimum = context();
    unknown_minimum.market.min_notional = 0.0;
    let mut no_digits = context();
    no_digits.market.price_digits = Some(0);
    let mut too_many_digits = context();
    too_many_digits.market.price_digits = Some(u32::MAX);
    let mut most_digits = context();
    most_digits.market.price_digits = Some(17);
    assert!(plan(&base, &most_digits).is_ok());
    let mut over_digits = context();
    over_digits.market.price_digits = Some(18);
    for context in [
        over_digits,
        unknown_step,
        unknown_fee,
        no_equity,
        no_digits,
        too_many_digits,
        unknown_minimum,
    ] {
        assert_eq!(plan(&base, &context), Err(StartRefusal::InvalidMarket));
    }
}

#[test]
fn a_moved_liquidation_estimate_is_still_the_same_plan() {
    let first = plan(&long(), &context()).unwrap();
    let mut later = context();
    later.margin = Margin::Cross { equity: 2_000.0 };
    let second = plan(&long(), &later).unwrap();
    assert_ne!(first.liquidation_price, second.liquidation_price);
    assert!(first.same_orders(&second));
    let other = GridParams {
        max_loss: 999.0,
        ..long()
    };
    assert!(!first.same_orders(&plan(&other, &context()).unwrap()));
}

#[test]
fn levels_rest_only_on_the_passive_side_with_the_stop_not_reached() {
    let quote = |bid, ask, mark| Quote { bid, ask, mark };
    let buys = plan(&long(), &context()).unwrap();
    assert!(buys.may_rest(950.0, quote(959.0, 960.0, 960.0)));
    assert!(!buys.may_rest(950.0, quote(949.0, 950.0, 950.0)));
    assert!(!buys.may_rest(950.0, quote(959.0, 960.0, buys.stop_price)));
    assert!(!buys.may_rest(950.0, quote(959.0, f64::NAN, 960.0)));
    let sells = plan(&short(), &context()).unwrap();
    assert!(sells.may_rest(950.0, quote(940.0, 941.0, 940.0)));
    assert!(!sells.may_rest(950.0, quote(950.0, 951.0, 950.0)));
    assert!(!sells.may_rest(950.0, quote(940.0, 941.0, sells.stop_price)));
    assert!(!sells.may_rest(950.0, quote(0.0, 941.0, 940.0)));
}

fn at(price: f64) -> ReanchorInput {
    ReanchorInput {
        price,
        flat: true,
        unanswered_command: false,
        since_last_ms: None,
    }
}

fn moved(params: &GridParams, current: &GridPlan, start: &GridPlan, price: f64) -> GridPlan {
    match reanchor(params, &context(), start, current, at(price)) {
        Reanchor::Move(plan) => plan,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_flat_grid_follows_price_by_whole_spacings() {
    let start = plan(&long(), &context()).unwrap();
    let context = context();
    let stay = |price| reanchor(&long(), &context, &start, &start, at(price));
    // The last is too far to count in spacings.
    for price in [800.0, 1_000.0, 1_024.9, f64::NAN, 1e300] {
        assert_eq!(stay(price), Reanchor::Stay(StayReason::PriceInRange));
    }
    let next = moved(&long(), &start, &start, 1_060.0);
    assert_eq!(opens(&next), [950.0, 975.0, 1_000.0, 1_025.0, 1_050.0]);
    assert_eq!(next.shift, 2);
    assert!(next.stop_price > start.stop_price);
    assert!(loss_at(&next, next.stop_price, &context) <= long().max_loss);
    // Price falling back never moves it towards a loss.
    assert_eq!(
        reanchor(&long(), &context, &start, &next, at(1_030.0)),
        Reanchor::Stay(StayReason::PriceInRange)
    );

    let start = plan(&short(), &context).unwrap();
    let next = moved(&short(), &start, &start, 874.0);
    assert_eq!(opens(&next), [875.0, 900.0, 925.0, 950.0, 975.0]);
    // A lower range is worth less, and the size still does not grow.
    assert_eq!(next.level_size, start.level_size);
}

#[test]
fn a_geometric_grid_moves_by_its_ratio() {
    let long = GridParams {
        lower: 100.0,
        upper: 400.0,
        levels: 3,
        spacing: Spacing::Geometric,
        max_loss: 600.0,
        size: 3.0,
        ..long()
    };
    let start = plan(&long, &context()).unwrap();
    assert_eq!(
        reanchor(&long, &context(), &start, &start, at(799.0)),
        Reanchor::Stay(StayReason::PriceInRange)
    );
    let next = moved(&long, &start, &start, 1_700.0);
    assert_eq!((next.shift, opens(&next)), (2, vec![400.0, 800.0, 1_600.0]));

    let short = GridParams {
        side: GridSide::Short,
        ..long
    };
    let start = plan(&short, &context()).unwrap();
    let next = moved(&short, &start, &start, 49.0);
    assert_eq!((next.shift, opens(&next)), (1, vec![50.0, 100.0, 200.0]));
}

#[test]
fn moves_never_add_up_past_the_admitted_notional() {
    let start = plan(&long(), &context()).unwrap();
    let mut current = start.clone();
    for price in [1_100.0, 1_300.0, 1_700.0] {
        current = moved(&long(), &current, &start, price);
        assert!(current.notional <= start.notional);
        assert!(current.level_size < start.level_size);
    }
    // In steps or in one move, the same price gives the same grid.
    assert!(current.same_orders(&moved(&long(), &start, &start, 1_700.0)));
}

#[test]
fn a_reanchor_waits_for_flat_settled_and_a_minute() {
    let start = plan(&long(), &context()).unwrap();
    let ask = |input| reanchor(&long(), &context(), &start, &start, input);
    let ready = at(1_060.0);
    for (input, reason) in [
        (
            ReanchorInput {
                flat: false,
                ..ready
            },
            StayReason::HoldingInventory,
        ),
        (
            ReanchorInput {
                unanswered_command: true,
                ..ready
            },
            StayReason::UnansweredCommand,
        ),
        (
            ReanchorInput {
                since_last_ms: Some(59_999.0),
                ..ready
            },
            StayReason::TooSoon,
        ),
        (
            ReanchorInput {
                since_last_ms: Some(f64::NAN),
                ..ready
            },
            StayReason::TooSoon,
        ),
        (
            ReanchorInput {
                since_last_ms: Some(-5.0),
                ..ready
            },
            StayReason::TooSoon,
        ),
    ] {
        assert_eq!(ask(input), Reanchor::Stay(reason));
    }
    let after = ReanchorInput {
        since_last_ms: Some(60_000.0),
        ..ready
    };
    assert!(matches!(ask(after), Reanchor::Move(_)));
}

#[test]
fn a_new_range_below_the_minimum_pauses_and_any_other_failure_stays() {
    let small = GridParams {
        size: 0.076,
        max_loss: 15.2,
        ..long()
    };
    let start = plan(&small, &context()).unwrap();
    // The notional cap shrinks each level until its stop is worth less than $10.
    assert_eq!(
        reanchor(&small, &context(), &start, &start, at(1_200.0)),
        Reanchor::PauseBelowMinimum
    );
    // The same spacing stops covering fees as the price climbs.
    let mut context = context();
    context.fees.maker = 0.012;
    let start = plan(&long(), &context).unwrap();
    assert_eq!(
        reanchor(&long(), &context, &start, &start, at(1_100.0)),
        Reanchor::Stay(StayReason::Refused(StartRefusal::SpacingBelowFees))
    );
}

/// Many shapes at once: the promises the contract makes about any accepted plan.
#[test]
fn every_accepted_plan_keeps_the_contract() {
    let (mut accepted, mut near_minimum) = (0, 0);
    for side in [GridSide::Long, GridSide::Short] {
        for spacing in [Spacing::Arithmetic, Spacing::Geometric] {
            for levels in [2, 3, 7, 20, 50] {
                for (lower, upper) in [(0.012, 0.015), (0.9, 1.3), (87.0, 113.0), (61e3, 74e3)] {
                    for limit in [0.05, 0.2, 0.6] {
                        let mut context = context();
                        let decade = f64::log10(upper).floor() as i32;
                        context.market.price_tick = 10f64.powi((decade - 4).min(0));
                        context.market.price_digits = Some(5);
                        context.market.amount_step = if upper > 1.0 { 1e-5 } else { 1.0 };
                        let params = GridParams {
                            side,
                            spacing,
                            levels,
                            lower,
                            upper,
                            size: 600.0 / lower,
                            max_loss: 600.0 * limit,
                        };
                        let Ok(plan) = plan(&params, &context) else {
                            continue;
                        };
                        accepted += 1;
                        assert_eq!(plan.levels.len(), levels as usize);
                        assert!(plan.total_size() <= params.size * (1.0 + 1e-12));
                        let cheapest = plan
                            .levels
                            .iter()
                            .flat_map(|level| [level.open, level.close])
                            .fold(plan.stop_price, f64::min);
                        let least = plan.level_size * cheapest;
                        assert!(least >= 10.0 - 1e-9);
                        near_minimum += u32::from(least < 13.0);
                        assert!(
                            loss_at(&plan, plan.stop_price, &context) <= params.max_loss + 1e-6
                        );
                        for level in &plan.levels {
                            let (profit, covered) = match side {
                                GridSide::Long => {
                                    (level.close - level.open, plan.stop_price < level.open)
                                }
                                GridSide::Short => {
                                    (level.open - level.close, plan.stop_price > level.open)
                                }
                            };
                            assert!(covered && profit > 0.0);
                        }
                    }
                }
            }
        }
    }
    assert!(
        accepted > 60 && near_minimum > 5,
        "{accepted} {near_minimum}"
    );
}

#[test]
fn the_stop_keeps_half_a_percent_from_liquidation() {
    for params in [long(), short()] {
        let stop = plan(&params, &context()).unwrap().stop_price;
        let size = 5.0;
        let value = 4_750.0;
        // The equity that liquidates the full grid `gap` past its stop.
        let with_gap = |gap: f64| {
            let mut context = context();
            let (rate, fees) = (context.maintenance_rate, context.fees.maker * value);
            let equity = match params.side {
                GridSide::Long => value - size * (1.0 - rate) * stop * (1.0 - gap),
                GridSide::Short => size * (1.0 + rate) * stop * (1.0 + gap) - value,
            } + fees;
            context.margin = Margin::Cross { equity };
            plan(&params, &context)
        };
        assert!(with_gap(0.0051).is_ok());
        for gap in [0.0049, 0.0, -0.01] {
            assert!(matches!(
                with_gap(gap),
                Err(StartRefusal::StopTooCloseToLiquidation { stop_price, .. }) if stop_price == stop
            ));
        }
    }
    assert_eq!(LIQUIDATION_GAP, 0.005);
}

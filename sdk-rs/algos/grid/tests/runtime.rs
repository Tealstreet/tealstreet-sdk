//! The grid against a simulated exchange: one case for each row of the contract's section 7
//! and the cases of section 13 that need no live venue.
#![cfg(not(target_arch = "wasm32"))]

mod support;

use safe_cex_algo_grid::factory::ended::{ENDED_WAITING_MAX, EndedGrid, EndedStop};
use safe_cex_algo_grid::{
    GridParams, GridSide, ORDERS_PER_LEVEL, SHARED_STOPS, StopReason, UNPACKED_MAX, pack, unpack,
};
use safe_cex_algos::{AlgoFactory, Change};
use safe_cex_engine::engine::Fill;
use safe_cex_engine::error::{ErrorCause, ErrorKind, Outcome};
use safe_cex_engine::model::{OrderSide, OrderType, TimeInForce};
use serde_json::json;
use support::*;

const ALL: [f64; 5] = [900.0, 925.0, 950.0, 975.0, 1_000.0];

fn rejected() -> Fault {
    Fault::Refuse(Outcome::Rejected, Some(ErrorKind::Rejected), None)
}

fn busy() -> Fault {
    Fault::Refuse(Outcome::NotSent, Some(ErrorKind::RateLimited), None)
}

/// A running grid above its range, every level resting with its stop confirmed.
async fn resting() -> Grid {
    let grid = Grid::at(1_010.0);
    grid.start();
    wait(3_000).await;
    assert_eq!(grid.level_prices(), ALL);
    grid
}

fn status(grid: &Grid, status: &str, reason: &str) {
    assert_eq!(
        grid.status(),
        (status.to_owned(), reason.to_owned()),
        "{}",
        grid.state()["detail"]
    );
}

// ---- trading ----

#[tokio::test(start_paused = true)]
async fn every_level_is_post_only_with_its_own_stop_and_marker() {
    run(async {
        let grid = resting().await;
        status(&grid, "running", "");
        let sent = grid.sim.sent.borrow();
        assert_eq!(sent.len(), 5, "no market order at the start");
        let prices: Vec<_> = sent.iter().map(|order| order.price.unwrap()).collect();
        assert_eq!(prices, [1_000.0, 975.0, 950.0, 925.0, 900.0]);
        for order in &*sent {
            assert_eq!(order.time_in_force, Some(TimeInForce::PostOnly));
            assert_eq!((order.side, order.amount), (OrderSide::Buy, 1.0));
            assert_eq!(order.stop_loss, sent[0].stop_loss);
            let id = order.client_order_id.as_ref().unwrap();
            assert!(id.starts_with("0x74736764") && id.len() == 34, "{id}");
        }
        assert_eq!(grid.sim.open(Kind::Stop).len(), 5);
        assert_eq!(grid.state()["stopOrderIds"].as_array().unwrap().len(), 5);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_next_level_waits_for_the_last_ones_stop() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.lookups_fail.set(true);
        grid.start();
        wait(900).await;
        assert_eq!(grid.sim.sent(Kind::Level), 1);
        grid.sim.lookups_fail.set(false);
        wait(4_000).await;
        assert_eq!(grid.level_prices(), ALL);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn only_levels_below_the_market_rest() {
    run(async {
        let grid = Grid::at(960.0);
        grid.start();
        wait(2_000).await;
        assert_eq!(grid.level_prices(), [900.0, 925.0, 950.0]);
        grid.sim.quote(980.0);
        wait(1_000).await;
        assert_eq!(grid.level_prices(), [900.0, 925.0, 950.0, 975.0]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_round_trip_removes_the_stop_before_the_level_goes_back() {
    run(async {
        let grid = resting().await;
        grid.sim.trade_to(1_000.0);
        wait(500).await;
        let closes = grid.sim.open(Kind::Close);
        assert_eq!((closes.len(), closes[0].1.price), (1, 1_025.0));
        assert_eq!(grid.state()["inventory"], 1.0);

        grid.sim.writes.borrow_mut().clear();
        grid.sim.trade_to(1_030.0);
        wait(2_000).await;
        let writes = grid.sim.writes.borrow();
        let writes: Vec<_> = writes.iter().map(|(_, what)| what.as_str()).collect();
        assert_eq!(writes, ["cancel Stop", "Level"]);
        assert_eq!(grid.level_prices(), ALL);
        let state = grid.state();
        assert_eq!(state["inventory"], 0.0);
        // 25 on one unit, less the maker fee on 1,000 and 1,025.
        let pnl = state["realizedPnl"].as_f64().unwrap();
        assert!((pnl - 24.595).abs() < 1e-9, "{pnl}");
    })
    .await;
}

/// The loss of a stop's and of a market close's fill, without a price as with one.
#[tokio::test(start_paused = true)]
async fn stop_and_market_fills_without_a_price_book_the_same_loss() {
    run(async {
        let stopped = async |unpriced| {
            let grid = position_wide_stop().await;
            wait(1_000).await;
            grid.sim.unpriced.set(unpriced);
            let stops = grid.sim.open(Kind::Stop);
            let stop = stops.iter().find(|(_, row)| row.whole).unwrap().0;
            // In two parts, so the first must not end it.
            grid.sim.execute(stop, 0.1);
            grid.sim.execute(stop, 0.2);
            wait(20_000).await;
            status(&grid, "stopped", "maxLoss");
            grid.state()["realizedPnl"].as_f64().unwrap()
        };
        let closed = async |unpriced| {
            let grid = Grid::at(1_010.0);
            grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
            grid.sim.fail(Kind::Stop, vec![busy(); 4]);
            grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
            grid.start();
            wait(50).await;
            grid.sim.unpriced.set(unpriced);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
            wait(5_000).await;
            assert!(grid.sim.sent(Kind::Market) > 0, "closed at market");
            grid.state()["realizedPnl"].as_f64().unwrap()
        };
        let (with, without) = (stopped(false).await, stopped(true).await);
        assert!(
            with < 0.0 && (with - without).abs() < 1e-9,
            "{with} {without}"
        );
        let (with, without) = (closed(false).await, closed(true).await);
        assert!(
            with != 0.0 && (with - without).abs() < 1e-9,
            "{with} {without}"
        );
    })
    .await;
}

/// Booked at each order's own price, never at zero: a round trip earns what a priced one does.
#[tokio::test(start_paused = true)]
async fn fills_without_a_price_do_not_corrupt_the_profit() {
    run(async {
        let grid = resting().await;
        grid.sim.unpriced.set(true);
        grid.sim.trade_to(1_000.0);
        wait(500).await;
        assert_eq!(grid.state()["inventory"], 1.0);
        grid.sim.trade_to(1_030.0);
        wait(2_000).await;
        let state = grid.state();
        assert_eq!(state["inventory"], 0.0);
        let pnl = state["realizedPnl"].as_f64().unwrap();
        assert!((pnl - 24.595).abs() < 1e-9, "{pnl}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_short_grid_mirrors_a_long_one() {
    run(async {
        let grid = Grid::at(890.0);
        let short = GridParams {
            side: safe_cex_algo_grid::GridSide::Short,
            ..params()
        };
        grid.op("grid:start", grid.start_json(short)).unwrap();
        wait(3_000).await;
        assert_eq!(grid.level_prices(), ALL);
        assert_eq!(grid.sim.sent.borrow()[0].price, Some(900.0));
        grid.sim.trade_to(900.0);
        wait(500).await;
        let closes = grid.sim.open(Kind::Close);
        assert_eq!((closes.len(), closes[0].1.price), (1, 875.0));
        grid.sim.trade_to(870.0);
        wait(2_000).await;
        assert_eq!(grid.level_prices(), ALL);
        assert!(grid.state()["realizedPnl"].as_f64().unwrap() > 24.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_partial_fill_closes_once_it_reaches_the_minimum() {
    run(async {
        let grid = resting().await;
        let level = grid.sim.level_at(1_000.0);
        grid.sim.execute(level, 0.005);
        wait(500).await;
        assert_eq!(grid.sim.open(Kind::Close).len(), 0, "worth 5, minimum 10");
        grid.sim.execute(level, 0.4);
        wait(500).await;
        assert_eq!(close_sizes(&grid), [0.405]);
        grid.sim.execute(level, 1.0);
        wait(500).await;
        assert_eq!(close_sizes(&grid), [0.405], "it rests a while first");
        wait(2_000).await;
        assert_eq!(close_sizes(&grid), [1.0], "one for all of it");
        assert_eq!(grid.sim.sent(Kind::Level), 5, "not bought again");
    })
    .await;
}

/// What each open closing order still has to trade.
fn close_sizes(grid: &Grid) -> Vec<f64> {
    let closes = grid.sim.open(Kind::Close);
    let left = |row: &Row| ((row.amount - row.filled) * 1_000.0).round() / 1_000.0;
    closes.iter().map(|(_, row)| left(row)).collect()
}

/// A level that bought 0.4 and then 0.3, with a closing order for the first part.
async fn bought_more() -> Grid {
    let grid = resting().await;
    let level = grid.sim.level_at(1_000.0);
    grid.sim.execute(level, 0.4);
    wait(2_500).await;
    assert_eq!(close_sizes(&grid), [0.4]);
    grid
}

#[tokio::test(start_paused = true)]
async fn a_level_filling_in_many_parts_replaces_its_close_only_now_and_then() {
    run(async {
        let grid = resting().await;
        let level = grid.sim.level_at(1_000.0);
        let mut most_stops = 0;
        for _ in 0..40 {
            grid.sim.execute(level, 0.025);
            wait(100).await;
            assert!(grid.sim.open(Kind::Close).len() <= 1);
            most_stops = most_stops.max(grid.sim.live_stops().len());
        }
        println!("{most_stops} stops at once");
        wait(5_000).await;
        assert_eq!(close_sizes(&grid), [1.0]);
        // Four seconds of fills, and two seconds between two orders.
        let sent = grid.sim.sent(Kind::Close);
        assert!((2..=4).contains(&sent), "{sent} closing orders");
    })
    .await;
}

/// What it traded before it went is not closed a second time.
#[tokio::test(start_paused = true)]
async fn a_close_that_filled_in_part_is_replaced_by_what_is_left() {
    run(async {
        let grid = bought_more().await;
        // Nobody hears of this fill until the order is read.
        grid.sim.silent.set(true);
        grid.sim.execute(grid.sim.open(Kind::Close)[0].0, 0.1);
        grid.sim.silent.set(false);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(3_000).await;
        assert_eq!(close_sizes(&grid), [0.6]);
        assert!((grid.sim.position.get() - 0.6).abs() < 1e-9);
    })
    .await;
}

/// It may still rest, so it is looked up, and no second one goes out meanwhile.
#[tokio::test(start_paused = true)]
async fn an_unanswered_cancel_of_a_close_is_looked_up_before_another_is_placed() {
    run(async {
        for fault in [CancelFault::Hang, CancelFault::Lose] {
            let grid = bought_more().await;
            grid.sim.fail_cancel(Kind::Close, [fault]);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
            wait(500).await;
            assert_eq!(grid.sim.sent(Kind::Close), 1);
            for _ in 0..200 {
                wait(100).await;
                assert!(grid.sim.open(Kind::Close).len() <= 1);
            }
            assert_eq!(close_sizes(&grid), [0.7]);
            assert_eq!(grid.state()["status"], "running");
        }
        // Nothing ever says whether it went.
        let grid = bought_more().await;
        grid.sim.fail_cancel(Kind::Close, [CancelFault::Lose]);
        grid.sim.lookups_fail.set(true);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Close), 1, "never a second one");
        assert_eq!(grid.state()["status"], "paused");
    })
    .await;
}

/// What the level gains can be too small for an order, but not once it is part of one. What a
/// replaced order would leave too small stays with the stop.
#[tokio::test(start_paused = true)]
async fn a_part_too_small_for_its_own_order_joins_the_resting_one() {
    run(async {
        let grid = bought_more().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.005);
        wait(3_000).await;
        assert_eq!(close_sizes(&grid), [0.405]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_trend_through_the_range_ends_at_the_ceiling() {
    run(async {
        let grid = resting().await;
        for mark in [990.0, 1_002.0, 960.0, 940.0, 955.0, 910.0, 895.0, 880.0] {
            grid.sim.trade_to(mark);
            wait(1_500).await;
        }
        assert_eq!(grid.state()["inventory"], 5.0);
        assert_eq!(grid.sim.position.get(), 5.0);
        assert!(grid.sim.peak.get() <= 5.0 + 1e-9, "{}", grid.sim.peak.get());
        status(&grid, "running", "");
    })
    .await;
}

// ---- section 7, level placements ----

#[tokio::test(start_paused = true)]
async fn an_unknown_level_is_looked_up_and_never_resent() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::Lose { landed: true }]);
        grid.start();
        wait(500).await;
        status(&grid, "paused", "unknownOutcome");
        assert_eq!(grid.sim.sent(Kind::Level), 1);
        assert_eq!(
            grid.sim.lookups.get(),
            0,
            "the first read is after a second"
        );
        wait(10_000).await;
        assert_eq!(grid.sim.sent(Kind::Level), 1);
        assert_eq!(grid.level_prices(), [] as [f64; 0], "found, then cancelled");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unknown_level_that_is_never_found_blocks_a_resume() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::Lose { landed: false }]);
        grid.start();
        wait(30_000).await;
        assert_eq!(grid.sim.lookups.get(), 4, "after 1, 2, 4 and 8 seconds");
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(30_000).await;
        status(&grid, "paused", "unknownOutcome");
        assert_eq!(grid.sim.sent(Kind::Level), 1);
        assert_eq!(grid.state()["unresolved"].as_array().unwrap().len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_busy_exchange_is_retried_and_pauses_after_five_in_a_row() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [busy(), busy()]);
        grid.start();
        wait(20_000).await;
        assert_eq!(grid.level_prices(), ALL);

        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, vec![busy(); 200]);
        grid.start();
        wait(60_000).await;
        status(&grid, "paused", "refusedRepeatedly");
        let sent = grid.sim.sent(Kind::Level);
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Level), sent, "a paused grid sends none");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn refusals_name_who_refused() {
    run(async {
        for (fault, reason) in [
            (Fault::Refuse(Outcome::NotSent, None, None), "notSent"),
            (rejected(), "venueRejected"),
        ] {
            let grid = resting().await;
            grid.sim.fail(Kind::Level, [fault]);
            grid.sim.trade_to(1_000.0);
            wait(500).await;
            grid.sim.trade_to(1_030.0);
            wait(3_000).await;
            status(&grid, "paused", reason);
            assert_eq!(grid.level_prices(), [] as [f64; 0]);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_post_only_cross_waits_and_never_pauses() {
    run(async {
        let cross = Fault::Refuse(
            Outcome::Rejected,
            Some(ErrorKind::Rejected),
            Some(ErrorCause::PostOnlyWouldTake),
        );
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, vec![cross; 12]);
        grid.start();
        wait(30_000).await;
        status(&grid, "running", "");
        assert_eq!(grid.level_prices(), ALL);
    })
    .await;
}

// ---- section 7, stops ----

/// Section 13, case 13.
#[tokio::test(start_paused = true)]
async fn a_level_whose_stop_is_refused_is_cancelled_at_once() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.start();
        wait(100).await;
        let writes = grid.sim.writes.borrow().clone();
        assert_eq!((&*writes[0].1, &*writes[1].1), ("Level", "cancel Level"));
        wait(5_000).await;
        assert_eq!(grid.level_prices(), ALL, "tried again after a pause");
        assert_eq!(grid.sim.sent(Kind::Stop), 0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn stops_refused_every_time_pause_the_grid() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, vec![Fault::RefuseStop; 200]);
        grid.start();
        wait(120_000).await;
        status(&grid, "paused", "refusedRepeatedly");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_fill_of_a_level_with_no_stop_gets_a_separate_one() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        grid.start();
        wait(50).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(100).await;
        let stops = grid.sim.open(Kind::Stop);
        assert_eq!((stops.len(), stops[0].1.amount), (1, 0.3));
        assert_eq!(grid.sim.sent(Kind::Market), 0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_cannot_be_found_cancels_its_level_and_places_none() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::MissStop]);
        grid.start();
        wait(14_000).await;
        assert_eq!(grid.level_prices(), [1_000.0], "still reading");
        wait(6_000).await;
        status(&grid, "paused", "stopUnconfirmed");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        assert_eq!(grid.sim.sent(Kind::Stop), 0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unprotected_level_whose_cancel_is_unknown_is_shown() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        grid.start();
        wait(7_900).await;
        status(&grid, "running", "");
        wait(300).await;
        status(&grid, "paused", "stopUnconfirmed");
        assert!(
            grid.sim
                .told("The level at 1000 may still be open with no stop")
        );
        wait(5_000).await;
        assert_eq!(
            grid.level_prices(),
            [] as [f64; 0],
            "read as still open, then cancelled again"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_filled_level_whose_stop_is_gone_gets_a_separate_one() {
    run(async {
        let grid = resting().await;
        let level = grid.sim.level_at(1_000.0);
        // It vanishes with the fill.
        grid.sim
            .rows
            .borrow_mut()
            .get_mut(&(level + 1))
            .unwrap()
            .open = false;
        grid.sim.trade_to(1_000.0);
        wait(500).await;
        let sent = grid.sim.sent.borrow();
        let stop = sent.iter().find(|order| order.kind == OrderType::StopLoss);
        let stop = stop.expect("a separate stop");
        assert_eq!((stop.amount, stop.reduce_only), (1.0, Some(true)));
        assert_eq!(stop.price, sent[0].stop_loss);
        drop(sent);
        status(&grid, "running", "");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_gone_while_its_level_rests_stops_the_fill_then_cancels_the_level() {
    run(async {
        let grid = resting().await;
        let level = grid.sim.level_at(1_000.0);
        grid.sim.writes.borrow_mut().clear();
        grid.sim.execute(level, 0.4);
        wait(500).await;
        grid.sim.remove(level + 1);
        grid.sim.publish(safe_cex_algos::Change {
            orders: true,
            ..Default::default()
        });
        wait(1_000).await;
        let writes = grid.sim.writes.borrow();
        let writes: Vec<_> = writes.iter().map(|(_, what)| what.as_str()).collect();
        assert_eq!(writes, ["Stop", "Close", "cancel Level"]);
        assert!(grid.sim.told("The level at 1000 lost its stop"));
    })
    .await;
}

/// Section 13, case 15.
#[tokio::test(start_paused = true)]
async fn a_refused_separate_stop_closes_the_fill_and_pauses() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.sim.fail(Kind::Stop, vec![busy(); 4]);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        grid.start();
        wait(50).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(700).await;
        assert_eq!(grid.sim.sent(Kind::Market), 0, "retried first");
        wait(1_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4, "one and three retries");
        let sent = grid.sim.sent.borrow();
        let close = sent.iter().find(|order| kind(order) == Kind::Market);
        let close = close.expect("a market close");
        assert_eq!((close.amount, close.reduce_only), (0.3, Some(true)));
        status(&grid, "paused", "stopUnconfirmed");
        assert_eq!(grid.sim.position.get(), 0.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_the_venue_judged_is_not_retried() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.sim.fail(Kind::Stop, [rejected()]);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        grid.start();
        wait(50).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(200).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 1);
        assert_eq!(grid.sim.sent(Kind::Market), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unknown_separate_stop_never_leads_to_a_close() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.sim.fail(Kind::Stop, [Fault::Lose { landed: false }]);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        grid.start();
        wait(50).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(40_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 2, "one more, once");
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        assert!(!grid.sim.told("may have no stop"));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn when_the_close_is_refused_too_the_user_sees_the_size_then_both_reasons() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.sim.fail(Kind::Stop, [rejected()]);
        grid.sim.fail(Kind::Market, vec![rejected(); 4]);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        grid.start();
        wait(50).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(5_000).await;
        assert_eq!(grid.sim.sent(Kind::Market), 4);
        let detail = grid.state()["detail"].as_str().unwrap().to_owned();
        assert!(detail.starts_with("0.3 has no stop. Stop: "), "{detail}");
        assert!(detail.contains("Close: "), "{detail}");
        status(&grid, "paused", "stopUnconfirmed");
    })
    .await;
}

/// The lead's note on step 2: an unanswered close must not leave its level without an
/// automatic stop for good.
#[tokio::test(start_paused = true)]
async fn an_unanswered_close_is_looked_up_and_then_the_rest_is_protected() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.sim.fail(Kind::Stop, [rejected()]);
        grid.sim.fail(Kind::Market, [Fault::Lose { landed: true }]);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Lose]);
        grid.start();
        wait(50).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(30_000).await;
        assert_eq!(grid.sim.sent(Kind::Market), 1, "never sent twice");
        assert_eq!(grid.sim.position.get(), 0.0);
        assert_eq!(grid.state()["unresolved"], json!([]));
        assert_eq!(grid.state()["inventory"], 0.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_old_stop_whose_cancel_is_unknown_pauses_until_settled() {
    run(async {
        // Another level still holds, so the venue does not remove the stop by itself.
        let grid = holding().await;
        grid.sim.fail_cancel(Kind::Stop, [CancelFault::Lose]);
        grid.sim.trade_to(1_000.0);
        wait(500).await;
        status(&grid, "paused", "stopUnconfirmed");
        assert_eq!(grid.sim.sent(Kind::Level), 5, "the level does not go back");
        let live = |grid: &Grid| {
            let stops = grid.sim.open(Kind::Stop);
            stops.iter().filter(|(_, row)| !row.waiting).count()
        };
        assert_eq!(live(&grid), 2);
        wait(3_000).await;
        assert_eq!(live(&grid), 1, "read as still open, then cancelled again");
        assert_eq!(grid.sim.sent(Kind::Stop), 0);
    })
    .await;
}

/// Review of step 3: the look-up that finds a lost level must also find its stop.
#[tokio::test(start_paused = true)]
async fn a_lost_level_that_filled_before_it_is_found_has_its_stop_read() {
    run(async {
        for filled in [0.4, 1.0] {
            let grid = Grid::at(1_010.0);
            grid.sim.fail(Kind::Level, [Fault::Lose { landed: true }]);
            grid.start();
            wait(500).await;
            grid.sim.execute(grid.sim.level_at(1_000.0), filled);
            wait(20_000).await;
            assert_eq!(grid.state()["inventory"], filled);
            assert_eq!(grid.state()["unresolved"], json!([]));
            let live: f64 = grid
                .sim
                .open(Kind::Stop)
                .iter()
                .map(|(_, r)| r.amount)
                .sum();
            assert!(live >= filled, "{filled} held, {live} stopped");
            assert!(!grid.sim.told("no stop"));

            // It runs again, and the fill gets its closing order.
            grid.op("grid:resume", json!({"id": "g"})).unwrap();
            wait(5_000).await;
            status(&grid, "running", "");
            assert_eq!(grid.sim.open(Kind::Close).len(), 1);
            assert_eq!(grid.level_prices(), ALL[..4]);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_level_that_filled_with_no_stop_says_how_much_is_unprotected() {
    run(async {
        for filled in [0.4, 1.0] {
            let grid = Grid::at(1_010.0);
            grid.sim.fail(Kind::Level, [Fault::LoseBare]);
            grid.start();
            wait(500).await;
            grid.sim.execute(grid.sim.level_at(1_000.0), filled);
            wait(40_000).await;
            status(&grid, "paused", "stopUnconfirmed");
            // A part fill had the shared stop from the start.
            let told = [
                "couldn’t find the stop for the level at 1000",
                "1 of your position may have no stop",
            ];
            assert!(grid.sim.told(told[usize::from(filled == 1.0)]));
            assert_eq!(grid.level_prices(), [] as [f64; 0]);
            assert_eq!(
                grid.sim.live_stops(),
                [(filled, false)],
                "and now it has one"
            );
        }
    })
    .await;
}

/// Hyperliquid answers a stop for the whole position with its client ID and no order ID.
#[tokio::test(start_paused = true)]
async fn a_separate_stop_answered_without_an_id_still_has_its_fill_booked() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.start();
        wait(5).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(1_000).await;
        let stops = grid.sim.open(Kind::Stop);
        let stop = stops.iter().find(|(_, row)| !row.waiting).unwrap();
        grid.sim.execute(stop.0, 0.3);
        wait(5_000).await;
        status(&grid, "stopped", "maxLoss");
        assert_eq!(grid.state()["inventory"], 0.0);
    })
    .await;
}

/// One level part-filled with its stop refused, so its separate stop is position-wide.
async fn position_wide_stop() -> Grid {
    let grid = Grid::at(1_010.0);
    // A stop for 0.3 is worth about 230.
    grid.host.min_notional.set(500.0);
    grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
    grid.start();
    wait(5).await;
    grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
    grid
}

/// It closes whatever the position is when it fires, not the size it was sent with.
#[tokio::test(start_paused = true)]
async fn a_position_wide_stop_books_everything_it_closed() {
    run(async {
        let grid = position_wide_stop().await;
        wait(1_000).await;
        grid.sim.execute(grid.sim.level_at(975.0), 1.0);
        wait(1_000).await;
        let stops = grid.sim.open(Kind::Stop);
        let stop = stops.iter().find(|(_, row)| row.whole).unwrap();
        // In two parts, so the first must not end it.
        grid.sim.execute(stop.0, 0.5);
        grid.sim.execute(stop.0, 0.8);
        wait(20_000).await;
        status(&grid, "stopped", "maxLoss");
        assert!(!grid.sim.told("outside the grid"));
        let lost = 0.3 * 1_000.0 + 975.0 - 1.3 * stop.1.price;
        let booked = grid.state()["realizedPnl"].as_f64().unwrap();
        // Fees come on top of the price loss.
        assert!((-booked - lost).abs() < 2.0, "booked {booked}, lost {lost}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_position_wide_stop_that_is_never_named_does_not_stall_a_loss_close() {
    run(async {
        let grid = position_wide_stop().await;
        grid.sim.whole_stops_hidden.set(true);
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 1, "it still counts as cover");
        grid.op("grid:stop", json!({"id": "g", "close": true}))
            .unwrap();
        wait(60_000).await;
        assert_eq!(grid.sim.position.get(), 0.0);
        status(&grid, "stopped", "user");
        // It was accepted, so it can't arrive later: the cancel by its client ID settles it.
        assert_eq!(grid.sim.cancelled_by_client_id.borrow().len(), 1);
        assert_eq!(grid.sim.live_stops(), []);
    })
    .await;
}

/// The trader may add to the position later, and this stop must not close that.
#[tokio::test(start_paused = true)]
async fn a_separate_stop_keeps_its_own_size() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.start();
        wait(5).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(1_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.3, false)]);
        grid.sim.trader_adds(5.0);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.3, false)]);
        assert!(!grid.sim.told("has no stop"));
    })
    .await;
}

/// The venue may accept a stop under its minimum and refuse it when it fires.
#[tokio::test(start_paused = true)]
async fn a_stop_under_the_minimum_covers_the_whole_position_only_while_that_is_the_grids() {
    run(async {
        let grid = position_wide_stop().await;
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.3, true)]);
        assert_eq!(grid.sim.sent(Kind::Stop), 1);

        grid.sim.trader_adds(5.0);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), []);
        assert!(grid.sim.told("0.3 of the grid’s position has no stop"));
        assert_eq!(grid.state()["inventory"], 0.3);
        assert_eq!(grid.sim.sent(Kind::Stop), 1);
        assert_eq!(grid.sim.sent(Kind::Market), 0);

        // The trader's part goes, so one can cover the grid's again.
        grid.sim.trader_adds(-5.0);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.3, true)]);
    })
    .await;
}

/// The level at 1,000 filled `filled`, its closing order traded `closed`, and then the trader
/// added to the position.
async fn shared_after_a_part_close(filled: f64, closed: f64) -> Grid {
    let grid = resting().await;
    grid.sim.execute(grid.sim.level_at(1_000.0), filled);
    wait(500).await;
    assert_eq!(grid.sim.live_stops(), [(filled, false)]);
    grid.sim.execute(grid.sim.open(Kind::Close)[0].0, closed);
    wait(500).await;
    // Nothing of anyone else's is there to close, so the stop stays as it is.
    assert_eq!(grid.sim.live_stops(), [(filled, false)]);
    grid.sim.trader_adds(5.0);
    grid.sim.writes.borrow_mut().clear();
    grid
}

/// What happened to the stops, in order.
fn stop_writes(grid: &Grid) -> Vec<String> {
    let writes = grid.sim.writes.borrow();
    let writes = writes.iter().map(|(_, what)| what.clone());
    writes.filter(|what| what.contains("Stop")).collect()
}

const TOO_LARGE: &str = "it can also close part of what you added";

/// It would close part of what the trader added. A full level is covered by its own stop, a
/// part fill by a separate one.
#[tokio::test(start_paused = true)]
async fn a_stop_larger_than_what_is_left_is_replaced_once_the_trader_shares_the_position() {
    run(async {
        for (filled, closed, left) in [(1.0, 0.4, 0.6), (0.4, 0.2, 0.2)] {
            let grid = shared_after_a_part_close(filled, closed).await;
            wait(20_000).await;
            assert_eq!(grid.sim.live_stops(), [(left, false)], "{filled}");
            assert_eq!(stop_writes(&grid), ["Stop", "cancel Stop"], "{filled}");
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
            assert_eq!(grid.sim.sent(Kind::Market), 0);
            assert!(!grid.sim.told(TOO_LARGE));
            status(&grid, "paused", "positionMismatch");

            // It closes the grid's part and nothing of the trader's.
            let stop = grid.sim.open(Kind::Stop);
            let stop = stop.iter().find(|(_, row)| !row.waiting).unwrap().0;
            grid.sim.execute(stop, 9.0);
            wait(60_000).await;
            assert_eq!(grid.sim.position.get(), 5.0);
            assert_eq!(grid.state()["inventory"], 0.0);
        }
    })
    .await;
}

/// The stop for part of the fill goes when the level's own takes over, not both.
#[tokio::test(start_paused = true)]
async fn two_stops_for_the_same_fill_leave_one_while_the_trader_shares_the_position() {
    run(async {
        let grid = resting().await;
        grid.sim.trader_adds(5.0);
        // The levels outlive the pause.
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang; 5]);
        let level = grid.sim.level_at(1_000.0);
        wait(6_000).await;
        grid.sim.execute(level, 0.4);
        wait(1_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        grid.sim.execute(level, 0.6);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// The venue could refuse a stop under its minimum when it fires. A level's own stop then stays.
/// The shared one goes, and the trader is told (lead, 2026-12-30).
#[tokio::test(start_paused = true)]
async fn what_is_left_under_the_minimum_has_no_shared_stop_and_the_trader_is_told() {
    run(async {
        for (filled, closed) in [(1.0, 0.995), (0.4, 0.395)] {
            let grid = shared_after_a_part_close(filled, closed).await;
            wait(20_000).await;
            if filled == 1.0 {
                assert_eq!(grid.sim.live_stops(), [(filled, false)]);
                assert_eq!(stop_writes(&grid), [] as [String; 0]);
                assert!(grid.sim.told(TOO_LARGE));
                assert!(grid.sim.told("more than the 0.005 it protects"));
                assert_eq!(grid.state()["unprotectedSize"], 0.0);
            } else {
                assert_eq!(grid.sim.live_stops(), []);
                assert_eq!(stop_writes(&grid), ["cancel Stop"]);
                assert!(grid.sim.told("0.005 of the grid’s position has no stop"));
                assert_eq!(grid.state()["unprotectedSize"], 0.005);
            }
        }
    })
    .await;
}

/// A level's own stop that stays closes more than its level still holds. In a shared position that
/// counts for the other fills, so nothing stops the same part twice (lead, 2026-12-30).
#[tokio::test(start_paused = true)]
async fn what_an_own_stop_covers_too_much_counts_for_the_other_levels() {
    run(async {
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 1.0);
        wait(500).await;
        grid.sim.execute(grid.sim.open(Kind::Close)[0].0, 0.995);
        wait(500).await;
        grid.sim.execute(grid.sim.level_at(975.0), 0.004);
        wait(500).await;
        grid.sim.trader_adds(5.0);
        wait(20_000).await;
        // It is for 1, its level holds 0.005, and the other level's 0.004 is within that.
        assert_eq!(grid.sim.live_stops(), [(1.0, false)]);
        assert_eq!(grid.state()["inventory"], 0.009);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert!(grid.sim.told("more than the 0.005 it protects"));
        assert!(!grid.sim.told("has no stop"));
    })
    .await;
}

/// While the position is only the grid's the shared stop is for all of it. Once the trader adds
/// to it, it is only for the part fills, and the smaller one goes in first (lead, 2026-12-30).
#[tokio::test(start_paused = true)]
async fn the_shared_stop_is_for_everything_until_the_trader_shares_the_position() {
    run(async {
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 1.0);
        wait(1_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false)], "its own");
        assert_eq!(grid.sim.sent(Kind::Stop), 0);
        for price in [975.0, 950.0] {
            grid.sim.execute(grid.sim.level_at(price), 0.1);
        }
        wait(3_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false), (1.2, false)]);
        let stop = grid.state()["stopPrice"].as_f64();
        for order in grid.sim.sent.borrow().iter() {
            match kind(order) {
                Kind::Level => assert_eq!(order.stop_loss, stop, "one price for all"),
                Kind::Stop => assert_eq!(order.price, stop, "one price for all"),
                _ => {}
            }
        }
        grid.sim.writes.borrow_mut().clear();
        grid.sim.trader_adds(5.0);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false), (0.2, false)]);
        assert_eq!(stop_writes(&grid), ["Stop", "cancel Stop"]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// Nobody makes it smaller afterwards, so a grid that keeps its position leaves one that would
/// not close what the trader opens later.
#[tokio::test(start_paused = true)]
async fn a_grid_that_keeps_its_position_leaves_stops_of_its_size() {
    run(async {
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 1.0);
        grid.sim.execute(grid.sim.level_at(975.0), 0.1);
        wait(3_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false), (1.1, false)]);
        grid.op("grid:stop", json!({"id": "g", "close": false}))
            .unwrap();
        wait(20_000).await;
        status(&grid, "stopped", "user");
        assert_eq!(grid.sim.live_stops(), [(1.0, false), (0.1, false)]);

        // Its own stops do for full levels.
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.1);
        wait(2_000).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.9);
        wait(2_000).await;
        assert_eq!(grid.sim.live_stops().len(), 2);
        grid.op("grid:stop", json!({"id": "g", "close": false}))
            .unwrap();
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false)]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_larger_stop_stays_when_the_smaller_one_is_refused() {
    run(async {
        for (filled, closed) in [(1.0, 0.4), (0.4, 0.2)] {
            let grid = shared_after_a_part_close(filled, closed).await;
            grid.sim.fail(Kind::Stop, [rejected()]);
            wait(60_000).await;
            assert_eq!(grid.sim.live_stops(), [(filled, false)]);
            assert_eq!(stop_writes(&grid), ["Stop"]);
            assert_eq!(grid.sim.sent(Kind::Market), 0);
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
            assert!(grid.sim.told(TOO_LARGE));
            status(&grid, "paused", "positionMismatch");
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_smaller_stop_that_was_not_sent_or_lost_its_answer_still_replaces_the_larger_one() {
    run(async {
        let busy = Fault::Refuse(Outcome::NotSent, Some(ErrorKind::RateLimited), None);
        let lost = |landed| Fault::Lose { landed };
        for (fault, sent) in [(busy, 2), (lost(true), 1), (lost(false), 2)] {
            let grid = shared_after_a_part_close(1.0, 0.4).await;
            grid.sim.fail(Kind::Stop, [fault]);
            wait(60_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.6, false)]);
            assert_eq!(grid.sim.sent(Kind::Stop), sent);
        }
    })
    .await;
}

/// A grid told to keep its position ends only once its stops are settled.
#[tokio::test(start_paused = true)]
async fn a_grid_that_keeps_its_position_finishes_replacing_a_stop_first() {
    run(async {
        let busy = Fault::Refuse(Outcome::NotSent, Some(ErrorKind::RateLimited), None);
        for (faults, cancels) in [
            (vec![], vec![]),
            (vec![busy], vec![]),
            // Still there after an answer was lost, so it is cancelled again.
            (vec![], vec![CancelFault::Lose]),
        ] {
            let grid = shared_after_a_part_close(1.0, 0.4).await;
            grid.sim.fail(Kind::Stop, faults);
            grid.sim.fail_cancel(Kind::Stop, cancels);
            // Until just after the grid knows whose position it is.
            while grid.status().0 == "running" {
                wait(1).await;
            }
            grid.op("grid:stop", json!({"id": "g", "close": false}))
                .unwrap();
            wait(60_000).await;
            status(&grid, "stopped", "user");
            assert_eq!(grid.sim.live_stops(), [(0.6, false)]);
        }
    })
    .await;
}

/// A level that filled completely while nothing could find its own stop. What had filled
/// first was too small for a stop of its own, so it has one for the whole position.
/// `closed` of it was then closed.
async fn full_level_with_an_unconfirmed_stop(closed: f64) -> Grid {
    let grid = Grid::at(1_010.0);
    grid.host.min_notional.set(500.0);
    grid.sim.own_stops_hidden.set(true);
    grid.start();
    let level = grid.sim.next_level().await;
    grid.sim.execute(level, 0.3);
    wait(100).await;
    grid.sim.execute(level, 0.7);
    wait(100).await;
    if closed > 0.0 {
        for (id, _) in grid.sim.open(Kind::Close) {
            grid.sim.execute(id, closed);
        }
    }
    wait(60_000).await;
    status(&grid, "paused", "stopUnconfirmed");
    assert_eq!(grid.sim.live_stops(), [(1.0, false), (0.3, true)]);
    grid.sim.writes.borrow_mut().clear();
    grid
}

/// It would also close what the trader added.
#[tokio::test(start_paused = true)]
async fn a_stop_for_the_whole_position_is_replaced_when_the_levels_own_is_unconfirmed() {
    run(async {
        let grid = full_level_with_an_unconfirmed_stop(0.0).await;
        let (lookups, warnings) = (grid.sim.lookups.get(), grid.sim.emits.borrow().len());
        grid.sim.trader_adds(5.0);
        wait(20_000).await;
        // The level's own stop may be there or not, so the grid's second one is an extra.
        assert_eq!(grid.sim.live_stops(), [(1.0, false), (1.0, false)]);
        assert_eq!(stop_writes(&grid), ["Stop", "cancel Stop"]);
        assert!(grid.sim.lookups.get() > lookups);
        let again = {
            let emits = grid.sim.emits.borrow();
            let warnings = emits[warnings..].iter().filter(|(op, _)| op == "warning");
            warnings.count()
        };
        assert_eq!(again, 0, "the user knows already");

        // Its own turns up, so the extra one goes.
        grid.sim.own_stops_hidden.set(false);
        grid.sim.reconnect();
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// The last read finds the level's own stop, so no other is needed.
#[tokio::test(start_paused = true)]
async fn a_level_stop_found_by_the_last_read_needs_no_other() {
    run(async {
        let grid = full_level_with_an_unconfirmed_stop(0.0).await;
        grid.sim.own_stops_hidden.set(false);
        grid.sim.trader_adds(5.0);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false)]);
        assert_eq!(stop_writes(&grid), ["cancel Stop"]);
    })
    .await;
}

/// What is left is too small for a stop of its own.
#[tokio::test(start_paused = true)]
async fn an_unconfirmed_level_under_the_minimum_is_said_to_have_no_stop() {
    run(async {
        let grid = full_level_with_an_unconfirmed_stop(0.7).await;
        assert_eq!(grid.state()["inventory"], 0.3);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        grid.sim.trader_adds(5.0);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false)]);
        assert_eq!(stop_writes(&grid), ["cancel Stop"]);
        assert!(grid.sim.told("0.3 of the grid’s position has no stop"));
        assert_eq!(grid.state()["unprotectedSize"], 0.3);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_for_the_whole_position_stays_when_its_replacement_fails() {
    run(async {
        for (fault, stops, writes) in [
            (rejected(), [(1.0, false), (0.3, true)], &["Stop"][..]),
            // Proven absent, so it is sent again.
            (
                Fault::Lose { landed: false },
                [(1.0, false), (1.0, false)],
                &["Stop", "Stop", "cancel Stop"],
            ),
        ] {
            let grid = full_level_with_an_unconfirmed_stop(0.0).await;
            grid.sim.fail(Kind::Stop, [fault]);
            grid.sim.trader_adds(5.0);
            wait(60_000).await;
            assert_eq!(grid.sim.live_stops(), stops);
            assert_eq!(stop_writes(&grid), writes);
            assert_eq!(grid.sim.sent(Kind::Market), 0);
            assert_eq!(grid.sim.told(TOO_LARGE), writes.len() == 1);
        }
    })
    .await;
}

/// The venue checks its minimum when the stop fires. A long's stop sells and may fill 10%
/// below its trigger; a short's buys, so its trigger is the least it can be worth.
#[tokio::test(start_paused = true)]
async fn a_stop_keeps_its_own_size_only_from_the_minimum_at_its_worst_fill() {
    run(async {
        for (side, slippage) in [(GridSide::Long, 0.9), (GridSide::Short, 1.0)] {
            for (short_by, whole) in [(0.0, false), (0.001, true)] {
                let long = side == GridSide::Long;
                let grid = Grid::at(if long { 1_010.0 } else { 890.0 });
                grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
                let start = grid.start_json(GridParams { side, ..params() });
                grid.op("grid:start", start).unwrap();
                wait(5).await;
                let stop = grid.state()["stopPrice"].as_f64().unwrap();
                let least = (10.0 / (stop * slippage) / 0.001).ceil() * 0.001;
                let filled = least - short_by;
                let level = grid.sim.level_at(if long { 1_000.0 } else { 900.0 });
                grid.sim.execute(level, filled);
                wait(1_000).await;
                let stops = grid.sim.live_stops();
                assert_eq!(stops.len(), 1, "{side:?} {filled}");
                assert!((stops[0].0 - filled).abs() < 1e-9, "{stops:?}");
                assert_eq!(stops[0].1, whole, "{side:?} {filled} at {stop}");
            }
        }
    })
    .await;
}

/// Each is under the minimum, so the trader must see what they add up to.
#[tokio::test(start_paused = true)]
async fn the_size_without_a_stop_is_the_total_over_all_levels() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.host.min_notional.set(500.0);
        grid.start();
        wait(3_000).await;
        for (price, filled) in [(1_000.0, 0.3), (975.0, 0.2)] {
            grid.sim.execute(grid.sim.level_at(price), filled);
        }
        wait(500).await;
        // One for the whole position, until the trader shares it.
        assert_eq!(grid.sim.live_stops(), [(0.5, true)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        grid.sim.trader_adds(5.0);
        wait(60_000).await;
        assert_eq!(grid.state()["inventory"], 0.5);
        assert_eq!(grid.sim.live_stops(), []);
        assert_eq!(grid.state()["unprotectedSize"], 0.5);
        assert!(grid.sim.told("0.5 of the grid’s position has no stop"));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn no_stop_for_the_whole_position_is_sent_over_a_position_the_trader_added_to() {
    run(async {
        for paused in [false, true] {
            let grid = Grid::at(1_010.0);
            grid.host.min_notional.set(500.0);
            grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
            // The level outlives its cancel, so it can fill after the pause.
            grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
            grid.start();
            wait(15).await;
            if paused {
                grid.op("grid:pause", json!({"id": "g"})).unwrap();
                wait(15).await;
            }
            grid.sim.position.set(5.0);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
            wait(30_000).await;
            assert_eq!(grid.sim.sent(Kind::Stop), 0);
            assert!(grid.sim.told("0.3 of the grid’s position has no stop"));
            assert_eq!(grid.sim.position.get(), 5.3);
        }
    })
    .await;
}

/// All it could do then is close the trader's part.
#[tokio::test(start_paused = true)]
async fn a_grid_that_closed_leaves_no_stop_for_the_whole_position() {
    run(async {
        let grid = position_wide_stop().await;
        wait(1_000).await;
        grid.sim.trader_adds(5.0);
        grid.op("grid:stop", json!({"id": "g", "close": true}))
            .unwrap();
        wait(60_000).await;
        status(&grid, "stopped", "user");
        assert!(grid.sim.told("that the grid didn’t open"));
        assert_eq!(grid.sim.live_stops(), []);
        assert_eq!(grid.sim.position.get(), 5.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_grid_that_keeps_its_position_says_its_stop_covers_all_of_it() {
    run(async {
        for hidden in [false, true] {
            let grid = position_wide_stop().await;
            grid.sim.whole_stops_hidden.set(hidden);
            wait(1_000).await;
            grid.op("grid:stop", json!({"id": "g", "close": false}))
                .unwrap();
            wait(60_000).await;
            status(&grid, "stopped", "user");
            assert_eq!(grid.sim.live_stops(), [(0.3, true)]);
            assert!(grid.sim.told("covers your whole position"));
            assert_eq!(grid.sim.told("Check your open orders and position"), hidden);
        }
    })
    .await;
}

/// Its look-up finds it later, and it closed more than it was sent for.
#[tokio::test(start_paused = true)]
async fn a_position_wide_stop_without_an_answer_books_everything_it_closed() {
    run(async {
        for fault in [Fault::Hang, Fault::Lose { landed: true }] {
            let grid = Grid::at(1_010.0);
            grid.host.min_notional.set(500.0);
            grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
            grid.sim.fail(Kind::Stop, [fault]);
            grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
            grid.start();
            wait(5).await;
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
            wait(50).await;
            // The level's cancel is not answered either, so it fills further.
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.2);
            let stops = grid.sim.open(Kind::Stop);
            let stop = stops.iter().find(|(_, row)| row.whole).unwrap().0;
            grid.sim.execute(stop, 0.5);
            wait(200_000).await;
            status(&grid, "stopped", "maxLoss");
            assert_eq!(grid.state()["inventory"], 0.0);
            assert!(!grid.sim.told("outside the grid"));
        }
    })
    .await;
}

/// The list drops a stop once its level fills, so only its own client ID still finds it.
#[tokio::test(start_paused = true)]
async fn a_stop_no_list_ever_showed_is_found_by_its_own_client_id() {
    run(async {
        for filled in [0.0, 1.0] {
            let grid = Grid::at(1_010.0);
            grid.sim.stops_unlisted.set(true);
            grid.start();
            let level = grid.sim.next_level().await;
            grid.sim.execute(level, filled);
            wait(30_000).await;
            status(&grid, "running", "");
            assert_eq!(grid.sim.sent(Kind::Stop), 0);
            assert!(!grid.state()["stopOrderIds"].as_array().unwrap().is_empty());
        }
    })
    .await;
}

/// The placement was given up on, but not yet looked up.
#[tokio::test(start_paused = true)]
async fn a_fill_before_the_look_up_of_a_level_without_an_answer_is_booked_once() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::Hang]);
        grid.start();
        let level = grid.sim.next_level().await;
        wait(130_500).await;
        assert_eq!(grid.state()["unresolved"].as_array().unwrap().len(), 1);
        grid.sim.execute(level, 0.4);
        wait(30_000).await;
        assert_eq!(grid.state()["inventory"], 0.4);
        let stopped: f64 = grid.sim.live_stops().iter().map(|(size, _)| size).sum();
        assert!(stopped >= 0.4, "{stopped} stopped");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_placement_that_is_never_answered_is_looked_up() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::Hang]);
        grid.start();
        wait(60_000).await;
        status(&grid, "running", "");
        wait(100_000).await;
        status(&grid, "paused", "unknownOutcome");
        assert_eq!(grid.state()["unresolved"], json!([]));
        assert!(grid.sim.rows.borrow().values().all(|row| !row.open));
        let sent = grid.sim.sent.borrow();
        let first = sent.iter().filter(|order| order.price == Some(1_000.0));
        assert_eq!(first.count(), 1, "it is never sent again");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_level_that_fills_while_its_cancel_is_out_keeps_a_stop() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::Lose { landed: true }]);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Lose]);
        grid.start();
        let level = grid.sim.next_level().await;
        // Found unfilled and its cancel sent, then it fills in part.
        while !grid.sim.wrote_cancel_of(Kind::Level) {
            wait(5).await;
        }
        grid.sim.execute(level, 0.4);
        wait(60_000).await;
        assert_eq!(grid.state()["inventory"], 0.4);
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        let live: f64 = grid
            .sim
            .open(Kind::Stop)
            .iter()
            .map(|(_, r)| r.amount)
            .sum();
        assert!(live >= 0.4, "{live} stopped");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_level_that_closes_has_its_stop_cancelled() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::Lose { landed: true }]);
        grid.start();
        let level = grid.sim.next_level().await;
        grid.sim.execute(level, 1.0);
        wait(20_000).await;
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(5_000).await;
        // Something else is held, so the venue removes no stop by itself.
        grid.sim.stops_stay.set(true);
        let close = grid.sim.open(Kind::Close)[0].0;
        grid.sim.execute(close, 1.0);
        wait(5_000).await;
        let rows = grid.sim.rows.borrow();
        let stop = rows.values().find(|row| row.parent == Some(level)).unwrap();
        assert!(!stop.open);
        assert!(grid.sim.wrote_cancel_of(Kind::Stop));
    })
    .await;
}

// ---- pause, resume, stop ----

/// Section 13, case 8, without the enforced-risk arm.
#[tokio::test(start_paused = true)]
async fn a_pause_keeps_the_position_and_its_stop_and_a_resume_carries_on() {
    run(async {
        let grid = resting().await;
        grid.sim.trade_to(1_000.0);
        wait(500).await;
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        wait(1_000).await;
        status(&grid, "paused", "user");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        assert_eq!(grid.sim.open(Kind::Close).len(), 0);
        assert_eq!(grid.sim.open(Kind::Stop).len(), 1);
        assert_eq!(grid.sim.position.get(), 1.0);

        assert_eq!(grid.sim.sent(Kind::Stop), 0, "its own stop is enough");

        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(3_000).await;
        status(&grid, "running", "");
        assert_eq!(grid.level_prices(), ALL[..4]);
        assert_eq!(grid.sim.open(Kind::Close).len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_partly_filled_level_gets_its_own_stop_before_it_is_cancelled() {
    run(async {
        let grid = resting().await;
        grid.sim.writes.borrow_mut().clear();
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
        wait(5).await;
        let sent = |what: &str| grid.sim.writes.borrow().iter().any(|(_, w)| w == what);
        assert!(sent("Stop"), "at the fill, not at the pause");
        assert!(!sent("cancel Level"));
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        wait(3_000).await;
        let writes = grid.sim.writes.borrow().clone();
        let at = |what: &str| {
            let at = writes.iter().rposition(|(_, write)| write == what);
            at.unwrap_or_else(|| panic!("no {what} in {writes:?}"))
        };
        assert!(at("Stop") < at("cancel Level"));
        // The level's own stop went with its remainder.
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.sim.position.get(), 0.4);
        status(&grid, "paused", "user");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_partly_filled_level_closes_its_fill_when_its_separate_stop_is_refused() {
    run(async {
        for paused in [false, true] {
            let grid = resting().await;
            grid.sim.fail(Kind::Stop, [rejected()]);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
            if paused {
                grid.op("grid:pause", json!({"id": "g"})).unwrap();
            }
            wait(3_000).await;
            assert_eq!(grid.level_prices(), [] as [f64; 0]);
            assert_eq!(grid.sim.sent(Kind::Market), 1, "its own stop does nothing");
            assert_eq!(grid.sim.position.get(), 0.0);
            assert!(grid.sim.told("0.4 is being closed at market"));
            status(&grid, "paused", "stopUnconfirmed");
        }
    })
    .await;
}

/// A level's own stop is listed from the start, but does nothing until the level is full.
#[tokio::test(start_paused = true)]
async fn a_part_fill_has_a_separate_stop_until_the_levels_own_one_works() {
    run(async {
        let grid = resting().await;
        let level = grid.sim.level_at(1_000.0);
        grid.sim.execute(level, 0.4);
        wait(1_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert!(grid.level_prices().contains(&1_000.0), "it may fill on");
        grid.sim.execute(level, 0.3);
        wait(1_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.7, false)], "one for all of it");
        grid.sim.execute(level, 0.3);
        wait(2_000).await;
        // The shared one stays until the grid holds nothing, and does no harm.
        assert_eq!(grid.sim.live_stops(), [(1.0, false), (0.7, false)]);
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
        status(&grid, "running", "");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_part_fill_whose_stop_is_not_answered_is_unprotected_and_holds_back_the_next_level() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.start();
        let level = grid.sim.next_level().await;
        grid.sim.fail(Kind::Stop, vec![busy(); 3]);
        grid.sim.execute(level, 0.4);
        wait(300).await;
        let state = grid.state();
        assert_eq!(state["unprotectedSize"], 0.4);
        assert_eq!(state["levels"][4]["unprotected"], true, "{state}");
        assert_eq!(grid.sim.sent(Kind::Level), 1, "the next level waits");
        wait(5_000).await;
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(grid.level_prices(), ALL);
    })
    .await;
}

/// The remainder goes only once the stop is known to be there, or cannot be confirmed.
#[tokio::test(start_paused = true)]
async fn a_part_filled_level_waits_for_its_separate_stop_but_not_for_ever() {
    run(async {
        for landed in [true, false] {
            let grid = resting().await;
            let fault = if landed {
                Fault::Hang
            } else {
                Fault::Lose { landed }
            };
            grid.sim.fail(Kind::Stop, [fault]);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
            wait(5).await;
            grid.op("grid:pause", json!({"id": "g"})).unwrap();
            wait(500).await;
            assert_eq!(grid.level_prices(), [1_000.0]);
            assert_eq!(grid.state()["unprotectedSize"], 0.4);
            wait(180_000).await;
            assert_eq!(grid.level_prices(), [] as [f64; 0]);
            assert_eq!(grid.sim.sent(Kind::Stop), 2, "one more after 3 seconds");
            assert_eq!(grid.sim.sent(Kind::Market), 0);
            assert_eq!(grid.sim.position.get(), 0.4);
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
            assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
            assert!(!grid.sim.told("may have no stop"));
            // The exchange never named the first, so that one stays open to question.
            let reason = if landed { "user" } else { "stopUnconfirmed" };
            status(&grid, "paused", reason);
        }
    })
    .await;
}

/// Its own stop is still listed, but does nothing for a part fill.
#[tokio::test(start_paused = true)]
async fn a_part_filled_level_that_may_still_be_open_after_a_failed_stop_is_shown() {
    run(async {
        for refused in [true, false] {
            let grid = resting().await;
            if refused {
                grid.sim.fail(Kind::Stop, [rejected()]);
            }
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
            wait(5).await;
            grid.sim
                .fail_cancel(Kind::Level, vec![CancelFault::Lose; 5]);
            grid.op("grid:pause", json!({"id": "g"})).unwrap();
            wait(3_000).await;
            let told = "The level at 1000 may still be open with no stop";
            assert_eq!(grid.sim.told(told), refused);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_for_the_whole_position_covers_what_its_level_fills_next() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.host.min_notional.set(500.0);
        grid.start();
        wait(3_000).await;
        for _ in 0..2 {
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.2);
            wait(1_000).await;
        }
        assert_eq!(grid.sim.sent(Kind::Stop), 1);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_level_that_fills_while_it_is_cancelled_is_read_and_kept() {
    run(async {
        let grid = resting().await;
        let level = grid.sim.level_at(1_000.0);
        grid.sim.silent.set(true);
        grid.sim.execute(level, 1.0);
        grid.sim.silent.set(false);
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        wait(1_000).await;
        assert_eq!(grid.state()["inventory"], 1.0);
        assert_eq!(grid.sim.open(Kind::Stop).len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unknown_level_cancel_pauses_and_is_not_replaced() {
    run(async {
        let grid = resting().await;
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Lose]);
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        wait(500).await;
        assert_eq!(grid.level_prices().len(), 1);
        assert!(grid.sim.told("couldn’t confirm that a level was cancelled"));
        assert_eq!(grid.sim.sent(Kind::Level), 5);
        wait(3_000).await;
        assert_eq!(grid.level_prices(), [] as [f64; 0], "still open, so again");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn stopping_keeps_the_position_unless_the_user_says_close() {
    run(async {
        let grid = resting().await;
        grid.sim.trade_to(1_000.0);
        wait(500).await;
        grid.op("grid:stop", json!({"id": "g"})).unwrap();
        wait(2_000).await;
        status(&grid, "stopped", "user");
        assert_eq!(grid.sim.position.get(), 1.0);
        assert_eq!(grid.sim.open(Kind::Stop).len(), 1, "its stop stays");
        assert!(grid.factory.active_grids().is_empty());

        let grid = resting().await;
        grid.sim.trade_to(1_000.0);
        wait(500).await;
        grid.op("grid:stop", json!({"id": "g", "close": true}))
            .unwrap();
        wait(2_000).await;
        status(&grid, "stopped", "user");
        assert_eq!(grid.sim.position.get(), 0.0);
        assert!(grid.sim.rows.borrow().values().all(|row| !row.open));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_duration_ends_the_grid_as_the_user_chose() {
    run(async {
        for (ending, left) in [("keep", 1.0), ("close", 0.0)] {
            let grid = Grid::at(1_010.0);
            let mut start = grid.start_json(params());
            start["durationMs"] = json!(60_000);
            start["onDuration"] = json!(ending);
            grid.op("grid:start", start).unwrap();
            wait(3_000).await;
            grid.sim.trade_to(1_000.0);
            wait(55_000).await;
            status(&grid, "running", "");
            wait(5_000).await;
            status(&grid, "stopped", "duration");
            assert_eq!(grid.sim.position.get(), left);
        }
    })
    .await;
}

// ---- section 6, the loss limit ----

/// A grid holding two levels, with 180 a unit still to lose before its venue stops.
async fn holding() -> Grid {
    let grid = resting().await;
    grid.sim.trade_to(975.0);
    wait(1_000).await;
    assert_eq!(grid.sim.position.get(), 2.0);
    grid
}

/// Section 13, cases 3 and 11: the host closes first when no venue stop can.
#[tokio::test(start_paused = true)]
async fn at_the_loss_limit_the_close_does_not_wait_for_the_cancels() {
    run(async {
        let grid = holding().await;
        grid.sim.writes.borrow_mut().clear();
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        // Mark falls through the stops without the simulated venue firing any.
        grid.sim.quote(480.0);
        wait(100).await;
        let writes = grid.sim.writes.borrow().clone();
        assert_eq!(writes[0].1, "Market", "{writes:?}");
        assert_eq!(writes[0].0, writes[1].0, "in the same moment");
        assert!(writes[1..].iter().any(|(_, what)| what == "cancel Level"));
        assert_eq!(grid.sim.position.get(), 0.0);
        status(&grid, "stopping", "maxLoss");

        // A late fill of the level whose cancel is unanswered is closed the same way.
        let left = grid.sim.open(Kind::Level);
        assert_eq!(left.len(), 1);
        grid.sim.execute(left[0].0, 1.0);
        wait(3_000).await;
        assert_eq!(grid.sim.sent(Kind::Market), 2);
        wait(12_000).await;
        status(&grid, "stopped", "maxLoss");
        assert_eq!(grid.sim.position.get(), 0.0);
        assert!(grid.sim.rows.borrow().values().all(|row| !row.open));
    })
    .await;
}

/// Section 6, step 5: every level confirmed ended, then the stops.
#[tokio::test(start_paused = true)]
async fn a_loss_close_keeps_every_stop_until_the_last_level_has_ended() {
    run(async {
        let grid = holding().await;
        grid.sim.stops_stay.set(true);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        grid.sim.quote(480.0);
        wait(200).await;
        assert_eq!(grid.sim.position.get(), 0.0);
        // A reconnect brings a fresh flat read while one level still rests.
        grid.sim.reconnect();
        wait(7_000).await;
        assert_eq!(grid.level_prices().len(), 1);
        let cancelled = |grid: &Grid| {
            let writes = grid.sim.writes.borrow();
            writes.iter().filter(|(_, w)| w == "cancel Stop").count()
        };
        assert_eq!(cancelled(&grid), 0);
        wait(30_000).await;
        assert_eq!(cancelled(&grid), 2);
        status(&grid, "stopped", "maxLoss");
        assert!(grid.sim.rows.borrow().values().all(|row| !row.open));
    })
    .await;
}

/// A level's stop is reduce-only at its full size, so it can close another level's fill.
#[tokio::test(start_paused = true)]
async fn a_stop_that_closes_another_levels_fill_leaves_nothing_behind() {
    run(async {
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
        grid.sim.execute(grid.sim.level_at(975.0), 0.5);
        wait(1_000).await;
        grid.sim.stops_stay.set(true);
        let stops = grid.sim.open(Kind::Stop);
        let live = stops.iter().find(|(_, row)| !row.waiting).unwrap();
        grid.sim.execute(live.0, 0.9);
        wait(20_000).await;
        status(&grid, "stopped", "maxLoss");
        assert!(grid.sim.rows.borrow().values().all(|row| !row.open));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn opening_orders_are_cancelled_before_closing_ones() {
    run(async {
        let grid = holding().await;
        grid.sim.writes.borrow_mut().clear();
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        wait(100).await;
        let writes = grid.sim.writes.borrow();
        let writes: Vec<_> = writes.iter().map(|(_, what)| what.as_str()).collect();
        assert_eq!(
            writes,
            [
                "cancel Level",
                "cancel Level",
                "cancel Level",
                "cancel Close",
                "cancel Close"
            ]
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_cannot_be_settled_does_not_keep_the_grid_stopping() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.sim.fail(Kind::Stop, [Fault::Lose { landed: false }]);
        grid.start();
        wait(5).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        grid.sim.lists_fail.set(true);
        wait(30_000).await;
        grid.op("grid:stop", json!({"id": "g"})).unwrap();
        wait(30_000).await;
        status(&grid, "stopped", "user");
        assert!(grid.sim.told("Check your open orders and position"));
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
        assert_eq!(grid.sim.live_stops(), [(0.3, false)]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn stopping_again_reads_a_level_that_could_not_be_settled() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.fail(Kind::Level, [Fault::Lose { landed: true }]);
        grid.sim.lookups_fail.set(true);
        grid.start();
        wait(30_000).await;
        let stop = || grid.op("grid:stop", json!({"id": "g"}));
        stop().unwrap();
        wait(30_000).await;
        assert_eq!(grid.status().0, "stopping", "the level may still rest");
        grid.sim.lookups_fail.set(false);
        stop().unwrap();
        wait(5_000).await;
        assert_eq!(grid.status().0, "stopped");
        assert!(grid.sim.rows.borrow().values().all(|row| !row.open));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_venue_stop_that_fires_ends_the_grid_as_max_loss() {
    run(async {
        let grid = holding().await;
        let stop = grid.sim.open(Kind::Stop);
        let live = stop.iter().find(|(_, row)| !row.waiting).unwrap();
        grid.sim.execute(live.0, 1.0);
        wait(3_000).await;
        status(&grid, "stopped", "maxLoss");
        assert_eq!(grid.sim.position.get(), 0.0);
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unsent_loss_close_is_retried_three_times_and_the_stops_stay() {
    run(async {
        let grid = holding().await;
        grid.sim.fail(Kind::Market, vec![busy(); 20]);
        grid.sim.quote(480.0);
        wait(30_000).await;
        assert_eq!(grid.sim.sent(Kind::Market), 4);
        assert_eq!(grid.sim.open(Kind::Stop).len(), 2);
        assert!(grid.sim.told("Check your position"));
        status(&grid, "stopping", "maxLoss");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unknown_loss_close_is_never_resent() {
    run(async {
        let grid = holding().await;
        grid.sim.fail(Kind::Market, [Fault::Lose { landed: false }]);
        grid.sim.quote(480.0);
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Market), 1);
        assert_eq!(grid.sim.open(Kind::Stop).len(), 2);
        assert!(grid.sim.told("Check your position"));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_loss_close_refused_for_resting_closes_waits_for_them_to_go() {
    run(async {
        let grid = holding().await;
        grid.sim.fail(Kind::Market, [rejected()]);
        grid.sim.quote(480.0);
        wait(5_000).await;
        let writes = grid.sim.writes.borrow().clone();
        let last_close = writes
            .iter()
            .rposition(|(_, w)| w == "cancel Close")
            .unwrap();
        let retry = writes.iter().rposition(|(_, w)| w == "Market").unwrap();
        assert!(last_close < retry);
        status(&grid, "stopped", "maxLoss");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_loss_limit_still_works_while_paused() {
    run(async {
        let grid = holding().await;
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        wait(1_000).await;
        grid.sim.quote(480.0);
        wait(3_000).await;
        status(&grid, "stopped", "maxLoss");
        assert_eq!(grid.sim.position.get(), 0.0);
    })
    .await;
}

// ---- uncertain fills and the live position ----

#[tokio::test(start_paused = true)]
async fn fills_missed_while_the_feed_was_down_are_read_back() {
    run(async {
        let grid = resting().await;
        grid.sim.silent.set(true);
        grid.sim.trade_to(975.0);
        wait(1_000).await;
        assert_eq!(grid.state()["inventory"], 0.0);
        grid.sim.reconnect();
        wait(2_000).await;
        assert_eq!(grid.state()["inventory"], 2.0);
        assert_eq!(grid.sim.open(Kind::Close).len(), 2);
        status(&grid, "running", "");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn nothing_but_protection_is_placed_while_fills_are_uncertain() {
    run(async {
        let grid = resting().await;
        grid.sim.silent.set(true);
        grid.sim.trade_to(1_000.0);
        grid.sim.lookups_fail.set(true);
        grid.sim.reconnect();
        wait(5_000).await;
        assert_eq!(grid.sim.sent(Kind::Close), 0);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        wait(20_000).await;
        assert_eq!(grid.status().0, "paused");
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        assert!(!grid.sim.open(Kind::Stop).is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_position_the_user_changed_pauses_the_grid() {
    run(async {
        let grid = holding().await;
        grid.sim.position.set(3.5);
        grid.sim.publish(safe_cex_algos::Change {
            positions: true,
            ..Default::default()
        });
        wait(4_000).await;
        status(&grid, "running", "");
        wait(2_000).await;
        status(&grid, "paused", "positionMismatch");
        assert_eq!(grid.sim.position.get(), 3.5, "it does not guess");
    })
    .await;
}

/// The lead's note on step 2: a close must not come out a lot too big.
#[tokio::test(start_paused = true)]
async fn a_close_never_exceeds_the_live_position() {
    run(async {
        let grid = holding().await;
        grid.sim.position.set(1.2004);
        grid.sim.publish(safe_cex_algos::Change {
            positions: true,
            ..Default::default()
        });
        grid.op("grid:stop", json!({"id": "g", "close": true}))
            .unwrap();
        wait(20).await;
        let sent = grid.sim.sent.borrow();
        let close = sent.iter().find(|order| kind(order) == Kind::Market);
        assert_eq!(close.unwrap().amount, 1.2);
    })
    .await;
}

// ---- re-anchor ----

async fn anchored(min_notional: f64) -> Grid {
    let grid = Grid::at(1_010.0);
    let mut start = grid.start_json(params());
    start["reanchor"] = json!(true);
    grid.op("grid:start", start).unwrap();
    wait(3_000).await;
    grid.host.min_notional.set(min_notional);
    grid
}

#[tokio::test(start_paused = true)]
async fn a_flat_grid_moves_only_after_every_old_level_is_gone() {
    run(async {
        let grid = anchored(10.0).await;
        grid.sim.writes.borrow_mut().clear();
        grid.sim.quote(1_055.0);
        wait(5_000).await;
        assert_eq!(
            grid.level_prices(),
            [950.0, 975.0, 1_000.0, 1_025.0, 1_050.0]
        );
        let writes = grid.sim.writes.borrow().clone();
        let first = writes.iter().position(|(_, what)| what == "Level").unwrap();
        let cancels = writes.iter().filter(|(_, what)| what == "cancel Level");
        assert_eq!((first, cancels.count()), (5, 5));
        for pair in writes.windows(2) {
            assert!(pair[1].0 - pair[0].0 >= 124.0, "at most 8 a second");
        }
        grid.sim.quote(1_105.0);
        wait(5_000).await;
        assert_eq!(grid.level_prices()[4], 1_050.0, "once a minute at most");
        wait(60_000).await;
        grid.sim.quote(1_105.1);
        wait(5_000).await;
        assert_eq!(grid.level_prices()[4], 1_100.0);
    })
    .await;
}

/// Section 13, case 14.
#[tokio::test(start_paused = true)]
async fn a_fill_in_the_middle_of_a_move_ends_it() {
    run(async {
        let grid = anchored(10.0).await;
        grid.sim.quote(1_055.0);
        wait(200).await;
        let left = grid.level_prices();
        assert!((1..5).contains(&left.len()), "{left:?}");
        grid.sim
            .execute(grid.sim.level_at(left[left.len() - 1]), 1.0);
        wait(5_000).await;
        let sent = grid.sim.sent.borrow();
        let levels = sent.iter().filter(|order| kind(order) == Kind::Level);
        for order in levels {
            assert!(ALL.contains(&order.price.unwrap()));
            assert_eq!(order.stop_loss, sent[0].stop_loss);
        }
        drop(sent);
        assert_eq!(grid.level_prices().len(), 4, "the others are back");
        assert_eq!(grid.state()["shift"], 0);
        status(&grid, "running", "");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_move_below_the_venue_minimum_pauses() {
    run(async {
        let grid = anchored(990.0).await;
        grid.sim.quote(1_055.0);
        wait(3_000).await;
        status(&grid, "paused", "belowMinimum");
    })
    .await;
}

// ---- starts and updates ----

/// Section 13, cases 6 and 12.
#[tokio::test(start_paused = true)]
async fn starts_are_refused_before_anything_is_sent() {
    run(async {
        let refused = |change: &dyn Fn(&Grid) -> serde_json::Value, text: &str| {
            let grid = Grid::at(1_010.0);
            let start = change(&grid);
            let error = grid.op("grid:start", start).unwrap_err();
            assert!(error.contains(text), "{error}");
            assert!(grid.sim.sent.borrow().is_empty());
            assert!(grid.factory.active_grids().is_empty());
        };
        let with = |params| move |grid: &Grid| grid.start_json(params);
        let small = GridParams {
            size: 0.05,
            max_loss: 10.0,
            ..params()
        };
        refused(&with(small), "below the exchange’s minimum order");
        let tight = GridParams {
            max_loss: 100.0,
            ..params()
        };
        refused(&with(tight), "inside the range");
        let narrow = GridParams {
            lower: 999.0,
            ..params()
        };
        refused(&with(narrow), "doesn’t cover the fees");
        let changed = |grid: &Grid| {
            let mut start = grid.start_json(params());
            start["plan"]["stopPrice"] = json!(700.0);
            start
        };
        refused(&changed, "plan changed");
        let holding = |grid: &Grid| {
            grid.sim.position.set(-0.5);
            grid.sim.publish(Default::default());
            grid.start_json(params())
        };
        refused(&holding, "Close your BTC position first");
        let busy = |grid: &Grid| {
            grid.host.refusal.replace(Some("A chase is running".into()));
            grid.start_json(params())
        };
        refused(&busy, "A chase is running");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn one_grid_a_symbol_and_one_use_of_an_id() {
    run(async {
        let grid = resting().await;
        let again = grid
            .op("grid:start", grid.start_json(params()))
            .unwrap_err();
        assert!(again.contains("already running"), "{again}");
        let mut other = grid.start_json(params());
        other["id"] = json!("other");
        let error = grid.op("grid:start", other).unwrap_err();
        assert!(error.contains("already running on BTC"), "{error}");
        assert!(grid.op("grid:pause", json!({"id": "missing"})).is_err());
    })
    .await;
}

/// Section 13, case 7.
#[tokio::test(start_paused = true)]
async fn an_update_during_an_unanswered_command_is_refused() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.start();
        let update = || json!({"id": "g", "reanchor": true});
        let error = grid.op("grid:update", update()).unwrap_err();
        assert!(error.contains("waiting for the exchange"), "{error}");
        assert_eq!(grid.state()["reanchor"], false);
        wait(3_000).await;
        grid.op("grid:update", update()).unwrap();
        assert_eq!(grid.state()["reanchor"], true);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_range_changes_only_while_paused_and_empty() {
    run(async {
        let grid = resting().await;
        let wider = GridParams {
            lower: 880.0,
            max_loss: 1_100.0,
            ..params()
        };
        let mut update = json!({"id": "g", "range": grid.start_json(wider)});
        update["plan"] = update["range"]["plan"].clone();
        let error = grid.op("grid:update", update.clone()).unwrap_err();
        assert!(error.contains("Pause the grid"), "{error}");
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        // The levels are kept for 3 seconds, in case a fill of one is still on its way.
        wait(4_000).await;
        grid.op("grid:update", update).unwrap();
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(3_000).await;
        assert_eq!(grid.level_prices(), [880.0, 910.0, 940.0, 970.0, 1_000.0]);
    })
    .await;
}

// ---- leaving and joining a server ----

/// Everything the client keeps, with the grid's copy unpacked so that a test can change it.
fn saved(grid: &Grid) -> serde_json::Value {
    let text = json!([grid.state()]).to_string();
    let mut kept: serde_json::Value = serde_json::from_str(&text).unwrap();
    kept[0]["saved"] = unpack::<serde_json::Value>(&kept[0]["saved"], &mut UNPACKED_MAX.clone())
        .unwrap()
        .unwrap();
    kept
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_cancels_the_levels_and_keeps_the_position_and_its_stops() {
    run(async {
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 1.0);
        grid.sim.execute(grid.sim.level_at(975.0), 0.4);
        wait(1_000).await;
        assert!(grid.factory.shutdown(StopReason::ServerRestart).await);
        status(&grid, "paused", "serverRestart");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        // They can only reduce the position (lead, 2026-12-31).
        assert_eq!(grid.sim.open(Kind::Close).len(), 2);
        assert_eq!(grid.sim.position.get(), 1.4);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        let stopped: f64 = grid.sim.live_stops().iter().map(|(size, _)| size).sum();
        assert!(stopped >= 1.4, "{stopped} stopped");
        for op in ["grid:resume", "grid:state"] {
            let data = if op == "grid:state" {
                saved(&grid)
            } else {
                json!({"id": "g"})
            };
            assert!(grid.op(op, data).unwrap_err().contains("restarting"));
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_cancel_has_its_eight_seconds_once_it_left() {
    for (waits, fault) in [
        (17_000, None),
        (17_000, Some(CancelFault::Hang)),
        (0, Some(CancelFault::Hang)),
    ] {
        run(async move {
            let grid = resting().await;
            let levels = grid.level_prices().len();
            grid.sim.cancels_wait.set(waits);
            grid.sim.fail_cancel(Kind::Level, fault);
            grid.factory.pause_all(StopReason::OwnerMoved);
            wait(waits + 7_900).await;
            // Still in time: nothing is asked again and no cancel is given up.
            let cancels = |grid: &Grid| {
                let writes = grid.sim.writes.borrow();
                writes
                    .iter()
                    .filter(|(_, what)| what == "cancel Level")
                    .count()
            };

            assert_eq!(cancels(&grid), levels, "{waits} {fault:?}");
            wait(waits + 10_000).await;
            assert_eq!(
                cancels(&grid) > levels,
                fault.is_some(),
                "{waits} {fault:?}"
            );
        })
        .await;
    }
}

/// A server that stops has 8 seconds, and each command leaves Hyperliquid's engine 334 ms after
/// the last (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_shutdown_cancels_every_level_in_one_command_the_nearest_first() {
    run(async {
        let grid = resting().await;
        let mut levels = grid.level_prices();
        levels.sort_by(|a, b| b.total_cmp(a));
        assert!(grid.factory.shutdown(StopReason::ServerRestart).await);
        assert_eq!(*grid.sim.cancels.borrow(), [levels.len()]);
        let named = grid.sim.cancelled.borrow();
        let price = |id: &u64| grid.sim.rows.borrow()[id].price;
        assert_eq!(named.iter().map(price).collect::<Vec<_>>(), levels);
    })
    .await;
}

/// Many accounts share the exchange's request limit (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn cancelled_levels_are_settled_by_one_list_and_one_read_of_the_fills() {
    run(async {
        let paused = async |set: fn(&Grid)| {
            let grid = resting().await;
            grid.sim.lookups.set(0);
            grid.sim.lists.set(0);
            grid.sim.looking.set((0, 0));
            set(&grid);
            grid.factory.pause_all(StopReason::OwnerMoved);
            grid
        };
        let reads = |grid: &Grid| {
            let sim = &grid.sim;
            (sim.lists.get(), sim.fill_reads.get(), sim.lookups.get())
        };

        let grid = paused(|_| {}).await;
        wait(1_000).await;
        assert!(grid.level_prices().is_empty());
        assert_eq!(reads(&grid), (1, 1, 0));
        assert_eq!(warnings(&grid), 0);

        // What a level bought in the meantime is known, also when no fill was announced.
        let grid = paused(|grid| {
            grid.sim.silent.set(true);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
            grid.sim.silent.set(false);
        })
        .await;
        wait(1_000).await;
        assert_eq!(
            grid.sim.live_stops().iter().map(|stop| stop.0).sum::<f64>(),
            0.4
        );
        assert_eq!(reads(&grid).0, 1);
        assert_eq!(reads(&grid).1, 1);

        // A fill the read did not have yet still counts, and has its one stop.
        for amount in [0.4, f64::INFINITY] {
            let grid = resting().await;
            let id = grid.sim.level_at(1_000.0);
            let amount = amount.min(grid.sim.rows.borrow()[&id].amount);
            grid.sim.fills_late.set(true);
            grid.sim.silent.set(true);
            grid.sim.execute(id, amount);
            grid.sim.silent.set(false);
            grid.factory.pause_all(StopReason::OwnerMoved);
            wait(2_000).await;
            assert_eq!(grid.sim.fill_reads.get(), 1);
            grid.sim.tell_fill(1_000.0, amount);
            wait(3_000).await;
            let stops = grid.sim.live_stops();
            assert_eq!(
                stops.iter().map(|stop| stop.0).sum::<f64>(),
                amount,
                "{stops:?}"
            );
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
        }

        // Without the fills, and without the list, each is looked up, a few at a time.
        let grid = paused(|grid| grid.sim.fills_fail.set(true)).await;
        wait(1_000).await;
        assert_eq!(reads(&grid), (1, 1, 5));
        assert_eq!(grid.sim.looking.get(), (0, 4));

        let grid = paused(|grid| grid.sim.lists_fail.set(true)).await;
        wait(1_900).await;
        assert_eq!(reads(&grid), (1, 0, 0));
        wait(1_000).await;
        assert_eq!(reads(&grid), (1, 0, 5));
        assert_eq!(grid.sim.looking.get(), (0, 4));
        assert_eq!(warnings(&grid), 0);
    })
    .await;
}

/// One order's own trouble says nothing about the others.
#[tokio::test(start_paused = true)]
async fn each_level_of_one_cancel_has_its_own_result() {
    run(async {
        let grid = resting().await;
        let levels = grid.level_prices().len();
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Lose]);
        grid.factory.pause_all(StopReason::OwnerMoved);
        wait(500).await;
        assert_eq!(grid.level_prices().len(), 1);
        wait(20_000).await;
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        assert_eq!(*grid.sim.cancels.borrow(), [levels, 1]);

        // The trader hears about a lost answer once, not once for each level.
        let grid = resting().await;
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Lose; 5]);
        grid.factory.pause_all(StopReason::OwnerMoved);
        wait(500).await;
        assert!(
            grid.sim
                .told("We couldn’t confirm that 5 levels were cancelled")
        );
        let warned = |(op, _): &&(String, serde_json::Value)| op == "warning";
        assert_eq!(grid.sim.emits.borrow().iter().filter(warned).count(), 1);
        wait(20_000).await;
        assert_eq!(grid.level_prices(), [] as [f64; 0]);

        // One that filled first is not a failure.
        let grid = resting().await;
        grid.sim.fills_before_cancel.set(true);
        grid.factory.pause_all(StopReason::OwnerMoved);
        wait(5_000).await;
        assert_eq!(*grid.sim.cancels.borrow(), [levels]);
        status(&grid, "paused", "ownerMoved");
        assert_eq!(grid.state()["inventory"], 1.0);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// The trader is cancelling one level at that moment. That is tried again soon, without a word,
/// and the levels tried again go together too.
#[tokio::test(start_paused = true)]
async fn a_cancel_that_never_left_is_tried_again_in_one_command() {
    run(async {
        let grid = resting().await;
        let levels = grid.level_prices().len();
        grid.sim
            .fail_cancel(Kind::Level, vec![CancelFault::Refuse; levels]);
        grid.factory.pause_all(StopReason::OwnerMoved);
        wait(1_000).await;
        assert_eq!(*grid.sim.cancels.borrow(), [levels, levels]);
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        assert!(!grid.sim.told("couldn’t confirm"));

        // It isn't tried for ever before the trader hears of it.
        let grid = resting().await;
        grid.sim
            .fail_cancel(Kind::Level, vec![CancelFault::Refuse; 9 * levels]);
        grid.factory.pause_all(StopReason::OwnerMoved);
        wait(2_500).await;
        assert!(
            grid.sim
                .told("We couldn’t confirm that 5 levels were cancelled")
        );
    })
    .await;
}

/// The cancel never arrives before the server is gone. The restored grid finds the levels and
/// cancels them before anything else, and a resume waits for that.
#[tokio::test(start_paused = true)]
async fn levels_a_restart_left_open_are_cancelled_first_after_it() {
    run(async {
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
        wait(1_000).await;
        let levels = grid.level_prices().len();
        grid.sim
            .fail_cancel(Kind::Level, vec![CancelFault::Hang; levels]);
        assert!(!grid.factory.shutdown(StopReason::ServerRestart).await);
        assert_eq!(grid.level_prices().len(), levels);
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.sim.cancels.borrow_mut().clear();
        let before = grid.sim.writes.borrow().len();
        grid.op("grid:state", kept).unwrap();
        wait(1_000).await;
        assert_eq!(*grid.sim.cancels.borrow().first().unwrap(), levels);
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        let wrote = grid.sim.writes.borrow();
        assert!(
            wrote[before..]
                .iter()
                .all(|(_, what)| what.starts_with("cancel ")),
            "{wrote:?}"
        );
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        status(&grid, "paused", "serverRestart");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_ends_in_one_window_when_a_cancel_is_not_answered() {
    run(async {
        let grid = resting().await;
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        let before = tokio::time::Instant::now();
        assert!(!grid.factory.shutdown(StopReason::ServerRestart).await);
        let took = before.elapsed().as_millis();
        assert!((8_000..8_100).contains(&took), "{took}");
        assert_eq!(grid.level_prices().len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_drained_grid_says_what_it_still_waits_for_and_can_be_resumed() {
    run(async {
        let grid = resting().await;
        let levels = grid.level_prices();
        assert_eq!(grid.factory.resting().len(), levels.len());
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Lose]);
        grid.factory.pause_all(StopReason::OwnerMoved);
        let job = grid.factory.jobs().remove(0);
        assert_eq!((job.paused, job.settling), (true, true));
        wait(20_000).await;
        status(&grid, "paused", "ownerMoved");
        assert!(!grid.factory.jobs()[0].settling);
        assert!(grid.factory.resting().is_empty());
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(3_000).await;
        assert_eq!(grid.level_prices(), levels);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_frozen_grid_is_shown_paused_and_sends_nothing() {
    run(async {
        let grid = resting().await;
        let (levels, writes) = (grid.level_prices(), grid.sim.writes.borrow().len());
        grid.factory.freeze(StopReason::OwnerMoved);
        wait(5_000).await;
        status(&grid, "paused", "ownerMoved");
        assert_eq!(grid.level_prices(), levels);
        assert_eq!(grid.sim.writes.borrow().len(), writes);
        assert!(grid.op("grid:resume", json!({"id": "g"})).is_err());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_restored_grid_is_paused_and_runs_on_when_resumed() {
    run(async {
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 1.0);
        wait(1_000).await;
        grid.factory.shutdown(StopReason::ServerRestart).await;
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.op("grid:state", kept.clone()).unwrap();
        wait(10_000).await;
        status(&grid, "paused", "serverRestart");
        assert_eq!(grid.state()["inventory"], 1.0);
        assert_eq!(grid.state()["unresolved"], json!([]));
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        // A second device sends its own copy.
        grid.op("grid:state", kept).unwrap();
        assert_eq!(grid.factory.active_grids().len(), 1);

        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(10_000).await;
        status(&grid, "running", "");
        assert_eq!(grid.sim.open(Kind::Close).len(), 1);
        assert_eq!(grid.level_prices(), ALL[..4]);
    })
    .await;
}

/// A crash cancels nothing, and levels can fill while no server runs.
#[tokio::test(start_paused = true)]
async fn a_grid_restored_after_a_crash_counts_what_filled_and_cancels_what_rests() {
    run(async {
        let grid = resting().await;
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.sim.execute(grid.sim.level_at(1_000.0), 1.0);
        grid.sim.execute(grid.sim.level_at(975.0), 0.4);
        grid.op("grid:state", kept).unwrap();
        wait(20_000).await;
        status(&grid, "paused", "serverRestart");
        assert_eq!(grid.state()["inventory"], 1.4);
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        let stopped: f64 = grid.sim.live_stops().iter().map(|(size, _)| size).sum();
        assert!(stopped >= 1.4, "{stopped} stopped");
        assert_eq!(grid.sim.sent(Kind::Market), 0);
    })
    .await;
}

/// A grid whose server crashed, brought back after `fills` came in, with `faults` on what
/// it sends. Returns what it wrote, with the time since the restore.
async fn restored_after(
    fills: &[(f64, f64)],
    faults: Vec<(Kind, Fault)>,
    resume: bool,
) -> (Grid, Vec<(f64, String)>) {
    let grid = resting().await;
    let kept = saved(&grid);
    let grid = grid.moved();
    for (price, amount) in fills {
        grid.sim.execute(grid.sim.level_at(*price), *amount);
    }
    grid.sim.writes.borrow_mut().clear();
    for (kind, fault) in faults {
        grid.sim.fail(kind, [fault]);
    }
    let from = now_ms();
    grid.op("grid:state", kept).unwrap();
    if resume {
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
    }
    wait(60_000).await;
    let wrote = grid.sim.writes.borrow().clone();
    let wrote = wrote.into_iter().map(|(at, what)| (at - from, what));
    let wrote = wrote.collect();
    (grid, wrote)
}

fn first(wrote: &[(f64, String)], what: &str) -> usize {
    let at = wrote.iter().position(|(_, wrote)| wrote == what);
    at.unwrap_or_else(|| panic!("no {what} in {wrote:?}"))
}

/// A part fill has no working stop while no server runs, so its stop is live before the
/// restored grid cancels or opens any level (lead, 2026-12-29).
#[tokio::test(start_paused = true)]
async fn a_restored_grid_stops_every_part_fill_before_it_touches_a_level() {
    run(async {
        for fills in [
            &[(1_000.0, 0.4)][..],
            &[(950.0, 0.4)],
            &[(900.0, 0.4)],
            &[(1_000.0, 1.0), (975.0, 0.4), (900.0, 0.3)],
        ] {
            let held: f64 = fills.iter().map(|(_, amount)| amount).sum();
            let (grid, wrote) = restored_after(fills, vec![], false).await;
            let stops = wrote.iter().take_while(|(_, what)| what == "Stop").count();
            // The position is not known yet, so the first is only for the fills without a stop of
            // their own. The one for everything follows, before any level is touched.
            let one_is_covered = fills.len() > 1;
            assert_eq!(
                stops,
                1 + usize::from(one_is_covered),
                "{fills:?}: {wrote:?}"
            );
            assert!(stopped_size(&grid) >= held - 1e-9, "{fills:?}");
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
            assert_eq!(grid.level_prices(), [] as [f64; 0]);
            assert_eq!(grid.sim.sent(Kind::Market), 0);

            // Resumed at once, it sends nothing before that stop either.
            let (_, wrote) = restored_after(fills, vec![], true).await;
            let level = wrote.iter().position(|(_, what)| what.contains("Level"));
            let stops = wrote[..level.unwrap_or(wrote.len())]
                .iter()
                .filter(|(_, what)| what == "Stop")
                .count();
            assert!(stops >= 1 && wrote[0].1 == "Stop", "{fills:?}: {wrote:?}");
        }
    })
    .await;
}

/// The stop's answer is lost, so the other levels wait until a look-up finds it.
#[tokio::test(start_paused = true)]
async fn a_restored_grid_waits_until_the_stop_of_a_part_fill_is_confirmed() {
    run(async {
        let lost = Fault::Lose { landed: true };
        let (grid, wrote) = restored_after(&[(900.0, 0.4)], vec![(Kind::Stop, lost)], false).await;
        let (stop, cancel) = (first(&wrote, "Stop"), first(&wrote, "cancel Level"));
        assert!(wrote[cancel].0 >= wrote[stop].0 + 1_000.0, "{wrote:?}");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
    })
    .await;
}

/// A stop that cannot come must not keep the levels resting.
#[tokio::test(start_paused = true)]
async fn a_restored_grid_does_not_wait_for_a_stop_that_cannot_come() {
    run(async {
        let (grid, wrote) =
            restored_after(&[(900.0, 0.4)], vec![(Kind::Stop, rejected())], false).await;
        assert!(
            wrote[first(&wrote, "cancel Level")].0 < 1_000.0,
            "{wrote:?}"
        );
        assert_eq!(grid.sim.sent(Kind::Market), 1, "the part is closed instead");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);

        // The close is refused too, so the part stays without cover, and the trader is told.
        let mut refused = vec![(Kind::Stop, rejected())];
        refused.extend((0..10).map(|_| (Kind::Market, rejected())));
        let (grid, wrote) = restored_after(&[(900.0, 0.4)], refused, false).await;
        assert!(
            wrote[first(&wrote, "cancel Level")].0 < 1_000.0,
            "{wrote:?}"
        );
        assert_eq!(grid.state()["unprotectedSize"], 0.4);

        // No answer to the first, so the wait ends with the second.
        let lost = vec![(Kind::Stop, Fault::Lose { landed: false })];
        let (grid, wrote) = restored_after(&[(900.0, 0.4)], lost, false).await;
        let at = wrote[first(&wrote, "cancel Level")].0;
        assert!((3_000.0..3_500.0).contains(&at), "{wrote:?}");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        status(&grid, "paused", "stopUnconfirmed");
    })
    .await;
}

/// The levels go after 30 seconds, but the grid keeps waiting for the stop and says what has
/// none until it is there (lead, 2026-12-29).
#[tokio::test(start_paused = true)]
async fn a_restored_grid_keeps_after_a_stop_that_is_late() {
    run(async {
        let hangs = vec![(Kind::Stop, Fault::Vanish); 3];
        let (grid, wrote) = restored_after(&[(900.0, 0.4)], hangs, false).await;
        let at = wrote[first(&wrote, "cancel Level")].0;
        assert!((30_000.0..31_000.0).contains(&at), "{wrote:?}");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        assert_eq!(grid.state()["unprotectedSize"], 0.4);
        assert!(grid.sim.told("0.4 of the grid’s position has no stop yet"));

        assert_eq!(
            grid.sim.sent(Kind::Stop),
            3,
            "no more until one is proven absent"
        );
        // The exchange never answers any of them, so there is never room for another.
        wait(300_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 3);
        status(&grid, "paused", "stopUnconfirmed");
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        assert_eq!(first(&wrote, "Stop"), 0);
    })
    .await;
}

/// The usual case after a server update: the remainder is gone and the stop rests.
#[tokio::test(start_paused = true)]
async fn a_restored_part_fill_has_its_stop_looked_up_before_any_warning() {
    run(async {
        for found in [true, false] {
            let grid = resting().await;
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
            wait(1_000).await;
            grid.factory.shutdown(StopReason::ServerRestart).await;
            assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
            let kept = saved(&grid);
            let grid = grid.moved();
            grid.sim.emits.borrow_mut().clear();
            grid.sim.lookups_fail.set(!found);
            grid.op("grid:state", kept).unwrap();
            wait(60_000).await;
            assert!(!grid.sim.told("We couldn’t confirm"));
            // The open orders list it, so it protects even while no look-up finds it. The closing
            // order stays through a restart, and no look-up finds that either.
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
            let reason = if found {
                "serverRestart"
            } else {
                "stopUnconfirmed"
            };
            status(&grid, "paused", reason);
            assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        }
    })
    .await;
}

/// A crash with a part fill, then a client's `copy`: the grid only protects what it holds.
async fn only_protects(grid: &Grid, copy: serde_json::Value, why: &str) {
    grid.sim.execute(grid.sim.level_at(900.0), 0.4);
    let levels = grid.sim.sent(Kind::Level);
    grid.sim.writes.borrow_mut().clear();
    grid.op("grid:state", copy).unwrap();
    wait(20_000).await;
    let writes = grid.sim.writes.borrow().clone();
    assert_eq!(first(&writes, "Stop"), 0, "{writes:?}");
    status(grid, "paused", "restoreRefused");
    assert!(grid.sim.told(why), "{why}");
    let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
    assert!(refused.contains(why), "{refused}");
    let settings = json!({"id": "g", "reanchor": true});
    assert!(grid.op("grid:update", settings).is_err());
    wait(60_000).await;
    status(grid, "paused", "restoreRefused");
    assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    assert_eq!(grid.sim.sent(Kind::Level), levels);
    assert_eq!(grid.sim.sent(Kind::Market), 0);
}

const EDITED: &str = "doesn’t match the plan it was started with";
const OLDER: &str = "older than the grid’s last change";

#[tokio::test(start_paused = true)]
async fn a_copy_whose_plan_does_not_add_up_only_protects() {
    run(async {
        for (path, value) in [
            ("params/lower", json!(890.0)),
            ("params/upper", json!(1_010.0)),
            ("params/levels", json!(6)),
            ("params/spacing", json!("Geometric")),
            ("params/size", json!(50.0)),
            ("params/max_loss", json!(2_000.0)),
            ("start/level_size", json!(10.0)),
            ("start/stop_price", json!(700.0)),
            ("start/notional", json!(1e9)),
            ("start/levels/0/open", json!(899.0)),
            ("plan/level_size", json!(10.0)),
            ("plan/stop_price", json!(700.0)),
            ("plan/levels/0/close", json!(930.0)),
            ("plan/shift", json!(1)),
            ("start_terms/fees/taker", json!(0.1)),
            ("start_terms/market/amount_step", json!(0.1)),
        ] {
            let grid = resting().await;
            let mut copy = saved(&grid);
            let kept = &mut copy[0]["saved"];
            let path = path.replace("start_terms", "startTerms");
            *kept
                .pointer_mut(&format!("/{path}"))
                .unwrap_or_else(|| panic!("{path}")) = value;
            // Nor does its duration end the grid.
            kept["settings"]["duration_ms"] = json!(5_000.0);
            println!("{path}");
            only_protects(&grid.moved(), copy, EDITED).await;
        }
    })
    .await;
}

/// The grid of [`resting`] with its range changed while paused, and the copy from before.
async fn changed() -> (Grid, serde_json::Value) {
    let grid = resting().await;
    let old = saved(&grid);
    grid.op("grid:pause", json!({"id": "g"})).unwrap();
    wait(5_000).await;
    let mut update = grid.start_json(GridParams {
        size: 2.5,
        ..params()
    });
    update["range"] = update.clone();
    grid.op("grid:update", update).unwrap();
    (grid, old)
}

/// Its new levels are on the exchange, and the copy doesn't know them.
#[tokio::test(start_paused = true)]
async fn a_copy_older_than_the_levels_that_rest_only_protects() {
    run(async {
        let (grid, old) = changed().await;
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(5_000).await;
        assert_eq!(grid.level_prices(), ALL);
        let grid = grid.moved();
        // The new server has read the open orders.
        grid.sim.reconnect();
        grid.op("grid:state", old).unwrap();
        wait(20_000).await;
        status(&grid, "paused", "restoreRefused");
        assert!(grid.sim.told(OLDER));
        // Each order it doesn't know is named, and stays.
        for order in ["buy 0.5 at 900", "buy 0.5 at 1000"] {
            assert!(grid.sim.told(order), "{order}");
        }
        assert_eq!(grid.level_prices(), ALL);
        let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
        assert!(refused.contains(OLDER), "{refused}");
        assert_eq!(grid.sim.sent(Kind::Level), 10);

        // Another server is not fooled either.
        let kept = saved(&grid);
        let grid = grid.moved();
        for (id, _) in grid.sim.open(Kind::Level) {
            grid.sim.remove(id);
        }
        grid.sim.reconnect();
        grid.op("grid:state", kept).unwrap();
        wait(20_000).await;
        // The orders that gave it away are gone, but the refusal stays with the copy.
        let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
        assert!(refused.contains(OLDER), "{refused}");
    })
    .await;
}

/// What an older copy left open also keeps a new grid off the coin, until it is gone.
#[tokio::test(start_paused = true)]
async fn no_grid_starts_beside_orders_an_earlier_one_left_open() {
    run(async {
        let grid = resting().await.moved();
        // The new server has read the open orders.
        grid.sim.reconnect();
        let start = grid.start_json(params());
        let refused = grid.op("grid:start", start.clone()).unwrap_err();
        assert!(refused.contains("earlier grid"), "{refused}");
        for price in ALL {
            assert!(refused.contains(&format!("buy 1 at {price}")), "{refused}");
        }
        grid.sim.orders_loaded(false);
        for (id, _) in grid.sim.open(Kind::Level) {
            grid.sim.remove(id);
        }
        grid.sim.reconnect();
        let refused = grid.op("grid:start", start.clone()).unwrap_err();
        assert!(refused.contains("still loading"), "{refused}");
        grid.sim.orders_loaded(true);
        grid.op("grid:start", start).unwrap();
    })
    .await;
}

/// The trader has to ask: a copy of a running grid stays paused through reconnects, prices, the
/// same copy sent again and another server (lead, 2026-12-29). The host doesn't remember a
/// grid's latest version, so this is what makes an unrecognised older copy acceptable.
#[tokio::test(start_paused = true)]
async fn a_restored_grid_never_resumes_by_itself() {
    run(async {
        let mut grid = resting().await;
        for _ in 0..2 {
            let mut copy = saved(&grid);
            copy[0]["status"] = json!("running");
            grid = grid.moved();
            let sent = grid.sim.sent(Kind::Level);
            grid.op("grid:state", copy.clone()).unwrap();
            for mark in [1_010.0, 960.0, 1_005.0, 1_200.0] {
                wait(60_000).await;
                grid.sim.quote(mark);
                grid.sim.reconnect();
                grid.op("grid:state", copy.clone()).unwrap();
            }
            wait(3_600_000).await;
            status(&grid, "paused", "serverRestart");
            assert_eq!(grid.sim.sent(Kind::Level), sent);
            assert!(grid.sim.open(Kind::Level).is_empty());
        }
        grid.sim.quote(1_010.0);
        grid.sim.orders_loaded(false);
        let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
        assert!(refused.contains("still loading"), "{refused}");
        grid.sim.orders_loaded(true);
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(5_000).await;
        assert_eq!(grid.level_prices(), ALL);
    })
    .await;
}

/// The device with the older copy came first. Nothing on the exchange gives it away, but the
/// copy of the next device does.
#[tokio::test(start_paused = true)]
async fn a_newer_copy_stops_a_grid_taken_up_from_an_older_one() {
    run(async {
        for resumed in [false, true] {
            for stopped in [false, true] {
                let (grid, old) = changed().await;
                let mut new = saved(&grid);
                if stopped {
                    new = old.clone();
                    new[0]["status"] = json!("stopped");
                }
                let grid = grid.moved();
                grid.op("grid:state", old.clone()).unwrap();
                wait(20_000).await;
                if resumed {
                    grid.op("grid:resume", json!({"id": "g"})).unwrap();
                    wait(5_000).await;
                    assert_eq!(grid.level_prices(), ALL);
                }
                // Its own copy again changes nothing.
                grid.op("grid:state", old).unwrap();
                assert_ne!(grid.state()["reason"], "restoreRefused");
                grid.op("grid:state", new).unwrap();
                wait(20_000).await;
                assert_eq!(grid.level_prices(), [] as [f64; 0]);
                let resume = grid.op("grid:resume", json!({"id": "g"}));
                if !resumed && !stopped {
                    // It never ran here, so the newer copy took its place.
                    resume.unwrap();
                    assert_eq!(grid.state()["size"], 2.5);
                    continue;
                }
                status(&grid, "paused", "restoreRefused");
                let why = if stopped {
                    "stopped on another device"
                } else {
                    OLDER
                };
                let refused = resume.unwrap_err();
                assert!(refused.contains(why), "{refused}");
            }
        }
    })
    .await;
}

/// A level that only the newer copy knows filled in part while no server ran, so it has no
/// working stop. It gets one whichever device comes first (lead, 2026-12-29).
#[tokio::test(start_paused = true)]
async fn a_part_fill_only_the_newer_copy_knows_gets_its_stop_in_either_order() {
    run(async {
        for older_first in [true, false] {
            for between in [0, 50, 20_000] {
                let (grid, old) = changed().await;
                grid.op("grid:resume", json!({"id": "g"})).unwrap();
                wait(5_000).await;
                let new = saved(&grid);
                let grid = grid.moved();
                grid.sim.execute(grid.sim.level_at(900.0), 0.2);
                grid.sim.reconnect();
                grid.sim.writes.borrow_mut().clear();
                let [one, two] = if older_first { [old, new] } else { [new, old] };
                grid.op("grid:state", one).unwrap();
                wait(between).await;
                if older_first && between == 20_000 {
                    let named = "buy 0.5 at 900 (0.2 filled, which may have no stop)";
                    assert!(grid.sim.told(named));
                }
                grid.op("grid:state", two).unwrap();
                wait(20_000).await;
                status(&grid, "paused", "serverRestart");
                assert_eq!(
                    grid.sim.live_stops(),
                    [(0.2, false)],
                    "{older_first} {between}"
                );
                assert_eq!(grid.level_prices(), [] as [f64; 0]);
                assert_eq!(grid.state()["inventory"], 0.2);
                let writes = grid.sim.writes.borrow().clone();
                assert_eq!(first(&writes, "Stop"), 0, "{writes:?}");
                grid.op("grid:resume", json!({"id": "g"})).unwrap();
                wait(5_000).await;
                status(&grid, "running", "");
            }
        }
    })
    .await;
}

/// Both copies know the level, so the stop the older one sent is not sent twice, whether or
/// not it was answered.
#[tokio::test(start_paused = true)]
async fn a_newer_copy_takes_over_the_stop_the_older_one_sent() {
    run(async {
        for between in [0, 1, 50, 200, 500, 1_000, 20_000] {
            let grid = resting().await;
            let old = saved(&grid);
            grid.op("grid:update", json!({"id": "g", "reanchor": true}))
                .unwrap();
            let new = saved(&grid);
            let grid = grid.moved();
            grid.sim.execute(grid.sim.level_at(900.0), 0.4);
            grid.sim.reconnect();
            grid.op("grid:state", old).unwrap();
            wait(between).await;
            grid.op("grid:state", new).unwrap();
            wait(20_000).await;
            status(&grid, "paused", "serverRestart");
            assert_eq!(grid.state()["reanchor"], true);
            assert_eq!(grid.sim.sent(Kind::Stop), 1, "{between}");
            assert_eq!(grid.sim.live_stops(), [(0.4, false)], "{between}");
        }
    })
    .await;
}

/// The stops that can fire now.
fn working_stops(grid: &Grid) -> Vec<u64> {
    let stops = grid.sim.open(Kind::Stop);
    let live = stops.iter().filter(|(_, row)| !row.waiting);
    live.map(|(id, _)| *id).collect()
}

/// The newer copy has a stop for the part fill already. The older one doesn't know it and sends
/// another, which goes. Both number that stop the same, so its answer, or a refusal, must not reach the newer.
#[tokio::test(start_paused = true)]
async fn a_stop_the_newer_copy_already_has_is_not_doubled() {
    run(async {
        for (between, refused) in (0..60).flat_map(|at| [(at, false), (at, true)]) {
            let grid = resting().await;
            let old = saved(&grid);
            grid.sim.execute(grid.sim.level_at(900.0), 0.4);
            wait(3_000).await;
            grid.op("grid:update", json!({"id": "g", "reanchor": true}))
                .unwrap();
            let kept = working_stops(&grid);
            assert_eq!(kept.len(), 1);
            let new = saved(&grid);
            let grid = grid.moved();
            grid.sim.reconnect();
            if refused {
                grid.sim.fail(Kind::Stop, [rejected()]);
            }
            grid.op("grid:state", old).unwrap();
            wait(between).await;
            grid.op("grid:state", new).unwrap();
            wait(20_000).await;
            status(&grid, "paused", "serverRestart");
            if grid.sim.sent(Kind::Market) > 0 {
                // The older grid heard of the refusal in time, so it closed the fill itself.
                assert!(refused, "{between}");
                assert_eq!(grid.state()["inventory"], 0.0, "{between}");
                assert_eq!(working_stops(&grid), [] as [u64; 0], "{between}");
                continue;
            }
            assert_eq!(working_stops(&grid), kept, "{between}");
        }
    })
    .await;
}

/// A server that went away, with a copy from before a level filled in part and was closed again,
/// and one from after the trader then changed the range. A new level has filled in part since.
async fn long_outdated() -> (Grid, serde_json::Value, serde_json::Value) {
    let grid = resting().await;
    let old = saved(&grid);
    grid.sim.execute(grid.sim.level_at(900.0), 0.4);
    wait(3_000).await;
    grid.op("grid:pause", json!({"id": "g"})).unwrap();
    wait(5_000).await;
    grid.op("grid:resume", json!({"id": "g"})).unwrap();
    wait(5_000).await;
    for (id, row) in grid.sim.open(Kind::Close) {
        grid.sim.execute(id, row.amount);
    }
    wait(5_000).await;
    grid.op("grid:pause", json!({"id": "g"})).unwrap();
    wait(5_000).await;
    let mut update = grid.start_json(GridParams {
        size: 2.5,
        ..params()
    });
    update["range"] = update.clone();
    grid.op("grid:update", update).unwrap();
    grid.op("grid:resume", json!({"id": "g"})).unwrap();
    wait(5_000).await;
    assert_eq!(grid.sim.live_stops(), []);
    let new = saved(&grid);

    let grid = grid.moved();
    grid.sim.execute(grid.sim.level_at(900.0), 0.2);
    grid.sim.reconnect();
    (grid, old, new)
}

/// The older copy stops the fill that was closed long ago. That stop goes, but only once the
/// newer copy's own is live, even if that takes long.
#[tokio::test(start_paused = true)]
async fn a_stop_for_a_level_that_is_gone_goes_after_the_new_one_is_live() {
    run(async {
        for late in [false, true] {
            let (grid, old, new) = long_outdated().await;
            grid.op("grid:state", old).unwrap();
            wait(20_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
            if late {
                grid.sim.fail(Kind::Stop, [Fault::Hang]);
            }
            grid.sim.writes.borrow_mut().clear();
            grid.op("grid:state", new).unwrap();
            wait(2_900).await;
            assert_eq!(grid.sim.wrote_cancel_of(Kind::Stop), !late);
            wait(120_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.2, false)]);
            let writes = grid.sim.writes.borrow().clone();
            assert!(
                first(&writes, "Stop") < first(&writes, "cancel Stop"),
                "{writes:?}"
            );
        }
    })
    .await;
}

/// The position is larger than the newer copy accounts for, so the stop the older one sent may
/// be all that protects the rest. It stays, and the trader hears of it.
#[tokio::test(start_paused = true)]
async fn a_stop_from_the_older_copy_stays_while_the_position_is_larger() {
    run(async {
        let (grid, old, new) = long_outdated().await;
        grid.sim.position.set(grid.sim.position.get() + 0.4);
        grid.sim.reconnect();
        grid.op("grid:state", old).unwrap();
        wait(20_000).await;
        grid.op("grid:state", new).unwrap();
        wait(60_000).await;
        assert_eq!(grid.sim.live_stops().len(), 2);
        assert!(
            grid.sim
                .told("a stop for 0.4 that an older copy of the grid placed stays")
        );
    })
    .await;
}

/// What the older grid asked for is answered after the newer copy took its place, and means
/// nothing to that one: it numbers its orders by itself.
#[tokio::test(start_paused = true)]
async fn answers_to_the_older_grid_do_not_reach_the_newer() {
    run(async {
        for between in 0..60 {
            let (grid, old, new) = long_outdated().await;
            grid.op("grid:state", old).unwrap();
            wait(between).await;
            grid.op("grid:state", new).unwrap();
            wait(20_000).await;
            status(&grid, "paused", "serverRestart");
            assert_eq!(grid.sim.live_stops(), [(0.2, false)], "{between}");
            assert_eq!(grid.level_prices(), [] as [f64; 0], "{between}");
        }
    })
    .await;
}

/// The older grid still waits for a stop's look-up when the newer copy takes its place. Both
/// number their stop the same, but they are different orders, and the older one's has ended.
#[tokio::test(start_paused = true)]
async fn a_late_answer_to_the_older_grid_does_not_end_a_stop_of_the_newer() {
    run(async {
        let grid = resting().await;
        let old = saved(&grid);
        grid.sim.execute(grid.sim.level_at(900.0), 0.4);
        wait(3_000).await;
        grid.op("grid:update", json!({"id": "g", "reanchor": true}))
            .unwrap();
        let kept = working_stops(&grid);
        let new = saved(&grid);
        let grid = grid.moved();
        grid.sim.reconnect();
        grid.sim.fail(Kind::Stop, [Fault::Lose { landed: true }]);
        grid.op("grid:state", old).unwrap();
        wait(500).await;
        let mut second = working_stops(&grid);
        second.retain(|id| !kept.contains(id));
        assert_eq!(second.len(), 1);
        grid.sim.remove(second[0]);
        grid.sim.stop_lookups_take.set(5_000);
        wait(1_500).await;
        assert!(
            grid.sim.slow_stop_lookups.get() > 0,
            "no answer is on its way"
        );
        grid.sim.stop_lookups_take.set(0);
        grid.op("grid:state", new).unwrap();
        wait(1_000).await;
        assert_eq!(grid.state()["reanchor"], true, "the newer copy is in place");
        wait(30_000).await;
        assert_eq!(working_stops(&grid), kept);
        // One before the server went, and the older grid's.
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
        status(&grid, "paused", "serverRestart");
    })
    .await;
}

/// The answer to the older grid's cancel never comes, which would pause that grid with a
/// warning. The newer one reads the level itself.
#[tokio::test(start_paused = true)]
async fn a_lost_cancel_of_the_older_grid_is_not_the_newers() {
    run(async {
        let grid = resting().await;
        let old = saved(&grid);
        grid.op("grid:update", json!({"id": "g", "reanchor": true}))
            .unwrap();
        let new = saved(&grid);
        let grid = grid.moved();
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
        grid.op("grid:state", old).unwrap();
        wait(1_000).await;
        assert!(grid.sim.wrote_cancel_of(Kind::Level));
        grid.op("grid:state", new).unwrap();
        wait(30_000).await;
        status(&grid, "paused", "serverRestart");
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        assert!(!grid.sim.told("We couldn’t confirm"));
    })
    .await;
}

/// The older grid cancels a stop the newer copy doesn't have, and no answer comes. Both number
/// their stop the same, so the newer grid must not take that for its own.
#[tokio::test(start_paused = true)]
async fn a_lost_cancel_of_a_stop_only_the_older_grid_had_is_not_the_newers() {
    run(async {
        let grid = resting().await;
        let old = saved(&grid);
        grid.sim.execute(grid.sim.level_at(900.0), 0.4);
        wait(3_000).await;
        grid.op("grid:update", json!({"id": "g", "reanchor": true}))
            .unwrap();
        let kept = working_stops(&grid);
        let new = saved(&grid);
        let grid = grid.moved();
        grid.sim.reconnect();
        // Too small for a stop of its own, so the older grid sends one for the whole position,
        // and cancels it when the trader adds to that.
        grid.host.min_notional.set(1_000.0);
        grid.op("grid:state", old).unwrap();
        wait(3_000).await;
        assert_eq!(working_stops(&grid).len(), 2);
        grid.sim.fail_cancel(Kind::Stop, [CancelFault::Hang]);
        grid.sim.trader_adds(1.0);
        while !grid.sim.wrote_cancel_of(Kind::Stop) {
            wait(100).await;
        }
        grid.host.min_notional.set(10.0);
        grid.op("grid:state", new).unwrap();
        wait(1_000).await;
        assert_eq!(grid.state()["reanchor"], true, "the newer copy is in place");
        wait(30_000).await;
        assert!(!grid.sim.told("We couldn’t confirm that an old stop"));
        assert_ne!(grid.state()["reason"], "stopUnconfirmed");
        assert!(working_stops(&grid).contains(&kept[0]));
    })
    .await;
}

/// The newer grid's own stop is refused, so it closes the fill at market. Until that close has
/// filled, the stop the older grid left is all there is, and it stays if the close is refused.
#[tokio::test(start_paused = true)]
async fn a_stop_of_the_older_grid_stays_while_a_close_is_on_its_way() {
    run(async {
        for refused in [true, false] {
            let (grid, old, new) = long_outdated().await;
            grid.op("grid:state", old).unwrap();
            wait(20_000).await;
            let left = working_stops(&grid);
            assert_eq!(left.len(), 1);
            grid.sim.fail(Kind::Stop, vec![rejected(); 20]);
            if refused {
                grid.sim.fail(Kind::Market, vec![rejected(); 20]);
            }
            grid.sim.closes_take.set(5_000);
            let closes = grid.sim.sent(Kind::Market);
            grid.op("grid:state", new).unwrap();
            while grid.sim.sent(Kind::Market) == closes {
                wait(10).await;
            }
            wait(4_000).await;
            // One that is not refused fills at once, and only its answer is late.
            let now = if refused { left.clone() } else { vec![] };
            assert_eq!(working_stops(&grid), now, "refused: {refused}");
            wait(120_000).await;
            let stays = if refused { left } else { vec![] };
            assert_eq!(working_stops(&grid), stays);
        }
    })
    .await;
}

/// The older copy ran here and is paused, but its levels still rest: no cancel is answered and
/// no read finds them. It keeps watching them, so the newer copy doesn't replace it.
#[tokio::test(start_paused = true)]
async fn a_grid_that_ran_is_not_replaced_while_its_levels_rest() {
    run(async {
        let (grid, old) = changed().await;
        let new = saved(&grid);
        let grid = grid.moved();
        grid.op("grid:state", old).unwrap();
        wait(20_000).await;
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        while grid.level_prices().is_empty() {
            wait(1).await;
        }
        grid.sim.lookups_fail.set(true);
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang; 50]);
        wait(50).await;
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        wait(120_000).await;
        let resting = grid.level_prices();
        assert!(!resting.is_empty());
        grid.op("grid:state", new).unwrap();
        wait(60_000).await;
        let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
        assert!(refused.contains(OLDER), "{refused}");
        assert_eq!(grid.state()["size"], 5.0);
        assert_eq!(grid.level_prices(), resting);
        // A fill of one of them is still the grid's.
        grid.sim.execute(grid.sim.open(Kind::Level)[0].0, 0.4);
        wait(1_000).await;
        assert_eq!(grid.state()["inventory"], 0.4);
    })
    .await;
}

/// The older copy ran here, but no read ever found one of its levels open. Its fill is still
/// one the newer copy doesn't know, so it is not replaced.
#[tokio::test(start_paused = true)]
async fn a_grid_that_ran_is_not_replaced_even_if_no_level_was_seen_resting() {
    run(async {
        let (grid, old) = changed().await;
        let new = saved(&grid);
        let grid = grid.moved();
        grid.op("grid:state", old).unwrap();
        wait(20_000).await;
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        while grid.level_prices().is_empty() {
            wait(1).await;
        }
        grid.sim.lookups_fail.set(true);
        wait(50).await;
        grid.sim.execute(grid.sim.open(Kind::Level)[0].0, 0.4);
        wait(1_000).await;
        grid.op("grid:pause", json!({"id": "g"})).unwrap();
        wait(2_000).await;
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        grid.sim.lookups_fail.set(false);
        wait(60_000).await;
        grid.op("grid:state", new).unwrap();
        wait(20_000).await;
        let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
        assert!(refused.contains(OLDER), "{refused}");
        assert_eq!(grid.state()["size"], 5.0);
        assert_eq!(grid.state()["inventory"], 0.4);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    })
    .await;
}

/// The trader stopped the grid on another device. A running copy of it from a third one must
/// not bring it back.
#[tokio::test(start_paused = true)]
async fn a_grid_stopped_on_another_device_is_not_replaced() {
    run(async {
        let (grid, old) = changed().await;
        let new = saved(&grid);
        let mut stopped = old.clone();
        stopped[0]["status"] = json!("stopped");
        let grid = grid.moved();
        for copy in [old, stopped, new] {
            grid.op("grid:state", copy).unwrap();
            wait(20_000).await;
        }
        let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
        assert!(refused.contains("stopped on another device"), "{refused}");
    })
    .await;
}

/// The newer copy can't be taken up before the orders have loaded. The trader hears of it if
/// that takes long, or if the grid ends first.
#[tokio::test(start_paused = true)]
async fn a_newer_copy_that_waits_or_is_dropped_is_told() {
    run(async {
        for stop in [false, true] {
            let (grid, old) = changed().await;
            let new = saved(&grid);
            let grid = grid.moved();
            grid.sim.orders_loaded(false);
            grid.op("grid:state", old).unwrap();
            wait(5_000).await;
            grid.op("grid:state", new).unwrap();
            wait(20_000).await;
            assert!(!grid.sim.told("isn’t in use yet"));
            if stop {
                grid.op("grid:stop", json!({"id": "g"})).unwrap();
                wait(20_000).await;
                assert!(grid.sim.told("check your open orders"));
                continue;
            }
            wait(11_000).await;
            let told = |grid: &Grid| {
                let emits = grid.sim.emits.borrow();
                let waits =
                    |data: &serde_json::Value| data.to_string().contains("isn’t in use yet");
                emits
                    .iter()
                    .filter(|(op, data)| op == "warning" && waits(data))
                    .count()
            };
            assert_eq!(told(&grid), 1);
            wait(60_000).await;
            assert_eq!(told(&grid), 1);
            grid.sim.orders_loaded(true);
            grid.sim.reconnect();
            wait(20_000).await;
            grid.op("grid:resume", json!({"id": "g"})).unwrap();
            assert_eq!(grid.state()["size"], 2.5);
        }
    })
    .await;
}

/// The older copy has run since, here or on another server, so the newer one doesn't know what
/// it opened. Neither knows everything: nothing takes over, and what the older one holds stays
/// protected.
#[tokio::test(start_paused = true)]
async fn a_newer_copy_does_not_replace_one_that_went_its_own_way() {
    run(async {
        for (here, amount) in [(true, 0.4), (false, 0.4), (false, 1.0)] {
            let (grid, old) = changed().await;
            let new = saved(&grid);
            let mut grid = grid.moved();
            grid.op("grid:state", old).unwrap();
            wait(20_000).await;
            grid.op("grid:resume", json!({"id": "g"})).unwrap();
            wait(5_000).await;
            if here {
                grid.sim.execute(grid.sim.level_at(900.0), amount);
                wait(1_000).await;
                grid.op("grid:pause", json!({"id": "g"})).unwrap();
                wait(5_000).await;
            } else {
                let ran = saved(&grid);
                grid = grid.moved();
                grid.sim.execute(grid.sim.level_at(900.0), amount);
                // Full, with none of the others left: only its own stop shows that it is held.
                if amount == 1.0 {
                    for (id, _) in grid.sim.open(Kind::Level) {
                        grid.sim.remove(id);
                    }
                }
                grid.sim.reconnect();
                grid.op("grid:state", ran).unwrap();
            }
            grid.op("grid:state", new).unwrap();
            wait(20_000).await;
            let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
            assert!(refused.contains(OLDER), "{refused}");
            assert_eq!(grid.sim.live_stops(), [(amount, false)]);
            assert_eq!(grid.state()["size"], 5.0);
        }
    })
    .await;
}

/// The copy is fine, but the account no longer carries the grid. It may again later.
#[tokio::test(start_paused = true)]
async fn a_grid_the_account_no_longer_allows_only_protects_until_it_does() {
    run(async {
        for early in [false, true] {
            let grid = resting().await;
            let kept = saved(&grid);
            let grid = grid.moved();
            grid.sim.execute(grid.sim.level_at(900.0), 0.4);
            grid.host.equity.set(500.0);
            grid.op("grid:state", kept).unwrap();
            if early {
                grid.factory.check_restored();
                status(&grid, "paused", "restoreRefused");
            }
            wait(20_000).await;
            assert_eq!(grid.level_prices(), [] as [f64; 0]);
            assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
            let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
            assert!(refused.contains("estimated liquidation price"), "{refused}");
            status(&grid, "paused", "restoreRefused");

            grid.host.equity.set(100_000.0);
            grid.op("grid:resume", json!({"id": "g"})).unwrap();
            wait(10_000).await;
            status(&grid, "running", "");
        }
    })
    .await;
}

/// The fees decide the stop price, and they change with volume.
#[tokio::test(start_paused = true)]
async fn a_copy_from_before_a_fee_change_or_after_a_move_is_taken_up() {
    run(async {
        let grid = Grid::at(1_010.0);
        let mut start = grid.start_json(params());
        start["reanchor"] = json!(true);
        grid.op("grid:start", start).unwrap();
        wait(3_000).await;
        for moves in [false, true] {
            if moves {
                grid.sim.quote(1_060.0);
                wait(20_000).await;
                assert_ne!(grid.level_prices(), ALL);
                assert_eq!(grid.level_prices().len(), 5);
            }
            let kept = saved(&grid);
            // A copy from before the move is the older one.
            assert_eq!(kept[0]["saved"]["revision"], u32::from(moves));
            assert_eq!(kept[0]["saved"]["plan"]["shift"] != 0, moves);
            grid.host.taker_fee.set(0.0002);
            let cx = safe_cex_algos::AlgoCx::new(grid.sim.clone(), safe_cex_algos::Scope::new());
            let other =
                safe_cex_algo_grid::factory::GridFactory::new(cx.clone(), grid.host.clone());
            use safe_cex_algos::AlgoFactory;
            let kept = json!([grid.state()]).to_string();
            other.handle("grid:state", &kept, &cx).unwrap();
            assert_eq!(other.active_grids()[0]["reason"], "serverRestart");
            let resume = json!({"id": "g"}).to_string();
            other.handle("grid:resume", &resume, &cx).unwrap();
            cx.scope.dispose();
        }
    })
    .await;
}

/// Fills may be missing, so a stop of the size known now could be too large for the grid's
/// part. Once they are read back, one stop of the right size replaces the larger.
#[tokio::test(start_paused = true)]
async fn no_stop_is_replaced_while_fills_are_uncertain() {
    run(async {
        let grid = shared_after_a_part_close(1.0, 0.4).await;
        // The grid learns that the position is shared in the same step as the gap.
        wait(4_000).await;
        assert_eq!(stop_writes(&grid), [] as [&str; 0]);
        grid.sim.silent.set(true);
        let close = grid.sim.open(Kind::Close)[0].0;
        grid.sim.execute(close, 0.3);
        grid.sim.silent.set(false);
        grid.sim.reconnect();
        wait(30_000).await;
        assert_eq!(stop_writes(&grid), ["Stop", "cancel Stop"]);
        assert_eq!(grid.sim.live_stops(), [(0.3, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// The crash came before the exchange's answer.
#[tokio::test(start_paused = true)]
async fn an_order_saved_on_its_way_out_is_looked_up_after_a_restore() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.start();
        let kept = saved(&grid);
        assert_eq!(kept[0]["inFlight"].as_array().unwrap().len(), 1);
        let grid = grid.moved();
        assert_eq!(grid.level_prices(), [1_000.0], "it landed");
        grid.op("grid:state", kept).unwrap();
        wait(20_000).await;
        assert_eq!(grid.state()["inFlight"], json!([]));
        assert_eq!(grid.state()["unresolved"], json!([]));
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
        assert_eq!(grid.sim.sent(Kind::Level), 1);
    })
    .await;
}

/// The user traded meanwhile.
#[tokio::test(start_paused = true)]
async fn a_restored_grid_that_cannot_account_for_the_position_does_not_run() {
    run(async {
        let grid = resting().await;
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.sim.trader_adds(2.0);
        grid.op("grid:state", kept).unwrap();
        wait(20_000).await;
        status(&grid, "paused", "positionMismatch");
        assert_eq!(grid.sim.position.get(), 2.0);
        assert_eq!(grid.level_prices(), [] as [f64; 0]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_saved_grid_that_was_changed_is_refused() {
    run(async {
        let grid = resting().await;
        let kept = saved(&grid);
        let grid = grid.moved();
        for (path, value) in [
            ("/0/saved", json!(null)),
            ("/0/saved/levels", json!([])),
            ("/0/saved/orders/0/1/role", json!({"Open": 70})),
            ("/0/saved/orders/0/1/client_id", json!("0x1234")),
            ("/0/saved/orders/0/1/amount", json!(-1.0)),
            ("/0/saved/ledger/0", json!(-1.0)),
            ("/0/saved/levels/0/filled", json!(-1.0)),
            ("/0/saved/levels/0/open", json!(999)),
        ] {
            let mut changed = kept.clone();
            *changed
                .pointer_mut(path)
                .unwrap_or_else(|| panic!("{path}")) = value;
            assert!(grid.op("grid:state", changed).is_err(), "{path}");
            assert!(grid.factory.active_grids().is_empty(), "{path}");
        }
        assert!(grid.op("grid:state", kept).is_ok());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_nuke_ends_every_grid_and_names_what_may_rest() {
    run(async {
        for hang in [false, true] {
            let grid = resting().await;
            if hang {
                grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang]);
                // The levels share the lost answer, and those that leave the list are read.
                grid.sim.publish(Change {
                    orders: true,
                    ..Change::default()
                });
                wait(100).await;
            }
            let done = grid.factory.stop_for_nuke().await;
            assert_eq!(done.stopped, ["g"]);
            assert_eq!(done.left.len(), usize::from(hang));
            assert_eq!(grid.level_prices().len(), usize::from(hang));
            assert_eq!(grid.sim.sent(Kind::Market), 0);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_plan_is_answered_to_the_request_that_asked() {
    run(async {
        let grid = Grid::at(1_010.0);
        let mut ask = grid.start_json(params());
        let expected = ask["plan"].clone();
        ask["requestId"] = json!("r1");
        grid.op("grid:plan", ask.clone()).unwrap();
        ask["requestId"] = json!("r2");
        ask["levels"] = json!(1);
        grid.op("grid:plan", ask).unwrap();
        let emits = grid.sim.emits.borrow();
        assert_eq!(emits.len(), 2);
        assert_eq!(emits[0].0, "grid:plan");
        assert_eq!(emits[0].1, json!({"requestId": "r1", "plan": expected}));
        assert_eq!(emits[1].1["requestId"], "r2");
        assert!(emits[1].1["error"].is_string());
        assert_eq!(grid.sim.sent.borrow().len(), 0);
    })
    .await;
}

/// A client's message to the server may be 64 KB at most, the rest of its frame included.
#[tokio::test(start_paused = true)]
async fn the_busiest_grid_still_fits_the_message_that_restores_it() {
    run(async {
        let grid = Grid::at(1_010.123_456_7);
        let largest = GridParams {
            lower: 701.123,
            levels: 50,
            size: 50.0,
            max_loss: 40_000.0,
            ..params()
        };
        grid.op("grid:start", grid.start_json(largest)).unwrap();
        wait(20_000).await;
        // Every level fills in eight parts, and each time a larger closing order takes over.
        for part in [0.125; 8] {
            for price in grid.level_prices() {
                grid.sim.execute(grid.sim.level_at(price), part);
            }
            wait(30_000).await;
        }
        let kept = saved(&grid);
        assert_eq!(grid.sim.open(Kind::Close).len(), 50, "one for each level");
        let unpacked = kept[0]["saved"].to_string().len();
        assert!(unpacked > 64 * 1024);
        assert!(unpacked < UNPACKED_MAX / 4, "{unpacked} bytes");
        let sent = grid.state()["saved"].to_string().len();
        // Real order IDs are longer and more varied than the simulated ones.
        assert!(sent < 32 * 1024, "{sent} bytes");
        let held = grid.state()["inventory"].clone();
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(60_000).await;
        assert_eq!(grid.state()["status"], "paused");
        assert_eq!(grid.state()["inventory"], held);
    })
    .await;
}

/// Sends a restore as a client does, without the test's own packing.
fn restore(grid: &Grid, rows: serde_json::Value) -> Result<(), String> {
    use safe_cex_algos::AlgoFactory;
    let cx = safe_cex_algos::AlgoCx::new(grid.sim.clone(), safe_cex_algos::Scope::new());
    grid.factory.handle("grid:state", &rows.to_string(), &cx)
}

/// JavaScript has one number type, and writes our `800.0` as `800`.
#[tokio::test(start_paused = true)]
async fn a_plan_with_whole_numbers_as_javascript_writes_them_starts_a_grid() {
    fn as_javascript(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Number(number) => {
                let float = number.as_f64().unwrap();
                if float.fract() == 0.0 {
                    *number = (float as i64).into();
                }
            }
            serde_json::Value::Array(rows) => rows.iter_mut().for_each(as_javascript),
            serde_json::Value::Object(fields) => fields.values_mut().for_each(as_javascript),
            _ => {}
        }
    }
    run(async {
        let grid = Grid::at(1_010.0);
        let mut start = grid.start_json(params());
        as_javascript(&mut start);
        assert!(start["plan"]["levels"][0]["open"].is_i64());
        for (path, value) in [
            ("/plan/levels/0/open", json!(1)),
            ("/plan/levels/0/close", json!(1)),
            ("/plan/levelSize", json!(1.5)),
            ("/plan/stopPrice", json!(1)),
            ("/plan/stopPrice", serde_json::Value::Null),
        ] {
            let mut changed = start.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(grid.op("grid:start", changed).is_err(), "{path}");
        }
        grid.op("grid:start", start).unwrap();
        wait(3_000).await;
        assert_eq!(grid.state()["status"], "running");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_restore_that_is_broken_or_too_large_takes_up_nothing() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.op("grid:start", grid.start_json(params())).unwrap();
        wait(3_000).await;
        let row = json!({"id": "g", "symbol": grid.state()["symbol"], "status": "running",
            "saved": grid.state()["saved"]});
        let grid = grid.moved();
        for (field, value) in [("packed", json!("AAAA")), ("revision", json!(9))] {
            let mut broken = row.clone();
            broken["saved"][field] = value;
            let refused = restore(&grid, json!([broken])).unwrap_err();
            assert!(refused.contains("couldn’t be read"), "{refused}");
            assert!(grid.factory.active_grids().is_empty());
        }
        // Each alone is small enough. Together they are not, so the sound one waits too.
        let mut half = row.clone();
        half["id"] = json!("other");
        half["saved"] = pack(&json!({"revision": 1, "detail": "a".repeat(UNPACKED_MAX / 2)}));
        let refused = restore(&grid, json!([row, half, half])).unwrap_err();
        assert!(refused.contains("one at a time"), "{refused}");
        assert!(grid.factory.active_grids().is_empty());
        restore(&grid, json!([row])).unwrap();
        assert_eq!(grid.factory.active_grids().len(), 1);
    })
    .await;
}

/// Whether it ended here or on another device, and whichever copy comes back.
#[tokio::test(start_paused = true)]
async fn an_ended_grid_is_not_brought_back_by_an_older_copy() {
    run(async {
        for here in [true, false] {
            let grid = Grid::at(1_010.0);
            grid.op("grid:start", grid.start_json(params())).unwrap();
            wait(3_000).await;
            let old = saved(&grid);
            let grid = if here {
                grid.op("grid:stop", json!({"id": "g"})).unwrap();
                grid
            } else {
                let grid = grid.moved();
                let mut stopped = old.clone();
                stopped[0]["status"] = json!("stopped");
                grid.op("grid:state", stopped).unwrap();
                grid
            };
            wait(20_000).await;
            assert!(grid.factory.active_grids().is_empty());
            let refused = grid.op("grid:state", old).unwrap_err();
            assert!(refused.contains("already ended"), "{refused}");
            assert!(grid.factory.active_grids().is_empty());
            let again = grid.op("grid:start", grid.start_json(params()));
            assert!(again.unwrap_err().contains("already ended"));
        }
    })
    .await;
}

/// Before this, each part fill had a closing order of its own. An older copy can hold several.
#[tokio::test(start_paused = true)]
async fn a_restored_level_with_several_closes_ends_with_one() {
    run(async {
        for lost in [false, true] {
            let grid = bought_more().await;
            let mut kept = saved(&grid);
            let copy = &mut kept[0]["saved"];
            let level = copy["levels"].as_array().unwrap().iter();
            let index = level.clone().position(|level| level["filled"] == 0.4);
            let index = index.unwrap();
            let first = copy["levels"][index]["closes"][0].clone();
            let orders = copy["orders"].as_array_mut().unwrap();
            let at = orders.iter().position(|row| row[0] == first).unwrap();
            // The first of the two closes 0.2, and so does the second.
            orders[at][1]["amount"] = json!(0.2);
            let mut second = orders[at].clone();
            let client_id = format!("0x74736764{:024x}", 0xabc);
            second[0] = json!(9_999);
            second[1]["id"] = json!("9999");
            second[1]["client_id"] = json!(client_id);
            orders.push(second);
            copy["levels"][index]["closes"] = json!([first, 9_999]);
            {
                let id = grid.sim.open(Kind::Close)[0].0;
                let mut rows = grid.sim.rows.borrow_mut();
                let row = rows.get_mut(&id).unwrap();
                row.amount = 0.2;
                let mut second = row.clone();
                second.client_id = client_id;
                rows.insert(9_999, second);
            }
            assert_eq!(close_sizes(&grid), [0.2, 0.2]);
            let grid = grid.moved();
            if lost {
                grid.sim.fail_cancel(Kind::Close, [CancelFault::Lose]);
            }
            grid.op("grid:state", kept).unwrap();
            wait(30_000).await;
            let _ = grid.op("grid:resume", json!({"id": "g"}));
            for _ in 0..300 {
                wait(100).await;
                let resting: f64 = close_sizes(&grid).iter().sum();
                assert!(resting <= 0.4 + 1e-9, "{resting} would close too much");
            }
            assert_eq!(close_sizes(&grid), [0.4]);
        }
    })
    .await;
}

/// The copy is from before the last closing order. A second one could close too much.
#[tokio::test(start_paused = true)]
async fn a_close_the_copy_does_not_know_keeps_the_grid_from_resuming() {
    run(async {
        let grid = bought_more().await;
        let kept = saved(&grid);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(3_000).await;
        assert_eq!(close_sizes(&grid), [0.7]);
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(20_000).await;
        let refused = grid.op("grid:resume", json!({"id": "g"})).unwrap_err();
        assert!(refused.contains("sell 0.7 at 1025"), "{refused}");
        assert_eq!(close_sizes(&grid), [0.7]);
    })
    .await;
}

/// Every order a grid sends is in the copy that left before it.
#[tokio::test(start_paused = true)]
async fn the_saved_copy_names_an_order_before_it_is_sent() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.saved_first.set(true);
        grid.start();
        wait(5_000).await;
        for part in [0.4, 0.3, 0.3] {
            grid.sim.execute(grid.sim.level_at(1_000.0), part);
            wait(3_000).await;
        }
        assert_eq!(close_sizes(&grid), [1.0]);
        assert_eq!(grid.sim.sent(Kind::Close), 3);
    })
    .await;
}

/// The server goes away once the old closing order is gone and before the next one is sent.
#[tokio::test(start_paused = true)]
async fn a_crash_between_the_cancel_and_the_new_close_leaves_one_close() {
    run(async {
        let grid = bought_more().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        while !grid.sim.open(Kind::Close).is_empty() {
            wait(1).await;
        }
        assert_eq!(grid.sim.sent(Kind::Close), 1);
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(20_000).await;
        assert!(grid.sim.live_stops().iter().map(|stop| stop.0).sum::<f64>() >= 0.7 - 1e-9);
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(10_000).await;
        assert_eq!(close_sizes(&grid), [0.7]);
        assert_eq!(grid.sim.sent(Kind::Close), 2);
    })
    .await;
}

/// It filled just before the cancel arrived, and that news comes only with the read.
#[tokio::test(start_paused = true)]
async fn a_close_that_filled_before_its_cancel_is_not_closed_again() {
    run(async {
        let grid = bought_more().await;
        grid.sim.fills_before_cancel.set(true);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(5_000).await;
        assert_eq!(close_sizes(&grid), [0.3]);
        assert!((grid.sim.position.get() - 0.3).abs() < 1e-9);
        assert_eq!(grid.state()["status"], "running");
        assert!(grid.sim.wrote_cancel_of(Kind::Close));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_new_close_without_an_answer_is_looked_up_first() {
    run(async {
        // It landed: the grid finds it and carries on.
        for fault in [Fault::Lose { landed: true }, Fault::Hang] {
            let grid = bought_more().await;
            grid.sim.fail(Kind::Close, [fault]);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
            wait(30_000).await;
            assert_eq!(close_sizes(&grid), [0.7]);
            assert_eq!(grid.sim.sent(Kind::Close), 2);
            assert_eq!(grid.state()["status"], "running");
        }
        // It is never found. It could still arrive, so no other is sent and the trader is told.
        let grid = bought_more().await;
        grid.sim.fail(Kind::Close, [Fault::Lose { landed: false }]);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Close), 2);
        assert_eq!(grid.state()["status"], "paused");
        assert_ne!(grid.state()["reasonDetail"], "");
        // One proven unsent is tried again, and after five in a row the trader is told.
        let grid = bought_more().await;
        grid.sim.fail(Kind::Close, vec![busy(); 5]);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Close), 6);
        status(&grid, "paused", "refusedRepeatedly");
    })
    .await;
}

/// Too little is left for a new order, so the one that rests is not given up for it.
#[tokio::test(start_paused = true)]
async fn a_close_is_kept_when_what_is_left_is_too_small_for_a_new_one() {
    run(async {
        let grid = bought_more().await;
        grid.sim.execute(grid.sim.open(Kind::Close)[0].0, 0.396);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.003);
        wait(30_000).await;
        assert_eq!(close_sizes(&grid), [0.004]);
        assert!(!grid.sim.wrote_cancel_of(Kind::Close));
        // A post-only one would be refused once the price is past it.
        let sent = grid.sim.sent.borrow();
        let mut closes = sent.iter().filter(|order| kind(order) == Kind::Close);
        assert!(closes.all(|order| order.time_in_force.is_none()));
    })
    .await;
}

/// Fifty levels that all fill in parts, `every` so many ms: the longest that part of one was
/// without a stop, and the most orders open at once.
async fn fifty_levels(parts: &[f64], every: u64) -> (f64, usize) {
    let grid = Grid::at(1_010.0);
    grid.op(
        "grid:start",
        grid.start_json(GridParams {
            levels: 50,
            size: 50.0,
            max_loss: 40_000.0,
            ..params()
        }),
    )
    .unwrap();
    wait(30_000).await;
    let levels = grid.sim.open(Kind::Level);
    assert_eq!(levels.len(), 50);
    let (mut bare_since, mut longest, mut most) = ([None; 50], 0.0_f64, 0);
    let mut look = |grid: &Grid| {
        let state = grid.state();
        for (since, level) in bare_since
            .iter_mut()
            .zip(state["levels"].as_array().unwrap())
        {
            if level["unprotected"] == true {
                longest = longest.max(now_ms() - *since.get_or_insert(now_ms()));
            } else {
                *since = None;
            }
        }
        let open = [Kind::Level, Kind::Stop, Kind::Close];
        most = most.max(open.iter().map(|kind| grid.sim.open(*kind).len()).sum());
    };
    for part in parts {
        for (level, _) in &levels {
            grid.sim.execute(*level, *part);
        }
        for _ in 0..every / 50 {
            look(&grid);
            wait(50).await;
        }
    }
    for _ in 0..200 {
        look(&grid);
        wait(50).await;
    }
    wait(60_000).await;
    assert_eq!(grid.state()["status"], "running");
    assert_eq!(grid.state()["unprotectedSize"], 0.0);
    let filled: f64 = parts.iter().sum();
    let closes = close_sizes(&grid);
    assert_eq!(closes.len(), 50);
    let sized = |size: &f64| (size - filled).abs() < 1e-9;
    assert!(
        closes.iter().all(sized),
        "each for its whole fill: {closes:?}"
    );
    let shared = grid.sim.live_stops();
    assert_eq!(shared.len(), 1, "one for all levels");
    assert!((shared[0].0 - 50.0 * filled).abs() < 1e-6 && !shared[0].1);
    let stops = grid.sim.sent(Kind::Stop);
    assert!(stops <= parts.len() + 2, "{stops} stops sent");
    // The server allows a user 128 writes at once and then 16 a second (`venue_budget.rs`).
    let (mut left, mut last) = (128.0_f64, 0.0);
    for (at, what) in grid.sim.writes.borrow().iter() {
        left = (left + (at - last) * 16.0 / 1_000.0).min(128.0) - 1.0;
        last = *at;
        assert!(left >= 0.0, "{what} would be refused at {at}");
    }
    (longest, most)
}

/// Runs [`fifty_levels`] and holds it to `limit` ms without a stop.
async fn fifty_levels_within(parts: &[f64], every: u64, limit: f64) {
    run(async {
        let (longest, most) = fifty_levels(parts, every).await;
        println!("{parts:?} every {every} ms: {longest} ms without a stop, {most} orders open");
        assert!(longest <= limit, "{longest} ms without a stop");
        let allowed = 50 * ORDERS_PER_LEVEL + SHARED_STOPS;
        assert!(most <= allowed as usize, "{most} orders");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn fifty_levels_filling_each_second_get_their_stops_within_a_second() {
    let parts = [0.3, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.05];
    fifty_levels_within(&parts, 1_000, 1_000.0).await;
}

#[tokio::test(start_paused = true)]
async fn fifty_levels_filling_at_once_get_their_stops_within_a_second() {
    fifty_levels_within(&[0.3, 0.2, 0.2], 250, 1_000.0).await;
}

/// The worst case: each part is more than all before it, so what stands never covers the next.
#[tokio::test(start_paused = true)]
async fn fifty_levels_that_outgrow_their_stop_get_a_larger_one_within_a_second() {
    fifty_levels_within(&[0.1, 0.12, 0.24, 0.48], 250, 1_100.0).await;
    fifty_levels_within(&[0.1, 0.12, 0.24, 0.48], 1_000, 1_100.0).await;
}

/// Stops of a level's fill, without its own, which does nothing until the level is full.
fn stopped_size(grid: &Grid) -> f64 {
    grid.sim.live_stops().iter().map(|stop| stop.0).sum()
}

#[tokio::test(start_paused = true)]
async fn a_level_filling_in_many_parts_keeps_one_stop_and_is_never_without() {
    run(async {
        let grid = resting().await;
        let level = grid.sim.level_at(1_000.0);
        grid.sim.execute(level, 0.02);
        wait(100).await;
        assert_eq!(grid.sim.live_stops(), [(0.02, false)], "the first at once");
        let (mut most, mut covered) = (0, 0.0_f64);
        for _ in 0..36 {
            grid.sim.execute(level, 0.025);
            for _ in 0..10 {
                wait(10).await;
                most = most.max(grid.sim.live_stops().len());
                let (now, held) = (stopped_size(&grid), grid.sim.position.get());
                assert!(
                    now >= covered.min(held) - 1e-9,
                    "{covered} became {now} of {held}"
                );
                covered = now;
            }
        }
        assert!(most <= 3, "{most} stops at once");
        wait(3_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.92, false)], "one for all of it");
        let sent = grid.sim.sent(Kind::Stop);
        assert!(
            (3..=6).contains(&sent),
            "{sent} stops in 3.6 seconds of fills"
        );
        status(&grid, "running", "");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_larger_stop_leaves_the_old_one() {
    run(async {
        let grid = bought_more().await;
        grid.sim.fail(Kind::Stop, [rejected()]);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(5_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert!(grid.sim.told("0.3 is being closed at market"));
        assert!(
            (grid.sim.position.get() - 0.4).abs() < 1e-9,
            "only the part without one"
        );
        status(&grid, "paused", "stopUnconfirmed");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_larger_stop_is_followed_by_another() {
    run(async {
        let grid = bought_more().await;
        grid.sim.fail(Kind::Stop, [Fault::Lose { landed: false }]);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(2_900).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)], "the old one stays");
        wait(60_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        assert_eq!(grid.sim.sent(Kind::Stop), 3);
        status(&grid, "paused", "stopUnconfirmed");
    })
    .await;
}

/// The old stop is only one too many, so a lost cancel or two does not pause the grid.
#[tokio::test(start_paused = true)]
async fn a_cancel_that_is_never_answered_pauses_the_grid_after_three() {
    run(async {
        for kind in [Kind::Stop, Kind::Close] {
            let what = format!("cancel {kind:?}");
            let cancels = |grid: &Grid| {
                let writes = grid.sim.writes.borrow();
                writes.iter().filter(|(_, wrote)| *wrote == what).count()
            };
            let grid = bought_more().await;
            grid.sim
                .fail_cancel(kind, [CancelFault::Lose, CancelFault::Lose]);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
            wait(20_000).await;
            assert_eq!(cancels(&grid), 3);
            assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
            assert_eq!(close_sizes(&grid), [0.7]);
            status(&grid, "running", "");

            let grid = bought_more().await;
            grid.sim.fail_cancel(kind, vec![CancelFault::Lose; 1_000]);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
            wait(10_000).await;
            assert_eq!(grid.state()["status"], "paused");
            assert!(grid.sim.told("couldn’t confirm"));
            assert!(stopped_size(&grid) >= 0.7 - 1e-9);
            if kind == Kind::Close {
                assert!(grid.sim.told("The level’s stop stays in place"));
            }
            let told = |grid: &Grid| {
                let emits = grid.sim.emits.borrow();
                emits.iter().filter(|(op, _)| op == "warning").count()
            };
            let (before, sent) = (told(&grid), cancels(&grid));
            wait(60_000).await;
            assert_eq!(told(&grid), before, "said once");
            assert!(cancels(&grid) - sent <= 8, "and tried ever more slowly");
        }
    })
    .await;
}

/// A new closing order that never arrived, and that no look-up finds.
async fn never_found() -> Grid {
    let grid = bought_more().await;
    grid.sim.fail(Kind::Close, [Fault::Lose { landed: false }]);
    grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
    wait(3_000).await;
    grid
}

#[tokio::test(start_paused = true)]
async fn a_close_that_is_never_found_does_not_keep_a_stop_waiting() {
    run(async {
        let grid = never_found().await;
        wait(30_000).await;
        status(&grid, "paused", "unknownOutcome");
        assert!(grid.sim.told("The level’s stop stays in place"));
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        // The open orders have to be known.
        grid.sim.orders_loaded(false);
        grid.op("grid:stop", json!({"id": "g", "close": false}))
            .unwrap();
        wait(20_000).await;
        assert_eq!(grid.state()["status"], "stopping");
        grid.sim.orders_loaded(true);
        grid.sim.reconnect();
        wait(30_000).await;
        assert!(grid.sim.told("isn’t among your open orders"));
        assert!(
            grid.sim
                .emits
                .borrow()
                .iter()
                .any(|(op, _)| op == "grid:complete")
        );
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        assert_eq!(grid.sim.sent(Kind::Close), 2, "never another");
    })
    .await;
}

/// The look-ups miss it, but the open orders hold it, so the grid must not end without it.
#[tokio::test(start_paused = true)]
async fn a_close_that_is_still_listed_is_not_given_up() {
    run(async {
        let grid = bought_more().await;
        grid.sim.fail(Kind::Close, [Fault::Lose { landed: true }]);
        grid.sim.lookups_fail.set(false);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        while grid.sim.sent(Kind::Close) < 2 {
            wait(1).await;
        }
        grid.sim.lookups_fail.set(true);
        wait(60_000).await;
        assert_eq!(grid.state()["status"], "paused");
        grid.op("grid:stop", json!({"id": "g", "close": false}))
            .unwrap();
        wait(30_000).await;
        assert_eq!(grid.state()["status"], "stopping");
        assert!(!grid.sim.told("isn’t among your open orders"));
    })
    .await;
}

/// The copy left before the order it names, and the server went away in between.
#[tokio::test(start_paused = true)]
async fn a_copy_that_names_a_close_that_was_never_sent_does_not_send_another() {
    run(async {
        let grid = never_found().await;
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(30_000).await;
        let _ = grid.op("grid:resume", json!({"id": "g"}));
        wait(60_000).await;
        assert_eq!(grid.state()["status"], "paused");
        assert_eq!(grid.sim.sent(Kind::Close), 2);
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        grid.op("grid:stop", json!({"id": "g", "close": false}))
            .unwrap();
        wait(30_000).await;
        assert!(
            grid.sim
                .emits
                .borrow()
                .iter()
                .any(|(op, _)| op == "grid:complete")
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_new_close_pauses_the_grid_with_its_stop() {
    run(async {
        let grid = bought_more().await;
        grid.sim.fail(Kind::Close, [rejected()]);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(30_000).await;
        assert_eq!(grid.state()["status"], "paused");
        assert!(grid.sim.told("didn’t accept a grid closing order"));
        assert!(grid.sim.told("The level’s stop stays in place"));
        assert_eq!(close_sizes(&grid), [] as [f64; 0]);
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(10_000).await;
        assert_eq!(close_sizes(&grid), [0.7]);
    })
    .await;
}

/// The first closing order had filled 0.1 when it went, which nobody knew when the next was sized.
#[tokio::test(start_paused = true)]
async fn a_fill_reported_late_makes_the_new_close_smaller() {
    run(async {
        let grid = bought_more().await;
        let first = grid.sim.open(Kind::Close)[0].0;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(3_000).await;
        assert_eq!(close_sizes(&grid), [0.7]);
        let late = |amount: f64| {
            grid.sim.position.set(grid.sim.position.get() - amount);
            let fill = Fill {
                id: None,
                order_id: first.to_string(),
                symbol: "BTC".into(),
                side: OrderSide::Sell,
                price: 1_025.0,
                amount,
            };
            grid.sim.publish(Change {
                positions: true,
                fills: vec![fill],
                ..Change::default()
            });
        };
        late(0.1);
        wait(1_000).await;
        assert_eq!(close_sizes(&grid), [0.6], "at once");
        assert!(stopped_size(&grid) >= 0.6 - 1e-9);
        wait(10_000).await;
        assert_eq!(close_sizes(&grid), [0.6]);
        status(&grid, "running", "");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_copy_from_before_a_close_that_filled_does_not_close_it_again() {
    run(async {
        let grid = bought_more().await;
        let kept = saved(&grid);
        // More than one level holds something, so a second close could reach the other's part.
        grid.sim.execute(grid.sim.open(Kind::Close)[0].0, 0.4);
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(20_000).await;
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(20_000).await;
        assert_eq!(grid.sim.sent(Kind::Close), 1);
        assert_eq!(grid.sim.position.get(), 0.0);
        assert_eq!(grid.state()["inventory"], 0.0);
        status(&grid, "running", "");
    })
    .await;
}

/// A list from before the stream dropped does not say that the order isn't there.
#[tokio::test(start_paused = true)]
async fn an_open_order_list_from_before_a_reconnect_does_not_end_the_grid() {
    run(async {
        let grid = never_found().await;
        wait(30_000).await;
        grid.sim.orders_stale(true);
        grid.op("grid:stop", json!({"id": "g", "close": false}))
            .unwrap();
        grid.sim.reconnect();
        wait(60_000).await;
        assert_eq!(grid.state()["status"], "stopping");
        grid.sim.orders_stale(false);
        grid.sim.reconnect();
        wait(30_000).await;
        let ended = |(op, _): &(String, serde_json::Value)| op == "grid:complete";
        assert!(grid.sim.emits.borrow().iter().any(ended));
    })
    .await;
}

/// When each stop left, since the first one.
fn stops_left(grid: &Grid) -> Vec<f64> {
    let writes = grid.sim.writes.borrow();
    let stops = writes.iter().filter(|(_, what)| what == "Stop");
    let stops: Vec<f64> = stops.map(|(at, _)| *at).collect();
    stops.iter().map(|at| at - stops[0]).collect()
}

/// A grid with a part fill of `filled` whose stop meets `faults`. In a position it shares with the
/// trader if `shared`.
async fn with_a_part_fill(shared: bool, faults: Vec<Fault>) -> Grid {
    let grid = resting().await;
    if shared {
        grid.sim.trader_adds(5.0);
        // The levels outlive the pause.
        grid.sim.fail_cancel(Kind::Level, [CancelFault::Hang; 5]);
        wait(6_000).await;
        status(&grid, "paused", "positionMismatch");
    }
    grid.sim.fail(Kind::Stop, faults);
    grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
    grid
}

/// While the position is only the grid's, two stops at the same price do no harm, and a part
/// without one does (lead, 2026-12-30).
#[tokio::test(start_paused = true)]
async fn a_stop_without_an_answer_is_followed_by_another_after_three_seconds() {
    run(async {
        let lose = |landed| Fault::Lose { landed };
        for fault in [lose(false), Fault::Vanish, Fault::Hang] {
            let grid = with_a_part_fill(false, vec![fault.clone()]).await;
            wait(2_900).await;
            assert_eq!(grid.state()["unprotectedSize"], 0.4, "{fault:?}");
            assert_eq!(stops_left(&grid), [0.0]);
            wait(200).await;
            assert_eq!(stops_left(&grid), [0.0, 3_000.0], "{fault:?}");
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
            let ids: Vec<_> = (grid.sim.sent.borrow().iter())
                .filter(|order| order.kind == OrderType::StopLoss)
                .map(|order| order.client_order_id.clone())
                .collect();
            assert_ne!(ids[0], ids[1]);
            wait(200_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.4, false)], "{fault:?}");
            assert_eq!(grid.sim.sent(Kind::Stop), 2, "{fault:?}");
            assert!(!grid.sim.told("confirmed"), "it had one after 3 seconds");
            // The first has turned up, and the grid runs on. One that the exchange never named
            // pauses it beside the second (lead, 2026-12-31).
            if matches!(fault, Fault::Hang) {
                status(&grid, "running", "");
                continue;
            }
            // It has no expiry and the exchange never answered it, so it may still arrive, also
            // once the connection broke off: "never placed" would prove nothing.
            status(&grid, "paused", "stopUnconfirmed");
            assert_eq!(warnings(&grid), 1);
            assert_eq!(*grid.sim.cancelled_by_client_id.borrow(), [""; 0]);
            let resumed = grid.op("grid:resume", json!({"id": "g"}));
            assert!(resumed.unwrap_err().contains("isn’t confirmed yet"));
        }
    })
    .await;
}

/// The one that turns up late is for less, as the level has bought more since.
#[tokio::test(start_paused = true)]
async fn the_smaller_of_two_stops_goes_when_the_first_turns_up() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Hang]).await;
        wait(1_000).await;
        grid.sim.lookups_fail.set(true);
        grid.sim.lists_fail.set(true);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(5_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false), (0.7, false)]);
        grid.sim.lookups_fail.set(false);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        status(&grid, "running", "");
    })
    .await;
}

/// An exchange that answers nothing does not get a stop every three seconds for ever.
#[tokio::test(start_paused = true)]
async fn at_most_three_stops_wait_for_an_answer_at_once() {
    run(async {
        // Refused at last, but only after 130 seconds.
        let faults = vec![rejected(), Fault::Vanish, Fault::Vanish];
        let grid = with_a_part_fill(false, faults).await;
        grid.sim.stops_take.borrow_mut().push_back(130_000);
        wait(8_900).await;
        status(&grid, "running", "");
        assert!(!grid.sim.told("may have no stop"));
        wait(200).await;
        status(&grid, "paused", "stopUnconfirmed");
        let told = "0.4 of your position may have no stop: we couldn’t confirm the ones";
        assert!(grid.sim.told(told));
        wait(111_000).await;
        assert_eq!(
            warnings(&grid),
            2,
            "first that it is late, then this, each once"
        );
        assert_eq!(stops_left(&grid), [0.0, 3_000.0, 6_000.0]);
        assert_eq!(grid.state()["unprotectedSize"], 0.4);
        // The exchange’s own refusal is proof, however late it comes.
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// In a position the trader shares, a second stop could close part of what is theirs, so the first
/// must be proven absent. The grid does not stop for it (lead, 2026-12-30).
#[tokio::test(start_paused = true)]
async fn in_a_shared_position_a_stop_proven_absent_is_sent_again() {
    run(async {
        let grid = with_a_part_fill(true, vec![Fault::Lose { landed: false }]).await;
        // Told after 5 seconds, and once more with the result (lead, 2026-12-31).
        wait(4_900).await;
        assert!(!grid.sim.told("confirmed"));
        wait(200).await;
        assert!(grid.sim.told("The stop for 0.4 BTC isn’t confirmed yet"));
        wait(8_900).await;
        assert!(!grid.sim.told("The stop for 0.4 BTC is confirmed"));
        assert_eq!(grid.sim.sent(Kind::Stop), 1, "it is looked up first");
        // The cancelled levels read a list of their own.
        grid.sim.lists.set(0);
        wait(3_000).await;
        // The second list is to show the other one, now also in a shared position.
        assert_eq!((grid.sim.lists.get(), grid.sim.sent(Kind::Stop)), (2, 2));
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert!(!grid.sim.told("may have no stop"));
        assert!(grid.sim.told("The stop for 0.4 BTC is confirmed"));

        // Without an answer to the command it may still leave, so not even a list proves it.
        let grid = with_a_part_fill(true, vec![Fault::Vanish]).await;
        wait(125_000).await;
        // The one list is the cancelled levels' own.
        assert_eq!((grid.sim.lists.get(), grid.sim.sent(Kind::Stop)), (1, 1));
        wait(30_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
    })
    .await;
}

/// No look-up finds it, but the open orders list it: it counts, and no other is sent.
#[tokio::test(start_paused = true)]
async fn a_stop_the_open_orders_list_needs_no_other() {
    run(async {
        let grid = with_a_part_fill(true, vec![Fault::Lose { landed: true }]).await;
        grid.sim.lookups_fail.set(true);
        wait(17_000).await;
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 1);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    })
    .await;
}

/// The trader is told how much has no stop. The grid keeps asking, so a list that comes later
/// still leads to a stop.
#[tokio::test(start_paused = true)]
async fn a_stop_that_nothing_proves_pauses_the_grid_with_the_size() {
    run(async {
        let grid = with_a_part_fill(true, vec![Fault::Lose { landed: false }]).await;
        grid.sim.lists_fail.set(true);
        wait(40_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 1);
        assert!(grid.sim.told("0.4 of your position may have no stop"));
        status(&grid, "paused", "stopUnconfirmed");
        let told = |grid: &Grid| {
            let emits = grid.sim.emits.borrow();
            emits.iter().filter(|(op, _)| op == "warning").count()
        };
        let before = told(&grid);
        grid.sim.lists_fail.set(false);
        wait(10_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(told(&grid), before, "said once");
    })
    .await;
}

fn warnings(grid: &Grid) -> usize {
    let emits = grid.sim.emits.borrow();
    emits.iter().filter(|(op, _)| op == "warning").count()
}

fn stop_sizes(grid: &Grid) -> Vec<f64> {
    let sent = grid.sim.sent.borrow();
    let stops = sent
        .iter()
        .filter(|order| order.kind == OrderType::StopLoss);
    stops.map(|order| order.amount).collect()
}

/// The second of three is live, so two still wait. A fourth could make four.
#[tokio::test(start_paused = true)]
async fn a_live_stop_counts_among_the_three() {
    run(async {
        let faults = vec![rejected(), Fault::Hang, rejected(), Fault::Vanish];
        let grid = with_a_part_fill(false, faults).await;
        grid.sim
            .stops_take
            .borrow_mut()
            .extend([130_000, 0, 130_000]);
        wait(6_500).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        // One more may take over from the live one, for all of it. It gets no answer either.
        wait(3_500).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4);
        assert!(!grid.sim.told("may have no stop"));
        wait(3_100).await;
        status(&grid, "paused", "stopUnconfirmed");
        assert!(grid.sim.told("0.3 of your position may have no stop"));
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4, "never a fifth");
        assert_eq!(
            grid.sim.live_stops(),
            [(0.4, false)],
            "and the live one stays"
        );
        // Two of them are refused after 130 seconds, which makes room.
        wait(120_000).await;
        assert!(stopped_size(&grid) >= 0.7 - 1e-9);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
    })
    .await;
}

/// The live one is cancelled only once the exchange shows the one that takes over, and a refusal of
/// that one leaves it alone. In a shared position there is no such stop (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_fourth_stop_takes_over_only_once_the_exchange_shows_it() {
    run(async {
        let faults = || vec![Fault::Vanish, Fault::Hang, Fault::Vanish];
        let four = async |shared: bool, last: Option<Fault>| {
            let faults = faults().into_iter().chain(last).collect();
            let grid = with_a_part_fill(false, faults).await;
            wait(6_500).await;
            assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
            if shared {
                grid.sim.trader_adds(1.0);
                wait(5_000).await;
            }
            grid
        };

        // Neither the answer nor a look-up shows it, only a list asked for after that.
        let grid = four(false, None).await;
        grid.sim.lists_fail.set(true);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(3_600).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(grid.sim.live_stops(), [(0.4, false), (0.7, false)]);
        wait(4_000).await;
        status(&grid, "running", "");
        grid.sim.lists_fail.set(false);
        wait(30_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        assert_eq!(grid.sim.sent(Kind::Stop), 4);

        // Refused again and again, the part has no stop for too long, which is said once.
        let grid = four(false, Some(rejected())).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(3_600).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.sim.sent(Kind::Market), 0);

        let grid = four(true, None).await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(60_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 3);
        assert!(grid.sim.told("may have no stop"));
    })
    .await;
}

/// No list says whether the one that takes over is there, so the grid pauses and keeps asking. Once
/// one does, it continues from that: the stops too many go (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_late_list_still_settles_the_stop_that_takes_over() {
    run(async {
        let faults = vec![Fault::Vanish, Fault::Hang, Fault::Vanish];
        let grid = with_a_part_fill(false, faults).await;
        wait(6_500).await;
        grid.sim.lookups_fail.set(true);
        grid.sim.lists_fail.set(true);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(60_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false), (0.7, false)]);
        status(&grid, "paused", "stopUnconfirmed");
        grid.sim.lists_fail.set(false);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// Three have been sent, of which one is live for 0.4, and the next one takes over for 0.7. The
/// others are refused, but only after 130 seconds.
async fn before_a_take_over() -> Grid {
    let faults = vec![rejected(), Fault::Hang, rejected()];
    let grid = with_a_part_fill(false, faults).await;
    grid.sim
        .stops_take
        .borrow_mut()
        .extend([130_000, 0, 130_000]);
    wait(6_500).await;
    assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    grid
}

async fn take_over(grid: &Grid) {
    grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
    while grid.sim.sent(Kind::Stop) < 4 {
        wait(1).await;
    }
}

/// Lets the lists of the open orders arrive `take` ms after each was asked for.
async fn with_slow_lists(grid: &Grid, take: f64, ms: u64) {
    for _ in 0..ms / 10 {
        wait(10).await;
        let due = |asked: &f64| *asked + take <= safe_cex_algos::executor::now_ms();
        let ready: Vec<f64> = {
            let mut asked = grid.sim.lists_asked.borrow_mut();
            let ready = asked.iter().copied().filter(due).collect();
            asked.retain(|asked| !due(asked));
            ready
        };
        for asked in ready {
            grid.sim.list_arrives(asked);
        }
    }
}

/// The next list is asked for before a slow one is there, which must not make that one too old
/// (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn slow_lists_still_show_the_stop_that_takes_over() {
    for (take, state) in [(3_000.0, "running"), (10_000.0, "paused")] {
        run(async {
            let grid = before_a_take_over().await;
            grid.sim.lists_fail.set(true);
            take_over(&grid).await;
            with_slow_lists(&grid, take, 9_500).await;
            assert_eq!(grid.status().0, state, "{take}");
            let stays = take > 9_000.0;
            assert_eq!(grid.sim.live_stops().len(), 1 + usize::from(stays));
            with_slow_lists(&grid, take, 10_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.7, false)], "{take}");
            assert_eq!(grid.sim.sent(Kind::Stop), 4);
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
        })
        .await;
    }
}

/// Look-ups find it open each time, which doesn't start the count of the lists again. All accounts
/// share the request limit, so a paused grid asks every 8 s (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn lists_are_asked_for_less_often_once_the_grid_is_paused() {
    run(async {
        let grid = before_a_take_over().await;
        grid.sim.lists_fail.set(true);
        grid.sim.lists.set(0);
        take_over(&grid).await;
        wait(9_500).await;
        status(&grid, "paused", "stopUnconfirmed");
        let first = grid.sim.lists.get();
        assert!((3..=5).contains(&first), "{first}");
        wait(80_000).await;
        let later = grid.sim.lists.get() - first;
        assert!((8..=11).contains(&later), "{later}");
        assert_eq!(grid.sim.live_stops(), [(0.4, false), (0.7, false)]);
    })
    .await;
}

/// The lists and look-ups lag behind the accepted stop. For a few seconds that changes nothing.
/// Later it counts as gone, and when a list has it after all, it is back and goes with the grid
/// (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_stop_that_a_list_shows_late_is_back() {
    for lag in [5_000, 40_000] {
        run(async {
            let grid = before_a_take_over().await;
            grid.sim.unlisted_from.set(Some(1 + newest(&grid)));
            grid.sim.lookups_fail.set(true);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
            for _ in 0..lag / 10 {
                wait(10).await;
                let live = grid.sim.live_stops();
                assert!(
                    live.contains(&(0.4, false)),
                    "the shown one stays: {live:?}"
                );
            }
            assert_eq!(grid.sim.sent(Kind::Stop), 4, "never more than four");
            assert_eq!(
                grid.sim.told("0.3 of your position may have no stop"),
                lag > 10_000
            );
            assert_eq!(grid.sim.sent(Kind::Market), 0);
            grid.sim.unlisted_from.set(None);
            grid.sim.lookups_fail.set(false);
            wait(30_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.7, false)], "{lag}");
            grid.op("grid:stop", json!({"id": "g", "close": true}))
                .unwrap();
            wait(30_000).await;
            assert_eq!(grid.sim.live_stops(), [], "{lag}");
        })
        .await;
    }
}

fn cancels(grid: &Grid) -> usize {
    let writes = grid.sim.writes.borrow();
    writes
        .iter()
        .filter(|(_, what)| what == "cancel Stop")
        .count()
}

/// No list and no look-up has the next stops, though they are there.
fn hide_next_stops(grid: &Grid) {
    let next = 1 + newest(grid);
    grid.sim.unlisted_from.set(Some(next));
    grid.sim.unfound_from.set(Some(next));
}

fn show_stops(grid: &Grid) {
    grid.sim.hidden.set(None);
    grid.sim.unfound.set(None);
    grid.sim.unlisted_from.set(None);
    grid.sim.unfound_from.set(None);
}

/// The first stop is there, but the exchange never answers it nor names it. The second stands.
async fn with_a_nameless_stop() -> (Grid, u64) {
    let grid = with_a_part_fill(false, vec![Fault::Hang]).await;
    let first = 1 + newest(&grid);
    grid.sim.stops_stay.set(true);
    grid.sim.unlisted_from.set(Some(first));
    grid.sim.unfound.set(Some(first));
    wait(4_000).await;
    // The lists show the second, but never the first.
    grid.sim.unlisted_from.set(None);
    grid.sim.hidden.set(Some(first));
    // Only then does the grid stop waiting for the answer.
    wait(160_000).await;
    assert_eq!(grid.sim.live_stops(), [(0.4, false), (0.4, false)]);
    (grid, first)
}

/// Its command is still open and it has no expiry, so nothing can prove its end before the exchange
/// has named it. The grid stays paused, also beside the stop that replaced it. Once it is named it is
/// cancelled (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_missing_stop_without_an_id_keeps_the_grid_paused_until_it_is_named() {
    run(async {
        let (grid, _) = with_a_nameless_stop().await;
        status(&grid, "paused", "stopUnconfirmed");
        assert_eq!(warnings(&grid), 1);
        wait(300_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
        assert_eq!(cancels(&grid), 0);
        assert_eq!(warnings(&grid), 1, "said once");
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        let resumed = grid.op("grid:resume", json!({"id": "g"}));
        assert!(resumed.unwrap_err().contains("isn’t confirmed yet"));

        grid.sim.hidden.set(None);
        grid.sim.unfound.set(None);
        wait(10_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(cancels(&grid), 1);
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        status(&grid, "running", "");
    })
    .await;
}

/// An edit by the trader makes a second order with the same client ID, and then a look-up by that
/// can't say which one it means.
#[tokio::test(start_paused = true)]
async fn a_look_up_counts_only_while_one_order_has_the_client_id() {
    run(async {
        let (grid, first) = with_a_nameless_stop().await;
        let id = grid.sim.rows.borrow()[&first].client_id.clone();
        grid.sim.hidden.set(None);
        let edited = grid.sim.others_stop(&id, 700.0, 0.4);
        grid.sim.unfound.set(None);
        wait(60_000).await;
        assert_eq!(cancels(&grid), 0);
        status(&grid, "paused", "stopUnconfirmed");
        grid.sim.remove(edited);
        wait(10_000).await;
        assert_eq!(cancels(&grid), 1);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    })
    .await;
}

/// Its command has no answer yet, so nothing but the stop itself says anything: it is neither let
/// go nor cancelled blindly. It arrives after a minute, is named and goes (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_stop_never_placed_keeps_its_place_while_its_command_runs() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Vanish; 3]).await;
        wait(400_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 3, "no place is free");
        assert_eq!(cancels(&grid), 0);
        status(&grid, "paused", "stopUnconfirmed");
        assert!(grid.sim.told("0.4 of your position may have no stop"));
        grid.sim.arrives(0);
        wait(10_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        grid.sim.arrives(1);
        wait(10_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)], "one is enough");
        assert_eq!(grid.sim.sent(Kind::Stop), 3);
    })
    .await;
}

/// The exchange names it long after the grid gave up waiting. That is not a sign that it is there
/// now, but it can be cancelled.
#[tokio::test(start_paused = true)]
async fn an_answer_that_comes_late_names_a_missing_stop() {
    run(async {
        let grid = resting().await;
        grid.sim.stops_take.borrow_mut().push_back(60_000);
        let first = 1 + newest(&grid);
        grid.sim.hidden.set(Some(first));
        grid.sim.unfound.set(Some(first));
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
        wait(59_000).await;
        assert_eq!(cancels(&grid), 0);
        assert_eq!(grid.sim.live_stops().len(), 2);
        wait(3_000).await;
        assert_eq!(cancels(&grid), 1);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    })
    .await;
}

/// A grid ends while one of its stops only seems gone. That one would close what the trader opens
/// next, so it is remembered and goes once it turns up. Meanwhile it holds up neither a new grid
/// there nor a shutdown (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_missing_stop_that_turns_up_after_the_grid_has_ended_is_cancelled() {
    for landed in [true, false] {
        run(async {
            let grid = if landed {
                with_a_nameless_stop().await.0
            } else {
                let grid = with_a_part_fill(false, vec![Fault::Vanish]).await;
                // As long as its command could still leave, the grid would wait for it.
                wait(200_000).await;
                grid
            };
            grid.op("grid:stop", json!({"id": "g", "close": true}))
                .unwrap();
            wait(12_000).await;
            assert_eq!(grid.status().0, "stopped");
            assert!(
                grid.sim
                    .told("We couldn’t confirm one of the grid’s stops. Check")
            );
            let mut start = grid.start_json(params());
            start["id"] = json!("next");
            grid.sim.quote(1_010.0);
            grid.op("grid:start", start).unwrap();
            wait(120_000).await;
            assert_eq!(grid.status().0, "running");
            assert_eq!(grid.sim.live_stops().len(), usize::from(landed));
            if landed {
                show_stops(&grid);
            } else {
                grid.sim.arrives(0);
            }
            wait(10_000).await;
            assert_eq!(grid.sim.live_stops(), [], "{landed}");
            assert_eq!(grid.status().0, "running");
            // Nothing is looked for any more.
            wait(1_000).await;
            let asked = (grid.sim.lookups.get(), grid.sim.lists.get());
            wait(100_000).await;
            assert_eq!((grid.sim.lookups.get(), grid.sim.lists.get()), asked);
        })
        .await;
    }
    run(async {
        let (grid, _) = with_a_nameless_stop().await;
        let from = now_ms();
        assert!(grid.factory.shutdown(StopReason::ServerRestart).await);
        assert!(now_ms() - from < 1_000.0);
    })
    .await;
}

/// The account is being let go, but as long as the server still runs, an ended grid's stop is looked
/// for and cancelled (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn an_ended_grids_missing_stop_is_still_cancelled_while_the_account_is_let_go() {
    run(async {
        let (grid, _) = with_a_nameless_stop().await;
        grid.op("grid:stop", json!({"id": "g", "close": true}))
            .unwrap();
        wait(10_000).await;
        assert_eq!(grid.status().0, "stopped");
        // The first cancel gets no answer in time, so the shutdown waits for the next.
        let before = cancels(&grid);
        grid.sim.fail_cancel(Kind::Stop, [CancelFault::Lose]);
        show_stops(&grid);
        while cancels(&grid) == before {
            wait(1).await;
        }
        wait(1_000).await;
        assert_eq!(grid.sim.live_stops().len(), 1);
        assert!(grid.factory.shutdown(StopReason::ServerRestart).await);
        assert_eq!(cancels(&grid), before + 2);
        assert_eq!(grid.sim.live_stops(), []);
    })
    .await;
    // Another server may trade already, so nothing goes out.
    run(async {
        let (grid, _) = with_a_nameless_stop().await;
        grid.op("grid:stop", json!({"id": "g", "close": true}))
            .unwrap();
        wait(10_000).await;
        grid.factory.freeze(StopReason::OwnerMoved);
        let writes = grid.sim.writes.borrow().len();
        show_stops(&grid);
        wait(60_000).await;
        assert_eq!(grid.sim.writes.borrow().len(), writes);
    })
    .await;
}

/// The grid has ended and kept the position. Its first stop is there, but nothing shows it, and the
/// trader took away the one that the grid sent in its place. Returns the first.
async fn ended_with_only_a_missing_stop() -> (Grid, u64) {
    let (grid, first) = with_a_nameless_stop().await;
    grid.op("grid:stop", json!({"id": "g", "close": false}))
        .unwrap();
    wait(20_000).await;
    assert_eq!(grid.status().0, "stopped");
    for (id, _) in grid.sim.open(Kind::Stop) {
        if id != first && !grid.sim.rows.borrow()[&id].waiting {
            grid.sim.remove(id);
        }
    }
    grid.sim.trader_adds(0.0);
    (grid, first)
}

fn orders_change(grid: &Grid) {
    grid.sim.publish(Change {
        orders: true,
        ..Change::default()
    });
}

/// An ended grid places nothing any more, so a stop that may be all there is stays. Nothing is asked
/// while nothing changes, and once it is shown it is the trader's (contract, section 9).
#[tokio::test(start_paused = true)]
async fn an_ended_grid_leaves_the_only_stop_of_a_position() {
    run(async {
        let (grid, first) = ended_with_only_a_missing_stop().await;
        let writes = grid.sim.writes.borrow().len();
        wait(20_000).await;
        assert!(grid.sim.told("can’t confirm whether its stop (sell 0.4 on"));
        let (said, asked) = (warnings(&grid), grid.sim.lists.get());
        for _ in 0..20 {
            wait(10_000).await;
            // Something else on the account changes.
            orders_change(&grid);
        }
        assert_eq!((warnings(&grid), grid.sim.lists.get()), (said, asked));
        // The position changes, so it is looked for again, but not told again.
        grid.sim.trader_adds(0.1);
        wait(20_000).await;
        assert!(grid.sim.lists.get() > asked);
        assert_eq!(warnings(&grid), said);
        show_stops(&grid);
        orders_change(&grid);
        wait(20_000).await;
        assert!(grid.sim.told("It is yours now"));
        assert_eq!(warnings(&grid), said + 1);
        // From then on it is left alone, also without a position.
        grid.sim.trader_adds(-0.5);
        wait(60_000).await;
        assert!(grid.sim.rows.borrow()[&first].open);
        assert_eq!(grid.sim.writes.borrow().len(), writes, "nothing was sent");
    })
    .await;
}

/// It goes once the position is closed, or once other stops cover all of it at least as tightly.
#[tokio::test(start_paused = true)]
async fn an_ended_grids_missing_stop_goes_once_nothing_needs_it() {
    let trigger = |grid: &Grid, first: u64| grid.sim.rows.borrow()[&first].price;
    // The price of the trader's own stops against the grid's, their sizes, and whether it goes.
    for (apart, sizes, goes) in [
        (0.0, vec![0.4], true),
        (5.0, vec![0.4], true),
        (5.0, vec![0.2, 0.2], true),
        (5.0, vec![0.3], false),
        (-5.0, vec![0.4], false),
        // The position is closed instead.
        (0.0, vec![], true),
    ] {
        run(async {
            let (grid, first) = ended_with_only_a_missing_stop().await;
            wait(20_000).await;
            let price = trigger(&grid, first) + apart;
            for size in &sizes {
                grid.sim.others_stop("0xtrader", price, *size);
            }
            if sizes.is_empty() {
                grid.sim.trader_adds(-0.4);
            }
            wait(10_000).await;
            show_stops(&grid);
            orders_change(&grid);
            wait(20_000).await;
            let row = grid.sim.rows.borrow()[&first].clone();
            assert_eq!(row.open, !goes, "{apart} {sizes:?}");
            assert_eq!(grid.sim.told("It is yours now"), !goes, "{apart} {sizes:?}");
            assert_eq!(cancels(&grid), usize::from(goes), "only its own");
        })
        .await;
    }
}

/// As long as the position isn't known, nothing is cancelled: it could be open.
#[tokio::test(start_paused = true)]
async fn an_ended_grids_stop_stays_while_the_position_is_not_known() {
    run(async {
        let (grid, first) = ended_with_only_a_missing_stop().await;
        grid.sim.positions_stale(true);
        grid.sim.trader_adds(-0.4);
        show_stops(&grid);
        orders_change(&grid);
        wait(60_000).await;
        assert!(grid.sim.rows.borrow()[&first].open);
        assert!(!grid.sim.told("It is yours now"));
        grid.sim.positions_stale(false);
        orders_change(&grid);
        wait(20_000).await;
        assert!(!grid.sim.rows.borrow()[&first].open);
    })
    .await;
}

/// Only a list of just now shows that another stop covers the position: the one in an older list may
/// be gone.
#[tokio::test(start_paused = true)]
async fn an_ended_grids_stop_waits_for_a_fresh_list() {
    run(async {
        let (grid, first) = ended_with_only_a_missing_stop().await;
        wait(20_000).await;
        grid.sim.lists_fail.set(true);
        let price = grid.sim.rows.borrow()[&first].price;
        grid.sim.others_stop("0xtrader", price, 0.4);
        show_stops(&grid);
        orders_change(&grid);
        wait(60_000).await;
        assert_eq!(grid.sim.live_stops().len(), 2);
        assert!(!grid.sim.told("It is yours now"));
        grid.sim.lists_fail.set(false);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert!(!grid.sim.rows.borrow()[&first].open);
    })
    .await;
}

/// Two of them turn up at once, each as large as the position. Only one may go because of the other.
#[tokio::test(start_paused = true)]
async fn two_missing_stops_do_not_go_because_of_each_other() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Hang, Fault::Hang]).await;
        let first = 1 + newest(&grid);
        grid.sim.stops_stay.set(true);
        grid.sim.hidden.set(Some(first));
        grid.sim.unfound.set(Some(first));
        grid.sim.hidden_too.set(Some(first + 2));
        wait(200_000).await;
        assert_eq!(grid.sim.live_stops().len(), 3);
        grid.op("grid:stop", json!({"id": "g", "close": false}))
            .unwrap();
        wait(60_000).await;
        assert_eq!(grid.status().0, "stopped");
        grid.sim.remove(newest(&grid));
        // Both are found before the position is known, so both are decided in one step.
        grid.sim.positions_stale(true);
        grid.sim.hidden_too.set(None);
        show_stops(&grid);
        orders_change(&grid);
        wait(20_000).await;
        assert_eq!(grid.sim.live_stops().len(), 2);
        grid.sim.positions_stale(false);
        orders_change(&grid);
        wait(60_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert!(grid.sim.told("It is yours now"));
    })
    .await;
}

/// A stop that is left because it is needed never holds up a server that restarts.
#[tokio::test(start_paused = true)]
async fn a_stop_that_an_ended_grid_leaves_does_not_hold_up_a_shutdown() {
    for shown in [false, true] {
        run(async {
            let (grid, _) = ended_with_only_a_missing_stop().await;
            if shown {
                show_stops(&grid);
                orders_change(&grid);
            }
            wait(20_000).await;
            assert_eq!(grid.sim.told("It is yours now"), shown);
            let from = now_ms();
            assert!(grid.factory.shutdown(StopReason::ServerRestart).await);
            assert!(now_ms() - from < 1_000.0);
            assert_eq!(cancels(&grid), 0);
        })
        .await;
    }
}

/// Nor does one whose ID is known, though its cancel would be worth waiting for if it were due.
#[tokio::test(start_paused = true)]
async fn a_needed_stop_with_an_id_does_not_hold_up_a_shutdown() {
    run(async {
        let grid = with_a_part_fill(false, vec![]).await;
        wait(3_000).await;
        let first = shared_stop(&grid);
        grid.sim.stops_stay.set(true);
        grid.sim.hidden_too.set(Some(first));
        // It is still missing when the grid ends, as its cancel never leaves.
        grid.sim
            .fail_cancel(Kind::Stop, vec![CancelFault::Refuse; 50]);
        grid.sim.reconnect();
        wait(30_000).await;
        assert_eq!(stop_state(&grid, 0), "Missing");
        grid.op("grid:stop", json!({"id": "g", "close": false}))
            .unwrap();
        wait(20_000).await;
        assert_eq!(grid.status().0, "stopped");
        for (id, row) in grid.sim.open(Kind::Stop) {
            if id != first && !row.waiting {
                grid.sim.remove(id);
            }
        }
        grid.sim.trader_adds(0.0);
        wait(20_000).await;
        assert!(grid.sim.told("can’t confirm whether its stop"));
        let from = now_ms();
        assert!(grid.factory.shutdown(StopReason::ServerRestart).await);
        assert!(now_ms() - from < 1_000.0);
    })
    .await;
}

/// The trader changed the stop, which made it another order with the same client ID. It is theirs:
/// it is neither counted nor cancelled, and the grid says so (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_stop_the_trader_edited_is_theirs() {
    for (price, amount) in [(700.0, 0.4), (0.0, 0.3)] {
        run(async {
            let (grid, first) = with_a_nameless_stop().await;
            let row = grid.sim.rows.borrow()[&first].clone();
            let price = if price == 0.0 { row.price } else { price };
            grid.sim.remove(first);
            let edited = grid.sim.others_stop(&row.client_id, price, amount);
            grid.sim.unfound.set(None);
            wait(60_000).await;
            status(&grid, "paused", "stopUnconfirmed");
            assert!(grid.sim.told("so it is yours now"));
            assert_eq!(warnings(&grid), 2, "said once");
            assert_eq!(cancels(&grid), 0);
            assert!(grid.op("grid:resume", json!({"id": "g"})).is_err());
            grid.op("grid:stop", json!({"id": "g", "close": false}))
                .unwrap();
            wait(20_000).await;
            assert_eq!(grid.status().0, "stopped");
            assert!(grid.sim.rows.borrow()[&edited].open);
            let asked = (grid.sim.lookups.get(), grid.sim.lists.get());
            wait(100_000).await;
            assert_eq!((grid.sim.lookups.get(), grid.sim.lists.get()), asked);
            assert!(grid.sim.rows.borrow()[&edited].open);
        })
        .await;
    }
}

/// The exchange gives the trigger price rounded. Within half a tick it is still the grid's own stop,
/// which goes like any other, and a whole tick away it is one that the trader edited.
#[tokio::test(start_paused = true)]
async fn a_stop_whose_price_the_exchange_rounded_is_still_the_grids() {
    for (ticks, own) in [(0.4, true), (-0.4, true), (1.0, false), (-1.0, false)] {
        run(async {
            let (grid, first) = with_a_nameless_stop().await;
            grid.sim.rows.borrow_mut().get_mut(&first).unwrap().price += ticks * 0.1;
            grid.sim.hidden.set(None);
            grid.sim.unfound.set(None);
            wait(10_000).await;
            assert_eq!(cancels(&grid), usize::from(own), "{ticks}");
            assert_eq!(grid.sim.told("so it is yours now"), !own, "{ticks}");
            let resumed = grid.op("grid:resume", json!({"id": "g"}));
            assert_eq!(resumed.is_ok(), own, "{ticks}");
        })
        .await;
    }
}

/// A restart doesn't begin the two minutes of a missing stop again (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_restart_does_not_give_a_missing_stop_more_time() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Vanish, Fault::Hang, Fault::Vanish]).await;
        wait(6_500).await;
        hide_next_stops(&grid);
        take_over(&grid).await;
        wait(100_000).await;
        assert_eq!(cancels(&grid), 0);
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(5_000).await;
        assert_eq!(cancels(&grid), 0);
        wait(45_000).await;
        assert_eq!(cancels(&grid), 1);
    })
    .await;
}

/// Its two minutes ended during the restart. The stop may be listed by now, so it is not cancelled
/// before the open orders are read again.
#[tokio::test(start_paused = true)]
async fn a_missing_stop_is_not_cancelled_after_a_restart_before_a_list_is_read() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Vanish, Fault::Hang, Fault::Vanish]).await;
        wait(6_500).await;
        hide_next_stops(&grid);
        take_over(&grid).await;
        wait(100_000).await;
        assert_eq!(cancels(&grid), 0);
        let kept = saved(&grid);
        wait(1).await;
        let grid = grid.moved();
        grid.sim.lists_fail.set(true);
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        grid.op("grid:state", kept).unwrap();
        wait(6_000).await;
        assert_eq!(cancels(&grid), 0);
        grid.sim.lists_fail.set(false);
        wait(12_000).await;
        assert_eq!(cancels(&grid), 1);
    })
    .await;
}

/// Another server takes the grid up. Its missing stops still are, and keep their places.
#[tokio::test(start_paused = true)]
async fn a_restored_missing_stop_keeps_its_place() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Vanish; 3]).await;
        wait(200_000).await;
        let kept = saved(&grid);
        let missing = |kept: &serde_json::Value| kept.to_string().matches("\"Missing\"").count();
        assert_eq!(missing(&kept), 3);
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(10).await;
        assert_eq!(missing(&saved(&grid)), 3);
        wait(300_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 3);
        assert_eq!(grid.state()["unprotectedSize"], 0.4);
        status(&grid, "paused", "stopUnconfirmed");
        grid.sim.arrives(2);
        wait(10_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// One stop is live, and then no list or look-up has it. There is room, so another goes at once,
/// but the first is cancelled only when a list has shown that one (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_missing_stop_goes_once_the_exchange_shows_the_one_in_its_place() {
    run(async {
        let grid = with_a_part_fill(false, vec![]).await;
        wait(3_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        let first = shared_stop(&grid);
        hide_next_stops(&grid);
        grid.sim.hidden.set(Some(first));
        grid.sim.unfound.set(Some(first));
        grid.sim.reconnect();
        let from = now_ms();
        while grid.sim.sent(Kind::Stop) < 2 {
            wait(1).await;
            assert!(now_ms() < from + 60_000.0, "no other stop went");
        }
        // Its look-ups found nothing, which pauses the grid.
        let levels = grid.sim.sent(Kind::Level);
        let resumed = grid.op("grid:resume", json!({"id": "g"}));
        assert!(resumed.unwrap_err().contains("hasn’t shown the stop"));
        wait(4_000).await;
        // The other is for when it has no answer after a second.
        assert!(grid.sim.told("The stop for 0.4 BTC isn’t confirmed yet"));
        assert_eq!(warnings(&grid), 2);
        // It takes too long, so the trader is told.
        wait(1_200).await;
        status(&grid, "paused", "stopUnconfirmed");
        assert_eq!(warnings(&grid), 3);
        let resumed = grid.op("grid:resume", json!({"id": "g"}));
        assert!(resumed.unwrap_err().contains("hasn’t shown the stop"));
        wait(1_500).await;
        assert_eq!(warnings(&grid), 3, "said once");
        assert!(!grid.sim.told("The stop for 0.4 BTC is confirmed"));
        assert_eq!(cancels(&grid), 0);
        assert_eq!(grid.sim.live_stops(), [(0.4, false), (0.4, false)]);
        assert_eq!(grid.sim.sent(Kind::Level), levels);
        grid.sim.unlisted_from.set(None);
        grid.sim.unfound_from.set(None);
        // The exchange only says that it is no longer open, which is proof enough.
        grid.sim.fail_cancel(Kind::Stop, [CancelFault::Unread]);
        wait(10_000).await;
        assert_eq!(cancels(&grid), 1);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        wait(60_000).await;
        assert_eq!((cancels(&grid), grid.sim.sent(Kind::Stop)), (1, 2));
        assert!(grid.sim.sent(Kind::Level) > levels);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        status(&grid, "running", "");
    })
    .await;
}

/// The first stop has triggered, but the position is still there, so another was sent. A running grid
/// opens nothing before the exchange shows that one, also once the first has proven to be over. If
/// it takes more than five seconds the trader is told (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn nothing_opens_before_the_stop_in_place_of_a_missing_one_is_shown() {
    for shown in [true, false] {
        run(async {
            let grid = with_a_part_fill(false, vec![]).await;
            wait(3_000).await;
            let first = shared_stop(&grid);
            grid.sim.list_arrives(now_ms());
            wait(10).await;
            hide_next_stops(&grid);
            grid.sim.triggers(first);
            while grid.sim.sent(Kind::Stop) < 2 {
                wait(1).await;
            }
            let from = now_ms();
            grid.sim.rows.borrow_mut().get_mut(&first).unwrap().refused = true;
            let levels = grid.sim.sent(Kind::Level);
            grid.sim.remove(grid.sim.level_at(975.0));
            grid.sim.reconnect();
            wait(4_000).await;
            status(&grid, "running", "");
            assert_eq!(grid.sim.sent(Kind::Level), levels);
            assert_eq!(warnings(&grid), 0);
            if shown {
                show_stops(&grid);
                wait(3_000).await;
                assert_eq!(grid.sim.sent(Kind::Level), levels + 1);
                status(&grid, "running", "");
            } else {
                while warnings(&grid) == 0 {
                    wait(1).await;
                }
                let took = now_ms() - from;
                assert!((4_900.0..5_100.0).contains(&took), "{took}");
                status(&grid, "paused", "stopUnconfirmed");
            }
        })
        .await;
    }
}

/// The trader has added to the position, so a stop that no look-up finds has to go at once. Another
/// one goes first, in the same step (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn when_the_trader_adds_a_new_stop_goes_before_the_doubtful_one_is_cancelled() {
    run(async {
        let grid = with_a_part_fill(true, vec![]).await;
        wait(3_000).await;
        let first = shared_stop(&grid);
        grid.sim.hidden.set(Some(first));
        grid.sim.unfound.set(Some(first));
        grid.sim.reconnect();
        while cancels(&grid) == 0 {
            wait(1).await;
        }
        wait(1_000).await;
        let writes = grid.sim.writes.borrow().clone();
        let at = |what: &str| writes.iter().rposition(|(_, wrote)| wrote == what).unwrap();
        assert_eq!((grid.sim.sent(Kind::Stop), cancels(&grid)), (2, 1));
        assert!(at("Stop") < at("cancel Stop"), "{writes:?}");
        assert_eq!(writes[at("Stop")].0, writes[at("cancel Stop")].0);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    })
    .await;
}

/// Look-ups and lists never have the one that takes over, and no place is free. The grid pauses,
/// names the size and asks every 8 s. After 2 minutes it cancels that one by its ID, and the next
/// goes only once that is answered (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_missing_stop_makes_room_after_two_minutes() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Vanish, Fault::Hang, Fault::Vanish]).await;
        wait(6_500).await;
        hide_next_stops(&grid);
        take_over(&grid).await;
        wait(20_000).await;
        status(&grid, "paused", "stopUnconfirmed");
        let lists = grid.sim.lists.get();
        wait(80_000).await;
        assert_eq!((grid.sim.sent(Kind::Stop), cancels(&grid)), (4, 0));
        let named = "0.3 of your position may have no stop: we couldn’t confirm";
        let detail = |grid: &Grid| grid.state()["detail"].as_str().unwrap().to_owned();
        assert!(detail(&grid).starts_with(named), "{}", detail(&grid));
        assert!((8..=22).contains(&(grid.sim.lists.get() - lists)));

        // One cancel never leaves and two get no answer. The stop keeps its place all that time.
        let lost = [CancelFault::Refuse, CancelFault::Lose, CancelFault::Hang];
        grid.sim.fail_cancel(Kind::Stop, lost);
        let from = now_ms();
        while cancels(&grid) < 4 {
            wait(1).await;
            assert_eq!(grid.sim.sent(Kind::Stop), 4);
            assert!(now_ms() < from + 100_000.0, "{}", cancels(&grid));
        }
        assert!(detail(&grid).starts_with(named), "{}", detail(&grid));
        wait(15).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 5);
        let last = grid.sim.writes.borrow().last().unwrap().1.clone();
        assert_eq!(last, "Stop");
        assert!(detail(&grid).starts_with(named));
        show_stops(&grid);
        wait(10_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.7, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// The exchange itself says that it ended, which makes room at once.
#[tokio::test(start_paused = true)]
async fn a_reported_end_makes_room_at_once() {
    run(async {
        let grid = before_a_take_over().await;
        hide_next_stops(&grid);
        take_over(&grid).await;
        let fourth = newest(&grid);
        wait(20_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4);
        grid.sim.rows.borrow_mut().get_mut(&fourth).unwrap().open = false;
        show_stops(&grid);
        wait(12_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 5);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// It could close part of what the trader has just added, so it is cancelled right away.
#[tokio::test(start_paused = true)]
async fn a_missing_stop_goes_when_the_trader_adds() {
    run(async {
        let grid = before_a_take_over().await;
        hide_next_stops(&grid);
        take_over(&grid).await;
        wait(20_000).await;
        assert_eq!(cancels(&grid), 0);
        assert_eq!(grid.sim.live_stops(), [(0.4, false), (0.7, false)]);
        grid.sim.trader_adds(5.0);
        wait(100).await;
        assert_eq!(cancels(&grid), 1);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    })
    .await;
}

/// A stop fires, and its close is still open. Nothing says that the position is closed, so that is
/// read first. If the close was refused, the position is unchanged and gets a stop again; if it
/// filled, no other goes (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_stop_that_fired_closes_nothing_until_the_position_says_so() {
    for refused in [true, false] {
        run(async {
            let grid = with_a_part_fill(false, vec![]).await;
            wait(3_000).await;
            let first = shared_stop(&grid);
            grid.sim.list_arrives(now_ms());
            wait(10).await;
            grid.sim.positions_fail.set(true);
            grid.sim.triggers(first);
            wait(1_500).await;
            assert_eq!(grid.state()["unprotectedSize"], 0.4);
            assert_eq!(grid.sim.sent(Kind::Stop), 1, "the position isn’t read yet");
            {
                let mut rows = grid.sim.rows.borrow_mut();
                let row = rows.get_mut(&first).unwrap();
                (row.triggered, row.refused, row.open) = (false, refused, !refused);
            }
            if !refused {
                grid.sim.execute(first, 0.4);
            }
            grid.sim.positions_fail.set(false);
            wait(30_000).await;
            assert_eq!(grid.sim.sent(Kind::Market), 0);
            if refused {
                assert_eq!(grid.sim.sent(Kind::Stop), 2);
                assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
                assert_eq!(grid.state()["unprotectedSize"], 0.0);
            } else {
                assert_eq!(grid.sim.sent(Kind::Stop), 1);
                status(&grid, "stopped", "maxLoss");
            }
        })
        .await;
    }
}

/// The one shared stop that is live.
fn shared_stop(grid: &Grid) -> u64 {
    let stops = grid.sim.open(Kind::Stop);
    let mut shared = stops.iter().filter(|(_, row)| row.parent.is_none());
    shared.next().unwrap().0
}

fn newest(grid: &Grid) -> u64 {
    *grid.sim.rows.borrow().keys().last().unwrap()
}

/// A failed look-up says nothing, so with a list that lags it doesn't prove that a stop is gone:
/// not the one that takes over, nor one without an answer (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_failed_look_up_never_proves_a_stop_gone() {
    run(async {
        let grid = before_a_take_over().await;
        grid.sim.unlisted_from.set(Some(1 + newest(&grid)));
        grid.sim.lookups_break.set(true);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(100_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4, "never a fifth");
        assert_eq!(grid.sim.live_stops(), [(0.4, false), (0.7, false)]);
        status(&grid, "paused", "stopUnconfirmed");

        let grid = with_a_part_fill(true, vec![Fault::Lose { landed: true }]).await;
        grid.sim.unlisted_from.set(Some(newest(&grid)));
        grid.sim.lookups_break.set(true);
        wait(100_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 1);
        assert!(grid.sim.told("0.4 of your position may have no stop"));
        grid.sim.lookups_break.set(false);
        wait(10_000).await;
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(grid.sim.sent(Kind::Stop), 1);
    })
    .await;
}

/// The trader adds while a fourth stop takes over. Four together could close part of what is
/// theirs, so the new one goes unless a list has shown it. What was shown stays (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn the_trader_adding_during_a_take_over_leaves_only_stops_that_were_shown() {
    for (after, slow) in [0, 5, 15, 30, 100, 1_000]
        .into_iter()
        .flat_map(|after| [(after, false), (after, true)])
    {
        run(async {
            let grid = before_a_take_over().await;
            grid.sim.lists_fail.set(slow);
            take_over(&grid).await;
            wait(after).await;
            grid.sim.trader_adds(5.0);
            for at in 0..400 {
                wait(5).await;
                let stops: f64 = grid.sim.live_stops().iter().map(|stop| stop.0).sum();
                assert!(stops > 0.39, "{after} {slow}: {stops}");
                assert!(at < 20 || stops < 0.71, "{after} {slow} {at}: {stops}");
            }
            if slow {
                assert_eq!(grid.sim.live_stops(), [(0.4, false)], "{after}");
            }
            grid.sim.lists_fail.set(false);
            // Two are refused after 130 seconds, which makes room for the right one.
            wait(200_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.7, false)], "{after} {slow}");
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
        })
        .await;
    }
}

/// Everything is answered and covered, so a refused stop holds up nothing (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_refused_stop_does_not_delay_the_one_for_the_next_part() {
    run(async {
        // The second is refused only after the first has its answer.
        let grid = with_a_part_fill(false, vec![Fault::Hang, rejected()]).await;
        grid.sim.stops_take.borrow_mut().extend([0, 4_000]);
        wait(3_100).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
        while grid.sim.stops_take.borrow().len() > 1 {
            wait(1).await;
        }
        wait(4_200).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(1_100).await;
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// The first turns out to stand between the two refusals, so they are not two in a row.
#[tokio::test(start_paused = true)]
async fn refusals_are_not_in_a_row_when_a_stop_stands_between_them() {
    run(async {
        let faults = vec![Fault::Hang, rejected(), Fault::Hang, rejected()];
        let grid = with_a_part_fill(false, faults).await;
        grid.sim.stop_lookups_take.set(500);
        wait(6_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(3_300).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 4);
        assert_eq!(grid.state()["unprotectedSize"], 0.3);
        status(&grid, "running", "");
        wait(10_000).await;
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(warnings(&grid), 0);
    })
    .await;
}

/// The first is answered in the very step that sends the second (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_stop_answered_as_the_next_one_goes_leaves_one() {
    for late in [2_988, 2_989, 2_990, 2_991, 2_992] {
        run(async {
            let grid = resting().await;
            grid.sim.stops_take.borrow_mut().push_back(late);
            grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
            wait(3_100).await;
            assert_eq!(grid.state()["unprotectedSize"], 0.0);
            wait(30_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.4, false)], "{late}");
            status(&grid, "running", "");
            assert_eq!(warnings(&grid), 0);
        })
        .await;
    }
}

/// The first has no answer, so a refusal of the others closes nothing, but the part is without a
/// stop for too long to stay silent.
#[tokio::test(start_paused = true)]
async fn stops_refused_again_and_again_are_not_silent() {
    run(async {
        let mut faults = vec![Fault::Vanish];
        faults.extend(vec![rejected(); 12]);
        let grid = with_a_part_fill(false, faults).await;
        wait(3_500).await;
        assert!(!grid.sim.told("may have no stop"));
        wait(4_000).await;
        status(&grid, "paused", "stopUnconfirmed");
        assert!(grid.sim.told("0.4 of your position may have no stop"));
        wait(12_000).await;
        assert_eq!(
            warnings(&grid),
            2,
            "first that it is late, then this, each once"
        );
        wait(60_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
    })
    .await;
}

fn not_sent() -> Fault {
    let kind = Some(ErrorKind::Network);
    Fault::Refuse(Outcome::NotSent, kind, None)
}

/// The first may still cover, so nothing is closed and nothing pauses (lead, 2026-12-30).
#[tokio::test(start_paused = true)]
async fn a_second_stop_refused_while_the_first_has_no_answer_is_dropped() {
    run(async {
        for refused in [rejected(), not_sent()] {
            let faults = vec![Fault::Vanish, refused.clone()];
            let grid = with_a_part_fill(false, faults).await;
            wait(3_500).await;
            assert_eq!(stops_left(&grid), [0.0, 3_000.0], "{refused:?}");
            status(&grid, "running", "");
            wait(4_000).await;
            assert_eq!(stops_left(&grid).len(), 3, "{refused:?}");
            assert_eq!(grid.sim.live_stops(), [(0.4, false)], "{refused:?}");
            wait(200_000).await;
            // That it is late and then confirmed, and that the exchange never named the first.
            assert!(grid.sim.told("The stop for 0.4 BTC is confirmed"));
            status(&grid, "paused", "stopUnconfirmed");
            assert_eq!(grid.sim.sent(Kind::Market), 0, "{refused:?}");
            assert_eq!(warnings(&grid), 3, "{refused:?}");
        }
    })
    .await;
}

/// With no other left to wait for, a refusal means what it says.
#[tokio::test(start_paused = true)]
async fn a_refused_stop_still_closes_the_part_once_no_other_is_left() {
    run(async {
        let faults = vec![
            Fault::Lose { landed: false },
            rejected(),
            rejected(),
            rejected(),
        ];
        let mut faults = faults;
        faults.extend([rejected(), rejected(), rejected(), rejected()]);
        let grid = with_a_part_fill(false, faults).await;
        wait(14_000).await;
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        wait(10_000).await;
        assert_eq!(grid.sim.sent(Kind::Market), 1);
        assert_eq!(grid.sim.position.get(), 0.0);
        status(&grid, "paused", "stopUnconfirmed");
    })
    .await;
}

/// The first stop's own answer comes a second after the second stop left, or in the same moment.
#[tokio::test(start_paused = true)]
async fn the_first_answer_may_come_after_the_second_stop_was_sent() {
    run(async {
        for late in [4_000, 2_990] {
            for refused in [None, Some(rejected()), Some(not_sent())] {
                let grid = resting().await;
                grid.sim.fail(Kind::Stop, refused.clone());
                grid.sim.lookups_fail.set(true);
                grid.sim.stops_take.borrow_mut().push_back(late);
                grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
                wait(3_300).await;
                grid.sim.lookups_fail.set(false);
                assert_eq!(grid.state()["unprotectedSize"], 0.0, "{late} {refused:?}");
                wait(30_000).await;
                if late < 3_000 && matches!(refused, Some(Fault::Refuse(Outcome::Rejected, ..))) {
                    // No other had left yet, so this is the refusal of the only stop.
                    assert_eq!(grid.sim.sent(Kind::Market), 1);
                    assert_eq!(grid.sim.position.get(), 0.0);
                    continue;
                }
                assert_eq!(grid.sim.live_stops(), [(0.4, false)], "{late} {refused:?}");
                assert_eq!(grid.sim.sent(Kind::Market), 0, "{late} {refused:?}");
                assert!(grid.sim.sent(Kind::Stop) <= 2);
                assert_eq!(warnings(&grid), 0, "{late} {refused:?}");
                status(&grid, "running", "");
            }
        }
    })
    .await;
}

/// A level with a stop of its own, then the trader adds, and at once another level fills: the
/// stops together are never for more than the grid holds (lead, 2026-12-30).
#[tokio::test(start_paused = true)]
async fn a_stop_sent_right_after_the_trader_adds_is_only_for_the_grids_part() {
    run(async {
        let grid = resting().await;
        grid.sim.execute(grid.sim.level_at(1_000.0), 1.0);
        wait(3_000).await;
        assert_eq!(grid.sim.live_stops(), [(1.0, false)]);
        grid.sim.trader_adds(5.0);
        grid.sim.execute(grid.sim.level_at(975.0), 0.4);
        wait(1_000).await;
        assert_eq!(stop_sizes(&grid), [0.4]);
        assert_eq!(stopped_size(&grid), 1.4);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        wait(30_000).await;
        assert!((stopped_size(&grid) - grid.state()["inventory"].as_f64().unwrap()).abs() < 1e-9);
    })
    .await;
}

/// The position could be shared, so time alone does not allow a second stop.
#[tokio::test(start_paused = true)]
async fn after_a_restart_a_second_stop_waits_for_the_positions() {
    run(async {
        let grid = resting().await;
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
        grid.sim.positions_fail.set(true);
        grid.sim.fail(Kind::Stop, [Fault::Lose { landed: false }]);
        grid.op("grid:state", kept).unwrap();
        wait(12_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 1);
        assert_eq!(grid.state()["unprotectedSize"], 0.4);
        grid.sim.positions_fail.set(false);
        wait(2_500).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
    })
    .await;
}

/// Auto SL protects the position with a stop of its own, which the grid leaves alone. When it
/// fires, the grid holds nothing any more, so it closes nothing and buys nothing.
#[tokio::test(start_paused = true)]
async fn an_auto_stop_on_the_grids_coin_is_left_alone_and_its_fill_pauses_the_grid() {
    run(async {
        let grid = with_a_part_fill(false, vec![]).await;
        let auto = grid
            .sim
            .others_stop("0x74736173000000000000000000000001", 940.0, 0.4);
        wait(20_000).await;
        assert!(grid.sim.rows.borrow()[&auto].open);
        status(&grid, "running", "");
        let sent = grid.sim.sent.borrow().len();
        grid.sim.execute(auto, 0.4);
        wait(30_000).await;
        assert_eq!(grid.sim.position.get(), 0.0);
        status(&grid, "paused", "positionMismatch");
        assert_eq!(grid.sim.sent.borrow().len(), sent, "nothing new");
    })
    .await;
}

/// The trader's "cancel all" takes the grid's stop too. What the grid holds gets a new one, and
/// no level comes back while that is missing.
#[tokio::test(start_paused = true)]
async fn after_the_trader_cancels_everything_the_fills_get_a_stop_again() {
    run(async {
        let grid = with_a_part_fill(false, vec![]).await;
        wait(1_000).await;
        // The stream has shown what was placed.
        grid.sim.publish(Change {
            orders: true,
            ..Change::default()
        });
        wait(5_000).await;
        grid.sim.someone_cancels_all();
        assert_eq!(grid.sim.live_stops(), []);
        wait(20_000).await;
        assert_eq!(stopped_size(&grid), 0.4);
        assert_eq!(grid.sim.sent(Kind::Stop), 2);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
    })
    .await;
}

// ---- stops that expire ----

/// Rests with an exchange whose clock is `ahead` of ours, then fills a part whose stops meet
/// `faults`.
async fn with_expiring_stops(ahead: f64, faults: Vec<Fault>) -> Grid {
    let grid = resting().await;
    grid.sim.clock_ahead.set(Some(ahead));
    grid.sim.tells_time();
    grid.sim.fail(Kind::Stop, faults);
    grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
    grid
}

/// The expiry is on the exchange's clock, whatever ours says. Only the grid's shared stops have one.
#[tokio::test(start_paused = true)]
async fn only_a_shared_stop_expires_and_by_the_exchanges_clock() {
    for ahead in [-20_000.0, 0.0, 20_000.0] {
        run(async {
            let grid = with_expiring_stops(ahead, vec![]).await;
            let from = now_ms();
            wait(1_000).await;
            let life = grid.sim.expiry(0).unwrap() - ahead - from;
            assert!((10_000.0..=10_050.0).contains(&life), "{life}");
            for order in grid.sim.sent.borrow().iter() {
                let id = order.client_order_id.as_deref().unwrap();
                let expires = safe_cex_engine::client_order_id::expiry(id).is_some();
                assert_eq!(expires, order.kind == OrderType::StopLoss, "{order:?}");
            }
        })
        .await;
    }
}

/// Two that came too late mean that the clocks are apart or the connection is slow. So the third has no
/// expiry, and the position isn't closed. Refused for another reason, it counts like any other.
#[tokio::test(start_paused = true)]
async fn after_two_expired_stops_the_next_has_no_expiry() {
    let expired = || Fault::Refuse(Outcome::Rejected, Some(ErrorKind::Timeout), None);
    let expiries = |grid: &Grid| {
        let sent = grid.sim.sent(Kind::Stop);
        let expiries = (0..sent).map(|nth| grid.sim.expiry(nth).is_some());
        expiries.collect::<Vec<_>>()
    };
    run(async {
        let grid = with_expiring_stops(0.0, vec![expired(), expired()]).await;
        wait(2_000).await;
        assert_eq!(expiries(&grid), [true, true, false]);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        // Once one was accepted, the next has an expiry again.
        grid.sim.tells_time();
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.2);
        wait(2_000).await;
        assert_eq!(expiries(&grid), [true, true, false, true]);
    })
    .await;
    run(async {
        let faults = vec![expired(), expired(), busy(), busy()];
        let grid = with_expiring_stops(0.0, faults).await;
        wait(3_000).await;
        assert_eq!(expiries(&grid), [true, true, false, false]);
        assert_eq!(grid.sim.sent(Kind::Market), 1);
        status(&grid, "paused", "stopUnconfirmed");
    })
    .await;
    // Not in a row.
    run(async {
        let grid = with_expiring_stops(0.0, vec![expired(), busy(), expired()]).await;
        wait(3_000).await;
        assert_eq!(expiries(&grid), [true; 4]);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
    })
    .await;
}

/// It waited behind other writes until its own expiry was near, so the exchange never refused it. The
/// next has no expiry and waits as long as any order. Only from then on does a try count towards a
/// close at market.
#[tokio::test(start_paused = true)]
async fn a_stop_that_its_expiry_kept_from_leaving_does_not_count_as_refused() {
    let waited = || Fault::Refuse(Outcome::NotSent, Some(ErrorKind::Timeout), None);
    let expiries = |grid: &Grid| {
        let sent = grid.sim.sent(Kind::Stop);
        let expiries = (0..sent).map(|nth| grid.sim.expiry(nth).is_some());
        expiries.collect::<Vec<_>>()
    };
    run(async {
        let faults = vec![waited(), waited(), waited(), waited()];
        let grid = with_expiring_stops(0.0, faults).await;
        wait(3_000).await;
        assert_eq!(expiries(&grid), [true, false, false, false, false]);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        status(&grid, "running", "");
    })
    .await;
    run(async {
        let faults = vec![waited(), waited(), waited(), waited(), waited()];
        let grid = with_expiring_stops(0.0, faults).await;
        wait(3_000).await;
        assert_eq!(grid.sim.sent(Kind::Stop), 5);
        assert_eq!(grid.sim.sent(Kind::Market), 1);
        status(&grid, "paused", "stopUnconfirmed");
    })
    .await;
}

/// Without the exchange's own time there is no expiry, nor with one that is too old, nor while the
/// account is out of requests: a write that arrives late costs five of those.
#[tokio::test(start_paused = true)]
async fn a_stop_has_no_expiry_without_a_recent_time_or_requests() {
    let expiry = |setup: fn(&Grid), waits: u64| async move {
        let grid = resting().await;
        setup(&grid);
        wait(waits).await;
        // Nothing the grid reads on the way gives a newer time.
        grid.sim.clock_ahead.set(None);
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.4);
        wait(1_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        grid.sim.expiry(0)
    };
    let told = |grid: &Grid| {
        grid.sim.clock_ahead.set(Some(0.0));
        grid.sim.tells_time();
    };
    let refused = |grid: &Grid| {
        grid.sim.clock_ahead.set(Some(0.0));
        grid.sim.tells_time();
        grid.sim.out_of_requests();
    };
    run(async {
        assert_eq!(expiry(|_| {}, 10).await, None, "never told");
        assert!(expiry(told, 10).await.is_some());
        assert_eq!(expiry(told, 31_000).await, None, "too old");
        assert_eq!(expiry(refused, 10).await, None, "out of requests");
    })
    .await;
}

/// The state of the `nth` stop that was sent, as saved.
fn stop_state(grid: &Grid, nth: usize) -> String {
    fn find(value: &serde_json::Value, id: &str) -> Option<String> {
        if value["client_id"] == id
            && let Some(state) = value["state"].as_str()
        {
            return Some(state.into());
        }
        match value {
            serde_json::Value::Array(items) => items.iter().find_map(|item| find(item, id)),
            serde_json::Value::Object(items) => items.values().find_map(|item| find(item, id)),
            _ => None,
        }
    }
    let sent = grid.sim.sent.borrow();
    let mut stops = sent
        .iter()
        .filter(|order| order.kind == OrderType::StopLoss);
    let id = stops.nth(nth).unwrap().client_order_id.clone().unwrap();
    drop(sent);
    // An ended one may be left out.
    find(&saved(grid), &id).unwrap_or("Ended".into())
}

/// The exchange never had it, whether its command fails or never ends. Once that can't change any
/// more, "never placed" to its cancel proves it, before the grid had to pause (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_lost_stop_is_dead_once_it_has_expired() {
    for fault in [Fault::Lose { landed: false }, Fault::Vanish] {
        run(async {
            let grid = with_expiring_stops(0.0, vec![fault.clone()]).await;
            wait(14_000).await;
            assert_eq!(grid.sim.live_stops(), [(0.4, false)], "the second");
            assert_ne!(stop_state(&grid, 0), "Ended", "it is within the margin");
            assert_eq!(*grid.sim.cancelled_by_client_id.borrow(), [""; 0]);
            wait(30_000).await;
            assert_eq!(stop_state(&grid, 0), "Ended");
            wait(200_000).await;
            status(&grid, "running", "");
            assert_eq!(cancels(&grid), 0);
            assert_eq!(grid.sim.cancelled_by_client_id.borrow().len(), 1);
            assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
            assert_eq!(grid.sim.sent(Kind::Market), 0);
        })
        .await;
    }
}

/// All three places are taken by lost stops. They get free, so the part gets its stop after all.
#[tokio::test(start_paused = true)]
async fn dead_stops_make_room_for_another() {
    run(async {
        let grid = with_expiring_stops(0.0, vec![Fault::Vanish; 3]).await;
        wait(12_000).await;
        assert_eq!(grid.sim.live_stops(), []);
        assert_eq!(grid.sim.sent(Kind::Stop), 3);
        wait(60_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// The time must come from the exchange itself. That ours has passed the expiry proves nothing. Once
/// it does, the trader can resume. The grid doesn't do so by itself (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_lost_stop_is_not_dead_while_the_exchange_gives_no_later_time() {
    run(async {
        let grid = with_expiring_stops(0.0, vec![Fault::Lose { landed: false }]).await;
        wait(100).await;
        grid.sim.clock_ahead.set(None);
        wait(300_000).await;
        status(&grid, "paused", "stopUnconfirmed");
        assert!(!grid.sim.told("You can resume the grid"));
        let resumed = grid.op("grid:resume", json!({"id": "g"}));
        assert!(resumed.unwrap_err().contains("isn’t confirmed yet"));
        assert_eq!(*grid.sim.cancelled_by_client_id.borrow(), [""; 0]);
        grid.sim.clock_ahead.set(Some(0.0));
        wait(30_000).await;
        status(&grid, "paused", "stopUnconfirmed");
        assert!(grid.sim.told("You can resume the grid"));
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        status(&grid, "running", "");
    })
    .await;
}

/// It has to be missing from a list and a look-up that were both asked for after its expiry.
#[tokio::test(start_paused = true)]
async fn an_expired_stop_is_dead_only_after_a_fresh_list_and_look_up() {
    for (lists, lookups) in [(true, false), (false, true)] {
        run(async {
            let grid = with_expiring_stops(0.0, vec![Fault::Lose { landed: false }]).await;
            wait(9_000).await;
            grid.sim.lists_fail.set(lists);
            grid.sim.lookups_break.set(lookups);
            wait(100_000).await;
            // The look-up from before doesn't count, so with a list alone the exchange is asked by
            // a cancel. Without a list nothing is.
            assert_eq!(stop_state(&grid, 0) == "Ended", lookups);
            let asked = grid.sim.cancelled_by_client_id.borrow().len();
            assert_eq!(asked, usize::from(lookups));
            grid.sim.lists_fail.set(false);
            grid.sim.lookups_break.set(false);
            wait(30_000).await;
            assert_eq!(stop_state(&grid, 0), "Ended", "{lists}");
        })
        .await;
    }
}

/// It arrives just before it expires and rests. From then on its expiry says nothing.
#[tokio::test(start_paused = true)]
async fn a_stop_that_arrives_in_time_outlives_its_expiry() {
    run(async {
        let grid = with_expiring_stops(0.0, vec![Fault::Vanish; 3]).await;
        wait(9_900).await;
        let first = grid.sim.arrives(0);
        wait(10_000).await;
        assert!(grid.sim.live_stops().contains(&(0.4, false)));
        // Neither a list nor a look-up has it for a while.
        grid.sim.hidden.set(Some(first));
        grid.sim.unfound.set(Some(first));
        wait(60_000).await;
        let row = grid.sim.rows.borrow()[&first].clone();
        let cancelled = grid.sim.cancelled.borrow().contains(&first);
        assert!(row.open || cancelled, "it is never just forgotten");
        assert_eq!(grid.sim.sent(Kind::Market), 0);
        assert_eq!(grid.state()["unprotectedSize"], 0.0);
    })
    .await;
}

/// The saved copy has the expiry, so another server can prove it too.
#[tokio::test(start_paused = true)]
async fn a_restored_lost_stop_is_still_dead_once_it_has_expired() {
    run(async {
        let grid = with_expiring_stops(0.0, vec![Fault::Lose { landed: false }]).await;
        wait(13_000).await;
        let kept = saved(&grid);
        assert!(kept.to_string().contains("expires_at"));
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(60_000).await;
        assert_eq!(stop_state(&grid, 0), "Ended");
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    })
    .await;
}

/// It had no expiry, so nothing can prove its end after a restart either. The grid may stay paused,
/// but the trader knows and can stop it (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_restored_lost_stop_without_an_expiry_is_told_and_the_grid_can_be_stopped() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Lose { landed: false }]).await;
        wait(20_000).await;
        let kept = saved(&grid);
        let grid = grid.moved();
        grid.op("grid:state", kept).unwrap();
        wait(60_000).await;
        assert_eq!(grid.state()["status"], "paused");
        assert!(grid.sim.told("We couldn’t confirm one of the grid’s stops"));
        let resumed = grid.op("grid:resume", json!({"id": "g"}));
        assert!(resumed.unwrap_err().contains("isn’t confirmed yet"));
        assert_eq!(*grid.sim.cancelled_by_client_id.borrow(), [""; 0]);
        grid.op("grid:stop", json!({"id": "g"})).unwrap();
        wait(200_000).await;
        status(&grid, "stopped", "user");
    })
    .await;
}

/// The trader edited it, so two orders have its client ID and a list can't tell them apart. Neither
/// the expiry nor a cancel by that ID may decide then.
#[tokio::test(start_paused = true)]
async fn an_edited_stop_is_neither_dead_nor_cancelled_by_its_client_id() {
    run(async {
        let grid = with_expiring_stops(0.0, vec![Fault::Vanish]).await;
        wait(5_000).await;
        let id = {
            let sent = grid.sim.sent.borrow();
            let stop = sent.iter().find(|order| order.kind == OrderType::StopLoss);
            stop.unwrap().client_order_id.clone().unwrap()
        };
        let edited = [700.0, 710.0].map(|price| grid.sim.others_stop(&id, price, 0.4));
        wait(200_000).await;
        assert!(!grid.sim.told("You can resume the grid"));
        assert_eq!(*grid.sim.cancelled_by_client_id.borrow(), [""; 0]);
        let cancelled = grid.sim.cancelled.borrow().clone();
        assert!(edited.iter().all(|id| !cancelled.contains(id)));
    })
    .await;
}

/// It was accepted in time and rests, but its answer is lost and neither a list nor a look-up has it.
/// Its expiry doesn't make it dead: the cancel by its client ID takes it away (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn a_missing_stop_without_an_id_goes_by_its_client_id() {
    run(async {
        let (grid, first) = {
            let grid = with_expiring_stops(0.0, vec![Fault::Lose { landed: true }]).await;
            let first = 1 + newest(&grid);
            grid.sim.stops_stay.set(true);
            grid.sim.hidden.set(Some(first));
            grid.sim.unfound.set(Some(first));
            wait(40_000).await;
            (grid, first)
        };
        let id = grid.sim.rows.borrow()[&first].client_id.clone();
        assert_eq!(*grid.sim.cancelled_by_client_id.borrow(), [id]);
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
        status(&grid, "running", "");
    })
    .await;
}

/// A cancel that is refused before it leaves is answered at once. It goes again every 8 s, not in a
/// loop.
#[tokio::test(start_paused = true)]
async fn a_stops_cancel_that_never_leaves_is_repeated_with_a_pause() {
    run(async {
        let grid = with_expiring_stops(0.0, vec![Fault::Lose { landed: true }]).await;
        let first = 1 + newest(&grid);
        grid.sim.stops_stay.set(true);
        grid.sim.hidden.set(Some(first));
        grid.sim.unfound.set(Some(first));
        let refused = vec![CancelFault::Refuse; 1_000];
        grid.sim.fail_cancel(Kind::Stop, refused);
        wait(100_000).await;
        let tries = grid.sim.cancelled_by_client_id.borrow().len();
        assert!((5..=12).contains(&tries), "{tries}");
        status(&grid, "paused", "stopUnconfirmed");
        assert!(grid.op("grid:resume", json!({"id": "g"})).is_err());
    })
    .await;
}

/// The cancel after its expiry gets no answer at first. The grid waits and says so, and the next
/// cancel settles it.
#[tokio::test(start_paused = true)]
async fn an_expired_stops_cancel_without_an_answer_pauses_the_grid() {
    run(async {
        let grid = with_expiring_stops(0.0, vec![Fault::Lose { landed: true }]).await;
        let first = 1 + newest(&grid);
        grid.sim.stops_stay.set(true);
        grid.sim.hidden.set(Some(first));
        grid.sim.unfound.set(Some(first));
        grid.sim.fail_cancel(Kind::Stop, [CancelFault::Refuse]);
        wait(60_000).await;
        assert_eq!(grid.sim.cancelled_by_client_id.borrow().len(), 2);
        status(&grid, "paused", "stopUnconfirmed");
        assert!(grid.sim.told("We couldn’t confirm one of the grid’s stops"));
        assert!(grid.sim.told("You can resume the grid"));
        grid.op("grid:resume", json!({"id": "g"})).unwrap();
        status(&grid, "running", "");
    })
    .await;
}

/// One for the whole position is answered without an order ID. It was there, so its expiry doesn't
/// prove its end when nothing shows it any more.
#[tokio::test(start_paused = true)]
async fn an_accepted_stop_without_an_id_is_not_dead_when_it_expires() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.sim.clock_ahead.set(Some(0.0));
        grid.host.min_notional.set(500.0);
        grid.sim.fail(Kind::Level, [Fault::RefuseStop]);
        grid.start();
        grid.sim.tells_time();
        wait(5).await;
        grid.sim.whole_stops_hidden.set(true);
        grid.sim.unlisted_from.set(Some(0));
        grid.sim.execute(grid.sim.level_at(1_000.0), 0.3);
        wait(60_000).await;
        assert!(grid.sim.expiry(0).is_some());
        assert!(grid.sim.live_stops().contains(&(0.3, true)));
        assert_ne!(stop_state(&grid, 0), "Ended");
    })
    .await;
}

/// As long as its command could still leave, "it has ended" would prove nothing: it could arrive
/// right after.
#[tokio::test(start_paused = true)]
async fn no_cancel_by_client_id_while_the_stop_could_still_arrive() {
    run(async {
        let grid = with_a_part_fill(false, vec![Fault::Vanish]).await;
        wait(400_000).await;
        assert_eq!(*grid.sim.cancelled_by_client_id.borrow(), [""; 0]);
        assert!(grid.op("grid:resume", json!({"id": "g"})).is_err());
        grid.sim.arrives(0);
        wait(10_000).await;
        assert_eq!(grid.sim.live_stops(), [(0.4, false)]);
    })
    .await;
}

// ---- the router's list of ended grids (contract, section 9; lead, 2027-01-01) ----

/// The same account on another server, which has to ask the router for the list first.
fn moved_with_list(grid: Grid) -> Grid {
    let grid = grid.moved();
    grid.factory.use_ended_list();
    grid
}

/// The router stores what it is sent. Returns that.
fn store_reports(grid: &Grid) -> Vec<EndedGrid> {
    let reports = grid.factory.ended_reports();
    grid.factory.ended_stored(&reports);
    reports
}

fn completed(grid: &Grid) -> usize {
    let emits = grid.sim.emits.borrow();
    emits.iter().filter(|(op, _)| op == "grid:complete").count()
}

fn frames(grid: &Grid) -> Vec<(String, String)> {
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
    let rows = grid.factory.active_grids();
    rows.iter()
        .map(|row| (text(&row["id"]), text(&row["status"])))
        .collect()
}

/// Until the router has answered, a copy could be of a grid that ended. So it waits, and no grid starts.
#[tokio::test(start_paused = true)]
async fn nothing_is_taken_up_before_the_list_is_here() {
    run(async {
        let grid = with_a_part_fill(false, vec![]).await;
        wait(3_000).await;
        let kept = saved(&grid);
        let grid = moved_with_list(grid);
        let writes = grid.sim.writes.borrow().len();
        grid.op("grid:state", kept).unwrap();
        wait(30_000).await;
        assert!(grid.factory.jobs().is_empty());
        let mut start = grid.start_json(params());
        start["id"] = json!("next");
        let refused = grid.op("grid:start", start).unwrap_err();
        assert!(refused.contains("still checking which"), "{refused}");
        for _ in 0..2 {
            grid.factory.ended_list_late();
        }
        let said = |text: &str| {
            let emits = grid.sim.emits.borrow();
            emits
                .iter()
                .filter(|(_, data)| data.to_string().contains(text))
                .count()
        };
        assert_eq!(said("so your grids stay paused"), 1);
        assert_eq!(grid.sim.writes.borrow().len(), writes);
        grid.factory.ended_list(vec![], 0.0);
        wait(5_000).await;
        status(&grid, "paused", "serverRestart");
    })
    .await;
}

/// Its end counts only once the router has it: until then the grid is listed as stopped, and no
/// device forgets its copy. That holds up neither a new grid nor a server that restarts.
#[tokio::test(start_paused = true)]
async fn an_ended_grid_is_listed_until_the_router_has_it() {
    run(async {
        let grid = Grid::at(1_010.0);
        grid.factory.use_ended_list();
        grid.factory.ended_list(vec![], 0.0);
        grid.start();
        wait(1_000).await;
        grid.op("grid:stop", json!({"id": "g"})).unwrap();
        wait(10_000).await;
        let stopped = ("g".to_owned(), "stopped".to_owned());
        assert_eq!(frames(&grid), std::slice::from_ref(&stopped));
        assert_eq!(completed(&grid), 0);
        assert!(grid.factory.jobs().is_empty());
        let mut next = grid.start_json(params());
        next["id"] = json!("next");
        grid.op("grid:start", next).unwrap();
        wait(1_000).await;
        assert_eq!(frames(&grid), [("next".into(), "running".into()), stopped]);
        let reports = store_reports(&grid);
        assert_eq!(reports.len(), 1);
        assert_eq!((reports[0].id.as_str(), reports[0].stops.len()), ("g", 0));
        assert!(reports[0].ended_at as f64 <= now_ms());
        assert_eq!(completed(&grid), 1);
        assert_eq!(frames(&grid), [("next".into(), "running".into())]);
        assert!(grid.factory.ended_reports().is_empty());
        let mut again = grid.start_json(params());
        again["id"] = json!("not valid");
        assert!(grid.op("grid:start", again).unwrap_err().contains("ID"));
    })
    .await;
    run(async {
        let grid = Grid::at(1_010.0);
        grid.factory.use_ended_list();
        grid.factory.ended_list(vec![], 0.0);
        grid.start();
        wait(1_000).await;
        grid.op("grid:stop", json!({"id": "g"})).unwrap();
        wait(10_000).await;
        let from = now_ms();
        assert!(grid.factory.shutdown(StopReason::ServerRestart).await);
        assert!(now_ms() - from < 1_000.0);
    })
    .await;
}

/// An ended grid's missing stop outlives the server. The next one cancels it if nothing needs it and
/// leaves it otherwise, and tells the router which.
#[tokio::test(start_paused = true)]
async fn another_server_looks_after_an_ended_grids_missing_stop() {
    for (flat, whole) in [(true, false), (false, false), (true, true), (false, true)] {
        run(async {
            let (grid, first) = with_a_nameless_stop().await;
            grid.factory.use_ended_list();
            grid.op("grid:stop", json!({"id": "g", "close": false}))
                .unwrap();
            wait(20_000).await;
            for (id, row) in grid.sim.open(Kind::Stop) {
                if id != first && !row.waiting {
                    grid.sim.remove(id);
                }
            }
            let mut ended = store_reports(&grid);
            assert_eq!(ended[0].stops.len(), 1);
            if whole {
                let mut rows = grid.sim.rows.borrow_mut();
                let row = rows.get_mut(&first).unwrap();
                (row.whole, row.amount) = (true, 0.0);
                let EndedStop::Open { size, .. } = &mut ended[0].stops[0] else {
                    panic!("it is open");
                };
                *size = None;
            }
            if flat {
                grid.sim.trader_adds(-0.4);
            }
            // As the router gives it back.
            let text = serde_json::to_string(&ended).unwrap();
            let grid = moved_with_list(grid);
            grid.factory
                .ended_list(serde_json::from_str(&text).unwrap(), 0.0);
            wait(20_000).await;
            assert!(grid.sim.rows.borrow()[&first].open);
            assert!(grid.factory.jobs().is_empty());
            let places =
                [Kind::Level, Kind::Close, Kind::Stop, Kind::Market].map(|of| grid.sim.sent(of));
            show_stops(&grid);
            orders_change(&grid);
            wait(20_000).await;
            assert_eq!(grid.sim.rows.borrow()[&first].open, !flat, "{flat} {whole}");
            assert_eq!(grid.sim.told("It is yours now"), !flat);
            let reports = store_reports(&grid);
            let done = if flat { "gone" } else { "left" };
            assert_eq!(json!(reports)[0]["stops"][0]["done"], done);
            let after =
                [Kind::Level, Kind::Close, Kind::Stop, Kind::Market].map(|of| grid.sim.sent(of));
            assert_eq!(after, places, "it never places anything");
        })
        .await;
    }
}

/// A copy of a grid that ended is refused, and so is one from before the router began to forget.
#[tokio::test(start_paused = true)]
async fn a_copy_of_an_ended_or_forgotten_grid_is_refused() {
    let list = |id: &str| EndedGrid {
        id: id.into(),
        ended_at: 1,
        stops: vec![],
    };
    for (ended, after, taken) in [
        (vec![], 0.0, true),
        (vec![list("other")], -1.0, true),
        (vec![list("g")], 0.0, false),
        (vec![], 1_000_000.0, false),
    ] {
        run(async {
            let grid = resting().await;
            let kept = saved(&grid);
            let at = kept[0]["saved"]["savedAt"].as_f64().unwrap();
            assert!(at > 0.0 && at <= now_ms());
            let until = if after == 0.0 { 0.0 } else { at + after };
            let grid = moved_with_list(grid);
            grid.op("grid:state", kept).unwrap();
            grid.factory.ended_list(ended, until);
            wait(5_000).await;
            assert_eq!(grid.factory.jobs().len(), usize::from(taken), "{after}");
        })
        .await;
    }
}

/// The trader stopped the grid, but the server went before the router knew. The device says so.
#[tokio::test(start_paused = true)]
async fn a_grid_that_a_device_says_was_stopped_is_reported() {
    run(async {
        let (grid, first) = with_a_nameless_stop().await;
        grid.factory.use_ended_list();
        grid.op("grid:stop", json!({"id": "g", "close": true}))
            .unwrap();
        wait(20_000).await;
        let kept = json!(grid.factory.active_grids());
        assert_eq!(kept[0]["status"], "stopped");
        let grid = moved_with_list(grid);
        grid.factory
            .handle("grid:state", &kept.to_string(), &grid.cx)
            .unwrap();
        grid.factory.ended_list(vec![], 0.0);
        let before = completed(&grid);
        let reports = grid.factory.ended_reports();
        assert_eq!((reports.len(), reports[0].stops.len()), (1, 1));
        grid.factory.ended_stored(&reports);
        assert_eq!(completed(&grid), before + 1);
        show_stops(&grid);
        orders_change(&grid);
        wait(20_000).await;
        assert!(!grid.sim.rows.borrow()[&first].open);
        assert_eq!(json!(store_reports(&grid))[0]["stops"][0]["done"], "gone");
        // The router has it by now, so the device may forget it at once.
        grid.factory
            .handle("grid:state", &kept.to_string(), &grid.cx)
            .unwrap();
        assert_eq!(completed(&grid), before + 2);
        assert!(grid.factory.ended_reports().is_empty());
    })
    .await;
}

/// What the router hasn't taken waits when the user gets another owner, as they may come back, but
/// never more than the router itself would keep, and a grid with an open stop goes last.
#[tokio::test(start_paused = true)]
async fn undelivered_ends_wait_for_the_account_to_come_back_within_a_limit() {
    run(async {
        let (grid, _) = with_a_nameless_stop().await;
        grid.factory.use_ended_list();
        grid.op("grid:stop", json!({"id": "g", "close": true}))
            .unwrap();
        wait(20_000).await;
        let kept = json!(grid.factory.active_grids());
        let symbol = kept[0]["symbol"].clone();
        let grid = moved_with_list(grid);
        grid.factory.ended_list(vec![], 0.0);
        let stopped = |rows: serde_json::Value| {
            grid.factory
                .handle("grid:state", &rows.to_string(), &grid.cx)
                .unwrap()
        };
        stopped(kept);
        let ids = || -> Vec<String> {
            let reports = grid.factory.ended_reports();
            reports.into_iter().map(|grid| grid.id).collect()
        };
        for n in 0..ENDED_WAITING_MAX + 5 {
            stopped(json!([{"id": format!("x{n}"), "symbol": symbol, "status": "stopped", "saved": null}]));
        }
        let waiting = ids();
        assert_eq!(waiting.len(), ENDED_WAITING_MAX);
        assert_eq!(waiting[..2], ["g", "x6"], "the oldest without a stop went");
        assert_eq!(waiting.last().unwrap(), "x1004");
        // The next owner follows up what the router has. The rest is known only here.
        let taken = grid.factory.ended_reports()[..2].to_vec();
        grid.factory.ended_stored(&taken);
        grid.factory.let_go_of_ended();
        assert_eq!(ids(), waiting[2..]);
    })
    .await;
}

/// The end is never earlier than a copy that was seen, whichever server's clock that has. A time that
/// no server's clock could have is not believed.
#[tokio::test(start_paused = true)]
async fn a_grids_end_is_not_earlier_than_its_copies() {
    for (ahead, recorded) in [(60_000.0, 60_000.0), (1e12, 240_000.0)] {
        run(async {
            let grid = resting().await;
            let mut kept = saved(&grid);
            let at = now_ms() + ahead;
            kept[0]["saved"]["savedAt"] = json!(at);
            let grid = moved_with_list(grid);
            let from = now_ms();
            grid.op("grid:state", kept).unwrap();
            grid.factory.ended_list(vec![], 0.0);
            grid.op("grid:stop", json!({"id": "g"})).unwrap();
            wait(20_000).await;
            let ended_at = grid.factory.ended_reports()[0].ended_at as f64;
            assert!(
                (ended_at - from - recorded).abs() < 2_000.0,
                "{}",
                ended_at - from
            );
        })
        .await;
    }
}

/// The user may have had another server in between, which could have ended a grid. A paused grid waits
/// for the new list, and one that is in it never runs again.
#[tokio::test(start_paused = true)]
async fn a_paused_grid_waits_for_a_list_that_has_to_be_read_again() {
    for ended_elsewhere in [false, true] {
        run(async {
            let grid = resting().await;
            let kept = saved(&grid);
            let grid = moved_with_list(grid);
            grid.op("grid:state", kept).unwrap();
            grid.factory.ended_list(vec![], 0.0);
            wait(10_000).await;
            grid.factory.forget_ended_list();
            let resume = || grid.op("grid:resume", json!({"id": "g"}));
            assert!(resume().unwrap_err().contains("still checking which"));
            let list = ended_elsewhere.then(|| EndedGrid {
                id: "g".into(),
                ended_at: 1,
                stops: vec![],
            });
            grid.factory.ended_list(list.into_iter().collect(), 0.0);
            assert_eq!(resume().is_err(), ended_elsewhere);
        })
        .await;
    }
}

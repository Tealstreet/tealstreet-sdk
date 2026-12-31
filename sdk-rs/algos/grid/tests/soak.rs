//! Random markets, fills and faults against the simulated exchange. Each seed must keep the
//! limits the user agreed to, whatever order things happen in.
#![cfg(not(target_arch = "wasm32"))]

mod support;

use safe_cex_engine::error::{ErrorKind, Outcome};
use serde_json::json;
use support::*;

/// xorshift: a failing seed replays exactly.
struct Random(u64);

impl Random {
    fn next(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }
}

fn fault(random: &mut Random) -> Fault {
    match random.next(6) {
        0 => Fault::Refuse(Outcome::NotSent, Some(ErrorKind::RateLimited), None),
        1 => Fault::Refuse(Outcome::Rejected, Some(ErrorKind::Rejected), None),
        2 => Fault::Lose { landed: true },
        3 => Fault::Lose { landed: false },
        4 => Fault::LoseBare,
        _ => Fault::RefuseStop,
    }
}

fn kind_of(random: &mut Random) -> Kind {
    [Kind::Level, Kind::Close, Kind::Stop, Kind::Market][random.next(4) as usize]
}

/// `shared`: the trader adds to the position partway through.
async fn soak(seed: u64, shared: bool) {
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let grid = Grid::at(1_010.0);
    let mut start = grid.start_json(params());
    start["reanchor"] = json!(seed.is_multiple_of(2));
    grid.op("grid:start", start).unwrap();
    let mut mark = 1_010.0_f64;
    let theirs = if shared { 5.0 } else { 0.0 };
    for turn in 0..60 {
        if shared && turn == 20 {
            grid.sim.trader_adds(theirs);
        }
        match random.next(12) {
            0 => {
                let kind = kind_of(&mut random);
                let mut fault = fault(&mut random);
                if kind != Kind::Level && matches!(fault, Fault::RefuseStop | Fault::LoseBare) {
                    fault = Fault::Lose { landed: true };
                }
                grid.sim.fail(kind, [fault]);
            }
            1 => {
                let fault = [CancelFault::Hang, CancelFault::Lose][random.next(2) as usize];
                grid.sim.fail_cancel(kind_of(&mut random), [fault]);
            }
            2 => {
                let levels = grid.sim.open(Kind::Level);
                if !levels.is_empty() {
                    let at = random.next(levels.len() as u64) as usize;
                    let part = 0.001 * (1 + random.next(900)) as f64;
                    grid.sim.execute(levels[at].0, part);
                }
            }
            3 => {
                grid.sim.silent.set(true);
                grid.sim.trade_to(mark);
                grid.sim.reconnect();
            }
            4 => drop(grid.op("grid:pause", json!({"id": "g"}))),
            5 => drop(grid.op("grid:resume", json!({"id": "g"}))),
            _ => {
                mark = (mark + random.next(81) as f64 - 40.0).clamp(700.0, 1_200.0);
                grid.sim.trade_to(mark);
            }
        }
        wait([5, 50, 900, 4_000][random.next(4) as usize]).await;
        assert!(
            grid.sim.writes.borrow().len() < 600,
            "seed {seed}: sending without end"
        );
        assert!(
            grid.sim.position.get() > -1e-9,
            "seed {seed}: a close went past flat"
        );
        assert!(
            grid.sim.peak.get() <= 5.0 + theirs + 1e-6,
            "seed {seed}: could have held {}",
            grid.sim.peak.get()
        );
        // One closing order per level, for no more than a level can buy.
        let closes = grid.sim.open(Kind::Close);
        for (at, (_, close)) in closes.iter().enumerate() {
            let twice = closes[..at].iter().any(|(_, row)| row.price == close.price);
            assert!(
                !twice && close.amount <= 1.0 + 1e-9,
                "seed {seed}: {closes:?}"
            );
        }
    }

    // With the faults over, the grid must come to rest.
    grid.sim.faults.borrow_mut().clear();
    grid.sim.cancel_faults.borrow_mut().clear();
    wait(120_000).await;
    let before = grid.sim.writes.borrow().len();
    wait(120_000).await;
    let writes = grid.sim.writes.borrow();
    assert_eq!(writes.len(), before, "seed {seed}: still sending");

    let held = if shared {
        grid.state()["inventory"].as_f64().unwrap()
    } else {
        grid.sim.position.get()
    };
    let stops = grid.sim.open(Kind::Stop);
    let covered: f64 = stops
        .iter()
        .filter(|(_, row)| !row.waiting)
        .map(|(_, row)| row.amount - row.filled)
        .sum();
    // The grid may be left with less cover only if it says so.
    let warned = grid.sim.told("no stop") || grid.sim.told("Check your position");
    assert!(
        covered >= held - 1e-6 || warned,
        "seed {seed}: holds {held} with {covered} stopped and said nothing: {}",
        grid.state()
    );
    // Nor may it be left with more, which would close part of what the trader added.
    let warned = grid.sim.told("it can also close part of what you added")
        || grid.sim.told("We couldn’t confirm")
        || grid.sim.told("covers your whole position");
    assert!(
        !shared || covered <= held + 1e-6 || warned,
        "seed {seed}: holds {held} with {covered} stopped and said nothing: {}",
        grid.state()
    );
}

/// `GRID_SOAK_SEED` replays one seed.
async fn soak_all(seeds: std::ops::Range<u64>, shared: bool) {
    let only: Option<u64> = std::env::var("GRID_SOAK_SEED")
        .ok()
        .map(|seed| seed.parse().unwrap());
    for seed in seeds.filter(|seed| only.is_none_or(|only| only == *seed)) {
        run(soak(seed, shared)).await;
    }
}

// Six tests, so they run at the same time.
#[tokio::test(start_paused = true)]
async fn random_markets_and_faults_keep_every_limit_1() {
    soak_all(0..100, false).await;
}

#[tokio::test(start_paused = true)]
async fn random_markets_and_faults_keep_every_limit_2() {
    soak_all(100..200, false).await;
}

#[tokio::test(start_paused = true)]
async fn random_markets_and_faults_keep_every_limit_3() {
    soak_all(200..300, false).await;
}

#[tokio::test(start_paused = true)]
async fn random_markets_and_faults_keep_every_limit_4() {
    soak_all(300..400, false).await;
}

#[tokio::test(start_paused = true)]
async fn a_position_the_trader_shares_keeps_every_limit_1() {
    soak_all(400..500, true).await;
}

#[tokio::test(start_paused = true)]
async fn a_position_the_trader_shares_keeps_every_limit_2() {
    soak_all(500..600, true).await;
}

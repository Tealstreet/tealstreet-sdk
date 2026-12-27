//! Cost of one algo-store read while a venue streams tickers and no algo runs.
//! `cargo run --release -p safe-cex-algos --example projection_profile [markets] [ticks per read]`
use std::time::Instant;

use safe_cex_algos::AlgoStore;
use safe_cex_algos::projection::{apply, project};
use safe_cex_engine::Store;
use safe_cex_engine::model::{Limits, Market, MinMax, Precision, Ticker};
use safe_cex_engine::order_minimum::OrderMinimum;

const READS: usize = 5_000;

fn market(index: usize) -> Market {
    let symbol = format!("COIN{index}USDT");
    Market {
        id: symbol.clone(),
        symbol,
        pretty_symbol: None,
        base: format!("COIN{index}"),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 1000.,
            },
            leverage: MinMax { min: 1., max: 100. },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn main() {
    let mut args = std::env::args().skip(1).map(|arg| arg.parse().unwrap());
    let markets = args.next().unwrap_or(945);
    let ticks = args.next().unwrap_or(10);
    let mut engine = Store::default();
    engine.set_markets((0..markets).map(market).collect());
    engine.set_tickers(
        engine
            .markets()
            .iter()
            .map(|market| Ticker {
                id: market.id.clone(),
                symbol: market.symbol.clone(),
                ..Default::default()
            })
            .collect(),
    );
    let minimum = |market: &Market, _| OrderMinimum::of_market(market);
    let mut store = AlgoStore::default();
    let mut row = 0;
    let mut spent = std::time::Duration::ZERO;
    for read in 0..READS {
        for _ in 0..ticks {
            engine.update_ticker_at((row % markets) as u32, |ticker| ticker.last = read as f64);
            row += 1;
        }
        let started = Instant::now();
        let snapshot = project(&engine, &minimum, store.engine_read);
        let change = apply(&mut store, snapshot, Vec::new(), false);
        spent += started.elapsed();
        assert!(read == 0 || ticks == 0 || change.tickers);
    }
    assert_eq!(store.tickers.len(), markets);
    println!(
        "{markets} markets, {ticks} ticks per read: {:.2} us per read",
        spent.as_secs_f64() * 1e6 / READS as f64
    );
}

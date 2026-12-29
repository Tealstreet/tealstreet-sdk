//! The `positions` projector (REALTIME_EVENTS_v1 §6.3, §8): one account's
//! store as a T0 section (symbols and sides, `loaded`) and a T1 section
//! (amounts), read in one engine turn. Only the link decides whether T1 goes.
use safe_cex_engine::Store;
use safe_cex_engine::model::{Market, Position, PositionSide};
use tealstreet_events::v1::{
    self, MAX_POSITION_ROWS, PositionRowT0, PositionRowT1, PositionsT0, PositionsT1,
};

pub(crate) struct Projection {
    pub t0: PositionsT0,
    pub t1: PositionsT1,
    pub shape: Shape,
}

/// What sends a frame at once (§8): any leg's side or size, or `loaded`. Built
/// from every leg by symbol and side, not from the shown rows, so a change in
/// notional order or past the row cap still counts. No `Debug`: it holds sizes.
#[derive(Clone, PartialEq)]
pub(crate) struct Shape {
    loaded: bool,
    legs: Vec<(String, u8, Option<u64>)>,
}

pub(crate) fn read(store: &Store) -> Projection {
    project(
        store.positions(),
        store.positions_complete(),
        |symbol| store.market(symbol),
        |symbol| store.ticker(symbol).map(|ticker| ticker.mark),
    )
}

/// Open legs only, the largest exposure first. A leg whose size cannot be read
/// (non-finite contracts, or notional left with zero contracts) is still
/// exposure: it is a row with an unknown size, and the frame cannot prove flat
/// (TEAL-294, as `live_position` reads it), so `loaded` is false. `loaded` is
/// otherwise the store's completeness proof. `rowCount` counts every leg, one
/// whose symbol the lane cannot carry included (§6.3).
pub(crate) fn project<'a>(
    positions: &'a [Position],
    complete: bool,
    market: impl Fn(&str) -> Option<&'a Market>,
    mark: impl Fn(&str) -> Option<f64>,
) -> Projection {
    let known_size = |p: &Position| p.contracts.is_finite() && p.contracts != 0.0;
    let mut open: Vec<(&Position, Option<&Market>)> = positions
        .iter()
        .filter(|p| p.contracts != 0.0 || p.notional != 0.0)
        .map(|p| (p, market(&p.symbol)))
        .collect();
    let exposure = |p: &Position| {
        let notional = p.notional.abs();
        if notional.is_finite() { notional } else { 0.0 }
    };
    open.sort_by(|(a, _), (b, _)| {
        exposure(b)
            .total_cmp(&exposure(a))
            .then_with(|| a.symbol.cmp(&b.symbol))
            .then_with(|| side(a.side).cmp(&side(b.side)))
    });
    let positive = |value: f64| (value.is_finite() && value > 0.0).then_some(value);
    let currency = |text: &str| v1_currency(text).then(|| text.to_owned());
    let rows: Vec<_> = open
        .iter()
        .map(|(position, market)| {
            let inverse = market.is_some_and(|m| m.is_inverse == Some(true));
            (
                PositionRowT0 {
                    symbol: position.symbol.clone(),
                    side: match position.side {
                        PositionSide::Long => v1::PositionSide::Long,
                        PositionSide::Short => v1::PositionSide::Short,
                    },
                    upnl_currency: market
                        .and_then(|m| currency(if inverse { &m.base } else { &m.quote })),
                    // `Position::contracts` is in the coin on every venue, inverse included.
                    size_currency: market.and_then(|m| currency(&m.base)),
                },
                PositionRowT1 {
                    size: known_size(position).then(|| position.contracts.abs()),
                    entry_price: positive(position.entry_price),
                    mark_price: mark(&position.symbol).and_then(positive),
                    upnl: position
                        .unrealized_pnl
                        .is_finite()
                        .then_some(position.unrealized_pnl),
                    liquidation_price: positive(position.liquidation_price),
                },
            )
        })
        .collect();
    // A symbol the lane cannot carry is counted, never shown, and cannot prove flat.
    let shown: Vec<_> = rows
        .iter()
        .filter(|(row, _)| v1::valid_symbol(&row.symbol))
        .take(MAX_POSITION_ROWS)
        .collect();
    let loaded = complete
        && open.iter().all(|(p, _)| known_size(p))
        && rows.iter().all(|(row, _)| v1::valid_symbol(&row.symbol));
    let mut legs: Vec<_> = open
        .iter()
        .map(|(p, _)| {
            let size = known_size(p).then(|| p.contracts.abs().to_bits());
            (p.symbol.clone(), side(p.side), size)
        })
        .collect();
    legs.sort();
    let totals = loaded.then(|| {
        v1::sum_upnl(
            rows.iter()
                .map(|(row, amounts)| (amounts.upnl, row.upnl_currency.as_deref())),
        )
    });
    Projection {
        t0: PositionsT0 {
            loaded,
            rows: shown.iter().map(|(row, _)| row.clone()).collect(),
            row_count: u32::try_from(rows.len()).unwrap_or(u32::MAX),
        },
        t1: PositionsT1 {
            rows: shown.iter().map(|(_, amounts)| amounts.clone()).collect(),
            totals,
        },
        shape: Shape { loaded, legs },
    }
}

fn side(side: PositionSide) -> u8 {
    match side {
        PositionSide::Long => 0,
        PositionSide::Short => 1,
    }
}

/// `v1`'s currency rule: alphanumeric, 1 to 32 bytes.
fn v1_currency(text: &str) -> bool {
    (1..=32).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn leg(symbol: &str, side: PositionSide, contracts: f64, notional: f64) -> Position {
        Position {
            id: format!("{symbol}-{side:?}"),
            symbol: symbol.into(),
            side,
            entry_price: 100.0,
            notional,
            leverage: 1.0,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 2.5,
            realized_pnl: None,
            contracts,
            liquidation_price: 0.0,
            margin_size: None,
            last_update: None,
        }
    }

    fn market(symbol: &str, base: &str, quote: &str, extra: serde_json::Value) -> Market {
        let mut value = json!({"id":symbol,"symbol":symbol,"base":base,"quote":quote,"active":true,
            "precision":{"amount":0.001,"price":0.1},
            "limits":{"amount":{"min":0,"max":1000},"leverage":{"min":1,"max":100}}});
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    fn markets() -> Vec<Market> {
        vec![
            market("BTCUSDT", "BTC", "USDT", json!({})),
            market("BTCUSD", "BTC", "USD", json!({"isInverse": true})),
            market("ETHUSDT", "ETH", "USDT", json!({"contractSize": 0.001})),
            market("DOGEUSDT", "DOGE", "USDT", json!({"contractSize": 1000})),
        ]
    }

    fn run(positions: &[Position], complete: bool, markets: &[Market]) -> Projection {
        project(
            positions,
            complete,
            |symbol| markets.iter().find(|m| m.symbol == symbol),
            |symbol| (symbol == "BTCUSDT").then_some(101.0),
        )
    }

    #[test]
    fn open_legs_largest_first_with_currencies_and_amounts_split() {
        let markets = markets();
        let rows = [
            leg("ETHUSDT", PositionSide::Long, 5.0, 10.0),
            leg("BTCUSDT", PositionSide::Short, -0.25, -25_000.0),
            leg("BTCUSD", PositionSide::Long, 0.001, 100.0),
            leg("DOGEUSDT", PositionSide::Long, 40.0, 4.0),
            leg("SOLUSDT", PositionSide::Long, 0.0, 0.0),
        ];
        let projection = run(&rows, true, &markets);
        let t0 = serde_json::to_value(&projection.t0).unwrap();
        assert_eq!(
            t0,
            json!({"loaded":true,"rowCount":4,"rows":[
                {"symbol":"BTCUSDT","side":"short","upnlCurrency":"USDT","sizeCurrency":"BTC"},
                {"symbol":"BTCUSD","side":"long","upnlCurrency":"BTC","sizeCurrency":"BTC"},
                {"symbol":"ETHUSDT","side":"long","upnlCurrency":"USDT","sizeCurrency":"ETH"},
                {"symbol":"DOGEUSDT","side":"long","upnlCurrency":"USDT","sizeCurrency":"DOGE"}]})
        );
        let t1 = serde_json::to_value(&projection.t1).unwrap();
        assert_eq!(t1["rows"][0]["size"], 0.25, "absolute size");
        assert_eq!(t1["rows"][0]["markPrice"], 101.0);
        assert_eq!(t1["rows"][0]["liquidationPrice"], json!(null), "0 is none");
        assert_eq!(t1["rows"][1]["markPrice"], json!(null));
        let sizes = [0, 1, 2, 3].map(|row| t1["rows"][row]["size"].as_f64().unwrap());
        assert_eq!(
            sizes,
            [0.25, 0.001, 5.0, 40.0],
            "the size itself is as held"
        );
        assert_eq!(
            t1["totals"],
            json!({"upnl": null, "currency": null}),
            "BTC and USDT cannot be summed"
        );
    }

    #[test]
    fn totals_only_with_the_completeness_proof() {
        let markets = markets();
        let rows = [leg("BTCUSDT", PositionSide::Long, 1.0, 100.0)];
        let complete = run(&rows, true, &markets);
        let totals = complete.t1.totals.as_ref().unwrap();
        assert_eq!(
            (totals.upnl, totals.currency.as_deref()),
            (Some(2.5), Some("USDT"))
        );
        let incomplete = run(&rows, false, &markets);
        assert!(!incomplete.t0.loaded);
        assert!(incomplete.t1.totals.is_none());
        assert_eq!(incomplete.t0.rows.len(), 1, "open rows still show");
    }

    #[test]
    fn a_flat_book_is_loaded_and_empty_only_with_the_proof() {
        let flat = run(&[], true, &[]);
        assert!(flat.t0.loaded && flat.t0.rows.is_empty() && flat.t0.row_count == 0);
        assert_eq!(flat.t1.totals.as_ref().unwrap().upnl, Some(0.0));
        assert!(!run(&[], false, &[]).t0.loaded);
    }

    #[test]
    fn a_leg_that_cannot_prove_flat_clears_loaded() {
        let markets = markets();
        for unreadable in [
            leg("BTCUSDT", PositionSide::Long, 0.0, 50.0),
            leg("BTCUSDT", PositionSide::Long, f64::NAN, 0.0),
        ] {
            let projection = run(&[unreadable], true, &markets);
            assert!(!projection.t0.loaded);
            assert!(projection.t1.totals.is_none());
            assert_eq!(projection.t0.row_count, 1, "exposure still counts");
            assert_eq!(projection.t0.rows[0].symbol, "BTCUSDT", "and still shows");
            assert!(projection.t1.rows[0].size.is_none(), "with an unknown size");
        }
    }

    #[test]
    fn a_symbol_the_lane_cannot_carry_is_counted_not_shown() {
        let rows = [
            leg("BTC USDT", PositionSide::Long, 1.0, 100.0),
            leg("BTCUSDT", PositionSide::Long, 1.0, 10.0),
        ];
        let projection = run(&rows, true, &markets());
        assert_eq!(projection.t0.row_count, 2);
        assert_eq!(projection.t0.rows.len(), 1);
        assert_eq!(projection.t1.rows.len(), 1);
        assert!(!projection.t0.loaded);
    }

    #[test]
    fn rows_are_capped_and_row_count_stays_true() {
        let rows: Vec<_> = (0..70)
            .map(|n| leg(&format!("C{n}USDT"), PositionSide::Long, 1.0, f64::from(n)))
            .collect();
        let projection = run(&rows, true, &[]);
        assert_eq!(projection.t0.rows.len(), MAX_POSITION_ROWS);
        assert_eq!(projection.t1.rows.len(), MAX_POSITION_ROWS);
        assert_eq!(projection.t0.row_count, 70);
        assert_eq!(projection.t0.rows[0].symbol, "C69USDT");
        assert_eq!(
            projection.t0.rows[0].size_currency, None,
            "no market: no coin to name"
        );
    }

    #[test]
    fn shape_changes_with_side_size_or_loaded_but_not_price() {
        let markets = markets();
        let base = run(
            &[leg("BTCUSDT", PositionSide::Long, 1.0, 100.0)],
            true,
            &markets,
        )
        .shape;
        let mut repriced = leg("BTCUSDT", PositionSide::Long, 1.0, 120.0);
        repriced.unrealized_pnl = 9.0;
        assert!(run(&[repriced], true, &markets).shape == base);
        for changed in [
            run(
                &[leg("BTCUSDT", PositionSide::Long, 2.0, 100.0)],
                true,
                &markets,
            ),
            run(
                &[leg("BTCUSDT", PositionSide::Short, 1.0, 100.0)],
                true,
                &markets,
            ),
            run(
                &[leg("BTCUSDT", PositionSide::Long, 1.0, 100.0)],
                false,
                &markets,
            ),
        ] {
            assert!(changed.shape != base);
        }
    }

    #[test]
    fn shape_follows_every_leg_not_the_shown_order_or_cap() {
        let mut rows: Vec<_> = (0..70)
            .map(|n| leg(&format!("C{n}USDT"), PositionSide::Long, 1.0, f64::from(n)))
            .collect();
        let base = run(&rows, true, &[]).shape;
        rows.swap(0, 69);
        rows[0].notional = 1_000.0;
        assert!(
            run(&rows, true, &[]).shape == base,
            "a new notional order is no change of side or size"
        );
        rows[1].contracts = 2.0;
        assert!(
            run(&rows, true, &[]).shape != base,
            "a leg past the 64 shown rows still changes the shape"
        );
    }
}

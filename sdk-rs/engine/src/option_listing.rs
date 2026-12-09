//! Option markets list and expire while an account runs. A fresh option listing
//! merges into the catalogue without moving a row: listed rows update in place,
//! new ones append, and a row the listing dropped stays, inactive, so positions,
//! orders and history keep resolving it. Market slots are never reused in a session.
use crate::model::Market;
use std::collections::{HashMap, HashSet};

/// A refresh at the first expiry plus this, so the venue has settled and relisted.
pub const AFTER_EXPIRY_MS: f64 = 120_000.;
/// The longest the option listing goes unrefreshed while the account runs.
pub const HOURLY_MS: f64 = 3_600_000.;
/// A chain view opening on a listing older than this refreshes it.
pub const CHAIN_VIEW_STALE_MS: f64 = 60_000.;

#[derive(Debug, Default, PartialEq)]
pub struct Merge {
    pub markets: Vec<Market>,
    /// Option symbols this listing appended, in listing order.
    pub added: Vec<String>,
    /// Option symbols this listing turned inactive.
    pub expired: Vec<String>,
}

/// Merges `listed` (the venue's complete option listing) into `current`.
/// Rows `is_option` rejects are kept exactly as they are.
pub fn merge(
    current: &[Market],
    listed: Vec<Market>,
    is_option: impl Fn(&Market) -> bool,
) -> Merge {
    let mut listed: HashMap<String, Market> = listed
        .into_iter()
        .map(|market| (market.symbol.clone(), market))
        .collect();
    let mut merge = Merge::default();
    let known: HashSet<&str> = current
        .iter()
        .map(|market| market.symbol.as_str())
        .collect();
    merge.markets.reserve(current.len() + listed.len());
    for market in current {
        if !is_option(market) {
            merge.markets.push(market.clone());
        } else if let Some(fresh) = listed.remove(&market.symbol) {
            merge.markets.push(fresh);
        } else {
            if market.active {
                merge.expired.push(market.symbol.clone());
            }
            merge.markets.push(Market {
                active: false,
                ..market.clone()
            });
        }
    }
    let mut order: Vec<String> = listed
        .keys()
        .filter(|symbol| !known.contains(symbol.as_str()))
        .cloned()
        .collect();
    order.sort_unstable();
    for symbol in order {
        let market = listed.remove(&symbol).expect("listed symbol");
        merge.added.push(symbol);
        merge.markets.push(market);
    }
    merge
}

/// When the option listing next refreshes: two minutes after the next expiry
/// still ahead of `now`, and at most an hour after the last refresh.
pub fn next_refresh_at(
    now: f64,
    refreshed_at: f64,
    expiries: impl IntoIterator<Item = f64>,
) -> f64 {
    let hourly = refreshed_at + HOURLY_MS;
    expiries
        .into_iter()
        .filter(|expiry| expiry.is_finite() && expiry + AFTER_EXPIRY_MS > now)
        .map(|expiry| expiry + AFTER_EXPIRY_MS)
        .fold(hourly, f64::min)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn market(symbol: &str) -> Market {
        crate::ingest::tests::market(symbol)
    }

    fn is_option(market: &Market) -> bool {
        market.symbol.ends_with("-C") || market.symbol.ends_with("-P")
    }

    #[test]
    fn listed_rows_keep_their_slot_new_rows_append_and_dropped_rows_go_inactive() {
        let current = [
            market("BTCUSDT"),
            market("A-C"),
            market("B-P"),
            market("ETHUSDT"),
        ];
        let mut updated = market("B-P");
        updated.taker_fee = Some(0.1);
        let merged = merge(
            &current,
            vec![market("D-C"), updated.clone(), market("C-P")],
            is_option,
        );
        let symbols: Vec<_> = merged.markets.iter().map(|m| m.symbol.as_str()).collect();
        assert_eq!(symbols, ["BTCUSDT", "A-C", "B-P", "ETHUSDT", "C-P", "D-C"]);
        assert!(
            !merged.markets[1].active,
            "a dropped option stays, inactive"
        );
        assert_eq!(merged.markets[2], updated);
        assert!(merged.markets[0].active && merged.markets[3].active);
        assert_eq!(merged.added, ["C-P", "D-C"]);
        assert_eq!(merged.expired, ["A-C"]);
    }

    #[test]
    fn an_inactive_row_is_not_expired_twice_and_a_relisting_reactivates_it_in_place() {
        let mut gone = market("A-C");
        gone.active = false;
        let current = [gone.clone(), market("B-P")];
        let merged = merge(&current, vec![market("B-P")], is_option);
        assert!(merged.expired.is_empty());
        assert_eq!(merged.markets, [gone, market("B-P")]);
        let relisted = merge(
            &merged.markets,
            vec![market("A-C"), market("B-P")],
            is_option,
        );
        assert_eq!(relisted.markets, [market("A-C"), market("B-P")]);
        assert!(relisted.added.is_empty());
    }

    #[test]
    fn the_next_refresh_is_the_next_expiry_plus_two_minutes_or_hourly() {
        assert_eq!(next_refresh_at(1_000., 0., []), HOURLY_MS);
        assert_eq!(next_refresh_at(1_000., 0., [600_000.]), 720_000.);
        // An expiry whose two minutes already passed no longer wakes the refresh.
        assert_eq!(
            next_refresh_at(800_000., 0., [600_000., f64::NAN]),
            HOURLY_MS
        );
        assert_eq!(
            next_refresh_at(1_000., 0., [7_200_000., 3_000_000.]),
            3_120_000.
        );
    }
}

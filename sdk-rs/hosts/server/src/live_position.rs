//! The Live Activity position read (TEAL-268): what a user's DELEGATED
//! account holds on one symbol, for the iOS Lock Screen card news-gateway
//! pushes. The gateway reaches it only through exchange-router's
//! `/admin/live-activity/position` (TEAL-267), which asks this box's
//! Access-checked `/proof/live-activity/position` for the user's owner boxes.
//!
//! The answer is `open` or `unavailable`, never `flat`: a loaded store does not
//! prove every venue row was kept (TEAL-294), and the card must never tell
//! someone holding a position that they hold none. No account here, an account
//! that is not DELEGATED, one still loading, a symbol the account does not
//! list, no open leg, or a position the card cannot show (two hedged legs of
//! equal size) all answer `unavailable`.

use safe_cex_engine::Store;
use safe_cex_engine::model::{Position, PositionSide};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq)]
pub enum LivePosition {
    Open {
        long: bool,
        size: f64,
        entry_price: Option<f64>,
        unrealized_pnl: Option<f64>,
    },
    Unavailable,
}

impl LivePosition {
    pub fn to_json(&self) -> Value {
        match self {
            LivePosition::Open {
                long,
                size,
                entry_price,
                unrealized_pnl,
            } => {
                let mut position = json!({
                    "side": if *long { "long" } else { "short" },
                    "size": size,
                });
                if let Some(entry) = entry_price {
                    position["entryPrice"] = json!(entry);
                }
                if let Some(pnl) = unrealized_pnl {
                    position["unrealizedPnl"] = json!(pnl);
                }
                json!({ "status": "open", "position": position })
            }
            LivePosition::Unavailable => json!({ "status": "unavailable" }),
        }
    }
}

/// Reads the card's symbol out of a loaded store. The card names publicdata's
/// key, which is either the store's symbol or the venue's market id, in any case.
pub fn read(store: &Store, symbol: &str) -> LivePosition {
    let loaded = store.loaded();
    if !(loaded.markets && loaded.positions) {
        return LivePosition::Unavailable;
    }
    let Some(market) = store.markets().iter().find(|market| {
        market.symbol.eq_ignore_ascii_case(symbol) || market.id.eq_ignore_ascii_case(symbol)
    }) else {
        return LivePosition::Unavailable;
    };
    summarise(store.positions(), &market.symbol)
}

/// One card's worth of position for `symbol`: hedged legs are netted, an
/// entry price is shown only when one leg is open, and two equal legs (net
/// zero, still exposed) and no open leg at all are `Unavailable`.
pub fn summarise(positions: &[Position], symbol: &str) -> LivePosition {
    let rows: Vec<&Position> = positions.iter().filter(|p| p.symbol == symbol).collect();
    // Zero contracts alone do not prove flat: a row with notional left is exposure.
    if rows
        .iter()
        .any(|p| !p.contracts.is_finite() || p.contracts == 0.0 && p.notional != 0.0)
    {
        return LivePosition::Unavailable;
    }
    let legs: Vec<&Position> = rows.into_iter().filter(|p| p.contracts != 0.0).collect();
    if legs.is_empty() {
        return LivePosition::Unavailable;
    }
    let signed = |p: &Position| match p.side {
        PositionSide::Long => p.contracts.abs(),
        PositionSide::Short => -p.contracts.abs(),
    };
    let net: f64 = legs.iter().map(|p| signed(p)).sum();
    if !net.is_finite() || net == 0.0 {
        return LivePosition::Unavailable;
    }
    let finite = |v: f64| v.is_finite().then_some(v);
    let pnl: f64 = legs.iter().map(|p| p.unrealized_pnl).sum();
    LivePosition::Open {
        long: net > 0.0,
        size: net.abs(),
        entry_price: match legs.as_slice() {
            [one] => finite(one.entry_price).filter(|v| *v > 0.0),
            _ => None,
        },
        unrealized_pnl: finite(pnl),
    }
}

/// The position `account` holds on `symbol`, when `label` still names it. Run in the
/// account's engine turn, so the label is resolved at the same moment as the store
/// read: a label that moved away and back while the read queued cannot answer.
pub(crate) fn read_resolved(
    registry: &crate::accounts::Registry,
    account: &std::sync::Arc<crate::accounts::Account>,
    (user, venue, label): (&str, &str, &str),
    store: &Store,
    symbol: &str,
) -> LivePosition {
    match registry.delegated_by_label(user, venue, label) {
        Some(named) if std::sync::Arc::ptr_eq(&named, account) => read(store, symbol),
        _ => LivePosition::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leg(symbol: &str, side: PositionSide, contracts: f64, entry: f64, pnl: f64) -> Position {
        Position {
            id: format!("{symbol}-{side:?}"),
            symbol: symbol.into(),
            side,
            entry_price: entry,
            notional: 0.0,
            leverage: 1.0,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: pnl,
            realized_pnl: None,
            contracts,
            liquidation_price: 0.0,
            margin_size: None,
            last_update: None,
        }
    }

    #[test]
    fn one_leg_is_open_with_its_entry() {
        let rows = [
            leg("BTCUSDT", PositionSide::Short, 2.0, 100.0, -3.0),
            leg("ETHUSDT", PositionSide::Long, 9.0, 1.0, 1.0),
        ];
        assert_eq!(
            summarise(&rows, "BTCUSDT"),
            LivePosition::Open {
                long: false,
                size: 2.0,
                entry_price: Some(100.0),
                unrealized_pnl: Some(-3.0),
            }
        );
        assert_eq!(
            summarise(&rows, "BTCUSDT").to_json(),
            json!({"status": "open", "position": {"side": "short", "size": 2.0, "entryPrice": 100.0, "unrealizedPnl": -3.0}})
        );
    }

    /// The lead's ruling on #4046 after Codex at f57440dc: a loaded store is no proof
    /// that every venue row was kept, so no position is never answered as flat.
    #[test]
    fn no_leg_or_zero_contracts_is_unavailable_never_flat() {
        assert_eq!(summarise(&[], "BTCUSDT"), LivePosition::Unavailable);
        let rows = [leg("BTCUSDT", PositionSide::Long, 0.0, 100.0, 0.0)];
        assert_eq!(summarise(&rows, "BTCUSDT"), LivePosition::Unavailable);
    }

    #[test]
    fn hedged_legs_net_and_equal_legs_are_unavailable_never_flat() {
        let rows = [
            leg("BTCUSDT", PositionSide::Long, 3.0, 100.0, 5.0),
            leg("BTCUSDT", PositionSide::Short, 1.0, 110.0, -1.0),
        ];
        assert_eq!(
            summarise(&rows, "BTCUSDT"),
            LivePosition::Open {
                long: true,
                size: 2.0,
                entry_price: None,
                unrealized_pnl: Some(4.0),
            }
        );
        let even = [
            leg("BTCUSDT", PositionSide::Long, 1.0, 100.0, 0.0),
            leg("BTCUSDT", PositionSide::Short, 1.0, 100.0, 0.0),
        ];
        assert_eq!(summarise(&even, "BTCUSDT"), LivePosition::Unavailable);
    }

    /// Codex on #4046 at 5763cf25: zero contracts alone never prove flat.
    #[test]
    fn a_row_that_cannot_prove_flat_is_unavailable() {
        let mut exposed = leg("BTCUSDT", PositionSide::Long, 0.0, 100.0, 0.0);
        exposed.notional = 100.0;
        assert_eq!(summarise(&[exposed], "BTCUSDT"), LivePosition::Unavailable);
        let unreadable = leg("BTCUSDT", PositionSide::Long, f64::NAN, 100.0, 0.0);
        assert_eq!(
            summarise(&[unreadable], "BTCUSDT"),
            LivePosition::Unavailable
        );
        let open = leg("BTCUSDT", PositionSide::Long, 1.0, 100.0, 0.0);
        let other = leg("ETHUSDT", PositionSide::Long, f64::NAN, 1.0, 0.0);
        assert!(matches!(
            summarise(&[open, other], "BTCUSDT"),
            LivePosition::Open { .. }
        ));
    }

    #[test]
    fn an_unloaded_store_or_unknown_symbol_is_unavailable() {
        let store = Store::default();
        assert_eq!(read(&store, "BTCUSDT"), LivePosition::Unavailable);
        assert_eq!(
            LivePosition::Unavailable.to_json(),
            json!({"status": "unavailable"})
        );
    }
}

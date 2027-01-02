//! Moving a stop by placing the new one first: what proves the new one rests, and what the trader
//! is told. Shared by Auto SL and a venue's own stop amend.

/// How long a new stop may stay off the order list before the move counts as unconfirmed.
pub const SHOWN_WAIT_MS: f64 = 10_000.0;

/// Starts every message about a move whose end is unknown; the final formatter keeps those.
pub const UNCONFIRMED: &str = "Moving your";

/// Whether the listed order is one the venue's answer named, by its id or its client id.
pub fn names(ids: &[String], order_id: &str, client_order_id: Option<&str>) -> bool {
    ids.iter()
        .any(|id| id == order_id || (!id.is_empty() && client_order_id == Some(id)))
}

/// How far a move got when its end is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The new stop was sent; the old one is untouched.
    Placing,
    /// The new stop rests; the old one's cancel was sent.
    Clearing,
    /// The side was proven flat; both stops were being cancelled.
    Flat,
}

/// The new stop was refused, so nothing was cancelled.
pub fn not_moved(symbol: &str, from: f64) -> String {
    format!("Your {symbol} stop was not moved, and the old stop at {from} is still in place.")
}

/// The old stop's cancel never left, and the new stop is no longer listed.
pub fn old_kept(symbol: &str, from: f64) -> String {
    format!("The old {symbol} stop at {from} was kept.")
}

/// The new stop rests and the old one's cancel was refused: both may rest. "may still be open"
/// stays true if the old stop fired meanwhile.
pub fn old_not_cancelled(symbol: &str, from: f64, to: f64) -> String {
    format!(
        "The new {symbol} stop at {to} is open, and the old one at {from} was not cancelled, so it may still be open too. Cancel it from your open orders."
    )
}

/// The position closed during the move; the move itself did not happen.
pub fn closed_while_moving(symbol: &str) -> String {
    format!("Your {symbol} position closed while its stop was moving, so its stops were removed.")
}

/// Which stops may rest when a move's end is unknown, at which prices.
pub fn unconfirmed(symbol: &str, from: f64, to: f64, stage: Stage) -> String {
    let stops = match stage {
        Stage::Placing => {
            format!(
                "The old stop at {from} was kept, and the new one at {to} may still be open too."
            )
        }
        Stage::Clearing => {
            format!(
                "The new stop at {to} is open, and the old one at {from} may still be open too."
            )
        }
        Stage::Flat => {
            format!("The position closed, and its stops at {from} and {to} may still be open.")
        }
    };
    format!("{UNCONFIRMED} {symbol} stop wasn’t confirmed. {stops} Check your open orders.")
}

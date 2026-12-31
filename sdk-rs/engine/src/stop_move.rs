//! Moving a stop by placing the new one first: what proves the new one rests. Shared by Auto SL
//! and a venue's own stop amend.

/// How long a new stop may stay off the order list before the move counts as unconfirmed.
pub const SHOWN_WAIT_MS: f64 = 10_000.0;

/// Whether the listed order is one the venue's answer named, by its id or its client id.
pub fn names(ids: &[String], order_id: &str, client_order_id: Option<&str>) -> bool {
    ids.iter()
        .any(|id| id == order_id || (!id.is_empty() && client_order_id == Some(id)))
}

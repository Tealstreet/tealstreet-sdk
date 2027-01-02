//! What the CLI's ledger does while the account's positions list is out of date (TEAL-1099). Web's ledger has no such
//! step, so this has no TypeScript twin. The rules are `landed_fills`', over reservations:
//! - the way from the last list to the next proves nothing ([`positions_gap`]);
//! - an opening row that leaves in that time may have filled unheard, so its unfilled part stays counted on its last
//!   terms ([`hold_unlisted`]), and where its size could not be read nothing new opens beside it;
//! - the first current list settles each leg it shows by itself, and proves only what was heard before the gap
//!   ([`current_list`]).

use std::rc::Rc;

use crate::attached_legs::fold_attached_legs;
use crate::cli_gate::{build_cli_enforced_risk_book, is_hedged_trade};
use crate::core::exposure::is_working_opening_order;
use crate::port::TradeRead;
use crate::reservations::{
    Reservation, ReservationLeg, ReservationLegPositions, Reservations, RestingOptions,
    credit_sends, drop_settled_journals, ids_of_order, is_order_of, known_position, on_trade,
    own_fills, release_absorbed, reserve_gone_entries, resync_journal, without_sends,
};
use crate::settings::AccountPolicy;
use crate::types::{Order, PerSide};

/// The list went out of date: no fill is matched to a move from before it to after it.
pub fn positions_gap(state: &Reservations, account: &str) -> Reservations {
    let mut out = state.clone();
    for journal in out.journals.iter_mut().filter(|j| j.account == account) {
        journal.baseline = None;
    }
    for send in out.sends.iter_mut().filter(|r| r.account == account) {
        send.first_fill_at = send.first_fill_at.map(|_| None);
    }
    out
}

/// Reserves each opening row of `before` that `trade` no longer lists working. `held` are the sends earlier calls added:
/// one whose row is back, or was amended under its client id, goes, since the row speaks for itself.
pub fn hold_unlisted(
    state: &Reservations,
    account: &str,
    trade: &TradeRead,
    before: &TradeRead,
    held: &[String],
    at: f64,
) -> Reservations {
    let symbol = trade.market.symbol.as_str();
    let opening = |rows: &[Rc<Order>]| -> Vec<Rc<Order>> {
        fold_attached_legs(rows)
            .into_iter()
            .filter(|o| is_working_opening_order(o, o.side, None))
            .collect()
    };
    let rows = opening(&trade.orders);
    let back: Vec<String> = state
        .sends
        .iter()
        .filter(|r| held.contains(&r.send_id) && on_trade(account, symbol, *r))
        .filter(|r| rows.iter().any(|row| is_order_of(r, ids_of_order(row))))
        .map(|r| r.send_id.clone())
        .collect();
    let state = without_sends(state, &back, false);
    let gone: Vec<Rc<Order>> = opening(&before.orders)
        .into_iter()
        .filter(|old| {
            !rows.iter().any(|row| {
                row.id == old.id
                    || (old.client_order_id.is_some() && row.client_order_id == old.client_order_id)
            })
        })
        .collect();
    let hedged = is_hedged_trade(&trade.positions, symbol, &state, trade.account_hedged);
    let mut book = build_cli_enforced_risk_book(
        before,
        account,
        AccountPolicy::Off,
        None,
        PerSide::default(),
        Vec::new(),
    );
    book.orders = gone;
    reserve_gone_entries(
        &state,
        &book,
        account,
        symbol,
        &RestingOptions { at, hedged },
    )
}

/// The list is current again. It was asked for after `as_of`, when the last one was still current, so a leg it shows
/// (`positions`, null where it says nothing) holds every fill heard by then; a later one counts until a move from here
/// on, or a read, proves it. The `held` sends on that leg go: what they filled is in the position. With `read` there was
/// no gap: `positions` were asked for after `as_of`, so they settle a leg whose start is known just the same.
pub fn current_list(
    state: &Reservations,
    account: &str,
    symbol: &str,
    as_of: f64,
    positions: &ReservationLegPositions,
    held: &[String],
    read: bool,
) -> Reservations {
    let shown = |leg: ReservationLeg| known_position(positions.get(leg));
    let mut credit = Vec::new();
    let mut resynced: Vec<ReservationLeg> = Vec::new();
    let mut journals = Vec::with_capacity(state.journals.len());
    for journal in &state.journals {
        let settles = journal.baseline.is_none() || read && as_of >= journal.baseline_at;
        if !on_trade(account, symbol, journal) || !settles || !shown(journal.leg) {
            journals.push(journal.clone());
            continue;
        }
        resynced.push(journal.leg);
        let mut next = resync_journal(
            &state.sends,
            journal,
            positions.get(journal.leg),
            as_of,
            &mut credit,
        );
        next.baseline_at = as_of.max(journal.baseline_at);
        journals.push(next);
    }
    let mut next = Reservations {
        sends: credit_sends(&state.sends, &credit),
        journals,
    };
    for index in 0..next.sends.len() {
        let r = &next.sends[index];
        if !on_trade(account, symbol, r) || !resynced.contains(&r.leg) || r.first_fill_at.is_none()
        {
            continue;
        }
        let start = positions.get(r.leg);
        let settled = own_fills(&next, &r.send_id).is_empty();
        next.sends[index].first_fill_at = (!settled).then_some(start);
    }
    let gone: Vec<String> = next
        .sends
        .iter()
        .filter(|r: &&Reservation| {
            held.contains(&r.send_id) && on_trade(account, symbol, *r) && shown(r.leg)
        })
        .map(|r| r.send_id.clone())
        .collect();
    release_absorbed(drop_settled_journals(without_sends(&next, &gone, false)))
}

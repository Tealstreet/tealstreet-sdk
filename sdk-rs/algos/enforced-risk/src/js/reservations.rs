//! Runners for `parity/reservationFamilies.ts`: the reservation ledger's operations in sequence, and
//! the books it reads. [`apply`] is also the `reservationOp` host op.

use super::book;
use super::trade::trade_of;
use super::wire::{Res, Wire, obj};
use crate::cli_ledger;
use crate::reservations::{self as res, ReservationError, Reservations, RestingOptions};

/// Every family this runner answers: each must reach the suite with cases.
pub const FAMILIES: &[&str] = &[
    "reservationSequence",
    "withReservations",
    "reserveRestingEntries",
    "restingSendId",
];

pub fn run(family: &str, input: &Wire) -> Option<Res<Wire>> {
    FAMILIES.contains(&family).then(|| answer(family, input))
}

/// A refused write as the oracle prints it.
fn refusal(error: ReservationError) -> Wire {
    obj([
        ("$error", Wire::Str(error.message)),
        ("code", Wire::of(&error.code)),
    ])
}

fn answer(family: &str, input: &Wire) -> Res<Wire> {
    Ok(match family {
        "reservationSequence" => {
            let mut state = res::no_reservations();
            let mut out = Vec::new();
            if let (Some(spec), Some(resting)) =
                (input.opt("book"), input.maybe::<RestingOptions>("resting")?)
            {
                let symbol = spec.get("ctx").get("market").get("symbol").str()?;
                state = res::reserve_resting_entries(
                    &state,
                    &book::build(spec)?,
                    "acct",
                    symbol,
                    &resting,
                );
                out.push(Wire::of(&state));
            }
            for op in input.get("ops").arr()? {
                out.push(match apply(&state, op)? {
                    Ok(next) => {
                        state = next;
                        Wire::of(&state)
                    }
                    // a refusal leaves the ledger as it was
                    Err(error) => refusal(error),
                });
            }
            Wire::Arr(out)
        }
        "withReservations" => {
            let built = book::build(input.get("book"))?;
            let state: Reservations = input.get("state").read()?;
            book::out(&res::with_reservations(
                &built,
                &state,
                input.get("account").str()?,
                input.get("symbol").str()?,
            ))
        }
        "reserveRestingEntries" => {
            let built = book::build(input.get("book"))?;
            let state: Reservations = input.get("state").read()?;
            let options: RestingOptions = input.get("options").read()?;
            Wire::of(&res::reserve_resting_entries(
                &state,
                &built,
                input.get("account").str()?,
                input.get("symbol").str()?,
                &options,
            ))
        }
        "restingSendId" => Wire::Str(res::resting_send_id(
            input.get("account").str()?,
            input.get("symbol").str()?,
            input.get("venueOrderId").str()?,
        )),
        _ => return Err(format!("unknown family {family}")),
    })
}

/// One ledger call of `enforcedRiskReservations.ts`, named by `op.op` with the TS function's own
/// arguments as members. The outer error is an unreadable op; the inner one the ledger's refusal.
pub fn apply(state: &Reservations, op: &Wire) -> Res<Result<Reservations, ReservationError>> {
    let trade = |op: &Wire| -> Res<(String, String)> {
        Ok((
            op.get("account").str()?.to_string(),
            op.get("symbol").str()?.to_string(),
        ))
    };
    Ok(Ok(match op.get("op").str()? {
        "reserveSend" => return Ok(res::reserve_send(state, &op.get("send").read()?)),
        "openFillJournal" => res::open_fill_journal(state, &op.get("baseline").read()?),
        "acknowledgeSend" => {
            res::acknowledge_send(state, op.get("id").str()?, &op.get("ack").read()?)
        }
        "releaseNotSent" => res::release_not_sent(state, op.get("id").str()?),
        "clearReservation" => {
            res::clear_reservation(state, op.get("sendId").str()?, op.get("at").num()?)
        }
        "reserveAmend" => return Ok(res::reserve_amend(state, &op.get("amend").read()?)),
        "recordFill" => res::record_fill(
            state,
            &op.get("event").read()?,
            op.get("positionBefore").maybe_number()?,
        ),
        "absorbFills" => {
            let (account, symbol) = trade(op)?;
            res::absorb_fills(state, &account, &symbol, &op.get("positions").read()?)
        }
        "applyVenueRead" => {
            let (account, symbol) = trade(op)?;
            res::apply_venue_read(state, &account, &symbol, &op.get("read").read()?)
        }
        // the CLI's own steps while the positions list is out of date: no parity family draws them
        "positionsGap" => cli_ledger::positions_gap(state, op.get("account").str()?),
        "holdUnlisted" => cli_ledger::hold_unlisted(
            state,
            op.get("account").str()?,
            &trade_of(op.get("trade"), None)?,
            &trade_of(op.get("before"), None)?,
            &op.get("held").read::<Vec<String>>()?,
            op.get("at").num()?,
        ),
        "currentList" => {
            let (account, symbol) = trade(op)?;
            cli_ledger::current_list(
                state,
                &account,
                &symbol,
                op.get("asOf").num()?,
                &op.get("positions").read()?,
                &op.get("held").read::<Vec<String>>()?,
                op.maybe("read")?.unwrap_or(false),
            )
        }
        other => return Err(format!("unknown reservation op {other}")),
    }))
}

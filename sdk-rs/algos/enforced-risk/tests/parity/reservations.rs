//! Runners for `parity/reservationFamilies.ts`: the reservation ledger's operations in sequence, and
//! the books it reads.

use super::book;
use super::leaf::obj;
use super::wire::Wire;
use safe_cex_enforced_risk::reservations::{
    self as res, ReservationError, Reservations, RestingOptions,
};

/// Every family this runner answers: each must reach the suite with cases.
pub const FAMILIES: &[&str] = &[
    "reservationSequence",
    "withReservations",
    "reserveRestingEntries",
    "restingSendId",
];

pub fn run(family: &str, input: &Wire) -> Option<Wire> {
    Some(match family {
        "reservationSequence" => {
            let mut state = res::no_reservations();
            let mut out = Vec::new();
            if let (Some(spec), Some(resting)) =
                (input.opt("book"), input.maybe::<RestingOptions>("resting"))
            {
                let symbol = spec.get("ctx").get("market").get("symbol").str();
                state = res::reserve_resting_entries(
                    &state,
                    &book::build(spec),
                    "acct",
                    symbol,
                    &resting,
                );
                out.push(Wire::of(&state));
            }
            out.extend(
                input
                    .get("ops")
                    .arr()
                    .iter()
                    .map(|op| match apply(&state, op) {
                        Ok(next) => {
                            state = next;
                            Wire::of(&state)
                        }
                        // a refusal leaves the ledger as it was
                        Err(error) => obj([
                            ("$error", Wire::Str(error.message)),
                            ("code", Wire::of(&error.code)),
                        ]),
                    }),
            );
            Wire::Arr(out)
        }
        "withReservations" => {
            let built = book::build(input.get("book"));
            let state: Reservations = input.get("state").read();
            book::out(&res::with_reservations(
                &built,
                &state,
                input.get("account").str(),
                input.get("symbol").str(),
            ))
        }
        "reserveRestingEntries" => {
            let built = book::build(input.get("book"));
            let state: Reservations = input.get("state").read();
            let options: RestingOptions = input.get("options").read();
            Wire::of(&res::reserve_resting_entries(
                &state,
                &built,
                input.get("account").str(),
                input.get("symbol").str(),
                &options,
            ))
        }
        "restingSendId" => Wire::Str(res::resting_send_id(
            input.get("account").str(),
            input.get("symbol").str(),
            input.get("venueOrderId").str(),
        )),
        _ => return None,
    })
}

fn apply(state: &Reservations, op: &Wire) -> Result<Reservations, ReservationError> {
    let trade = |op: &Wire| {
        (
            op.get("account").str().to_string(),
            op.get("symbol").str().to_string(),
        )
    };
    Ok(match op.get("op").str() {
        "reserveSend" => return res::reserve_send(state, &op.get("send").read()),
        "openFillJournal" => res::open_fill_journal(state, &op.get("baseline").read()),
        "acknowledgeSend" => {
            res::acknowledge_send(state, op.get("id").str(), &op.get("ack").read())
        }
        "releaseNotSent" => res::release_not_sent(state, op.get("id").str()),
        "clearReservation" => {
            res::clear_reservation(state, op.get("sendId").str(), op.get("at").num())
        }
        "reserveAmend" => return res::reserve_amend(state, &op.get("amend").read()),
        "recordFill" => res::record_fill(
            state,
            &op.get("event").read(),
            op.get("positionBefore").maybe_number(),
        ),
        "absorbFills" => {
            let (account, symbol) = trade(op);
            res::absorb_fills(state, &account, &symbol, &op.get("positions").read())
        }
        "applyVenueRead" => {
            let (account, symbol) = trade(op);
            res::apply_venue_read(state, &account, &symbol, &op.get("read").read())
        }
        other => panic!("unknown reservation op {other}"),
    })
}

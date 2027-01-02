//! TEALSTREET-NEXT-FAV (2026-12-16, inverse BTCUSD): a Partial stop no longer open when
//! the edit was planned is refused before any request, which hosts report as a warning.
use super::*;

fn command_error(h: &Harness) -> &safe_cex_engine::VenueError {
    h.notices
        .iter()
        .find_map(|notice| match notice {
            safe_cex_engine::Notice::CommandFailed { command: 91, error } => Some(error),
            _ => None,
        })
        .expect("the edit fails")
}

#[test]
fn a_stop_no_longer_open_is_an_expected_unsent_refusal() {
    for profile in PROFILES {
        let mut h = ready(profile);
        seed(
            &mut h,
            profile,
            "Sell",
            "StopLoss",
            "MarkPrice",
            false,
            true,
        );
        h.engine
            .store_mut()
            .set_order_status("partial", OrderStatus::Updating);
        h.command(Command::AmendOrder {
            command: 91,
            id: "partial".into(),
            price: Some(95.0),
            amount: None,
        });
        let error = command_error(&h);
        assert_eq!(
            error.message,
            format!(
                "Your {} stop is no longer open and unfilled, so the edit wasn't sent. Check your open orders.",
                profile.symbol()
            )
        );
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::NotSent),
            "{profile:?}"
        );
        assert_eq!(
            serde_json::to_value(error).unwrap()["causeCode"],
            "PROTECTIVE_AMEND_REFUSED",
            "{profile:?}"
        );
        assert!(
            !h.requests
                .iter()
                .any(|request| request.method == safe_cex_engine::Method::Post),
            "{profile:?}"
        );
    }
}

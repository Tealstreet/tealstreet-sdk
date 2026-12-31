//! TEAL-1292: Bybit starts an attached stop with the first fill, sized for exactly what filled, and
//! keeps it when the rest is cancelled (live, linear). A separate stop would be a second one.
use super::*;

const ROWS: &str = include_str!("../fixtures/partly-filled-entry-and-stop-leg.jsonl");

#[test]
fn a_part_filled_entry_already_has_its_stop_and_never_gets_a_second_one() {
    for profile in PROFILES {
        let mut h = ready(profile);
        let rows = ROWS.trim().lines().collect::<Vec<_>>().join(",");
        let rows = rows.replace("TESTUSDT", profile.symbol()).replace(
            r#""orderType""#,
            &format!(r#""category":"{}","orderType""#, profile.category()),
        );
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"order","data":[{rows}]}}"#),
        );
        let orders = h.engine.store().orders();
        let entry = orders.iter().find(|o| o.kind == OrderType::Limit).unwrap();
        let stop = orders
            .iter()
            .find(|o| o.kind == OrderType::StopLoss)
            .unwrap();
        assert!(entry.filled > 0. && entry.remaining > 0.);
        assert_eq!(
            (stop.status, stop.amount),
            (OrderStatus::Open, entry.filled)
        );
        let id = entry.id.clone();

        assert!(!h.engine.capabilities().attached_stop_starts_when_whole);
        h.requests.clear();
        h.command(Command::CoverFilledPart { command: 91, id });
        h.command(Command::Venue {
            command: 92,
            action: safe_cex_engine::VenueAction::FilledPartsDue,
        });
        let refused = |command: u32| h.result(command).unwrap().clone().unwrap_err();
        assert!(refused(91).contains("own stop already works here"));
        assert!(refused(92).contains("not supported on this venue"));
        assert!(h.requests.is_empty(), "{:?}", h.paths());
    }
}

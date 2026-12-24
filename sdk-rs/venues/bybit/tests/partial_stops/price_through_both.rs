//! TEALSTREET-NEXT-EVZ (2026-12-03 14:43Z, Bybit BTCUSDT long, fast market): a Partial stop
//! drag cancelled the old stop, then the last price known locally stood through both the
//! new and the old trigger. Both were refused without a venue call, leaving a live long with
//! no stop. The put-back is the stop Bybit already held, so Bybit now judges its trigger.
use super::*;

/// A long's Partial stop at 90 dragged to 95 with last and mark at 100; the cancel lands,
/// then `mark`/`last` move before the proof completes. Returns the trading-stop bodies sent,
/// each answered with `answer`.
fn drag_then_move(
    profile: Profile,
    trigger: &str,
    mark: f64,
    last: f64,
    answer: &str,
) -> (Harness, Vec<String>) {
    let mut h = ready(profile);
    seed(&mut h, profile, "Sell", "StopLoss", trigger, false, true);
    let original = h.engine.store().order("partial").unwrap().clone();
    amend(&mut h, Some(95.0), None);
    h.respond(
        profile.cancel_path(),
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"partial"},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#,
    );
    set_reference_prices(&mut h, mark, last);
    confirm_partial_reads(&mut h, profile, &original);
    let mut writes = Vec::new();
    for _ in 0..20 {
        if h.result(91).is_some() {
            break;
        }
        if h.has_request("/v5/position/trading-stop") {
            let request = h.take("/v5/position/trading-stop");
            writes.push(body(&request).to_owned());
            h.reply(request.id, 200, answer);
        } else {
            h.advance(200.0);
        }
    }
    (h, writes)
}

fn command_failure(h: &Harness) -> Option<&safe_cex_engine::VenueError> {
    h.notices.iter().find_map(|notice| match notice {
        safe_cex_engine::Notice::CommandFailed { command: 91, error } => Some(error),
        _ => None,
    })
}

#[test]
fn evz_replay_price_through_both_stops_still_puts_the_old_stop_back() {
    let mut failures = Vec::new();
    for profile in PROFILES {
        for (trigger, mark, last) in [("LastPrice", 100.0, 85.0), ("MarkPrice", 85.0, 100.0)] {
            let shape = format!("{profile:?}/{trigger}");
            let (h, writes) = drag_then_move(profile, trigger, mark, last, OK);
            let [put_back] = writes.as_slice() else {
                failures.push(format!(
                    "{shape}: expected only the put-back: {writes:?} {:?}",
                    h.result(91)
                ));
                continue;
            };
            let put_back: serde_json::Value = serde_json::from_str(put_back).unwrap();
            if put_back["stopLoss"] != "90" || put_back["slTriggerBy"] != trigger {
                failures.push(format!("{shape}: not the exact old stop: {put_back}"));
            }
            match command_failure(&h) {
                Some(error)
                    if error.message.contains("stop is unchanged")
                        && error.message.contains("put back")
                        && error.protection
                            == Some(safe_cex_engine::error::Protection::Restored) => {}
                other => failures.push(format!("{shape}: {other:?}")),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn evz_replay_a_put_back_bybit_refuses_ends_unprotected_without_a_loop() {
    let mut failures = Vec::new();
    for profile in PROFILES {
        let shape = format!("{profile:?}");
        let refused = r#"{"retCode":10001,"retMsg":"PartialStopLoss set for Buy position should lower than base_price LastPrice","result":{}}"#;
        let (h, writes) = drag_then_move(profile, "LastPrice", 100.0, 85.0, refused);
        if writes.len() != 1 || h.has_request("/v5/position/trading-stop") {
            failures.push(format!("{shape}: one put-back and no loop: {writes:?}"));
            continue;
        }
        match command_failure(&h) {
            Some(error)
                if error.message.contains("long position has no stop")
                    && error.message.contains("putting it back failed too")
                    && error.protection
                        == Some(safe_cex_engine::error::Protection::Unprotected) => {}
            other => failures.push(format!("{shape}: {other:?}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Control (EVY): the price through the new stop only puts the old stop back, as before.
#[test]
fn evy_control_price_through_the_new_stop_only_puts_the_old_stop_back() {
    for profile in PROFILES {
        let (h, writes) = drag_then_move(profile, "LastPrice", 100.0, 92.0, OK);
        assert_eq!(writes.len(), 1, "{profile:?}: {writes:?}");
        assert!(
            writes[0].contains(r#""stopLoss":"90""#),
            "{profile:?}: {writes:?}"
        );
        let error = command_failure(&h).expect("presented");
        assert!(
            error.message.contains("would trigger at once"),
            "{profile:?}: {error:?}"
        );
    }
}

//! A REST timestamp refusal re-anchors the signing clock (TEALSTREET-NEXT-F6P); synthetic replies only.
mod support;

use safe_cex_engine::Method;
use serde_json::json;
use support::*;

const TIME: &str = "/api/v2/public/time";
const EXPIRED: &str = r#"{"code":"40008","msg":"Request timestamp expired","data":null}"#;

fn time_reply(server: f64) -> String {
    json!({"code":"00000", "data":{"serverTime":(server as u64).to_string()}}).to_string()
}

fn until_requested(h: &mut Harness, path: &str) -> Option<f64> {
    let from = h.now;
    for _ in 0..200 {
        if h.requests.iter().any(|r| r.url.contains(path)) {
            return Some(h.now - from);
        }
        let (timer, at) = h
            .timers
            .iter()
            .copied()
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        h.timers.retain(|(t, _)| *t != timer);
        h.now = at;
        h.event(safe_cex_engine::Event::TimerFired { timer });
    }
    None
}

fn count(h: &Harness, path: &str) -> usize {
    h.requests.iter().filter(|r| r.url.contains(path)).count()
}

#[test]
fn a_rest_timestamp_refusal_samples_bitgets_clock_once_and_signs_on_it() {
    let mut h = Harness::private_started();
    h.respond("/account/settings", 200, EXPIRED);
    let sample = h.take(TIME);
    assert_eq!(sample.method, Method::Get);
    assert_eq!(
        sample.headers,
        [("X-CHANNEL-API-CODE", "Tealstreet".into())]
    );

    // Another refusal while the sample is out does not send a second one.
    let settings = until_requested(&mut h, "/account/settings");
    assert!(settings.is_some(), "the probe is retried");
    h.respond("/account/settings", 200, EXPIRED);
    assert_eq!(count(&h, TIME), 0);

    let server = (h.now + 90_000.).floor();
    h.reply(sample.id, 200, &time_reply(server));
    assert_eq!(h.engine.signing_clock(h.now).0, server);
    assert!(h.startup_failures.is_empty(), "{:?}", h.startup_failures);
}

#[test]
fn other_rest_refusals_never_sample_the_clock() {
    let mut h = Harness::private_started();
    for body in [
        r#"{"code":"40009","msg":"sign signature error","data":null}"#,
        r#"{"code":"40800","msg":"Request timestamp expired","data":null}"#,
        r#"{"code":"00000","msg":"success","data":"not settings"}"#,
    ] {
        h.respond("/account/settings", 200, body);
        assert_eq!(count(&h, TIME), 0, "{body}");
        until_requested(&mut h, "/account/settings").expect("the probe is retried");
    }
}

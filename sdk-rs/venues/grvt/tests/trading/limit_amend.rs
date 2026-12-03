//! TEAL-241: GRVT amends a limit by cancel-then-place, so what GRVT would refuse
//! after the cancel is refused before it. Live captures: fixtures/limit-amend-probes.json.
use super::*;
use safe_cex_engine::{Outcome, VenueError};

#[derive(Deserialize)]
struct Probes {
    instrument: String,
    mini: String,
    #[serde(rename = "noBand")]
    no_band: NoBand,
    #[serde(rename = "bulkReplaceRefusals")]
    refusals: Vec<Refusal>,
    #[serde(rename = "bulkReplacePostOnlyCross")]
    post_only_cross: Cross,
    #[serde(rename = "bulkReplaceGoneTarget")]
    gone_target: Gone,
}
#[derive(Deserialize)]
struct NoBand {
    #[serde(rename = "postOnlyRested")]
    rested: Vec<Rested>,
}
#[derive(Deserialize)]
struct Rested {
    state: String,
}
#[derive(Deserialize)]
struct Refusal {
    refusal: String,
    #[serde(rename = "originalAfter")]
    original_after: String,
}
#[derive(Deserialize)]
struct Cross {
    replacement: Replacement,
    #[serde(rename = "originalAfter")]
    original_after: serde_json::Value,
}
#[derive(Deserialize)]
struct Replacement {
    state: serde_json::Value,
}
#[derive(Deserialize)]
struct Gone {
    replacement: Rested,
}
fn probes() -> Probes {
    serde_json::from_str(include_str!("../fixtures/limit-amend-probes.json")).unwrap()
}
/// The live mini-ticker reply with its best bid and ask replaced.
fn mini(bid: &str, ask: &str) -> String {
    probes()
        .mini
        .replace(r#""bb":"0.05777""#, &format!(r#""bb":"{bid}""#))
        .replace(r#""ba":"0.05779""#, &format!(r#""ba":"{ask}""#))
}
fn amend(e: &mut Engine<Grvt>, price: Option<f64>, amount: Option<f64>) -> HttpRequest {
    http(
        command(
            e,
            Command::AmendOrder {
                command: 9,
                id: "42".into(),
                price,
                amount,
            },
        ),
        "/order",
    )
}
fn failure(actions: &[Action]) -> VenueError {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 9, error }) => Some(error.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("amend did not fail: {actions:?}"))
}
fn sent(actions: &[Action], suffix: &str) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Http(r) if r.url.ends_with(suffix)))
}
fn assert_unchanged(e: &Engine<Grvt>, actions: &[Action], text: &str) {
    let error = failure(actions);
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(error.message.contains(text), "{}", error.message);
    assert!(
        error
            .message
            .starts_with("Your BTC_USDT_PERP order was not changed: ")
            || error
                .message
                .starts_with("Your DOGE_USDT_PERP order was not changed: "),
        "{}",
        error.message
    );
    assert!(!error.message.ends_with("POST_ONLY_REFUSED"));
    assert!(!sent(actions, "cancel_order") && !sent(actions, "create_order"));
    assert_eq!(e.store().order("42").unwrap().status, OrderStatus::Open);
}

#[test]
fn live_captures_pin_grvts_amend_rules() {
    let probes = probes();
    // No limit-price band: post-only limits from 0.1x to 10x mark all rested.
    assert!(probes.no_band.rested.iter().all(|r| r.state == "OPEN"));
    // Refusals GRVT checks before the book leave the original in place...
    for refusal in &probes.refusals {
        assert!(refusal.refusal.contains(r#""s":400"#));
        assert_eq!(refusal.original_after, "OPEN");
    }
    // ...but a post-only replacement through the book is rejected after the cancel.
    assert_eq!(probes.post_only_cross.replacement.state["s"], "REJECTED");
    assert_eq!(
        probes.post_only_cross.replacement.state["rr"],
        "FAIL_POST_ONLY"
    );
    assert_eq!(probes.post_only_cross.original_after["s"], "CANCELLED");
    // The bulk cancel-replace places its order even when the target is already gone,
    // so it cannot stand in for a modify: an amend still cancels and proves it first.
    assert_eq!(probes.gone_target.replacement.state, "OPEN");
}

#[test]
fn a_post_only_buy_moved_onto_the_best_ask_is_refused_before_the_cancel() {
    for ask in ["110", "109.9", "105"] {
        let mut e = boot();
        seed(&mut e);
        let get = amend(&mut e, Some(110.), None);
        let read = http(reply(&mut e, &get, 200, OPEN), "/lite/v1/mini");
        assert!(read.url.starts_with("https://market-data.grvt.io/"));
        assert_eq!(read.body.as_deref(), Some(r#"{"i":"BTC_USDT_Perp"}"#));
        assert!(
            !read
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("cookie")),
            "the public read carries no session"
        );
        let actions = reply(&mut e, &read, 200, &mini("90", ask));
        assert_unchanged(
            &e,
            &actions,
            &format!("a post-only buy at 110 would meet GRVT's best ask of {ask}"),
        );
    }
}

#[test]
fn a_post_only_sell_moved_onto_the_best_bid_is_refused_before_the_cancel() {
    let mut e = boot();
    seed(&mut e);
    let mut order = e.store().order("42").unwrap().clone();
    order.side = OrderSide::Sell;
    e.store_mut().upsert_order(order);
    let open = OPEN.replace(r#""ib":true"#, r#""ib":false"#);
    let get = amend(&mut e, Some(90.), None);
    let read = http(reply(&mut e, &get, 200, &open), "/lite/v1/mini");
    let actions = reply(&mut e, &read, 200, &mini("90.2", "120"));
    assert_unchanged(
        &e,
        &actions,
        "a post-only sell at 90 would meet GRVT's best bid of 90.2",
    );
}

#[test]
fn a_post_only_move_short_of_the_book_reads_it_then_amends() {
    let mut e = boot();
    seed(&mut e);
    let get = amend(&mut e, Some(110.), None);
    let read = http(reply(&mut e, &get, 200, OPEN), "/lite/v1/mini");
    let cancel = http(
        reply(&mut e, &read, 200, &mini("90", "110.1")),
        "cancel_order",
    );
    let verify = http(reply(&mut e, &cancel, 200, r#"{"r":{"a":true}}"#), "/order");
    let replacement = http(reply(&mut e, &verify, 200, CANCELED), "create_order");
    let o = body(&replacement).o;
    assert_eq!(o.l[0].lp.as_deref(), Some("110"));
    assert!(
        replacement
            .body
            .as_deref()
            .unwrap()
            .contains(r#""po":true"#)
    );
}

#[test]
fn an_unreadable_book_refuses_before_the_cancel() {
    for (status, answer) in [
        (200, mini("90", "0")),
        (200, probes().mini.replace(r#","ba":"0.05779""#, "")),
        (200, r#"{"r":[]}"#.to_owned()),
        (200, "not json".to_owned()),
        (
            500,
            r#"{"c":1002,"m":"Internal Server Error","s":500}"#.to_owned(),
        ),
        (429, r#"{"c":1006,"m":"rate limited","s":429}"#.to_owned()),
    ] {
        let mut e = boot();
        seed(&mut e);
        let get = amend(&mut e, Some(110.), None);
        let read = http(reply(&mut e, &get, 200, OPEN), "/lite/v1/mini");
        let actions = reply(&mut e, &read, status, &answer);
        assert_unchanged(
            &e,
            &actions,
            "GRVT's best prices couldn't be read. Try again.",
        );
    }
}

#[test]
fn a_size_change_or_a_gtc_move_needs_no_book_read() {
    let gtc = OPEN.replace(r#""po":true"#, r#""po":false"#);
    for (price, amount, order) in [(None, Some(2.), OPEN), (Some(110.), None, gtc.as_str())] {
        let mut e = boot();
        seed(&mut e);
        let get = amend(&mut e, price, amount);
        let actions = reply(&mut e, &get, 200, order);
        assert!(!sent(&actions, "/lite/v1/mini"));
        assert!(sent(&actions, "cancel_order"));
    }
}

#[test]
fn a_replacement_below_the_minimum_value_is_refused_before_the_cancel() {
    // The order keeps 0.8 unfilled: 0.8 x 110 = 88 is under a 100 minimum.
    let catalog = CATALOG.replace(r#""qd":6"#, r#""qd":6,"mn":"100""#);
    let (mut e, _) = boot_with_catalog(&catalog);
    seed(&mut e);
    let get = amend(&mut e, Some(110.), None);
    let actions = reply(&mut e, &get, 200, OPEN);
    assert!(!sent(&actions, "/lite/v1/mini"));
    assert_unchanged(
        &e,
        &actions,
        "its new value of 88 is below GRVT's minimum order value of 100",
    );
    // 0.8 x 125 = 100 meets it exactly and goes on to the book read.
    let get = amend(&mut e, Some(125.), None);
    let actions = reply(&mut e, &get, 200, OPEN);
    assert!(sent(&actions, "/lite/v1/mini"));
}

#[test]
fn the_live_doge_rules_refuse_the_captured_losses() {
    // GRVT's own DOGE instrument row (min notional 5, tick 0.00001) and book.
    let probes = probes();
    let instrument = &probes.instrument["{\"r\":".len()..probes.instrument.len() - 1];
    let open = r#"{"r":{"oi":"0x1234","im":false,"ti":"GOOD_TILL_TIME","po":true,"ro":false,"l":[{"i":"DOGE_USDT_Perp","s":"100","lp":"0.052","ib":true}],"m":{"co":"42","ct":"1699999999000000000"},"s1":{"s":"OPEN","ts":["0"],"ut":"1700000000000000000"}}}"#;
    let snapshot = format!(
        r#"{{"r":[{}]}}"#,
        open["{\"r\":".len()..open.len() - 1].replacen('{', r#"{"sa":"9007199254740993","#, 1)
    );
    let (mut e, _, _, _) = boot_capturing_public(
        &format!(r#"{{"r":[{instrument}]}}"#),
        Some(AUTHORIZED),
        &snapshot,
    );
    assert_eq!(e.store().order("42").unwrap().symbol, "DOGE_USDT_PERP");
    // Live 2066: resizing to 50 DOGE at 0.0521 is worth 2.6, under the 5 minimum.
    let get = amend(&mut e, Some(0.0521), Some(50.));
    let actions = reply(&mut e, &get, 200, open);
    assert_unchanged(&e, &actions, "is below GRVT's minimum order value of 5");
    // Live FAIL_POST_ONLY: a buy on the captured best ask (0.05779) would be rejected.
    let get = amend(&mut e, Some(0.05779), None);
    let read = http(reply(&mut e, &get, 200, open), "/lite/v1/mini");
    let actions = reply(&mut e, &read, 200, &probes.mini);
    assert_unchanged(
        &e,
        &actions,
        "a post-only buy at 0.05779 would meet GRVT's best ask of 0.05779",
    );
    // One tick under it rests.
    let get = amend(&mut e, Some(0.05778), None);
    let read = http(reply(&mut e, &get, 200, open), "/lite/v1/mini");
    let actions = reply(&mut e, &read, 200, &probes.mini);
    assert!(sent(&actions, "cancel_order"));
}

/// Amend 42 to a post-only 110 and stop at the live book read.
fn at_book_read(e: &mut Engine<Grvt>) -> HttpRequest {
    let get = amend(e, Some(110.), None);
    http(reply(e, &get, 200, OPEN), "/lite/v1/mini")
}
fn fill_arrives(e: &mut Engine<Grvt>, socket: SocketId) {
    e.handle(
        NOW + 4.,
        Event::WsMessage {
            socket,
            text: execution_frame(),
        },
    );
    drain(e);
}
fn aborted_before_the_cancel(e: &Engine<Grvt>, actions: &[Action]) {
    let error = failure(actions);
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(error.message.contains("execution"), "{}", error.message);
    assert!(!sent(actions, "cancel_order") && !sent(actions, "create_order"));
    assert_eq!(e.store().order("42").unwrap().status, OrderStatus::Open);
}

#[test]
fn a_fill_during_the_book_read_aborts_before_the_cancel() {
    let (mut e, socket) = authenticated();
    seed(&mut e);
    let read = at_book_read(&mut e);
    fill_arrives(&mut e, socket);
    let actions = reply(&mut e, &read, 200, &mini("90", "110.1"));
    aborted_before_the_cancel(&e, &actions);
}

#[test]
fn a_fill_before_the_cancels_authentication_resend_aborts_it() {
    let (mut e, socket) = authenticated();
    seed(&mut e);
    let read = at_book_read(&mut e);
    let cancel = http(
        reply(&mut e, &read, 200, &mini("90", "110.1")),
        "cancel_order",
    );
    // The fill lands while the cancel is in flight; its 401 is resent after a login.
    fill_arrives(&mut e, socket);
    let login = http(
        reply(&mut e, &cancel, 401, r#"{"c":1000,"m":"expired"}"#),
        "auth/api_key/login",
    );
    e.handle(
        NOW + 5.,
        Event::HttpResponse {
            request: login.id,
            response: Response {
                status: 200,
                headers: "Set-Cookie: gravity=renewed-session; Path=/\nX-Grvt-Account-Id: renewed-account",
                body: r#"{"sub_account_id":"9007199254740993"}"#,
            },
        },
    );
    let actions: Vec<_> = drain(&mut e).collect();
    aborted_before_the_cancel(&e, &actions);
}

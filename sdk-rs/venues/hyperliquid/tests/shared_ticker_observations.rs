mod support;
use safe_cex_engine::model::StopTriggerType::MarkPrice;
use safe_cex_engine::protective_amend::fresh_reference;
use safe_cex_engine::{PublicFeedPolicy, PublicFeedUpdate};

#[test]
fn shared_source_provenance_cannot_replace_local_mark_receipts() {
    let (mut e, _, _) = support::ready_with_policy("disabled", PublicFeedPolicy::Shared);
    let update = |mark, observed| {
        serde_json::from_str::<PublicFeedUpdate>(
        &format!(r#"{{"tickers":[{{"symbol":"BTC-PERP","mark":{mark},"observedAt":[null,{observed},null]}}]}}"#)
    ).unwrap()
    };
    e.apply_public_feed(2_000., update(101., 1_900.)).unwrap();
    assert_eq!(
        e.store().reference_seen_at("BTC-PERP", MarkPrice),
        Some(2_000.)
    );
    assert_eq!(
        fresh_reference(e.store(), "BTC-PERP", MarkPrice, 2_000.),
        Some(101.)
    );
    assert_eq!(source_mark(&mut e, 2_000.), 1_900.);
    e.apply_public_feed(8_000., update(101., 7_900.)).unwrap();
    assert_eq!(
        e.store().reference_seen_at("BTC-PERP", MarkPrice),
        Some(2_000.)
    );
    assert_eq!(
        fresh_reference(e.store(), "BTC-PERP", MarkPrice, 8_000.),
        None
    );
    assert_eq!(source_mark(&mut e, 8_000.), 7_900.);
    e.apply_public_feed(14_000., update(101., 7_900.)).unwrap();
    assert_eq!(
        e.store().reference_seen_at("BTC-PERP", MarkPrice),
        Some(2_000.)
    );
    assert_eq!(
        fresh_reference(e.store(), "BTC-PERP", MarkPrice, 14_000.),
        None
    );
    assert_eq!(source_mark(&mut e, 20_000.), 7_900.);
    assert_eq!(
        e.store().reference_seen_at("BTC-PERP", MarkPrice),
        Some(2_000.)
    );
    e.apply_public_feed(
        20_000.,
        serde_json::from_str(r#"{"tickers":[{"symbol":"BTC-PERP","mark":102}]}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(
        e.store().reference_seen_at("BTC-PERP", MarkPrice),
        Some(20_000.),
        "an older producer retains changed-value dating"
    );
    e.apply_public_feed(
        26_000.,
        serde_json::from_str(r#"{"tickers":[{"symbol":"BTC-PERP","mark":102}]}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(
        fresh_reference(e.store(), "BTC-PERP", MarkPrice, 26_000.),
        None,
        "missing time never refreshes an unchanged value"
    );
}

type Engine = safe_cex_engine::Engine<safe_cex_venue_hyperliquid::Hyperliquid>;

/// A feed that delivered mark 101 at 2,000 and then died.
fn with_dead_feed() -> (Engine, safe_cex_engine::SocketId) {
    let (mut e, socket, _) = support::ready_with_policy("disabled", PublicFeedPolicy::Shared);
    deliver(&mut e, 2_000., 101.);
    (e, socket)
}

fn deliver(e: &mut Engine, at: f64, mark: f64) {
    let update = format!(r#"{{"tickers":[{{"symbol":"BTC-PERP","mark":{mark}}}]}}"#);
    e.apply_public_feed(at, serde_json::from_str(&update).unwrap())
        .unwrap();
}

/// A venue REST read at `at` writes every ticker, with this mark; the feed's price is put back after.
fn rest_write(e: &mut Engine, socket: safe_cex_engine::SocketId, at: f64, mark: f64) {
    support::message(e, socket, at, r#"{"channel":"pong"}"#);
    let mut seed = e.store().tickers().to_vec();
    let row = seed.iter_mut().find(|row| row.symbol == "BTC-PERP");
    row.unwrap().mark = mark;
    e.store_mut().set_tickers(seed);
    support::message(e, socket, at, r#"{"channel":"pong"}"#);
}

fn mark(e: &Engine) -> (f64, Option<f64>) {
    (
        e.store().ticker("BTC-PERP").unwrap().mark,
        e.store().reference_seen_at("BTC-PERP", MarkPrice),
    )
}

#[test]
fn a_price_put_back_after_a_rest_write_keeps_its_age() {
    let (mut e, socket) = with_dead_feed();
    for at in [3_000., 6_500.] {
        rest_write(&mut e, socket, at, 99.);
        assert_eq!(mark(&e), (101., Some(2_000.)), "written at {at}");
    }
    assert_eq!(
        fresh_reference(e.store(), "BTC-PERP", MarkPrice, 7_000.),
        Some(101.)
    );
    assert_eq!(
        fresh_reference(e.store(), "BTC-PERP", MarkPrice, 7_001.),
        None,
        "a dead feed's mark is stale 5 s after the feed's last change, whatever REST wrote"
    );
}

#[test]
fn a_dead_feeds_price_never_replaces_a_newer_rest_price() {
    let (mut e, socket) = with_dead_feed();
    rest_write(&mut e, socket, 20_000., 99.);
    assert_eq!(mark(&e), (99., Some(20_000.)));
    support::message(&mut e, socket, 30_000., r#"{"channel":"pong"}"#);
    assert_eq!(mark(&e), (99., Some(20_000.)));
    assert_eq!(
        fresh_reference(e.store(), "BTC-PERP", MarkPrice, 30_000.),
        None
    );
    // the list a feed repeats on a reconnect proves nothing; its next change does
    deliver(&mut e, 31_000., 101.);
    assert_eq!(mark(&e), (99., Some(20_000.)));
    deliver(&mut e, 32_000., 103.);
    assert_eq!(mark(&e), (103., Some(32_000.)));
}

fn source_mark(
    e: &mut safe_cex_engine::Engine<safe_cex_venue_hyperliquid::Hyperliquid>,
    now: f64,
) -> f64 {
    let row = e
        .store()
        .tickers()
        .iter()
        .position(|ticker| ticker.symbol == "BTC-PERP")
        .unwrap();
    let frame = e.snapshot_frame(now);
    let (_, bytes) = safe_cex_engine::wire::sections(frame)
        .find(|(kind, _)| *kind == safe_cex_engine::wire::section::TICKER_OBSERVATIONS)
        .unwrap();
    f64::from_le_bytes(bytes[row * 32 + 16..row * 32 + 24].try_into().unwrap())
}

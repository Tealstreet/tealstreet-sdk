//! A cancel of an order whose row a snapshot dropped while it was open still reaches
//! Crypto.com, by the row's kept copy and on its own path (AGT-394, TEAL-289). A rowless
//! id with no copy is refused unsent and never guessed onto a symbol (TEAL-23).
mod support;
use safe_cex_engine::{Action, Command, Engine, Event, Notice, Outcome, VenueError};
use safe_cex_venue_cryptocom::Cryptocom;
use support::*;

const LIMIT_ID: &str = "9007199254740993";
const STOP_ID: &str = "9007199254740994";
const NOT_FOUND: &str = r#"{"code":40401,"message":"NOT_FOUND"}"#;
const CANCELLED: &str = r#"{"code":0}"#;

fn stop() -> String {
    ORDER
        .replace(LIMIT_ID, STOP_ID)
        .replace("\"client_oid\":\"caller\",", "")
        .replace("LIMIT", "STOP_LOSS")
        .replace("\"limit_price\":\"90\"", "\"ref_price\":\"80\"")
}

fn list(rows: &[&str]) -> String {
    format!(
        "{{\"code\":0,\"result\":{{\"data\":[{}]}}}}",
        rows.join(",")
    )
}

/// A loaded engine listing the BTCUSD-PERP limit and the advanced stop.
fn listed() -> Harness {
    let mut h = Harness::new();
    h.reply("get-positions", EMPTY);
    h.reply("user-balance", BALANCE);
    h.reply("private/get-open-orders", &list(&[ORDER]));
    h.reply("advanced/get-open-orders", &list(&[&stop()]));
    assert!(h.engine.store().order(LIMIT_ID).is_some());
    assert!(h.engine.store().order(STOP_ID).is_some());
    h.actions.clear();
    h.failures.clear();
    h
}

/// `listed()` after a snapshot without either row dropped them.
fn dropped() -> Harness {
    let mut h = listed();
    h.engine.store_mut().set_orders(vec![]);
    assert!(h.engine.store().order(LIMIT_ID).is_none());
    assert!(h.engine.store().lost_order(LIMIT_ID).is_some());
    assert!(h.engine.store().lost_order(STOP_ID).is_some());
    h.collect();
    h.actions.clear();
    h
}

fn page(frames: &[&[u8]]) -> Harness {
    let mut engine: Engine<Cryptocom> = fixture::engine(Harness::options());
    engine.set_frame_fed().unwrap();
    let mut h = Harness {
        engine,
        actions: vec![],
        failures: vec![],
        now: 1_610_000_000_000.0,
    };
    h.engine.start(h.now);
    h.collect();
    h.reply("public/get-instruments", INSTRUMENTS);
    for frame in frames {
        h.engine.apply_frame(h.now, frame, true).unwrap();
    }
    h.collect();
    h.actions.clear();
    h
}

fn cancel(h: &mut Harness, command: u32, id: &str) {
    h.event(Event::Command(Command::CancelOrders {
        command,
        ids: vec![id.into()],
    }));
}

fn failure(h: &Harness, command: u32) -> &VenueError {
    h.actions
        .iter()
        .rev()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command => {
                Some(error)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("command {command} did not fail: {:?}", h.actions))
}

fn done(h: &Harness, command: u32) -> bool {
    h.actions.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandDone { command: id, .. }) if *id == command),
    )
}

fn cancels(h: &Harness) -> usize {
    h.actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains("cancel-order")))
        .count()
}

fn advance(h: &mut Harness, ms: f64) {
    h.now += ms;
    while let Some(index) = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms <= h.now))
    {
        let Action::SetTimer { timer, .. } = h.actions.remove(index) else {
            unreachable!()
        };
        h.event(Event::TimerFired { timer });
    }
}

fn params(request: &safe_cex_engine::HttpRequest) -> serde_json::Value {
    let body: serde_json::Value =
        serde_json::from_str(request.body.as_deref().expect("a signed body")).unwrap();
    body["params"].clone()
}

#[test]
fn a_dropped_open_limit_is_cancelled_on_its_own_symbol() {
    let mut h = dropped();
    cancel(&mut h, 7, LIMIT_ID);
    let request = h.http("private/cancel-order");
    assert_eq!(
        params(&request),
        serde_json::json!({"instrument_name":"BTCUSD-PERP","order_id":LIMIT_ID})
    );
    h.respond(&request, CANCELLED);
    advance(&mut h, 50.0);
    assert!(done(&h, 7), "{:?}", h.actions);
    assert!(h.engine.store().lost_order(LIMIT_ID).is_none());
}

/// A stop's kept copy is an advanced order: it goes by the advanced path, as a
/// listed stop's cancel does, with no instrument.
#[test]
fn a_dropped_stop_is_cancelled_by_the_advanced_path() {
    let mut h = dropped();
    cancel(&mut h, 7, STOP_ID);
    let request = h.http("private/advanced/cancel-order");
    assert_eq!(params(&request), serde_json::json!({"order_id":STOP_ID}));
    h.respond(&request, CANCELLED);
    advance(&mut h, 50.0);
    assert!(done(&h, 7), "{:?}", h.actions);
    assert!(h.engine.store().lost_order(STOP_ID).is_none());
}

/// Crypto.com's 40401 NOT_FOUND answers a kept copy's cancel exactly as it answers a
/// listed row's, and ends the copy.
#[test]
fn a_dropped_row_the_venue_no_longer_has_ends_its_copy() {
    let mut listed = listed();
    cancel(&mut listed, 7, LIMIT_ID);
    let request = listed.http("private/cancel-order");
    listed.respond(&request, NOT_FOUND);
    advance(&mut listed, 50.0);
    let expected = failure(&listed, 7).clone();

    let mut h = dropped();
    cancel(&mut h, 7, LIMIT_ID);
    let request = h.http("private/cancel-order");
    h.respond(&request, NOT_FOUND);
    advance(&mut h, 50.0);
    let error = failure(&h, 7);
    assert_eq!(error.outcome, expected.outcome);
    assert_eq!(error.message, expected.message);
    assert!(h.engine.store().lost_order(LIMIT_ID).is_none());
    assert!(h.engine.store().order(LIMIT_ID).is_none());
}

/// An unknown cancel of a kept copy is never resent: the copy stays for the census.
#[test]
fn an_unknown_cancel_of_a_dropped_row_is_not_resent() {
    let mut h = dropped();
    cancel(&mut h, 7, LIMIT_ID);
    let request = h.http("private/cancel-order");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "connection reset",
    });
    advance(&mut h, 50.0);
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown));
    advance(&mut h, 30_000.0);
    assert_eq!(cancels(&h), 0, "never resent: {:?}", h.actions);
    assert!(h.engine.store().lost_order(LIMIT_ID).is_some());
}

#[test]
fn a_rowless_id_with_no_copy_is_refused_unsent_and_says_so_plainly() {
    let mut h = listed();
    cancel(&mut h, 9, "77");
    assert_eq!(cancels(&h), 0, "{:?}", h.actions);
    let error = failure(&h, 9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Order 77 isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
    );
}

/// The page engine drops a row when a later source snapshot omits it; the user's
/// cancel of the row it still shows reaches Crypto.com.
#[test]
fn a_page_engine_cancels_a_row_a_later_snapshot_dropped() {
    let mut source = listed();
    let with = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().set_orders(vec![]);
    let without = source.engine.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&with, &without]);
    assert!(page.engine.store().order(LIMIT_ID).is_none());
    cancel(&mut page, 7, LIMIT_ID);
    let request = page.http("private/cancel-order");
    assert_eq!(
        params(&request),
        serde_json::json!({"instrument_name":"BTCUSD-PERP","order_id":LIMIT_ID})
    );
}

/// A source snapshot without its orders leaves the page engine with none loaded: a
/// rowless id is "still loading", not "not found". A row it dropped on the way still
/// reaches Crypto.com from its kept copy.
#[test]
fn a_page_engine_without_its_sources_orders_says_they_are_still_loading() {
    let mut source = listed();
    let with = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().reset_account();
    let unloaded = source.engine.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&with, &unloaded]);
    assert!(!page.engine.store().loaded().orders);
    cancel(&mut page, 9, "77");
    assert_eq!(cancels(&page), 0, "{:?}", page.actions);
    let error = failure(&page, 9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Open orders are still loading, so order 77 wasn’t cancelled. Try again in a moment."
    );
    cancel(&mut page, 10, LIMIT_ID);
    page.http("private/cancel-order");
}

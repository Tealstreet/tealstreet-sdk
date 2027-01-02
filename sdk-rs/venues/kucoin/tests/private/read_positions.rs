//! `readPositions`: success only after a read issued after the command commits (TEAL-1537).
use super::*;
use safe_cex_engine::error::{ErrorKind, Outcome};
use safe_cex_engine::{Notice, VenueAction, VenueError};

const POSITIONS: &str = "/api/v1/positions";
const FLAT: &str = r#"{"code":"200000","data":[]}"#;

fn list(rows: &str) -> String {
    format!(r#"{{"code":"200000","data":[{rows}]}}"#)
}
fn read(h: &mut Harness, command: u32) {
    h.event(Event::Command(Command::Venue {
        command,
        action: VenueAction::ReadPositions,
    }));
}
fn reads(h: &Harness) -> usize {
    h.actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains(POSITIONS)))
        .count()
}
fn done(h: &Harness, id: u32) -> Option<Result<String, VenueError>> {
    h.actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command, result }) if *command == id => {
            Some(Ok(result.clone()))
        }
        Action::Notice(Notice::CommandFailed { command, error }) if *command == id => {
            Some(Err(error.clone()))
        }
        _ => None,
    })
}
fn answer(h: &Harness, id: u32) -> String {
    match done(h, id) {
        Some(Ok(result)) => result,
        other => panic!("expected an answer for {id}: {other:?}"),
    }
}
fn failure(h: &Harness, id: u32) -> VenueError {
    match done(h, id) {
        Some(Err(error)) => error,
        other => panic!("expected a failure for {id}: {other:?}"),
    }
}
const NONE_OPEN: &str = r#"{"skipped":[],"open":[]}"#;

#[test]
fn a_read_issued_after_the_command_answers_it() {
    let mut h = Harness::new();
    h.ready();
    read(&mut h, 40);
    assert_eq!(reads(&h), 1);
    assert!(done(&h, 40).is_none());
    h.reply(
        POSITIONS,
        &list(&POSITION.replace("1610000000000", "1610000000100")),
    );
    let open = answer(&h, 40);
    assert!(
        open.starts_with(r#"{"skipped":[],"open":[{"symbol":"BTCUSDT","side":"long","#),
        "{open}"
    );

    read(&mut h, 41);
    h.reply(POSITIONS, FLAT);
    assert_eq!(answer(&h, 41), NONE_OPEN);
    assert!(h.engine.store().positions().is_empty());
}

#[test]
fn a_read_already_out_is_followed_by_a_new_one() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    assert_eq!(reads(&h), 1);
    read(&mut h, 42);
    assert_eq!(reads(&h), 1, "one positions read at a time");
    h.reply(POSITIONS, FLAT);
    assert!(done(&h, 42).is_none(), "the older read cannot answer");
    assert_eq!(reads(&h), 1, "a new read follows");
    h.reply(POSITIONS, FLAT);
    assert_eq!(answer(&h, 42), NONE_OPEN);
}

#[test]
fn a_failed_read_fails_the_command_and_proves_nothing() {
    for (body, code) in [
        (
            r#"{"code":"429000","msg":"Too Many Requests"}"#,
            Some("429000"),
        ),
        (r#"{"code":"200000","data":null}"#, None),
        (r#"{"code":"200000"}"#, None),
        ("not json", None),
    ] {
        let mut h = Harness::new();
        h.ready();
        read(&mut h, 43);
        for _ in 0..3 {
            assert!(done(&h, 43).is_none(), "{body}");
            h.reply(POSITIONS, body);
        }
        let error = failure(&h, 43);
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{body}");
        if let Some(code) = code {
            assert_eq!(error.venue_code.as_deref(), Some(code), "{}", error.message);
        }
        assert_eq!(h.engine.store().positions().len(), 1, "{body}");
        assert!(!h.engine.store().positions_complete(), "{body}");
    }
}

#[test]
fn a_lost_connection_fails_the_command() {
    let mut h = Harness::new();
    h.ready();
    read(&mut h, 44);
    for _ in 0..3 {
        assert!(done(&h, 44).is_none());
        let request = h.http(POSITIONS);
        h.event(Event::HttpFailed {
            request: request.id,
            error: "connection lost",
        });
    }
    assert_eq!(failure(&h, 44).outcome, Some(Outcome::NotSent));
    assert!(!h.engine.store().positions_complete());

    // The next command asks again and is answered.
    read(&mut h, 45);
    h.reply(POSITIONS, FLAT);
    assert_eq!(answer(&h, 45), NONE_OPEN);
}

#[test]
fn a_row_that_cannot_be_read_is_never_flat() {
    let mut rows = vec![r#"{"currentQty":{}}"#.to_owned()];
    for size in ["null", r#""""#, r#""lots""#, "{}"] {
        rows.push(POSITION.replace("\"currentQty\":10", &format!("\"currentQty\":{size}")));
    }
    for row in &rows {
        let mut h = Harness::new();
        h.ready();
        read(&mut h, 46);
        h.reply(POSITIONS, &list(row));
        let error = failure(&h, 46);
        assert!(error.message.contains("could not be read"), "{error:?}");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert_eq!(h.engine.store().positions().len(), 1, "{row}");
        assert!(!h.engine.store().positions_complete(), "{row}");
    }
}

#[test]
fn an_event_whose_size_cannot_be_read_closes_nothing() {
    for size in ["null", r#""""#, r#""lots""#] {
        let mut h = Harness::new();
        h.ready();
        let held = h.engine.store().positions()[0].contracts;
        read(&mut h, 50);
        let event = POSITION
            .replace("\"currentQty\":10", &format!("\"currentQty\":{size}"))
            .replace("1610000000000", "1610000000100");
        h.ws("/contract/position:XBTUSDTM", &event);
        assert_eq!(h.engine.store().positions()[0].contracts, held, "{size}");

        // The list asked for before the event does not answer; the next one does.
        h.reply(POSITIONS, FLAT);
        assert!(done(&h, 50).is_none(), "{size}");
        h.advance(500.0);
        h.reply(POSITIONS, FLAT);
        assert_eq!(answer(&h, 50), NONE_OPEN, "{size}");
    }
}

#[test]
fn a_position_outside_the_catalogue_is_named() {
    let mut h = Harness::with_markets(PARTIAL_MARKETS);
    h.ready();
    read(&mut h, 47);
    h.reply(POSITIONS, &list(&POSITION.replace("XBTUSDTM", "ETHUSDCM")));
    assert_eq!(answer(&h, 47), r#"{"skipped":["ETHUSDCM"],"open":[]}"#);
}

#[test]
fn a_list_an_event_overtook_is_followed_by_a_new_one() {
    // A full row, and one KuCoin sends without what a new position needs.
    for event in [
        POSITION.replace("1610000000000", "1610000000100"),
        r#"{"symbol":"XBTUSDTM","currentQty":-3,"currentTimestamp":1610000000100}"#.to_owned(),
    ] {
        let mut h = Harness::new();
        h.ready();
        read(&mut h, 48);
        h.reply(POSITIONS, FLAT);
        assert_eq!(answer(&h, 48), NONE_OPEN);

        read(&mut h, 49);
        h.ws("/contract/position:XBTUSDTM", &event);
        h.reply(POSITIONS, FLAT);
        assert!(done(&h, 49).is_none(), "{event}");
        h.advance(500.0);
        assert!(reads(&h) >= 1, "a new read follows");
        h.reply(POSITIONS, FLAT);
        assert_eq!(answer(&h, 49), NONE_OPEN);
    }
}

#[test]
fn a_row_the_engine_holds_closed_is_not_reported_flat() {
    let mut h = Harness::new();
    h.ready();
    let closed = POSITION
        .replace("\"currentQty\":10", "\"currentQty\":0")
        .replace("1610000000000", "1610000000500");
    h.ws("/contract/position:XBTUSDTM", &closed);
    assert!(h.engine.store().positions().is_empty());
    read(&mut h, 50);
    h.reply(POSITIONS, &list(POSITION));
    assert!(done(&h, 50).is_none(), "KuCoin still lists it");
    h.advance(500.0);
    h.reply(POSITIONS, FLAT);
    assert_eq!(answer(&h, 50), NONE_OPEN);
}

#[test]
fn before_the_account_loads_nothing_is_sent() {
    let mut h = Harness::with_engine(
        MARKET,
        support::credentials::engine(
            Options {
                key: Some("key".into()),
                secret: Some("secret".into()),
                passphrase: Some("passphrase".into()),
                ..Default::default()
            },
            Kucoin::new,
        ),
    );
    // The first list is still out: only one asked for after the command answers.
    read(&mut h, 51);
    h.reply(POSITIONS, FLAT);
    assert!(done(&h, 51).is_none());
    h.reply(POSITIONS, FLAT);
    assert_eq!(answer(&h, 51), NONE_OPEN);

    let mut keyless = support::credentials::engine(Options::default(), Kucoin::new);
    keyless.start(h.now);
    keyless.handle(
        h.now,
        Event::Command(Command::Venue {
            command: 52,
            action: VenueAction::ReadPositions,
        }),
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut keyless, h.now);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains(POSITIONS)))
    );
    assert!(actions.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 52, error })
            if error.kind != Some(ErrorKind::Unsupported))));
}

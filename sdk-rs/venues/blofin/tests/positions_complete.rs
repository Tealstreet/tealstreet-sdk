//! When the positions list is proven whole (TEAL-1252). A consumer treats a missing row on a
//! complete list as a flat side, so a list nothing proved whole must never say so.
#![allow(dead_code)]
mod support;
use safe_cex_engine::{Action, Event};
use support::*;

const POSITIONS: &str = "account/positions";
const BALANCES: &str = "asset/balances";
const WALLET: &str = r#"{"code":"0","data":[{"currency":"USDT","balance":"1000"}]}"#;

fn leg(side: &str, size: &str) -> String {
    POSITION
        .replace(
            r#""positionSide":"net""#,
            &format!(r#""positionSide":"{side}""#),
        )
        .replace(r#""positions":"4""#, &format!(r#""positions":"{size}""#))
}
fn list(rows: &[String]) -> String {
    format!(r#"{{"code":"0","data":[{}]}}"#, rows.join(","))
}
fn push(rows: &[String]) -> String {
    format!(
        r#"{{"arg":{{"channel":"positions"}},"data":[{}]}}"#,
        rows.join(",")
    )
}
fn asked(h: &Harness) -> bool {
    h.pending
        .iter()
        .any(|r| r.url.contains(POSITIONS) || r.url.contains(BALANCES))
}
fn answer(h: &mut Harness, rows: &[String]) {
    h.reply(POSITIONS, &list(rows));
    h.reply(BALANCES, WALLET);
}
fn complete(h: &Harness) -> bool {
    h.e.store().positions_complete()
}
fn sides(h: &Harness) -> Vec<String> {
    h.e.store()
        .positions()
        .iter()
        .map(|p| p.id.clone())
        .collect()
}
fn settings(h: &mut Harness, mode: &str) {
    h.reply(
        "margin-mode",
        r#"{"code":"0","data":{"marginMode":"cross"}}"#,
    );
    h.reply("position-mode", &format!(r#"{{"code":"0","data":{mode}}}"#));
}
const HEDGE: &str = r#"{"positionMode":"long_short_mode","multiPosition":"false"}"#;
const MULTI: &str = r#"{"positionMode":"long_short_mode","multiPosition":"true"}"#;

/// Logged in, every read answered with `rows`.
fn started(mode: &str, rows: &[String]) -> Harness {
    started_on(Harness::new(), mode, rows)
}
fn started_on(mut h: Harness, mode: &str, rows: &[String]) -> Harness {
    settings(&mut h, mode);
    h.open_private();
    for _ in 0..4 {
        if h.pending.iter().any(|r| r.url.contains(POSITIONS)) {
            answer(&mut h, rows);
        }
        if !complete(&h) {
            fire_reread(&mut h);
        }
    }
    h.pending.clear();
    h
}
/// Fire the last armed short re-read timer, if there is one.
fn fire_reread(h: &mut Harness) -> bool {
    let at = h.now + 500.0;
    let timer = h.actions.iter().rev().find_map(|a| match a {
        Action::SetTimer { timer, at_ms } if *at_ms == at => Some(*timer),
        _ => None,
    });
    if let Some(timer) = timer {
        h.now = at;
        h.handle(at, Event::TimerFired { timer });
        h.collect();
    }
    timer.is_some()
}

#[test]
fn a_full_read_proves_the_list_flat_or_open() {
    assert!(complete(&started(HEDGE, &[])));
    assert!(complete(&started(HEDGE, &[leg("long", "4")])));
}

#[test]
fn a_flat_hedge_accounts_first_entry_keeps_the_list_proven() {
    let mut h = started(HEDGE, &[]);
    let proofs = h.e.store().positions_undated();
    // BloFin repeats the whole list on every change and every two seconds.
    for size in ["1", "1", "2"] {
        h.ws(&push(&[leg("long", size)]));
        assert!(complete(&h));
        assert_eq!(sides(&h), ["BTCUSDT:long"]);
    }
    h.ws(&push(&[leg("short", "-1"), leg("long", "2")]));
    assert!(complete(&h));
    assert_eq!(h.e.store().positions().len(), 2);
    // A box ends a trade it never saw on a later proof, so a push must not pass for one.
    assert_eq!(h.e.store().positions_undated(), proofs);
}

#[test]
fn a_push_alone_never_proves_the_list() {
    let mut h = Harness::new();
    settings(&mut h, HEDGE);
    h.open_private();
    h.ws(&push(&[]));
    assert!(!complete(&h));
    h.ws(&push(&[leg("long", "1")]));
    assert!(!complete(&h));
}

#[test]
fn a_position_missing_from_a_push_waits_for_a_read_to_prove_it_closed() {
    let mut h = started(HEDGE, &[leg("long", "2"), leg("short", "-1")]);
    h.ws(&push(&[leg("long", "2")]));
    assert!(!complete(&h), "left out is not yet closed");
    assert!(asked(&h), "a read is asked at once");
    // The same push again leaves nothing out of the new table, and still proves nothing.
    h.ws(&push(&[leg("long", "2")]));
    assert!(!complete(&h));
    answer(&mut h, &[leg("long", "2")]);
    assert!(!complete(&h), "that read was overtaken");
    assert!(fire_reread(&mut h), "so another follows");
    answer(&mut h, &[leg("long", "2")]);
    assert!(complete(&h));
    assert_eq!(sides(&h), ["BTCUSDT:long"]);
}

#[test]
fn a_position_a_push_names_at_zero_is_closed() {
    let mut h = started(HEDGE, &[leg("long", "2")]);
    h.ws(&push(&[leg("long", "0")]));
    assert!(complete(&h));
    assert!(sides(&h).is_empty());
}

#[test]
fn a_push_with_a_row_it_cannot_place_ends_the_proof() {
    let unreadable = leg("long", "bad");
    let nameless = r#"{"positions":"1"}"#.to_owned();
    let unlisted = leg("long", "1").replace("BTC-USDT", "NEW-USDT");
    for bad in [unreadable, nameless, unlisted] {
        let mut h = started(HEDGE, &[]);
        h.ws(&push(&[leg("short", "-1"), bad.clone()]));
        assert!(!complete(&h), "{bad}");
        h.ws(&push(&[leg("short", "-1")]));
        assert!(
            !complete(&h),
            "a later clean push does not repair it: {bad}"
        );
    }
    let mut h = started(HEDGE, &[]);
    h.ws(r#"{"arg":{"channel":"positions"}}"#);
    assert!(!complete(&h), "a push without its list");
}

#[test]
fn a_clean_reads_rows_leave_the_proof_until_it_is_answered() {
    let mut h = started(HEDGE, &[leg("long", "2")]);
    tick(&mut h);
    h.reply(POSITIONS, &list(&[leg("long", "2")]));
    assert!(complete(&h), "its balance half is still out");
    h.ws(&push(&[leg("long", "2")]));
    h.reply(BALANCES, WALLET);
    assert!(complete(&h), "a push that overtook it keeps the proof");
}

#[test]
fn a_failed_or_partial_read_ends_the_proof() {
    for (positions, balances) in [
        ("not json".to_owned(), None),
        (list(&[leg("long", "bad")]), None),
        (list(&[leg("long", "2")]), Some("not json")),
        (
            list(&[leg("long", "2").replace("BTC-USDT", "NEW-USDT")]),
            Some(WALLET),
        ),
    ] {
        let mut h = started(HEDGE, &[]);
        tick(&mut h);
        h.reply(POSITIONS, &positions);
        if let Some(balances) = balances {
            h.reply(BALANCES, balances);
        }
        assert!(!complete(&h), "{positions} {balances:?}");
        h.ws(&push(&[]));
        assert!(!complete(&h), "a push does not repair it");
    }
}

#[test]
fn a_reconnect_ends_the_proof_until_a_later_read_finishes() {
    let mut h = started(HEDGE, &[leg("long", "2")]);
    tick(&mut h);
    let early = h.take(POSITIONS);
    h.reconnect_private();
    assert!(!complete(&h), "the socket is down");
    h.respond(early, &list(&[leg("long", "2")]));
    h.reply(BALANCES, WALLET);
    assert!(!complete(&h), "asked before the drop");
    let socket = h.private;
    h.handle(
        h.now,
        Event::WsMessage {
            socket,
            text: r#"{"event":"login","code":"0"}"#,
        },
    );
    h.collect();
    assert!(!complete(&h), "logged in again, nothing read yet");
    h.ws(&push(&[leg("long", "2")]));
    assert!(!complete(&h));
    for _ in 0..3 {
        if h.pending.iter().any(|r| r.url.contains(POSITIONS)) {
            answer(&mut h, &[leg("long", "2")]);
        }
        if !complete(&h) {
            assert!(fire_reread(&mut h), "an unproven list is read again");
        }
    }
    assert!(complete(&h));
}

/// With BloFin's Multi-Position switch on, one message may hold one of several positions.
#[test]
fn a_multi_position_accounts_push_proves_nothing() {
    let mut h = started(MULTI, &[]);
    assert!(complete(&h));
    h.ws(&push(&[leg("long", "1")]));
    assert!(!complete(&h));
}

/// The ten-second account read.
fn tick(h: &mut Harness) {
    h.pending.clear();
    let timer = h.tick;
    h.handle(10_000.0, Event::TimerFired { timer });
    h.collect();
    assert!(h.pending.iter().any(|r| r.url.contains(POSITIONS)));
}

fn unlisted(id: &str, size: &str) -> String {
    leg("long", size).replace("BTC-USDT", id)
}
fn names(h: &Harness) -> String {
    h.e.store().positions_complete_except().join(",")
}

/// A position on a market the SDK does not list never completes the list, but the list says so by
/// name and still speaks for every other market (TEAL-1258).
#[test]
fn a_push_repeating_a_named_position_keeps_the_rest_of_the_list_proven() {
    let mut h = started(HEDGE, &[unlisted("NEW-USDT", "3")]);
    assert_eq!(names(&h), "NEW-USDT");
    assert!(h.e.store().positions_complete_for("BTCUSDT"), "flat");
    // The first entry on a listed market, and a changed size on the one that is not.
    for size in ["3", "5"] {
        h.ws(&push(&[unlisted("NEW-USDT", size), leg("long", "1")]));
        assert_eq!(names(&h), "NEW-USDT");
        assert!(!complete(&h) && !asked(&h));
        assert_eq!(sides(&h), ["BTCUSDT:long"]);
    }
    // A routine read of the same list never drops the proof on its way in.
    tick(&mut h);
    let rows = [unlisted("NEW-USDT", "5"), leg("long", "1")];
    h.reply(POSITIONS, &list(&rows));
    assert_eq!(names(&h), "NEW-USDT", "its balance half is still out");
    h.reply(BALANCES, WALLET);
    assert_eq!(names(&h), "NEW-USDT");
}

#[test]
fn a_named_position_that_ends_or_a_new_one_waits_for_a_read() {
    let held = [unlisted("NEW-USDT", "3")];
    for (rows, after) in [
        (vec![], ""),
        (vec![unlisted("NEW-USDT", "0")], ""),
        (
            vec![unlisted("NEW-USDT", "3"), unlisted("ODD-USDT", "1")],
            "NEW-USDT,ODD-USDT",
        ),
    ] {
        let mut h = started(HEDGE, &held);
        h.ws(&push(&rows));
        assert!(!complete(&h), "a push never completes the list");
        assert_eq!(names(&h), "", "nor renames what it misses");
        assert!(asked(&h), "a read is asked at once");
        answer(&mut h, &rows);
        assert_eq!(names(&h), after);
        assert_eq!(complete(&h), after.is_empty());
    }
}

/// The push advances the balance too, so the read it asks for must be the newer of the two.
#[test]
fn the_read_a_push_asks_for_also_sets_the_balance() {
    let mut h = started(HEDGE, &[leg("long", "2")]);
    h.ws(&push(&[]));
    h.reply(POSITIONS, &list(&[]));
    h.reply(BALANCES, &WALLET.replace("1000", "900"));
    assert!(complete(&h));
    assert_eq!(h.e.store().balance().total, 900.0);
}

/// A market listed after the list was read is unknown until a newer list covers it (TEAL-1258).
/// BloFin reads its catalogue again only while a row of it could not be read.
#[test]
fn a_push_after_its_market_is_listed_proves_nothing() {
    let catalogue = |id: &str, size: &str| {
        let mut both: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut row = both["data"][0].clone();
        row["instId"] = id.into();
        row["contractValue"] = size.into();
        both["data"].as_array_mut().unwrap().push(row);
        both.to_string()
    };
    let h = Harness::with_instruments(&catalogue("BAD-USDT", "bad"));
    let (retry, at) = h
        .actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if (750.0..=1000.0).contains(at_ms) => {
                Some((*timer, *at_ms))
            }
            _ => None,
        })
        .expect("a partial catalogue is read again");
    let mut h = started_on(h, HEDGE, &[unlisted("NEW-USDT", "3")]);
    assert_eq!(names(&h), "NEW-USDT");
    h.handle(at, Event::TimerFired { timer: retry });
    h.collect();
    h.reply("instruments", &catalogue("NEW-USDT", "0.001"));
    let new = h.e.store().market_by_id("NEW-USDT").expect("listed");
    let new = new.symbol.clone();
    let flat = |h: &Harness| h.e.store().positions_complete_for(&new);
    assert!(!flat(&h));
    h.ws(&push(&[]));
    assert!(!flat(&h), "a push leaving it out");
    tick(&mut h);
    answer(&mut h, &[]);
    assert!(flat(&h), "a newer read");
}

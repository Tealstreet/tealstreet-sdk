#![allow(dead_code)]
#[path = "../../../algos/enforced-risk/tests/support/hedge_closer.rs"]
mod hedge_closer;
mod support;
use crate::support::FixtureOptions as Options;
use crate::support::*;
use safe_cex_engine::model::{MarginType, PositionSide};
use safe_cex_engine::{Action, Engine, Event, Level, Notice};
use safe_cex_venue_okx::Okx;

const POSITION: &str = r#"{"instId":"BTC-USDT-SWAP","pos":"5","posSide":"net","avgPx":"39000","lever":"10","upl":"50","liqPx":"30000","mgnMode":"cross","imr":"200","mmr":"20"}"#;
const ORDER: &str = r#"{"instId":"BTC-USDT-SWAP","ordId":"123","ordType":"limit","state":"live","side":"buy","sz":"4","accFillSz":"1","px":"38000","lever":"10","reduceOnly":"false","clOrdId":"caller123"}"#;

#[test]
fn periodic_policy_does_not_suppress_local_valuation_or_create_network_polls() {
    let mut e = crate::support::engine(Options {
        key: Some("test-key".into()),
        secret: Some("test-secret".into()),
        passphrase: Some("test-passphrase".into()),
        ..Default::default()
    });
    e.start(0.);
    let market = take_http(&mut prepared(&mut e, 0.));
    reply(&mut e, &market, &envelope(MARKET), 1.);
    // Account config is requested alongside the ticker seed once markets load.
    let mut initial = prepared(&mut e, 1.);
    let ticker = take_http(&mut initial);
    reply(&mut e, &ticker, &envelope(TICKER), 2.);
    initial.extend(prepared(&mut e, 2.));
    let config = initial
        .into_iter()
        .find(|a| is_get(a, "/api/v5/account/config"))
        .unwrap();
    reply(
        &mut e,
        &config,
        &envelope(r#"{"posMode":"net_mode","acctLv":"2"}"#),
        3.,
    );
    let pending = prepared(&mut e, 3.);
    let timer = pending
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 2003. => Some(*timer),
            _ => None,
        })
        .unwrap();
    complete(&mut e, pending, ORDER, 5.0);
    let expected = e.store().balance().clone();
    for scale in [f64::INFINITY, 15., 0.25] {
        e.handle(100., Event::PollScaleChanged { scale });
        assert!(prepared(&mut e, 100.).is_empty());
    }
    e.handle(
        100.,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    e.store_mut().set_balance(Default::default());
    e.handle(2003., Event::TimerFired { timer });
    assert_eq!(e.store().balance(), &expected);
    let after = prepared(&mut e, 2003.);
    assert!(!after.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        after
            .iter()
            .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == 4003.))
    );
}

fn startup() -> (
    Engine<Okx>,
    safe_cex_engine::SocketId,
    safe_cex_engine::SocketId,
    Vec<Action>,
) {
    let opts = Options {
        key: Some("test-key".into()),
        secret: Some("test-secret".into()),
        passphrase: Some("test-passphrase".into()),
        ..Options::default()
    };
    let mut e = crate::support::engine(opts);
    e.start(0.0);
    let a = take_http(&mut prepared(&mut e, 0.0));
    reply(&mut e, &a, &envelope(MARKET), 1.0);
    let mut initial = prepared(&mut e, 1.0);
    let a = take_http(&mut initial);
    reply(&mut e, &a, &envelope(TICKER), 2.0);
    initial.extend(prepared(&mut e, 2.0));
    let business = initial
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/business") => Some(*socket),
            _ => None,
        })
        .unwrap();
    let config = initial
        .iter()
        .find(|a| is_get(a, "/api/v5/account/config"))
        .unwrap();
    reply(
        &mut e,
        config,
        &envelope(r#"{"posMode":"net_mode","acctLv":"2"}"#),
        3.0,
    );
    let pending = prepared(&mut e, 3.0);
    let private = pending
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/private") => Some(*socket),
            _ => None,
        })
        .unwrap();
    for socket in [private, business] {
        e.handle(4.0, Event::WsOpened { socket });
        let sent = prepared(&mut e, 4.0);
        assert!(sent.iter().any(|a| matches!(a, Action::WsSend { socket: s, text } if *s == socket && text.contains("\"op\":\"login\"") && text.contains("test-passphrase"))));
        ws(&mut e, socket, r#"{"event":"login","code":"0","msg":""}"#);
        let subscriptions = handoff_actions(&mut e, 4.);
        assert!(subscriptions.iter().any(|a| matches!(a, Action::WsSend { text, .. } if text.contains(if socket == business { "orders-algo" } else { "positions" }))));
    }
    (
        e,
        private,
        business,
        pending
            .into_iter()
            .filter(|a| matches!(a, Action::Http(_)))
            .collect(),
    )
}

fn complete(e: &mut Engine<Okx>, requests: Vec<Action>, orders: &str, at: f64) {
    complete_with(e, requests, POSITION, orders, at);
}

fn complete_with(
    e: &mut Engine<Okx>,
    mut requests: Vec<Action>,
    positions: &str,
    orders: &str,
    at: f64,
) {
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else if r.url.contains("/positions?") {
            envelope(positions)
        } else if r.url.contains("orders-pending") {
            envelope(orders)
        } else {
            envelope("")
        };
        reply(e, &a, &body, at);
        requests.extend(
            prepared(e, at)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
}

/// Answers only reads already out; a later re-read, a fresh venue read, stays unanswered.
fn complete_inflight(
    e: &mut Engine<Okx>,
    requests: Vec<Action>,
    orders: &str,
    at: f64,
) -> Vec<Action> {
    let mut later = Vec::new();
    let mut requests = requests;
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        let paged = r.url.contains("account-position-risk")
            || r.url.contains("/positions?")
            || r.url.contains("orders-pending");
        if !paged {
            continue;
        }
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else if r.url.contains("/positions?") {
            envelope(POSITION)
        } else {
            envelope(orders)
        };
        reply(e, &a, &body, at);
        later.extend(prepared(e, at));
    }
    later
}

// A startup read running when the stream subscribed may have missed what it delivered.
#[test]
fn a_startup_read_in_flight_at_the_subscribe_is_read_again() {
    let (mut e, _, _, pending) = startup();
    let mut requests = pending;
    let mut reads = 0;
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        reads += usize::from(r.url.contains("/positions?"));
        let body = if r.url.contains("/positions?") {
            envelope(POSITION)
        } else {
            envelope("")
        };
        reply(&mut e, &a, &body, 5.0);
        requests.extend(prepared(&mut e, 5.0));
    }
    assert_eq!(reads, 2);
}

#[test]
fn authenticates_two_sockets_and_maps_contract_units_and_balance() {
    let (mut e, _, _, pending) = startup();
    complete(&mut e, pending, ORDER, 5.0);
    assert!(
        e.store().loaded().balance && e.store().loaded().positions && e.store().loaded().orders
    );
    let p = &e.store().positions()[0];
    assert_eq!(p.contracts, 0.05);
    assert_eq!(p.notional, 2000.0);
    assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, 10.0);
    let o = &e.store().orders()[0];
    assert_eq!(o.amount, 4.0);
    assert_eq!(o.filled, 0.01);
    assert_eq!(o.remaining, 0.03);
    assert_eq!(o.client_order_id.as_deref(), Some("caller123"));
    assert_eq!(e.store().balance().total, 4950.0);
    assert_eq!(e.store().balance().used, 200.0);
    assert_eq!(e.store().balance().free, 4674.6);
}

#[test]
fn terminal_push_wins_over_delayed_snapshot_and_fills_dedupe() {
    let (mut e, private, _, pending) = startup();
    let live = format!(r#"{{"arg":{{"channel":"orders"}},"data":[{ORDER}]}}"#);
    ws(&mut e, private, &live);
    let filled = ORDER.replace("\"live\"", "\"filled\"").replace(
        "\"accFillSz\":\"1\"",
        "\"accFillSz\":\"4\",\"fillSz\":\"3\",\"fillPx\":\"38000\",\"tradeId\":\"987\"",
    );
    let frame = format!(r#"{{"arg":{{"channel":"orders"}},"data":[{filled}]}}"#);
    ws(&mut e, private, &frame);
    ws(&mut e, private, &frame);
    complete_inflight(&mut e, pending, ORDER, 5.0);
    assert_eq!(e.store().orders().len(), 1);
    assert_eq!(
        e.store().orders()[0].status,
        safe_cex_engine::model::OrderStatus::Closed
    );
    // FILLS section length identifies one execution, not duplicate delivery.
    let frame = e.take_frame(10.0).unwrap();
    let mut at = 16;
    let mut count = 0;
    while at < frame.len() {
        let kind = u16::from_le_bytes(frame[at..at + 2].try_into().unwrap());
        let len = u32::from_le_bytes(frame[at + 4..at + 8].try_into().unwrap()) as usize;
        if kind == 11 {
            count = u32::from_le_bytes(frame[at + 8..at + 12].try_into().unwrap());
        }
        at += 8 + len;
    }
    assert_eq!(count, 1);
}

#[test]
fn position_tombstone_and_new_equity_win_over_inflight_rest() {
    let (mut e, private, _, pending) = startup();
    let zero = POSITION.replace("\"pos\":\"5\"", "\"pos\":\"0\"");
    ws(
        &mut e,
        private,
        &format!(r#"{{"arg":{{"channel":"positions"}},"data":[{zero}]}}"#),
    );
    ws(
        &mut e,
        private,
        r#"{"arg":{"channel":"account"},"data":[{"totalEq":"6000"}]}"#,
    );
    complete_inflight(&mut e, pending, "", 5.0);
    assert!(e.store().positions().is_empty());
    assert_eq!(e.store().balance().total, 6000.0);
}

/// A BTC-USDT-SWAP row; `pos` "0" is what OKX sends for a position that is flat.
fn position_row(hedged: bool, mode: &str, pos: &str) -> String {
    let side = if hedged { "long" } else { "net" };
    let (margin, lever) = if pos == "0" {
        ("0", "3")
    } else {
        ("200", "10")
    };
    format!(
        r#"{{"instId":"BTC-USDT-SWAP","pos":"{pos}","posSide":"{side}","avgPx":"39000","lever":"{lever}","upl":"50","liqPx":"30000","mgnMode":"{mode}","imr":"{margin}","mmr":"20"}}"#
    )
}

fn push_position(
    e: &mut Engine<Okx>,
    private: safe_cex_engine::SocketId,
    hedged: bool,
    mode: &str,
    pos: &str,
) {
    let row = position_row(hedged, mode, pos);
    ws(
        e,
        private,
        &format!(r#"{{"arg":{{"channel":"positions"}},"data":[{row}]}}"#),
    );
    prepared(e, 6.0);
}

/// An engine whose only position arrived on the stream, in this mode.
fn holding(hedged: bool, mode: &str) -> (Engine<Okx>, safe_cex_engine::SocketId) {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    push_position(&mut e, private, false, "cross", "0");
    assert!(e.store().positions().is_empty());
    e.store_mut().set_hedged(hedged);
    push_position(&mut e, private, hedged, mode, "5");
    assert_eq!(e.store().positions().len(), 1);
    (e, private)
}

const MODES: [(&str, &str); 2] = [("isolated", "cross"), ("cross", "isolated")];

/// The position, the margin it uses and its setting: what a flat row for the other mode must leave.
fn held(e: &Engine<Okx>) -> impl PartialEq + std::fmt::Debug + use<> {
    let setting = e.store().setting("BTCUSDT").unwrap();
    let balance = e.store().balance();
    (
        e.store().positions().to_vec(),
        (balance.used, balance.upnl),
        (setting.margin_type, setting.leverage),
    )
}

/// Live OKX, TEAL-1313: a cross entry placed or cancelled beside an isolated position pushes a
/// size-0 cross row, which must not close the isolated one.
#[test]
fn a_flat_row_for_the_other_mode_leaves_the_held_position_and_its_own_closes_it() {
    for hedged in [false, true] {
        for (mode, other) in MODES {
            let (mut e, private) = holding(hedged, mode);
            let before = held(&e);
            push_position(&mut e, private, hedged, other, "0");
            assert_eq!(held(&e), before, "hedged={hedged} {mode}");
            push_position(&mut e, private, hedged, mode, "0");
            assert!(e.store().positions().is_empty(), "hedged={hedged} {mode}");
            assert_eq!(e.store().balance().used, 0.0, "hedged={hedged} {mode}");
        }
    }
}

/// A full list may also name the other mode's flat position, before or after the live one. It must
/// not replace what is stored for the live one, whose own close right after still lands.
#[test]
fn a_flat_row_beside_a_live_one_in_a_full_list_changes_nothing() {
    for hedged in [false, true] {
        for (mode, other) in MODES {
            for flat_first in [false, true] {
                let case = format!("hedged={hedged} {mode} flat_first={flat_first}");
                let (mut e, private) = holding(hedged, mode);
                let before = held(&e);
                let mut rows = [
                    position_row(hedged, mode, "5"),
                    position_row(hedged, other, "0"),
                ];
                if flat_first {
                    rows.reverse();
                }
                let private = resweep(
                    &mut e,
                    private,
                    r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#,
                    &rows.join(","),
                    "",
                    10.0,
                );
                assert_eq!(held(&e), before, "{case}");
                push_position(&mut e, private, hedged, mode, "0");
                assert!(e.store().positions().is_empty(), "{case}");
                assert_eq!(e.store().balance().used, 0.0, "{case}");
            }
        }
    }
}

/// An unreadable row keeps the stored copy; the other mode's flat row is no proof it closed, its own is.
#[test]
fn only_its_own_flat_row_ends_a_position_whose_list_row_is_unreadable() {
    for (mode, other) in MODES {
        for (flat_mode, kept) in [(other, true), (mode, false)] {
            let (mut e, private) = holding(false, mode);
            let before = held(&e);
            let rows = [
                position_row(false, mode, "bad"),
                position_row(false, flat_mode, "0"),
            ];
            resweep(
                &mut e,
                private,
                r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#,
                &rows.join(","),
                "",
                10.0,
            );
            if kept {
                assert_eq!(held(&e), before, "{mode}");
            } else {
                assert!(e.store().positions().is_empty(), "{mode}");
            }
        }
    }
}

/// The ignored flat row keeps nothing alive: a full list without the position still ends it.
#[test]
fn a_full_list_without_the_position_ends_it_after_an_ignored_flat_row() {
    let (mut e, private) = holding(false, "isolated");
    push_position(&mut e, private, false, "cross", "0");
    assert_eq!(e.store().positions().len(), 1);
    resweep(
        &mut e,
        private,
        r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#,
        "",
        "",
        10.0,
    );
    assert!(e.store().positions().is_empty());
    assert_eq!(e.store().balance().used, 0.0);
}

/// The listed mode and size, then the second position's.
fn both(e: &Engine<Okx>) -> (Option<MarginType>, f64, Option<(MarginType, f64)>) {
    let [listed] = e.store().positions() else {
        panic!("{:?}", e.store().positions())
    };
    let second = e.store().second_positions();
    assert!(second.len() < 2, "{second:?}");
    let second = second.first().map(|p| {
        assert_eq!((&p.id, &p.symbol), (&listed.id, &listed.symbol));
        (p.margin_type, p.contracts)
    });
    (listed.margin_type, listed.contracts, second)
}
const CROSS: MarginType = MarginType::Cross;
const ISOLATED: MarginType = MarginType::Isolated;
const NO_DEBT: &str = r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#;

/// TEAL-1317: the last row received used to replace the other, so the list switched between the two.
#[test]
fn of_a_cross_and_an_isolated_position_the_cross_one_stays_listed() {
    for hedged in [false, true] {
        for (first, second) in MODES {
            let case = format!("hedged={hedged} {first} first");
            let (mut e, private) = holding(hedged, first);
            push_position(&mut e, private, hedged, second, "5");
            assert_eq!(
                both(&e),
                (Some(CROSS), 0.05, Some((ISOLATED, 0.05))),
                "{case}"
            );
            assert_eq!(e.store().balance().used, 400., "{case}: both use margin");
            for (mode, pos) in [("isolated", "6"), ("cross", "7"), ("isolated", "8")] {
                push_position(&mut e, private, hedged, mode, pos);
            }
            assert_eq!(
                both(&e),
                (Some(CROSS), 0.07, Some((ISOLATED, 0.08))),
                "{case}"
            );
            push_position(&mut e, private, hedged, "cross", "0");
            assert_eq!(
                both(&e),
                (Some(ISOLATED), 0.08, None),
                "{case}: the other is listed at once"
            );
            assert_eq!(e.store().balance().used, 200., "{case}");
            push_position(&mut e, private, hedged, "isolated", "0");
            assert!(e.store().positions().is_empty(), "{case}");
        }
    }
}

/// One-way mode has one ID per market, so a cross long and an isolated short share it too.
#[test]
fn a_second_position_on_the_other_side_is_kept_and_listed_when_its_turn_comes() {
    let (mut e, private) = holding(false, "cross");
    push_position(&mut e, private, false, "isolated", "-3");
    assert_eq!(both(&e), (Some(CROSS), 0.05, Some((ISOLATED, 0.03))));
    assert_eq!(e.store().positions()[0].side, PositionSide::Long);
    assert_eq!(e.store().second_positions()[0].side, PositionSide::Short);
    push_position(&mut e, private, false, "cross", "0");
    assert_eq!(both(&e), (Some(ISOLATED), 0.03, None));
    assert_eq!(e.store().positions()[0].side, PositionSide::Short);
}

#[test]
fn a_second_position_that_closes_leaves_the_listed_one() {
    let (mut e, private) = holding(false, "cross");
    push_position(&mut e, private, false, "isolated", "5");
    push_position(&mut e, private, false, "isolated", "0");
    assert_eq!(both(&e), (Some(CROSS), 0.05, None));
    assert_eq!(e.store().balance().used, 200.);
}

/// The config answer comes first. Until the positions are read, no second position is not "none" (TEAL-1317).
#[test]
fn having_no_second_position_is_said_only_once_the_positions_are_read() {
    let written = |e: &Engine<Okx>| {
        let state = safe_cex_engine::Venue::export_venue_state_for(e.venue(), e.store()).unwrap();
        assert_eq!(state[..2], [1, 2]);
        String::from_utf8(state[2..].to_vec()).unwrap()
    };
    let (mut e, _, _, pending) = startup();
    assert_eq!(written(&e), "", "configured, nothing read yet");
    complete(&mut e, pending, "", 5.0);
    assert!(e.store().positions_complete());
    assert_eq!(written(&e), "[]");
}

/// A reload reads the lists again, in any order, and must list the same one: where an order of ours
/// closes only the isolated position, that one.
#[test]
fn a_full_list_picks_the_position_our_resting_order_closes_else_cross() {
    let order = |tag: &str, mode: &str| {
        format!(
            r#"{{"instId":"BTC-USDT-SWAP","ordId":"9{mode}","ordType":"limit","state":"live","side":"sell","posSide":"net","sz":"1","accFillSz":"0","px":"42000","lever":"10","reduceOnly":"true","tag":"{tag}","tdMode":"{mode}"}}"#
        )
    };
    let ours = "4415b2ef965e42BC";
    for (orders, listed) in [
        (vec![], CROSS),
        (vec![order(ours, "isolated")], ISOLATED),
        (vec![order("", "isolated")], CROSS),
        (vec![order(ours, "isolated"), order(ours, "cross")], CROSS),
    ] {
        for (first, second) in MODES {
            let (mut e, _, _, pending) = startup();
            let rows = [
                position_row(false, first, "5"),
                position_row(false, second, "5"),
            ]
            .join(",");
            complete_with(&mut e, pending, &rows, &orders.join(","), 5.0);
            let other = if listed == CROSS { ISOLATED } else { CROSS };
            assert_eq!(
                both(&e),
                (Some(listed), 0.05, Some((other, 0.05))),
                "{first} first, {orders:?}"
            );
        }
    }
}

#[test]
fn a_reread_keeps_the_listed_one_and_drops_a_second_position_it_leaves_out() {
    let (mut e, private) = holding(false, "cross");
    push_position(&mut e, private, false, "isolated", "5");
    let rows = [
        position_row(false, "isolated", "6"),
        position_row(false, "cross", "7"),
    ]
    .join(",");
    let private = resweep(&mut e, private, NO_DEBT, &rows, "", 10.0);
    assert_eq!(both(&e), (Some(CROSS), 0.07, Some((ISOLATED, 0.06))));
    resweep(
        &mut e,
        private,
        NO_DEBT,
        &position_row(false, "cross", "7"),
        "",
        40_000.0,
    );
    assert_eq!(both(&e), (Some(CROSS), 0.07, None));
}

/// The page engine, a second tab and the other clients learn of it from the frames.
#[test]
fn a_page_engine_learns_of_the_second_position_and_of_its_end() {
    let (mut source, private) = holding(false, "cross");
    let mut page = crate::support::engine(Options::default());
    page.set_frame_fed().unwrap();
    page.start(0.);
    let market = take_http(&mut prepared(&mut page, 0.));
    reply(&mut page, &market, &envelope(MARKET), 1.);
    prepared(&mut page, 1.);
    push_position(&mut source, private, false, "isolated", "3");
    let frame = source.snapshot_frame(7.).to_vec();
    page.apply_frame(7., &frame, true).unwrap();
    assert_eq!(
        page.store().second_positions(),
        source.store().second_positions()
    );
    assert_eq!(page.store().second_positions()[0].contracts, 0.03);
    push_position(&mut source, private, false, "isolated", "0");
    let frame = source.take_frame(8.).expect("it closed").to_vec();
    page.apply_frame(8., &frame, false).unwrap();
    assert!(page.store().second_positions().is_empty());
}

#[test]
fn failed_account_snapshot_preserves_existing_state() {
    let (mut e, _, _, pending) = startup();
    for a in pending {
        if is_get(&a, "/api/v5/account/positions?instType=SWAP") {
            reply(
                &mut e,
                &a,
                r#"{"code":"50011","msg":"Rate limit","data":[]}"#,
                5.0,
            );
        } else {
            reply(&mut e, &a, &envelope(""), 5.0);
        }
    }
    assert!(!e.store().loaded().positions);
}

#[test]
fn stale_live_push_cannot_reopen_terminal_order() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, ORDER, 5.0);
    let canceled = ORDER.replace("\"live\"", "\"canceled\"");
    ws(
        &mut e,
        private,
        &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{canceled}]}}"#),
    );
    ws(
        &mut e,
        private,
        &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{ORDER}]}}"#),
    );
    assert_eq!(
        e.store().orders()[0].status,
        safe_cex_engine::model::OrderStatus::Canceled
    );
}

#[test]
fn empty_and_unknown_position_pushes_preserve_balance() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    let before = e.store().balance().clone();
    ws(
        &mut e,
        private,
        r#"{"arg":{"channel":"positions"},"data":[]}"#,
    );
    let unknown = POSITION.replace("BTC-USDT-SWAP", "BTC-USD-SWAP");
    ws(
        &mut e,
        private,
        &format!(r#"{{"arg":{{"channel":"positions"}},"data":[{unknown}]}}"#),
    );
    assert_eq!(e.store().balance(), &before);
}

#[test]
fn rejected_login_closes_and_reconnects() {
    let (mut e, private, _, _) = startup();
    ws(
        &mut e,
        private,
        r#"{"event":"login","code":"60009","msg":"Login failed"}"#,
    );
    let out = prepared(&mut e, 4.0);
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::WsClose { socket } if *socket == private))
    );
    let timer = out
        .iter()
        .find_map(|a| {
            if let Action::SetTimer { timer, .. } = a {
                Some(*timer)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(20_000.0, Event::TimerFired { timer });
    assert!(
        prepared(&mut e, 20_000.0)
            .iter()
            .any(|a| matches!(a, Action::WsConnect { url, .. } if url.ends_with("/private")))
    );
}

#[test]
fn malformed_known_position_row_without_a_stored_copy_commits_flat() {
    let (mut e, _, _, pending) = startup();
    for a in pending {
        if is_get(&a, "/api/v5/account/positions?instType=SWAP") {
            reply(
                &mut e,
                &a,
                &envelope(&POSITION.replace("\"pos\":\"5\"", "\"pos\":\"bad\"")),
                5.0,
            );
        } else if is_get(&a, "/api/v5/account/account-position-risk?instType=SWAP") {
            reply(
                &mut e,
                &a,
                &envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#),
                5.0,
            );
        }
    }
    assert!(e.store().loaded().positions && e.store().loaded().balance);
    assert!(e.store().positions().is_empty());
    let errors: Vec<_> = prepared(&mut e, 5.0)
        .into_iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.level == Level::Error => {
                Some(event.message)
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors, ["OKX skipped unmappable BTCUSDT position row"]);
}

/// Starts a second account sweep after `complete` and answers it with these bodies.
fn resweep(
    e: &mut Engine<Okx>,
    private: safe_cex_engine::SocketId,
    risk: &str,
    position: &str,
    orders: &str,
    now: f64,
) -> safe_cex_engine::SocketId {
    // A duplicate ACK on an already authenticated epoch must not resync.
    // Obtain a real replacement epoch to exercise the financial reducer.
    e.handle(
        now,
        Event::WsClosed {
            socket: private,
            code: 1006,
        },
    );
    let out = prepared(e, now);
    let (timer, at) = out
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms }
                if *at_ms >= now + 750. && *at_ms <= now + 30_000. =>
            {
                Some((*timer, *at_ms))
            }
            _ => None,
        })
        .expect("private reconnect backoff");
    e.handle(at, Event::TimerFired { timer });
    let private = prepared(e, at)
        .into_iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/private") => Some(socket),
            _ => None,
        })
        .expect("replacement private epoch");
    e.handle(at, Event::WsOpened { socket: private });
    prepared(e, at);
    e.handle(
        at,
        Event::WsMessage {
            socket: private,
            text: r#"{"event":"login","code":"0"}"#,
        },
    );
    let mut requests: Vec<_> = handoff_actions(e, at)
        .into_iter()
        .filter(|a| matches!(a, Action::Http(_)))
        .collect();
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else { continue };
        let body = if r.url.contains("account-position-risk") {
            envelope(risk)
        } else if r.url.contains("/positions?") {
            envelope(position)
        } else if r.url.contains("orders-pending") {
            envelope(orders)
        } else {
            envelope("")
        };
        reply(e, &a, &body, at + 1.0);
        requests.extend(
            prepared(e, at + 1.0)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
    private
}

#[test]
fn bad_position_row_keeps_its_stored_copy_while_the_balance_commits() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, ORDER, 5.0);
    let bad = POSITION.replace("\"pos\":\"5\"", "\"pos\":\"bad\"");
    resweep(
        &mut e,
        private,
        r#"{"balData":[{"ccy":"USDT","eq":"6000"}]}"#,
        &bad,
        ORDER,
        10.0,
    );
    assert_eq!(e.store().positions().len(), 1);
    assert_eq!(e.store().positions()[0].contracts, 0.05);
    assert_eq!(e.store().balance().total, 5950.0);
}

#[test]
fn bad_balance_currency_row_keeps_its_equity_while_positions_commit() {
    for risk in [
        r#"{"balData":[{"ccy":"USDT","eq":"bad"}]}"#,
        r#"{"balData":[{"ccy":"","eq":"6000"}]}"#,
    ] {
        let (mut e, private, _, pending) = startup();
        complete(&mut e, pending, ORDER, 5.0);
        let grown = POSITION.replace("\"pos\":\"5\"", "\"pos\":\"6\"");
        resweep(&mut e, private, risk, &grown, ORDER, 10.0);
        assert_eq!(e.store().positions()[0].contracts, 0.06, "{risk}");
        assert_eq!(e.store().balance().total, 4950.0, "{risk}");
    }
}

#[test]
fn bad_order_row_keeps_its_stored_copy_and_new_orders_commit() {
    let fresh = ORDER
        .replace("\"ordId\":\"123\"", "\"ordId\":\"456\"")
        .replace("caller123", "caller456");
    for bad in [
        ORDER.replace("\"side\":\"buy\"", "\"side\":\"up\""),
        r#"{"instId":"BTC-USDT-SWAP","ordId":"123","sz":4}"#.to_string(),
        r#"{"ordId":123}"#.to_string(),
    ] {
        let (mut e, private, _, pending) = startup();
        complete(&mut e, pending, ORDER, 5.0);
        let balance = r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#;
        resweep(
            &mut e,
            private,
            balance,
            POSITION,
            &format!("{bad},{fresh}"),
            10.0,
        );
        let mut ids: Vec<_> = e.store().orders().iter().map(|o| o.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["123", "456"], "{bad}");
        assert_eq!(e.store().order("123").unwrap().amount, 4.0);
    }
}

fn complete_fresh(e: &mut Engine<Okx>, mut requests: Vec<Action>, position: &str) {
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else { continue };
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"6000"}]}"#)
        } else if r.url.contains("/positions?") {
            envelope(position)
        } else {
            envelope("")
        };
        // Inside the shared 20 s read deadline of a page issued after reconnect.
        reply(e, &a, &body, 10_000.0);
        requests.extend(
            prepared(e, 10_000.0)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
}

#[test]
fn authenticated_reopen_retires_pre_disconnect_reads_and_order_walk() {
    let (mut e, private, _, stale) = startup();
    e.handle(
        100.0,
        Event::WsClosed {
            socket: private,
            code: 1006,
        },
    );
    let out = prepared(&mut e, 100.0);
    let timer = out
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, .. } => Some(*timer),
            _ => None,
        })
        .unwrap();
    e.handle(2_000.0, Event::TimerFired { timer });
    let out = prepared(&mut e, 2_000.0);
    let socket = out
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/private") => Some(*socket),
            _ => None,
        })
        .unwrap();
    e.handle(2_001.0, Event::WsOpened { socket });
    prepared(&mut e, 2_001.0);
    e.handle(
        2_002.,
        Event::WsMessage {
            socket,
            text: r#"{"event":"login","code":"0","msg":""}"#,
        },
    );
    let fresh: Vec<_> = handoff_actions(&mut e, 2_002.)
        .into_iter()
        .filter(|a| matches!(a, Action::Http(_)))
        .collect();
    assert_eq!(fresh.len(), 3);
    complete_fresh(&mut e, fresh, "");
    assert!(e.store().loaded().orders && e.store().loaded().positions);
    assert!(e.store().orders().is_empty() && e.store().positions().is_empty());
    assert_eq!(e.store().balance().total, 6000.0);
    // The old page must not restart paging or replace the post-reconnect view.
    complete(&mut e, stale, ORDER, 10_001.0);
    assert!(e.store().orders().is_empty() && e.store().positions().is_empty());
    assert_eq!(e.store().balance().total, 6000.0);
}

#[test]
fn settings_refresh_retires_position_join_without_discarding_inflight_orders() {
    use safe_cex_engine::Command;
    let (mut e, private, _, initial) = startup();
    complete(&mut e, initial, ORDER, 5.0);
    // The SDK completes startup before commands; repeat authentication starts
    // another read sweep whose replies race the acknowledged settings write.
    ws(&mut e, private, r#"{"event":"login","code":"0"}"#);
    let stale = prepared(&mut e, 4.0)
        .into_iter()
        .filter(|a| matches!(a, Action::Http(_)))
        .collect();
    e.handle(
        5.0,
        Event::Command(Command::SetLeverage {
            command: 9,
            symbol: "BTCUSDT".into(),
            leverage: 20.0,
            side: None,
        }),
    );
    let out = prepared(&mut e, 5.0);
    let request = out.iter().find(|a| matches!(a, Action::Http(_))).unwrap();
    reply(
        &mut e,
        request,
        &envelope(r#"{"instId":"BTC-USDT-SWAP","lever":"20","mgnMode":"cross"}"#),
        6.0,
    );
    let fresh: Vec<_> = prepared(&mut e, 6.0)
        .into_iter()
        .filter(|a| matches!(a, Action::Http(_)))
        .collect();
    assert_eq!(fresh.len(), 2);
    assert!(
        !fresh
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("orders")))
    );
    // Retired position reads cannot overwrite the acknowledged leverage.
    complete(&mut e, stale, ORDER, 7.0);
    assert_eq!(e.store().orders().len(), 1);
    assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, 20.0);
    complete_fresh(
        &mut e,
        fresh,
        &POSITION.replace("\"lever\":\"10\"", "\"lever\":\"20\""),
    );
    assert_eq!(e.store().positions()[0].leverage, 20.0);
    assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, 20.0);
    assert_eq!(e.store().orders().len(), 1);
}

fn fill_count(frame: &[u8]) -> u32 {
    let mut at = 16;
    while at < frame.len() {
        let kind = u16::from_le_bytes(frame[at..at + 2].try_into().unwrap());
        let len = u32::from_le_bytes(frame[at + 4..at + 8].try_into().unwrap()) as usize;
        if kind == 11 {
            return u32::from_le_bytes(frame[at + 8..at + 12].try_into().unwrap());
        }
        at += 8 + len;
    }
    0
}

#[test]
fn distinct_earlier_fill_survives_terminal_order_guard_and_deduplicates() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, ORDER, 5.0);
    let filled = ORDER.replace("\"live\"", "\"filled\"").replace(
        "\"accFillSz\":\"1\"",
        "\"accFillSz\":\"4\",\"fillSz\":\"2\",\"fillPx\":\"38000\",\"tradeId\":\"last\"",
    );
    let partial = ORDER.replace("\"live\"", "\"partially_filled\"").replace(
        "\"accFillSz\":\"1\"",
        "\"accFillSz\":\"2\",\"fillSz\":\"1\",\"fillPx\":\"37900\",\"tradeId\":\"earlier\"",
    );
    for row in [&filled, &filled, &partial, &partial] {
        ws(
            &mut e,
            private,
            &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{row}]}}"#),
        );
    }
    assert_eq!(
        e.store().orders()[0].status,
        safe_cex_engine::model::OrderStatus::Closed
    );
    assert_eq!(fill_count(e.take_frame(10.0).unwrap()), 2);
}

// AGT-83: the native tradeId is the fill identity; a row without one keeps the order id.
#[test]
fn trade_id_is_the_fill_identity_and_equal_partials_stay_distinct() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, ORDER, 5.0);
    e.take_frame(6.0);
    for (filled, identity) in [
        ("2", r#""tradeId":"t1""#),
        ("3", r#""tradeId":"t2""#),
        ("4", r#""fillTime":"3""#),
    ] {
        let row = ORDER.replace("\"live\"", "\"partially_filled\"").replace(
            "\"accFillSz\":\"1\"",
            &format!(r#""accFillSz":"{filled}","fillSz":"1","fillPx":"38000",{identity}"#),
        );
        ws(
            &mut e,
            private,
            &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{row}]}}"#),
        );
    }
    let fills = safe_cex_engine::wire::fills(e.take_frame(10.0).unwrap()).unwrap();
    let identities: Vec<_> = fills
        .iter()
        .map(|fill| (fill.id.as_deref(), fill.order_id.as_str()))
        .collect();
    // The frame writes the order id where `Fill.id` is None (`fill_output::event_id`).
    assert_eq!(
        identities,
        [
            (Some("t1"), "123"),
            (Some("t2"), "123"),
            (Some("123"), "123")
        ]
    );
    assert!(fills.iter().all(|fill| fill.amount == fills[0].amount));
}

#[test]
fn invalid_execution_does_not_emit_or_consume_the_execution_identity() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, ORDER, 5.0);
    let valid = ORDER.replace("\"live\"", "\"filled\"").replace(
        "\"accFillSz\":\"1\"",
        "\"accFillSz\":\"4\",\"fillSz\":\"3\",\"fillPx\":\"38000\",\"tradeId\":\"987\"",
    );
    let invalid = valid.replace("\"fillPx\":\"38000\"", "\"fillPx\":\"bad\"");
    ws(
        &mut e,
        private,
        &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{invalid}]}}"#),
    );
    assert_eq!(fill_count(e.take_frame(9.0).unwrap()), 0);
    ws(
        &mut e,
        private,
        &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{valid}]}}"#),
    );
    assert_eq!(fill_count(e.take_frame(10.0).unwrap()), 1);
}

#[test]
fn malformed_risk_outer_rows_preserve_existing_atomic_snapshot() {
    for body in [
        envelope(""),
        envelope("{}"),
        envelope(r#"{"balData":null}"#),
        envelope(r#"{"balData":[]},{"balData":[]}"#),
    ] {
        let (mut e, _, _, pending) = startup();
        complete(&mut e, pending, ORDER, 5.0);
        let balance = e.store().balance().clone();
        let positions = e.store().positions().to_vec();
        e.handle(
            6.0,
            Event::Command(safe_cex_engine::Command::SetLeverage {
                command: 901,
                symbol: "BTCUSDT".into(),
                leverage: 12.0,
                side: None,
            }),
        );
        let request = prepared(&mut e, 6.0)
            .into_iter()
            .find(|a| matches!(a, Action::Http(_)))
            .unwrap();
        reply(
            &mut e,
            &request,
            &envelope(r#"{"instId":"BTC-USDT-SWAP","lever":"12","mgnMode":"cross"}"#),
            7.0,
        );
        let requests = prepared(&mut e, 7.0);
        for a in requests
            .iter()
            .filter(|a| is_get(a, "/api/v5/account/positions?instType=SWAP"))
        {
            reply(
                &mut e,
                a,
                &envelope(&POSITION.replace("\"pos\":\"5\"", "\"pos\":\"6\"")),
                8.0,
            );
        }
        for a in requests
            .iter()
            .filter(|a| is_get(a, "/api/v5/account/account-position-risk?instType=SWAP"))
        {
            reply(&mut e, a, &body, 9.0);
        }
        assert_eq!(e.store().balance(), &balance);
        assert_eq!(e.store().positions(), positions);
        assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, 12.0);
    }
}

#[test]
fn documented_empty_bal_data_is_a_valid_zero_balance() {
    let (mut e, _, _, pending) = startup();
    for a in pending {
        if is_get(&a, "/api/v5/account/positions?instType=SWAP") {
            reply(&mut e, &a, &envelope(""), 5.0);
        } else if is_get(&a, "/api/v5/account/account-position-risk?instType=SWAP") {
            reply(&mut e, &a, &envelope(r#"{"balData":[]}"#), 5.0);
        }
    }
    assert!(e.store().loaded().balance && e.store().loaded().positions);
    assert_eq!(e.store().balance().total, 0.0);
}

#[test]
fn filtered_market_rows_are_skipped_and_the_rest_of_the_snapshot_commits() {
    let (mut e, _, _, mut pending) = startup();
    let filtered_position = POSITION.replace("BTC-USDT-SWAP", "BTC-USD-250926");
    let filtered_order = ORDER
        .replace("BTC-USDT-SWAP", "BTC-USD-250926")
        .replace("\"123\"", "\"456\"");
    let mut logs = vec![];
    while let Some(action) = pending.pop() {
        match &action {
            Action::Http(r) => {
                let body = if r.url.contains("account-position-risk") {
                    envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
                } else if r.url.contains("/positions?") {
                    envelope(&format!("{filtered_position},{POSITION}"))
                } else if r.url.contains("orders-pending") {
                    envelope(&format!("{filtered_order},{ORDER}"))
                } else {
                    envelope("")
                };
                reply(&mut e, &action, &body, 5.0);
                pending.extend(prepared(&mut e, 5.0));
            }
            Action::Notice(safe_cex_engine::Notice::Event(event)) => {
                logs.push(event.message.clone())
            }
            _ => {}
        }
    }
    let loaded = e.store().loaded();
    assert!(loaded.balance && loaded.positions && loaded.orders);
    assert_eq!(e.store().positions().len(), 1);
    assert_eq!(e.store().positions()[0].symbol, "BTCUSDT");
    assert_eq!(e.store().orders().len(), 1);
    assert_eq!(e.store().orders()[0].id, "123");
    assert_eq!(e.store().balance().total, 4950.0);
    assert!(
        logs.iter()
            .any(|log| log.contains("BTC-USD-250926 is not a listed market"))
    );
    assert!(!logs.iter().any(|log| log.contains("preserving")));
}

#[test]
fn partially_effective_algo_remains_visible_and_accepts_later_live_updates() {
    let (mut e, _, business, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    let algo = r#"{"instId":"BTC-USDT-SWAP","algoId":"algo123","ordType":"conditional","state":"partially_effective","side":"sell","sz":"4","accFillSz":"0","slTriggerPx":"36000","slOrdPx":"-1","tpTriggerPx":"42000","tpOrdPx":"-1","reduceOnly":"true"}"#;
    ws(
        &mut e,
        business,
        &format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{algo}]}}"#),
    );
    assert!(e.store().order("algo123_sl").is_some());
    assert!(e.store().order("algo123_tp").is_some());
    ws(
        &mut e,
        business,
        &format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
            algo.replace("partially_effective", "live")
                .replace("42000", "43000")
        ),
    );
    assert_eq!(e.store().order("algo123_tp").unwrap().price, 43000.0);
}

/// AGT-98: amend-algos adds a leg (`conditional` -> `oco`) or deletes one
/// (`oco` -> `conditional`) under the same algoId. The update after a deletion
/// no longer lists that leg, so its row goes and the other leg stays.
#[test]
fn an_algo_update_without_a_leg_removes_that_leg_row() {
    let (mut e, _, business, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    let frame = |row: &str| format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#);
    let stop_only = r#"{"instId":"BTC-USDT-SWAP","algoId":"algo7","ordType":"conditional","state":"live","side":"sell","sz":"","closeFraction":"1","slTriggerPx":"36000","slOrdPx":"-1","slTriggerPxType":"mark","reduceOnly":"true"}"#;
    let both = r#"{"instId":"BTC-USDT-SWAP","algoId":"algo7","ordType":"oco","state":"live","side":"sell","sz":"","closeFraction":"1","slTriggerPx":"36000","slOrdPx":"-1","slTriggerPxType":"mark","tpTriggerPx":"42000","tpOrdPx":"-1","tpTriggerPxType":"last","reduceOnly":"true"}"#;
    ws(&mut e, business, &frame(stop_only));
    assert!(e.store().order("algo7_sl").is_some());
    assert!(e.store().order("algo7_tp").is_none());
    ws(&mut e, business, &frame(both));
    assert_eq!(e.store().order("algo7_tp").unwrap().price, 42000.0);
    assert_eq!(e.store().order("algo7_sl").unwrap().price, 36000.0);
    ws(&mut e, business, &frame(stop_only));
    assert!(
        e.store().order("algo7_tp").is_none(),
        "{:?}",
        e.store().orders()
    );
    assert_eq!(e.store().order("algo7_sl").unwrap().price, 36000.0);
    let tp_only = both.replace("\"oco\"", "\"conditional\"").replace(
        r#""slTriggerPx":"36000","slOrdPx":"-1","slTriggerPxType":"mark","#,
        "",
    );
    ws(&mut e, business, &frame(&tp_only));
    assert!(e.store().order("algo7_sl").is_none());
    assert_eq!(e.store().order("algo7_tp").unwrap().price, 42000.0);
}

/// AGT-98 review: a reduce-only `trigger` amended across the reference price
/// changes kind (TP to SL) and so its row suffix. The update removes the old
/// suffix's row, and a cancel of the trigger stays a cancel-algos.
#[test]
fn a_trigger_crossing_the_reference_keeps_one_row_and_cancels_whole() {
    let (mut e, _, business, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    let frame = |px: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT-SWAP","algoId":"algo9","ordType":"trigger","state":"live","side":"sell","sz":"1","triggerPx":"{px}","triggerPxType":"last","ordPx":"-1","reduceOnly":"true"}}]}}"#
        )
    };
    ws(&mut e, business, &frame("42000"));
    assert_eq!(
        e.store().order("algo9_tp").map(|o| o.kind),
        Some(safe_cex_engine::model::OrderType::TakeProfit)
    );
    ws(&mut e, business, &frame("38000"));
    assert!(
        e.store().order("algo9_tp").is_none(),
        "{:?}",
        e.store().orders()
    );
    assert_eq!(
        e.store().order("algo9_sl").map(|o| o.kind),
        Some(safe_cex_engine::model::OrderType::StopLoss)
    );
    // A stale sibling (as a census could restore) still never turns the cancel into a leg delete.
    let mut stale = e.store().order("algo9_sl").unwrap().clone();
    stale.id = "algo9_tp".into();
    stale.kind = safe_cex_engine::model::OrderType::TakeProfit;
    e.store_mut().upsert_order(stale);
    e.handle(
        6.0,
        Event::Command(safe_cex_engine::Command::CancelOrders {
            command: 9,
            ids: vec!["algo9_sl".into()],
        }),
    );
    let out = prepared(&mut e, 6.0);
    let write = out
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.method != safe_cex_engine::Method::Get => Some(r),
            _ => None,
        })
        .expect("a cancel write");
    assert!(
        write.url.contains("/api/v5/trade/cancel-algos"),
        "{}",
        write.url
    );
}

#[test]
fn undecodable_instrument_row_still_reports_its_exposure() {
    for bad in [
        r#"{"instId":"ETH-USDT-SWAP","instType":"SWAP","ctType":"linear","ctVal":1}"#,
        r#"{"instId":"ETH-USDT-SWAP","instType":"SWAP","ctType":null,"ctVal":"1"}"#,
    ] {
        reports_exposure_on_malformed_instrument(bad);
    }
}

fn reports_exposure_on_malformed_instrument(bad: &str) {
    let mut e = crate::support::engine(Options {
        key: Some("test-key".into()),
        secret: Some("test-secret".into()),
        passphrase: Some("test-passphrase".into()),
        ..Options::default()
    });
    e.start(0.0);
    let a = take_http(&mut prepared(&mut e, 0.0));
    reply(&mut e, &a, &envelope(&format!("{MARKET},{bad}")), 1.0);
    // Private startup begins once markets load, alongside the ticker read.
    let out = prepared(&mut e, 1.0);
    let tickers = out
        .iter()
        .find(|a| is_get(a, "/api/v5/market/tickers?instType=SWAP"))
        .unwrap();
    let config = out
        .iter()
        .find(|a| is_get(a, "/api/v5/account/config"))
        .unwrap()
        .clone();
    reply(&mut e, tickers, &envelope(TICKER), 2.0);
    reply(
        &mut e,
        &config,
        &envelope(r#"{"posMode":"net_mode","acctLv":"2"}"#),
        3.0,
    );
    let joined = prepared(&mut e, 3.0);
    let positions = joined
        .iter()
        .find(|a| is_get(a, "/api/v5/account/positions?instType=SWAP"))
        .unwrap();
    let risk = joined
        .iter()
        .find(|a| is_get(a, "/api/v5/account/account-position-risk?instType=SWAP"))
        .unwrap();
    reply(
        &mut e,
        positions,
        &envelope(&format!(
            "{},{POSITION}",
            POSITION.replace("BTC-USDT-SWAP", "ETH-USDT-SWAP")
        )),
        4.0,
    );
    let out = prepared(&mut e, 4.0);
    assert!(out.iter().any(|a| matches!(
        a,
        Action::Notice(safe_cex_engine::Notice::Event(event))
            if event.message.contains("ETH-USDT-SWAP has open exposure")
    )));
    reply(
        &mut e,
        risk,
        &envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#),
        5.0,
    );
    // Exposure on a malformed catalogue row holds the whole positions/balance join.
    assert!(!e.store().loaded().positions);
    assert!(!e.store().loaded().balance);
    assert!(e.store().positions().is_empty());
}

#[test]
fn partial_catalogue_is_reread_without_restarting_the_account() {
    let eth = MARKET
        .replace("BTC-USDT-SWAP", "ETH-USDT-SWAP")
        .replace("\"BTC\"", "\"ETH\"");
    let bad = eth.replace("\"lotSz\":\"0.01\"", "\"lotSz\":\"0\"");
    let mut e = crate::support::engine(Options {
        key: Some("test-key".into()),
        secret: Some("test-secret".into()),
        passphrase: Some("test-passphrase".into()),
        ..Options::default()
    });
    e.start(0.0);
    let a = take_http(&mut prepared(&mut e, 0.0));
    reply(&mut e, &a, &envelope(&format!("{MARKET},{bad}")), 1.0);
    assert!(e.store().loaded().markets);
    let out = prepared(&mut e, 1.0);
    assert_eq!(
        out.iter()
            .filter(|a| is_get(a, "/api/v5/account/config"))
            .count(),
        1
    );
    let retry = retry_timer(&out, 1.0, 1_000.0).expect("partial catalogue schedules a re-read");
    e.handle(1001.0, Event::TimerFired { timer: retry });
    let reread = prepared(&mut e, 1001.0)
        .into_iter()
        .find(|a| is_get(a, "/api/v5/public/instruments?instType=SWAP"))
        .unwrap();
    reply(
        &mut e,
        &reread,
        &envelope(&format!("{MARKET},{eth}")),
        1002.0,
    );
    assert!(e.store().market("ETHUSDT").is_some());
    let out = prepared(&mut e, 1002.0);
    assert!(!out.iter().any(|a| is_get(a, "/api/v5/account/config")));
    // The complete re-read clears the retry instead of scheduling another.
    assert!(retry_timer(&out, 1002.0, 2_000.0).is_none());
}

#[test]
fn rejected_currency_row_holds_the_usd_balance_instead_of_double_counting() {
    let (mut e, private, _, pending) = startup();
    let mut pending = pending;
    while let Some(a) = pending.pop() {
        let Action::Http(r) = &a else { continue };
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"BTC","eq":"1"},{"ccy":"USDT","eq":"0"}]}"#)
        } else {
            envelope("")
        };
        reply(&mut e, &a, &body, 5.0);
        pending.extend(
            prepared(&mut e, 5.0)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
    let before = e.store().balance().clone();
    assert_eq!(before.total, 40_000.0);
    // The BTC was sold for USDT; the BTC row now fails to read.
    let private = resweep(
        &mut e,
        private,
        r#"{"balData":[{"ccy":"BTC","eq":"bad"},{"ccy":"USDT","eq":"40000"}]}"#,
        "",
        "",
        10.0,
    );
    assert_eq!(*e.store().balance(), before);
    let mut coins: Vec<_> = e
        .store()
        .currency_balances()
        .unwrap_or_default()
        .iter()
        .map(|c| (c.currency.clone(), c.balance.total))
        .collect();
    coins.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        coins,
        [("BTC".to_string(), 1.0), ("USDT".to_string(), 40_000.0)]
    );
    resweep(
        &mut e,
        private,
        r#"{"balData":[{"ccy":"BTC","eq":"0"},{"ccy":"USDT","eq":"40000"}]}"#,
        "",
        "",
        5000.0,
    );
    assert_eq!(e.store().balance().total, 40_000.0);
}

#[test]
fn undecodable_order_row_on_a_malformed_market_holds_the_order_snapshot() {
    let bad_market = r#"{"instId":"ETH-USDT-SWAP","instType":"SWAP","ctType":null,"ctVal":"1"}"#;
    for row in [
        r#"{"instId":"ETH-USDT-SWAP","ordId":"9","sz":4}"#,
        r#"{"instId":"ETH-USDT-SWAP","ordId":9,"state":null}"#,
    ] {
        let mut e = crate::support::engine(Options {
            key: Some("test-key".into()),
            secret: Some("test-secret".into()),
            passphrase: Some("test-passphrase".into()),
            ..Options::default()
        });
        e.start(0.0);
        let a = take_http(&mut prepared(&mut e, 0.0));
        reply(
            &mut e,
            &a,
            &envelope(&format!("{MARKET},{bad_market}")),
            1.0,
        );
        let out = prepared(&mut e, 1.0);
        let tickers = out
            .iter()
            .find(|a| is_get(a, "/api/v5/market/tickers?instType=SWAP"))
            .unwrap();
        reply(&mut e, tickers, &envelope(TICKER), 2.0);
        let config = out
            .iter()
            .find(|a| is_get(a, "/api/v5/account/config"))
            .unwrap();
        reply(
            &mut e,
            config,
            &envelope(r#"{"posMode":"net_mode","acctLv":"2"}"#),
            3.0,
        );
        let mut pending = prepared(&mut e, 3.0);
        let mut logs = vec![];
        while let Some(a) = pending.pop() {
            match &a {
                Action::Http(r) => {
                    let body = if r.url.contains("account-position-risk") {
                        envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
                    } else if r.url.contains("orders-pending") {
                        envelope(row)
                    } else {
                        envelope("")
                    };
                    reply(&mut e, &a, &body, 4.0);
                    pending.extend(prepared(&mut e, 4.0));
                }
                Action::Notice(Notice::Event(event)) => logs.push(event.message.clone()),
                _ => {}
            }
        }
        assert!(e.store().loaded().positions, "{row}");
        assert!(!e.store().loaded().orders, "{row}");
        assert!(
            logs.iter()
                .any(|l| l.contains("ETH-USDT-SWAP has open exposure")),
            "{row}: {logs:?}"
        );
    }
}

#[test]
fn undecodable_out_of_scope_order_row_fails_the_order_read() {
    let (mut e, _, _, pending) = startup();
    complete(
        &mut e,
        pending,
        r#"{"instId":"BTC-USDT-SWAP","instType":"FUTURES","ordId":"9","sz":4}"#,
        5.0,
    );
    assert!(e.store().loaded().positions);
    assert!(!e.store().loaded().orders);
}

#[test]
fn undecodable_out_of_scope_position_row_fails_the_position_read() {
    let (mut e, _, _, pending) = startup();
    for a in pending {
        if is_get(&a, "/api/v5/account/positions?instType=SWAP") {
            let row = r#"{"instId":"BTC-USDT-SWAP","instType":"FUTURES","pos":5}"#;
            reply(&mut e, &a, &envelope(row), 5.0);
        } else if is_get(&a, "/api/v5/account/account-position-risk?instType=SWAP") {
            let risk = r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#;
            reply(&mut e, &a, &envelope(risk), 5.0);
        }
    }
    assert!(!e.store().loaded().positions);
}

#[test]
fn market_maker_and_liquidity_program_orders_keep_their_ord_id() {
    for kind in ["mmp", "mmp_and_post_only", "elp"] {
        let (mut e, _, _, pending) = startup();
        complete(
            &mut e,
            pending,
            &ORDER.replace(r#""ordType":"limit""#, &format!(r#""ordType":"{kind}""#)),
            5.0,
        );
        let o = &e.store().orders()[0];
        assert_eq!(o.id, "123", "{kind}");
        assert_eq!(o.filled, 0.01, "{kind}");
        assert_eq!(o.client_order_id.as_deref(), Some("caller123"), "{kind}");
    }
}

// Real order: the parent's effective arrives first on the business socket.
#[test]
fn triggered_order_row_survives_its_parent_algo_going_effective() {
    let (mut e, private, business, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    ws(
        &mut e,
        business,
        r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT-SWAP","algoId":"algo9","ordId":"900","ordType":"trigger","state":"effective","side":"buy","sz":"4","triggerPx":"39000","triggerPxType":"last","ordPx":"39000"}]}"#,
    );
    ws(
        &mut e,
        private,
        r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT-SWAP","ordId":"900","algoId":"algo9","ordType":"limit","state":"live","side":"buy","sz":"4","accFillSz":"0","px":"39000"}]}"#,
    );
    assert!(e.store().order("900").is_some());
}

// OKX's published `orders` push (docs-v5 "WS / Order channel", "Push data
// example", fetched 2026-11-25), verbatim except where that page's field table
// says a triggered stop-market child differs: `algoId`/`algoClOrdId` ("a value
// when algo order is triggered"), `source` 7 ("the normal order triggered by the
// TP/SL order"), `ordType` market, and a SWAP instrument and size. No recorded
// live capture of such a child exists in this repo.
const TRIGGERED_STOP_MARKET_FILLED: &str = r#"{"arg":{"channel":"orders","instType":"SWAP","instId":"BTC-USDT-SWAP","uid":"614488474791936"},"data":[{"accFillSz":"1","algoClOrdId":"0f6b1d2c3e4a5b6c7d8e9f0a1b2c3d4e","algoId":"452197707845865000","amendResult":"","amendSource":"","avgPx":"31527.1","cancelSource":"","category":"normal","ccy":"","clOrdId":"","code":"0","cTime":"1654084334977","execType":"T","fee":"-0.02522168","feeCcy":"USDT","fillFee":"-0.02522168","fillFeeCcy":"USDT","fillNotionalUsd":"31.50818374","fillPx":"31527.1","fillSz":"1","fillPnl":"0.01","fillTime":"1654084353263","fillPxVol":"","fillPxUsd":"","fillMarkVol":"","fillFwdPx":"","fillMarkPx":"","fillIdxPx":"","instId":"BTC-USDT-SWAP","instType":"SWAP","lever":"10","msg":"","notionalUsd":"31.50818374","ordId":"452197707845865472","ordType":"market","pnl":"0","posSide":"net","px":"","pxUsd":"","pxVol":"","pxType":"","quickMgnType":"","rebate":"0","rebateCcy":"USDT","reduceOnly":"true","reqId":"","side":"sell","attachAlgoClOrdId":"","slOrdPx":"","slTriggerPx":"","slTriggerPxType":"last","source":"7","state":"filled","stpId":"","stpMode":"","sz":"1","tag":"","tdMode":"cross","tgtCcy":"","tpOrdPx":"","tpTriggerPx":"","tpTriggerPxType":"last","attachAlgoOrds":[],"tradeId":"242589207","tradeQuoteCcy":"USDT","lastPx":"38892.2","uTime":"1654084353264","isTpLimit":"false","riskBypassResult":"","linkedAlgoOrd":{"algoId":""}}]}"#;

/// (order id, its algo's identities), each on the fill's own symbol.
fn triggered(actions: &[Action]) -> Vec<(String, Vec<String>)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::OrderTriggered {
                symbol,
                order_id,
                by,
            }) => {
                assert_eq!(symbol, "BTCUSDT", "the child's symbol");
                Some((order_id.clone(), by.clone()))
            }
            _ => None,
        })
        .collect()
}

// AGT-196: a stop-market child's first private frame is already `filled`, so no
// row for it is ever stored. Its fill still names the algo that placed it, by
// `algoId` and `algoClOrdId`, so the placer's host can claim it.
#[test]
fn a_stop_market_child_filled_in_its_first_frame_names_its_algo_with_the_fill() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    e.take_frame(6.0);
    ws(&mut e, private, TRIGGERED_STOP_MARKET_FILLED);
    let actions = prepared(&mut e, 7.0);
    assert!(
        e.store().order("452197707845865472").is_none(),
        "no row stored"
    );
    let fills = safe_cex_engine::wire::fills(e.take_frame(8.0).unwrap()).unwrap();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].order_id, "452197707845865472");
    assert_eq!(
        triggered(&actions),
        [(
            "452197707845865472".to_owned(),
            vec![
                "452197707845865000".to_owned(),
                "0f6b1d2c3e4a5b6c7d8e9f0a1b2c3d4e".to_owned()
            ]
        )]
    );
}

// A trigger-limit child that rests first links on its later fill too, by
// `algoClOrdId` alone when that is all it carries; a plain order links nothing.
// Hand-built rows in OKX's documented `orders` field names, not a live capture.
#[test]
fn a_resting_triggered_child_links_on_its_fill_and_a_plain_order_never_does() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    let child = r#"{"instId":"BTC-USDT-SWAP","ordId":"900","clOrdId":"","algoId":"","algoClOrdId":"tsalgo900","ordType":"limit","state":"live","side":"buy","sz":"4","accFillSz":"0","px":"39000"}"#;
    let plain = r#"{"instId":"BTC-USDT-SWAP","ordId":"901","clOrdId":"caller901","algoId":"","algoClOrdId":"","ordType":"limit","state":"live","side":"buy","sz":"4","accFillSz":"0","px":"38000"}"#;
    for row in [child, plain] {
        ws(
            &mut e,
            private,
            &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{row}]}}"#),
        );
    }
    assert!(triggered(&prepared(&mut e, 6.0)).is_empty(), "no fill yet");
    for row in [child, plain] {
        let filled = row.replace("\"live\"", "\"filled\"").replace(
            "\"accFillSz\":\"0\"",
            "\"accFillSz\":\"4\",\"fillSz\":\"4\",\"fillPx\":\"39000\",\"tradeId\":\"t\"",
        );
        ws(
            &mut e,
            private,
            &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{filled}]}}"#),
        );
    }
    assert_eq!(
        triggered(&prepared(&mut e, 7.0)),
        [("900".to_owned(), vec!["tsalgo900".to_owned()])]
    );
}

#[test]
fn a_failed_algo_is_reported_once_and_ends() {
    let stop = r#"{"instId":"BTC-USDT-SWAP","algoId":"algo5","ordType":"conditional","state":"live","side":"sell","sz":"4","slTriggerPx":"36000","slOrdPx":"-1","reduceOnly":"true"}"#;
    // A pair fails as one, so its notice names neither leg.
    let pair = stop.replace("conditional", "oco").replace(
        r#""reduceOnly""#,
        r#""tpTriggerPx":"42000","tpOrdPx":"-1","reduceOnly""#,
    );
    for (state, row, kind) in [
        ("order_failed", stop, Some("stop_market")),
        ("partially_failed", stop, Some("stop_market")),
        ("order_failed", &pair, None),
    ] {
        let (mut e, _, business, pending) = startup();
        complete(&mut e, pending, "", 5.0);
        let frame = |row: &str| format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#);
        ws(&mut e, business, &frame(row));
        actions(&mut e);
        let failed = row.replace("\"live\"", &format!("\"{state}\""));
        ws(&mut e, business, &frame(&failed));
        ws(&mut e, business, &frame(&failed));
        let told: Vec<_> = actions(&mut e)
            .into_iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) if event.code == "order.rejected" => {
                    Some(event)
                }
                _ => None,
            })
            .collect();
        assert_eq!(told.len(), 1, "{state} {told:?}");
        assert!(told[0].message.contains("algo5"));
        let named = told[0].fields.iter().find(|(name, _)| *name == "orderType");
        assert_eq!(named.map(|(_, value)| value), kind.map(Into::into).as_ref());
        assert_eq!(
            e.store().order("algo5_sl").unwrap().status,
            safe_cex_engine::model::OrderStatus::Canceled,
            "{state}"
        );
    }
}

/// TEAL-1318: a failed stop or take profit is marked for the server, a failed entry is not.
#[test]
fn a_failed_stop_is_marked_as_refused_when_it_triggered() {
    use safe_cex_engine::refused_trigger::{RefusedTrigger, TriggerRefusal as Why, Triggered};
    let (stop, target) = (Triggered::StopLoss, Triggered::TakeProfit);
    let row = |kind: &str, prices: &str, rest: &str, code: &str, state: &str| {
        format!(
            r#"{{"instId":"BTC-USDT-SWAP","algoId":"algo5","algoClOrdId":"mine","ordType":"{kind}","state":"{state}","side":"sell","sz":"4",{prices},{rest},"failCode":"{code}"}}"#
        )
    };
    let sl = r#""slTriggerPx":"36000","slOrdPx":"-1""#;
    let tp = r#""tpTriggerPx":"42000","tpOrdPx":"-1""#;
    let both = format!("{sl},{tp}");
    let closing = r#""reduceOnly":"true""#;
    for (kind, prices, rest, code, expected) in [
        (
            "conditional",
            sl,
            closing,
            "51008",
            Some((stop, Why::InsufficientMargin)),
        ),
        (
            "conditional",
            tp,
            closing,
            "51020",
            Some((target, Why::BelowMinimum(None))),
        ),
        // OKX answered this beside an open position too.
        (
            "conditional",
            sl,
            closing,
            "51169",
            Some((stop, Why::Other)),
        ),
        ("conditional", sl, closing, "", Some((stop, Why::Other))),
        // A pair is the leg OKX says triggered, and neither when it does not say.
        (
            "oco",
            &both,
            r#""reduceOnly":"true","actualSide":"tp""#,
            "51008",
            Some((target, Why::InsufficientMargin)),
        ),
        (
            "oco",
            &both,
            r#""reduceOnly":"true","actualSide":"sl""#,
            "51008",
            Some((stop, Why::InsufficientMargin)),
        ),
        (
            "oco",
            &both,
            r#""reduceOnly":"true","actualSide":"""#,
            "51008",
            Some((Triggered::Pair, Why::InsufficientMargin)),
        ),
        (
            "oco",
            &both,
            closing,
            "51008",
            Some((Triggered::Pair, Why::InsufficientMargin)),
        ),
        // Hedge mode, placed elsewhere without the flag.
        (
            "conditional",
            sl,
            r#""posSide":"long""#,
            "51008",
            Some((stop, Why::InsufficientMargin)),
        ),
        ("conditional", sl, r#""posSide":"short""#, "51008", None),
        (
            "trigger",
            r#""triggerPx":"36000""#,
            r#""posSide":"net""#,
            "51008",
            None,
        ),
    ] {
        let (mut e, _, business, pending) = startup();
        complete(&mut e, pending, "", 5.0);
        for state in ["live", "order_failed", "order_failed"] {
            let row = row(kind, prices, rest, code, state);
            ws(
                &mut e,
                business,
                &format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#),
            );
        }
        let marked: Vec<_> = actions(&mut e)
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) => RefusedTrigger::read(event),
                _ => None,
            })
            .collect();
        let told = marked.iter().map(|m| (m.triggered, m.refusal));
        assert_eq!(
            told.collect::<Vec<_>>(),
            expected.into_iter().collect::<Vec<_>>(),
            "{kind} {rest} {code}"
        );
        for refused in marked {
            assert_eq!(refused.side, safe_cex_engine::model::OrderSide::Sell);
            assert_eq!(refused.client_order_id.as_deref(), Some("mine"));
            assert!(refused.order_id.starts_with("algo5"));
        }
    }
}

// Whether OKX sends these is unknown; one such field must not hide a row.
#[test]
fn a_null_number_or_escape_in_a_row_keeps_it() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, "", 5.0);
    ws(
        &mut e,
        private,
        r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT-SWAP","ordId":"501","ordType":"limit","state":"live","side":"buy","sz":4,"accFillSz":"0","px":"38000","lever":null,"reduceOnly":null,"clOrdId":"a\/b"}]}"#,
    );
    let order = e.store().order("501").expect("row kept");
    assert_eq!(order.client_order_id.as_deref(), Some("a/b"));
    ws(
        &mut e,
        private,
        r#"{"arg":{"channel":"positions"},"data":[{"instId":"BTC-USDT-SWAP","instType":"SWAP","pos":"2","posSide":"net","avgPx":"38000","markPx":"38000","lever":null,"upl":"0","liqPx":"","mgnMode":"cross","imr":null,"mmr":"1","ccy":"USDT"}]}"#,
    );
    assert!(e.store().positions().iter().any(|p| p.contracts != 0.0));
}

// TEAL-271: an order frame that moves an order's remaining size moves its reserve at once,
// not at the next census, account read or 2 s tick.
#[test]
fn an_order_frame_recomputes_the_margin_its_order_reserves() {
    let (mut e, private, _, pending) = startup();
    complete(&mut e, pending, ORDER, 5.0);
    let usdt_used = |e: &Engine<Okx>| {
        e.store()
            .currency_balances()
            .unwrap_or_default()
            .iter()
            .find(|c| c.currency == "USDT")
            .map(|c| c.balance.used)
            .unwrap()
    };
    // 3 of 4 contracts open: 0.03 BTC at 38000 on 10x, plus the 10% buffer.
    assert_eq!(e.store().balance().free, 4674.6);
    let reserved = usdt_used(&e);
    let partial = ORDER.replace("\"live\"", "\"partially_filled\"").replace(
        "\"accFillSz\":\"1\"",
        "\"accFillSz\":\"3\",\"fillSz\":\"2\",\"fillPx\":\"38000\",\"tradeId\":\"988\"",
    );
    ws(
        &mut e,
        private,
        &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{partial}]}}"#),
    );
    assert_eq!(e.store().orders()[0].remaining, 0.01);
    assert!((e.store().balance().free - 4758.2).abs() < 1e-9);
    assert!((reserved - usdt_used(&e) - 83.6).abs() < 1e-9);
    let canceled = partial.replace("\"partially_filled\"", "\"canceled\"");
    ws(
        &mut e,
        private,
        &format!(r#"{{"arg":{{"channel":"orders"}},"data":[{canceled}]}}"#),
    );
    assert_eq!(e.store().balance().free, 4800.0);
    assert!((reserved - usdt_used(&e) - 125.4).abs() < 1e-9);
}

#[test]
fn malformed_position_notification_fences_an_older_census() {
    let (mut e, private, _, pending) = startup();
    e.handle(6.0, Event::WsMessage { socket: private, text: r#"{"arg":{"channel":"positions"},"data":[{"instId":"BTC-USDT-SWAP","pos":"bad"}]}"# });
    assert!(!e.store().positions_complete());
    complete_inflight(&mut e, pending, ORDER, 7.0);
    assert!(!e.store().positions_complete());
}

#[test]
fn missing_position_data_revokes_completeness() {
    let (mut e, socket, _, pending) = startup();
    complete(&mut e, pending, ORDER, 5.0);
    assert!(e.store().positions_complete());
    e.handle(
        6.0,
        Event::WsMessage {
            socket,
            text: r#"{"arg":{"channel":"positions"}}"#,
        },
    );
    assert!(!e.store().positions_complete());
}

/// TEAL-550: a standalone stop's `algoClOrdId` is its client order ID, on the REST
/// pending read and the `orders-algo` channel alike. Rows trimmed from a live
/// capture (2026-12-13, DOGE-USDT-SWAP, renamed to the fixture market).
#[test]
fn a_stop_row_carries_its_algo_client_id_from_rest_and_ws() {
    let rest_row = r#"{"algoClOrdId":"tsaslvtfgojPg9jQ2npaYP8oRA8I3eIA","algoId":"4183027663486201857","clOrdId":"","closeFraction":"","instId":"BTC-USDT-SWAP","instType":"SWAP","ordId":"","ordType":"conditional","posSide":"net","reduceOnly":"true","side":"sell","slOrdPx":"-1","slTriggerPx":"36000","slTriggerPxType":"mark","state":"live","sz":"0.1","tag":"","tpOrdPx":"","tpTriggerPx":"","tpTriggerPxType":""}"#;
    let (mut e, _, business, mut requests) = startup();
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else if r.url.contains("/positions?") {
            envelope(POSITION)
        } else if r.url.contains("orders-algo-pending") && r.url.contains("conditional") {
            envelope(rest_row)
        } else {
            envelope("")
        };
        reply(&mut e, &a, &body, 5.0);
        requests.extend(
            prepared(&mut e, 5.0)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
    let stop = e
        .store()
        .order("4183027663486201857_sl")
        .expect("REST stop row");
    assert_eq!(stop.kind, safe_cex_engine::model::OrderType::StopLoss);
    assert_eq!(
        stop.client_order_id.as_deref(),
        Some("tsaslvtfgojPg9jQ2npaYP8oRA8I3eIA")
    );

    let ws_row = r#"{"algoClOrdId":"tsaslATHU6Cdlf7sufaXzbvLI60k1Vj8","algoId":"4183026532534071297","clOrdId":"","closeFraction":"","instId":"BTC-USDT-SWAP","instType":"SWAP","ordId":"","ordType":"conditional","posSide":"net","reduceOnly":"true","side":"sell","slOrdPx":"-1","slTriggerPx":"35000","slTriggerPxType":"mark","state":"live","sz":"0.2","tag":"","tpOrdPx":"","tpTriggerPx":""}"#;
    ws(
        &mut e,
        business,
        &format!(r#"{{"arg":{{"channel":"orders-algo","instType":"SWAP"}},"data":[{ws_row}]}}"#),
    );
    let stop = e
        .store()
        .order("4183026532534071297_sl")
        .expect("WS stop row");
    assert_eq!(
        stop.client_order_id.as_deref(),
        Some("tsaslATHU6Cdlf7sufaXzbvLI60k1Vj8")
    );
}

/// TEAL-933: OKX sends stop orders on the Business socket, so losing it hides them too.
#[test]
fn losing_the_stop_order_socket_marks_loaded_orders_stale() {
    let (mut e, private, business, mut pending) = startup();
    for (socket, topic) in [
        (private, "orders"),
        (business, "orders-algo"),
        (business, "algo-advance"),
    ] {
        pending.extend(acknowledge_order_topic(&mut e, socket, 4., topic, "SWAP"));
    }
    for action in pending
        .iter()
        .filter(|a| matches!(a, Action::Http(_)) && !is_get(a, "/api/v5/account/config"))
    {
        reply(&mut e, action, &envelope(""), 5.);
    }
    for _ in 0..8 {
        let next: Vec<_> = prepared(&mut e, 5.)
            .into_iter()
            .filter(|a| matches!(a, Action::Http(_)))
            .collect();
        for action in &next {
            reply(&mut e, action, &envelope(""), 5.);
        }
    }
    assert!(e.store().loaded().orders && !e.store().loaded().orders_stale);
    e.handle(
        6.,
        Event::WsClosed {
            socket: business,
            code: 1006,
        },
    );
    assert!(e.store().loaded().orders && e.store().loaded().orders_stale);
    assert!(e.store().loaded().positions && !e.store().loaded().positions_stale);

    // Its topics come back only after the login: a list read before that ends nothing.
    let mut timers: Vec<_> = prepared(&mut e, 6.)
        .iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*at_ms, *timer)),
            _ => None,
        })
        .collect();
    timers.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (business, at) = timers
        .into_iter()
        .find_map(|(at, timer)| {
            e.handle(at, Event::TimerFired { timer });
            prepared(&mut e, at).into_iter().find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with("/business") => {
                    Some((socket, at))
                }
                _ => None,
            })
        })
        .expect("replacement business socket");
    e.handle(at, Event::WsOpened { socket: business });
    prepared(&mut e, at);
    e.store_mut().set_orders(Vec::new());
    assert!(!e.store().loaded().orders_stale);
    e.handle(
        at,
        Event::WsMessage {
            socket: business,
            text: r#"{"event":"login","code":"0","msg":""}"#,
        },
    );
    handoff_actions(&mut e, at);
    assert!(e.store().loaded().orders_stale);
}

/// TEAL-487: OKX documents `reduceOnly` for net mode only, so in long/short mode a closer reads
/// false and only the row's `posSide` says which leg it closes.
#[test]
fn a_hedge_closer_names_its_leg_and_does_not_block_the_other_legs_stop() {
    use safe_cex_engine::model::PositionSide;
    let cases = [
        ("sell", r#","posSide":"long""#, Some(PositionSide::Long)),
        ("buy", r#","posSide":"short""#, Some(PositionSide::Short)),
        ("sell", r#","posSide":"net""#, None),
        ("sell", r#","posSide":"sideways""#, None),
        ("sell", "", None),
    ];
    let limit = |id: usize, side: &str, leg: &str| {
        let px = if side == "sell" { "60500" } else { "59500" };
        format!(
            r#"{{"instId":"BTC-USDT-SWAP","ordId":"{id}","ordType":"limit","state":"live","side":"{side}","sz":"5","accFillSz":"0","px":"{px}","lever":"10","reduceOnly":"false"{leg}}}"#
        )
    };
    let algo = |id: usize, side: &str, leg: &str| {
        format!(
            r#"{{"instId":"BTC-USDT-SWAP","algoId":"{id}","ordType":"oco","state":"live","side":"{side}","sz":"5","slTriggerPx":"58000","slOrdPx":"-1","slTriggerPxType":"last","tpTriggerPx":"62000","tpOrdPx":"-1","tpTriggerPxType":"last","reduceOnly":"false"{leg}}}"#
        )
    };
    let rows = |row: &dyn Fn(usize, &str, &str) -> String, base: usize| {
        let rows: Vec<_> = cases
            .iter()
            .enumerate()
            .map(|(i, (side, leg, _))| row(base + i, side, leg))
            .collect();
        rows.join(",")
    };
    let (mut e, private, business, pending) = startup();
    complete(&mut e, pending, &rows(&limit, 700), 5.0);
    for (socket, channel, data) in [
        (private, "orders", rows(&limit, 740)),
        (business, "orders-algo", rows(&algo, 760)),
    ] {
        let frame = format!(r#"{{"arg":{{"channel":"{channel}"}},"data":[{data}]}}"#);
        ws(&mut e, socket, &frame);
    }
    for (i, (_, _, expected)) in cases.into_iter().enumerate() {
        for id in [
            format!("{}", 700 + i),
            format!("{}", 740 + i),
            format!("{}_sl", 760 + i),
            format!("{}_tp", 760 + i),
        ] {
            let order = e.store().order(&id).unwrap_or_else(|| panic!("{id}"));
            let leg = order.extra.as_ref().and_then(|extra| extra.position_side);
            assert_eq!(leg, expected, "{id}");
        }
    }
    for id in ["700", "740"] {
        hedge_closer::assert_leg_unblocks_the_other_stop(e.store(), id, PositionSide::Long);
    }
    for id in ["701", "741"] {
        hedge_closer::assert_leg_unblocks_the_other_stop(e.store(), id, PositionSide::Short);
    }
}

/// TEAL-1099: nothing else lists positions, so a read sent before the gap must be followed by one.
#[test]
fn a_position_list_from_before_a_gap_is_read_again() {
    let (mut e, private, _, mut pending) = startup();
    let mut timers = Vec::new();
    let mut settle = |e: &mut Engine<Okx>, mut pending: Vec<Action>, now: f64| {
        let mut listed = 0;
        for _ in 0..8 {
            for action in std::mem::take(&mut pending) {
                match action {
                    Action::Http(_) if !is_get(&action, "/api/v5/account/config") => {
                        let risk = is_get(&action, "/account-position-risk?instType=SWAP");
                        listed += usize::from(is_get(&action, "/account/positions?instType=SWAP"));
                        let row = if risk { r#"{"balData":[]}"# } else { "" };
                        reply(e, &action, &envelope(row), now);
                    }
                    Action::SetTimer { timer, at_ms } => timers.push((at_ms, timer)),
                    _ => {}
                }
            }
            pending = prepared(e, now);
        }
        timers.sort_by(|a, b| a.0.total_cmp(&b.0));
        (listed, timers.clone())
    };
    e.handle(
        6.,
        Event::WsClosed {
            socket: private,
            code: 1006,
        },
    );
    pending.extend(prepared(&mut e, 6.));
    let (_, timers) = settle(&mut e, pending, 6.);
    assert!(e.store().loaded().positions && e.store().loaded().positions_stale);
    let mut again = Vec::new();
    for (at, timer) in timers.into_iter().filter(|(at, _)| *at <= 5_006.) {
        e.handle(at, Event::TimerFired { timer });
        again.extend(prepared(&mut e, at));
    }
    assert_eq!(settle(&mut e, again, 5_006.).0, 1, "listed again");
    assert!(!e.store().loaded().positions_stale);
}

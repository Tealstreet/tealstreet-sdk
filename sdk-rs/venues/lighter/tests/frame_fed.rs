//! Frame-fed Lighter: the page engine loads only the public market catalogue,
//! takes its account rows and account index from a data source's frames, and
//! sends each write as its signed transaction alone (plus the one nextNonce
//! seed its own credential needs before its first write).
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome};
use safe_cex_venue_lighter::Lighter;
use support::*;

const ACCOUNT_INDEX: u64 = 718_895;

fn page_engine() -> (Engine<Lighter>, Timers) {
    let mut e = engine(options());
    e.set_frame_fed().unwrap();
    e.start(NOW);
    let mut timers = Timers::new();
    let mut paths = Vec::new();
    for _ in 0..10 {
        let actions = drain(&mut e, &mut timers);
        if actions.is_empty() {
            break;
        }
        for action in actions {
            match action {
                Action::Http(r) => {
                    assert!(
                        r.url.ends_with("/api/v1/orderBookDetails"),
                        "frame-fed start read {}",
                        r.url
                    );
                    paths.push(r.url.clone());
                    reply(&mut e, &r, 200, META);
                }
                Action::WsConnect { .. } => panic!("frame-fed start opened a socket"),
                _ => {}
            }
        }
    }
    assert_eq!(paths.len(), 1, "{paths:?}");
    assert!(e.store().loaded().markets);
    (e, timers)
}

/// Every action until `until`, timers included; asserts none opens a socket.
fn run(e: &mut Engine<Lighter>, timers: &mut Timers, until: f64) -> Vec<Action> {
    let actions = advance(e, timers, until);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::WsConnect { .. })),
        "a frame-fed engine opens no socket"
    );
    actions
}

fn http(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r.clone()),
            _ => None,
        })
        .collect()
}

fn terminal(actions: &[Action], command: u32) -> Option<Notice> {
    actions.iter().find_map(|a| match a {
        Action::Notice(
            n @ (Notice::CommandDone { command: c, .. } | Notice::CommandFailed { command: c, .. }),
        ) if *c == command => Some(n.clone()),
        _ => None,
    })
}

/// A data source's snapshot: resting order 42 on ETH and Lighter's VENUE_STATE
/// (version 1: account 718895, tier plus).
fn source_frame() -> Vec<u8> {
    source_frame_with(None)
}

/// The same snapshot with ETH at `leverage` (cross).
fn source_frame_with(leverage: Option<f64>) -> Vec<u8> {
    source_frame_of(leverage, Vec::new())
}

/// The same snapshot with `more` orders resting beside order 42.
fn source_frame_of(leverage: Option<f64>, more: Vec<Order>) -> Vec<u8> {
    source_frame_holding(leverage, more, Vec::new())
}

fn source_frame_holding(
    leverage: Option<f64>,
    more: Vec<Order>,
    held: Vec<safe_cex_engine::model::Position>,
) -> Vec<u8> {
    let mut source = safe_cex_engine::Store::default();
    if let Some(leverage) = leverage {
        source.update_setting("ETH", |s| {
            s.leverage = leverage;
            s.margin_type = Some(MarginType::Cross);
        });
    }
    let mut orders = vec![resting()];
    orders.extend(more);
    source.set_orders(orders);
    source.set_positions(held);
    snapshot_frame(&source)
}

fn resting() -> Order {
    Order {
        id: "42".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "ETH".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 90.0,
        amount: 2.0,
        filled: 0.0,
        remaining: 2.0,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn snapshot_frame(source: &safe_cex_engine::Store) -> Vec<u8> {
    let mut state = vec![1u8, 1];
    state.extend_from_slice(&ACCOUNT_INDEX.to_le_bytes());
    state.push(3);
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.0);
    source.write(&source.account_snapshot(), &mut writer);
    writer.venue_state(&state);
    writer.finish()
}

fn fed() -> (Engine<Lighter>, Timers) {
    let (mut e, mut timers) = page_engine();
    e.apply_frame(NOW, &source_frame(), true).unwrap();
    assert!(e.store().order("42").is_some());
    assert!(http(&run(&mut e, &mut timers, NOW)).is_empty());
    (e, timers)
}

fn limit(price: f64) -> PlaceOrderOpts {
    serde_json::from_value(serde_json::json!(
        {"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":price}
    ))
    .unwrap()
}

fn place(e: &mut Engine<Lighter>, command: u32, orders: Vec<PlaceOrderOpts>) {
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders { command, orders }),
    );
}

fn seed_nonce(e: &mut Engine<Lighter>, timers: &mut Timers) -> Vec<Action> {
    let sent = http(&run(e, timers, NOW));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]
            .url
            .ends_with("/api/v1/nextNonce?account_index=718895&api_key_index=1"),
        "{}",
        sent[0].url
    );
    reply(e, &sent[0], 200, r#"{"code":200,"nonce":10}"#);
    run(e, timers, NOW)
}

fn ack(e: &mut Engine<Lighter>, timers: &mut Timers, r: &HttpRequest) -> Vec<Action> {
    reply(e, r, 200, r#"{"code":200,"tx_hash":"transaction-hash"}"#);
    let actions = run(e, timers, NOW);
    if r.body.as_deref().unwrap().contains("tx_type=15") {
        // An acknowledged cancel is proven by its own read of the ended orders.
        let id = tx_info(r)["Index"].as_u64().unwrap();
        let mut out = answer_cancels(e, NOW, actions, &[id]);
        out.extend(run(e, timers, NOW));
        return out;
    }
    if !creates(r) {
        return actions;
    }
    // A frame-fed placement is proven by its own accountOrders read too.
    let proofs = http(&actions)
        .iter()
        .filter(|p| p.url.contains("/api/v1/accountOrders?"))
        .count();
    assert_eq!(proofs, 1, "{actions:?}");
    let mut out = answer_proofs(e, NOW, actions, "open");
    out.extend(run(e, timers, NOW));
    out
}

/// The page's reads can fail while its data source still streams the account (FGM).
#[test]
fn a_stop_the_source_lists_as_taken_is_placed_even_when_the_page_reads_fail() {
    for taken in [true, false] {
        let (mut e, mut timers) = fed();
        let stop = serde_json::from_value(serde_json::json!(
            {"symbol":"ETH","type":"stop_market","side":"sell","amount":0.2,"price":80}
        ))
        .unwrap();
        place(&mut e, 7, vec![stop]);
        let sent = http(&seed_nonce(&mut e, &mut timers));
        let send = sent.iter().find(|r| creates(r)).expect("stop write");
        reply(&mut e, send, 200, r#"{"code":200,"tx_hash":"0xstop"}"#);
        let reads = http(&run(&mut e, &mut timers, NOW));
        let read = reads
            .iter()
            .find(|r| r.url.contains("/api/v1/accountOrders?"))
            .expect("proof read");
        let id = proof_ids(read).remove(0);

        let mut source = safe_cex_engine::Store::default();
        source.set_orders(vec![
            resting(),
            Order {
                id: "77".into(),
                kind: OrderType::StopLoss,
                side: OrderSide::Sell,
                price: 80.0,
                amount: 0.2,
                remaining: 0.2,
                reduce_only: true,
                client_order_id: Some(id.clone()),
                extra: Some(OrderExtra {
                    taken,
                    ..OrderExtra::default()
                }),
                ..resting()
            },
        ]);
        e.apply_frame(NOW, &snapshot_frame(&source), true).unwrap();
        reply(&mut e, read, 429, "<html>Too many requests</html>");
        let done = terminal(&run(&mut e, &mut timers, NOW), 7);
        if !taken {
            assert!(
                done.is_none(),
                "still in progress, or an older source: {done:?}"
            );
            continue;
        }
        let Some(Notice::CommandDone { result, .. }) = done else {
            panic!("a listed stop is placed: {done:?}");
        };
        assert_eq!(result, format!("[\"{id}\"]"));
    }
}

#[test]
fn frame_fed_start_reads_only_the_market_catalogue_and_never_polls() {
    let (mut e, mut timers) = page_engine();
    let later = http(&run(&mut e, &mut timers, NOW + 300_000.0));
    assert!(
        later.is_empty(),
        "no ticker seed, poll or account read: {later:?}"
    );
    assert!(timers.is_empty(), "no poll or keepalive timer: {timers:?}");
}

#[test]
fn unknown_telemetry_once_in_frame_fed_whole_and_streamed_delivery() {
    for streamed in [false, true] {
        for (status, body, expected) in [
            (408, "unproven", 1),
            (429, "unproven", 1),
            (503, "unproven", 1),
            (200, "not json", 1),
            (400, r#"{"code":21600,"message":"invalid order"}"#, 0),
        ] {
            let (mut e, mut timers) = fed();
            place(&mut e, 7, vec![limit(90.)]);
            let actions = seed_nonce(&mut e, &mut timers);
            let requests = http(&actions);
            assert_eq!(requests.len(), 1);
            let r = &requests[0];
            if streamed {
                e.handle(
                    NOW,
                    Event::HttpStart {
                        request: r.id,
                        status,
                        headers: "",
                    },
                );
                e.handle(
                    NOW,
                    Event::HttpChunk {
                        request: r.id,
                        data: body.as_bytes(),
                    },
                );
                e.handle(NOW, Event::HttpEnd { request: r.id });
            } else {
                reply(&mut e, r, status, body);
            }
            let actions = run(&mut e, &mut timers, NOW);
            assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown")).count(), expected, "{status}, streamed={streamed}: {actions:?}");
            assert!(
                matches!(terminal(&actions, 7), Some(Notice::CommandFailed { error, .. }) if error.outcome == Some(if expected == 1 { Outcome::Unknown } else { Outcome::Rejected }))
            );
            assert!(
                http(&actions).is_empty(),
                "telemetry must not send a write or read"
            );
            reply(&mut e, r, status, body);
            assert!(!run(&mut e, &mut timers, NOW).iter().any(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown")));
        }
    }
}

#[test]
fn an_ingested_account_places_with_no_account_tier_or_approval_read() {
    let (mut e, mut timers) = fed();
    place(&mut e, 1, vec![limit(90.0)]);
    let after_seed = seed_nonce(&mut e, &mut timers);
    let sent = http(&after_seed);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.ends_with("/api/v1/sendTx"), "{}", sent[0].url);
    let done = ack(&mut e, &mut timers, &sent[0]);
    assert!(
        matches!(terminal(&done, 1), Some(Notice::CommandDone { .. })),
        "{done:?}"
    );
    assert!(http(&done).is_empty(), "no post-write read: {done:?}");

    // A seeded counter: the next placement is exactly its one write.
    place(&mut e, 2, vec![limit(89.0)]);
    let sent = http(&run(&mut e, &mut timers, NOW));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.ends_with("/api/v1/sendTx"), "{}", sent[0].url);
    let done = ack(&mut e, &mut timers, &sent[0]);
    assert!(matches!(
        terminal(&done, 2),
        Some(Notice::CommandDone { .. })
    ));
    assert!(http(&run(&mut e, &mut timers, NOW + 300_000.0)).is_empty());
}

#[test]
fn a_cancel_of_an_ingested_order_is_its_one_write() {
    let (mut e, mut timers) = fed();
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 3,
            ids: vec!["42".into()],
        }),
    );
    let after_seed = seed_nonce(&mut e, &mut timers);
    let sent = http(&after_seed);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.ends_with("/api/v1/sendTx"));
    let body = sent[0].body.as_deref().unwrap();
    assert!(body.contains("tx_type=15"), "a cancel transaction: {body}");
    let done = ack(&mut e, &mut timers, &sent[0]);
    assert!(
        matches!(terminal(&done, 3), Some(Notice::CommandDone { .. })),
        "{done:?}"
    );
    assert!(
        http(&done).is_empty(),
        "no read besides its proof: {done:?}"
    );
}

#[test]
fn a_stale_page_cancels_a_visible_row_missing_from_its_store() {
    let (mut e, mut timers) = fed();
    let mut visible = e.store().order("42").unwrap().clone();
    visible.id = "43".into();
    assert!(e.apply_frame(NOW, &[0], false).is_err());
    e.handle(
        NOW,
        Event::Command(Command::CancelSymbolOrders {
            command: 20,
            symbol: "ETH".into(),
        }),
    );
    let sent = http(&seed_nonce(&mut e, &mut timers));
    assert_eq!(sent.len(), 1);
    ack(&mut e, &mut timers, &sent[0]);
    assert!(e.store().order("43").is_none());
    assert!(e.store().lost_order("43").is_none());
    e.handle(
        NOW,
        Event::Command(Command::CancelVisibleOrder {
            command: 21,
            order: Box::new(visible),
        }),
    );
    let sent = http(&run(&mut e, &mut timers, NOW));
    assert_eq!(sent.len(), 1, "the UI-only row must reach the venue");
    assert!(sent[0].body.as_deref().unwrap().contains("tx_type=15"));
    assert_eq!(
        tx_info(&sent[0])["Index"],
        43,
        "the pin names the native order"
    );
    let done = ack(&mut e, &mut timers, &sent[0]);
    assert!(matches!(
        terminal(&done, 21),
        Some(Notice::CommandDone { .. })
    ));
}

fn stale_page_with_visible_row() -> (Engine<Lighter>, Timers, Order) {
    let (mut e, timers) = fed();
    let mut visible = e.store().order("42").unwrap().clone();
    visible.id = "43".into();
    assert!(e.apply_frame(NOW, &[0], false).is_err());
    (e, timers, visible)
}

fn visible_cancel(e: &mut Engine<Lighter>, command: u32, order: &Order) {
    e.handle(
        NOW,
        Event::Command(Command::CancelVisibleOrder {
            command,
            order: Box::new(order.clone()),
        }),
    );
}

fn nuke(e: &mut Engine<Lighter>, command: u32) {
    e.handle(
        NOW,
        Event::Command(Command::CancelSymbolOrders {
            command,
            symbol: "ETH".into(),
        }),
    );
}

/// TEAL-303 double nuke: the extra cancel is the page's first write, still waiting
/// on nextNonce, when the next nuke arrives. It never sent, so it ends NotSent.
#[test]
fn another_nuke_retires_an_extra_cancel_still_reading_its_nonce() {
    let (mut e, mut timers, visible) = stale_page_with_visible_row();
    visible_cancel(&mut e, 21, &visible);
    let nonce = http(&run(&mut e, &mut timers, NOW));
    assert_eq!(nonce.len(), 1, "{nonce:?}");
    assert!(
        nonce[0].url.contains("/api/v1/nextNonce?"),
        "{}",
        nonce[0].url
    );
    nuke(&mut e, 22);
    let actions = run(&mut e, &mut timers, NOW);
    assert!(
        matches!(terminal(&actions, 21), Some(Notice::CommandFailed { error, .. }) if error.outcome == Some(Outcome::NotSent)),
        "{actions:?}"
    );
    assert!(e.store().lost_order("43").is_none(), "its pin ends with it");
    reply(&mut e, &nonce[0], 200, r#"{"code":200,"nonce":10}"#);
    let late = run(&mut e, &mut timers, NOW);
    assert!(terminal(&late, 21).is_none(), "{late:?}");
    let reseed = http(&actions)
        .into_iter()
        .chain(http(&late))
        .filter(|r| r.url.contains("/api/v1/nextNonce?"))
        .collect::<Vec<_>>();
    assert_eq!(
        reseed.len(),
        1,
        "the nuke seeds its own nonce: {actions:?} {late:?}"
    );
    reply(&mut e, &reseed[0], 200, r#"{"code":200,"nonce":10}"#);
    let sent = http(&run(&mut e, &mut timers, NOW));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.ends_with("/api/v1/sendTx"), "{}", sent[0].url);
    let done = ack(&mut e, &mut timers, &sent[0]);
    assert!(
        matches!(terminal(&done, 22), Some(Notice::CommandDone { .. })),
        "{done:?}"
    );
    // The page engine keeps writing.
    visible_cancel(&mut e, 23, &visible);
    let sent = http(&run(&mut e, &mut timers, NOW));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].body.as_deref().unwrap().contains("tx_type=15"));
}

/// Control: an extra cancel already sent ends Unknown, and its late reply settles nothing.
#[test]
fn another_nuke_leaves_a_sent_extra_cancel_unknown() {
    let (mut e, mut timers, visible) = stale_page_with_visible_row();
    visible_cancel(&mut e, 21, &visible);
    let extra = http(&seed_nonce(&mut e, &mut timers));
    assert_eq!(extra.len(), 1, "{extra:?}");
    assert!(extra[0].body.as_deref().unwrap().contains("tx_type=15"));
    nuke(&mut e, 22);
    let mut actions = run(&mut e, &mut timers, NOW);
    assert!(
        matches!(terminal(&actions, 21), Some(Notice::CommandFailed { error, .. }) if error.outcome == Some(Outcome::Unknown)),
        "{actions:?}"
    );
    if let Some(nonce) = http(&actions)
        .into_iter()
        .find(|r| r.url.contains("/api/v1/nextNonce?"))
    {
        reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":11}"#);
        actions = run(&mut e, &mut timers, NOW);
    }
    let main = http(&actions);
    assert_eq!(main.len(), 1, "{actions:?}");
    assert!(main[0].url.ends_with("/api/v1/sendTx"), "{}", main[0].url);
    let late = ack(&mut e, &mut timers, &extra[0]);
    assert!(
        terminal(&late, 21).is_none() && terminal(&late, 22).is_none(),
        "{late:?}"
    );
    let done = ack(&mut e, &mut timers, &main[0]);
    assert!(
        matches!(terminal(&done, 22), Some(Notice::CommandDone { .. })),
        "{done:?}"
    );
}

/// A creating row's id is a placeholder: never a UI-only cancel target.
#[test]
fn a_creating_visible_row_is_refused_unsent() {
    let (mut e, mut timers, mut visible) = stale_page_with_visible_row();
    visible.status = OrderStatus::Creating;
    visible_cancel(&mut e, 21, &visible);
    let actions = run(&mut e, &mut timers, NOW);
    assert!(http(&actions).is_empty(), "{actions:?}");
    assert!(
        matches!(terminal(&actions, 21), Some(Notice::CommandFailed { error, .. }) if error.outcome == Some(Outcome::NotSent)),
        "{actions:?}"
    );
    assert!(e.store().lost_order("43").is_none());
}

#[test]
fn an_unknown_placement_is_never_re_sent_or_read_back() {
    let (mut e, mut timers) = fed();
    place(&mut e, 4, vec![limit(90.0)]);
    let sent = http(&seed_nonce(&mut e, &mut timers));
    assert_eq!(sent.len(), 1, "{sent:?}");
    e.handle(
        NOW,
        Event::HttpFailed {
            request: sent[0].id,
            error: "connection reset",
        },
    );
    let out = run(&mut e, &mut timers, NOW + 300_000.0);
    assert!(
        matches!(terminal(&out, 4), Some(Notice::CommandFailed { error, .. }) if error.outcome == Some(Outcome::Unknown)),
        "{out:?}"
    );
    assert!(http(&out).is_empty(), "no re-send or read: {out:?}");
}

fn grouped(price: u32) -> PlaceOrderOpts {
    serde_json::from_value(serde_json::json!(
        {"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":price,"stopLoss":80,"takeProfit":100}
    ))
    .unwrap()
}

/// The client order indexes of a grouped transaction: entry, stop loss, take profit.
fn legs(sent: &HttpRequest) -> Vec<String> {
    assert!(sent.body.as_deref().unwrap().contains("tx_type=28"));
    tx_info(sent)["Orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["ClientOrderIndex"].to_string())
        .collect()
}

/// Places `orders` as command 5; returns the first grouped transaction, not yet answered.
fn send_grouped(
    e: &mut Engine<Lighter>,
    timers: &mut Timers,
    orders: Vec<PlaceOrderOpts>,
) -> HttpRequest {
    place(e, 5, orders);
    let sent = http(&seed_nonce(e, timers));
    assert_eq!(sent.len(), 1, "one grouped transaction: {sent:?}");
    sent[0].clone()
}

/// Accepts `sent`, then answers each row read with the asked-for `rows` (client index,
/// status, optionally "<status> filled <amount>") and each transaction read with `tx`, until the command ends or the time is up.
/// Returns every other action, and the time.
fn settle(
    e: &mut Engine<Lighter>,
    timers: &mut Timers,
    sent: &HttpRequest,
    rows: &[(String, &str)],
    tx: &str,
) -> (Vec<Action>, f64) {
    settle_by(e, timers, sent, rows, |_| tx.to_owned())
}
/// `settle` whose transaction answer depends on when it is read.
fn settle_by(
    e: &mut Engine<Lighter>,
    timers: &mut Timers,
    sent: &HttpRequest,
    rows: &[(String, &str)],
    tx: impl Fn(f64) -> String,
) -> (Vec<Action>, f64) {
    reply(e, sent, 200, r#"{"code":200,"tx_hash":"transaction-hash"}"#);
    let (mut out, mut now) = (Vec::new(), NOW);
    while now <= NOW + 15_000.0 {
        let actions = run(e, timers, now);
        // Answers may settle more at this same instant; time moves only once it is quiet.
        let quiet = actions.is_empty();
        for action in actions {
            match &action {
                Action::Http(r) if r.url.contains("/api/v1/accountOrders?") => {
                    let asked = proof_ids(r);
                    let rows: Vec<_> = rows
                        .iter()
                        .filter(|(id, _)| asked.contains(id))
                        .map(|(id, status)| {
                            let (status, filled) =
                                status.split_once(" filled ").unwrap_or((status, "0"));
                            serde_json::json!({"client_order_index": id.parse::<u64>().unwrap(),
                                "order_index": 1, "status": status, "filled_base_amount": filled})
                        })
                        .collect();
                    let body = serde_json::json!({"code":200,"orders":rows}).to_string();
                    reply_at(e, now, r, 200, &body);
                }
                Action::Http(r) if r.url.contains("/api/v1/tx?by=hash") => {
                    reply_at(e, now, r, 200, &tx(now));
                }
                _ => out.push(action),
            }
        }
        if terminal(&out, 5).is_some() || !http(&out).is_empty() {
            break;
        }
        if quiet {
            now += 50.0;
        }
    }
    (out, now)
}
const TX_QUEUED: &str = r#"{"code":200,"status":1}"#;

fn failed(actions: &[Action]) -> safe_cex_engine::VenueError {
    match terminal(actions, 5) {
        Some(Notice::CommandFailed { error, .. }) => error,
        other => panic!("{other:?}: {actions:?}"),
    }
}

/// Each leg's role and result, as the page reads them.
fn journal(error: &safe_cex_engine::VenueError) -> Vec<(String, String)> {
    let rows = serde_json::to_value(error).unwrap()["elements"].clone();
    rows.as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|row| {
            let text = |key: &str| row[key].as_str().unwrap().to_owned();
            (text("role"), text("status"))
        })
        .collect()
}
fn roles(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(role, status)| (role.to_string(), status.to_string()))
        .collect()
}

// This test once pinned an immediate Unknown: a frame-fed engine has no private stream, so
// nothing proved the legs, and a trader told "not confirmed" placed a live order again
// (TEAL-1278). It now reads the legs by their own client order indexes, as for one order.
#[test]
fn a_grouped_placement_is_proven_by_its_own_read_without_a_stream() {
    let (mut e, mut timers) = fed();
    let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
    let ids = legs(&sent);
    let rows = [
        (ids[0].clone(), "open"),
        (ids[1].clone(), "pending"),
        (ids[2].clone(), "pending"),
    ];
    let (out, now) = settle(&mut e, &mut timers, &sent, &rows, TX_QUEUED);
    let Some(Notice::CommandDone { result, .. }) = terminal(&out, 5) else {
        panic!("{out:?}");
    };
    assert_eq!(serde_json::from_str::<Vec<String>>(&result).unwrap(), ids);
    assert_eq!(now, NOW, "the first read settles it");
    assert!(http(&out).is_empty(), "sent once: {out:?}");
}

#[test]
fn a_group_whose_stop_is_refused_names_the_stop_and_keeps_the_entry() {
    let (mut e, mut timers) = fed();
    let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
    let ids = legs(&sent);
    let rows = [
        (ids[0].clone(), "open"),
        (ids[1].clone(), "canceled-position-not-allowed"),
        (ids[2].clone(), "pending"),
    ];
    let (out, _) = settle(&mut e, &mut timers, &sent, &rows, TX_QUEUED);
    let error = failed(&out);
    assert!(
        error.message.starts_with(
            "Lighter placed the entry and take profit but not the stop loss: the position is not allowed"
        ),
        "{error:?}"
    );
    assert_eq!(error.outcome, None, "known, partly placed: {error:?}");
    assert_eq!(
        error.partial.as_ref().unwrap().order_ids,
        [ids[0].clone(), ids[2].clone()]
    );
    assert_eq!(
        journal(&error),
        roles(&[
            ("entry", "placed"),
            ("stopLoss", "notSent"),
            ("takeProfit", "placed")
        ])
    );
    assert!(e.store().order(&ids[0]).is_some() && e.store().order(&ids[2]).is_some());
    assert!(e.store().order(&ids[1]).is_none(), "the refused row goes");
    assert!(http(&out).is_empty(), "sent once: {out:?}");
}

/// A recorded `accountOrders` answer, its orders renamed to this group's client indexes.
fn recorded(fixture: &str, ids: &[String]) -> String {
    let mut body: serde_json::Value = serde_json::from_str(fixture).unwrap();
    for row in body["orders"].as_array_mut().unwrap() {
        let leg = match row["type"].as_str().unwrap() {
            "limit" => 0,
            "stop-loss" => 1,
            "take-profit" => 2,
            other => panic!("{other}"),
        };
        row["client_order_index"] = ids[leg].parse::<u64>().unwrap().into();
    }
    body.to_string()
}

/// Lighter's own rows for a resting entry with both stops, and for one the trader then
/// cancelled: the first read places either (measured live, TEAL-1278).
#[test]
fn a_group_is_placed_by_the_rows_lighter_really_answers() {
    for fixture in [
        include_str!("fixtures/grouped-entry-resting.json"),
        include_str!("fixtures/grouped-entry-cancelled.json"),
    ] {
        let (mut e, mut timers) = fed();
        let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
        let ids = legs(&sent);
        reply(
            &mut e,
            &sent,
            200,
            r#"{"code":200,"tx_hash":"transaction-hash"}"#,
        );
        let read = http(&run(&mut e, &mut timers, NOW))
            .into_iter()
            .find(|r| r.url.contains("client_order_indexes="))
            .expect("the legs are read");
        reply_at(&mut e, NOW, &read, 200, &recorded(fixture, &ids));
        let out = run(&mut e, &mut timers, NOW);
        let Some(Notice::CommandDone { result, .. }) = terminal(&out, 5) else {
            panic!("{out:?}");
        };
        assert_eq!(serde_json::from_str::<Vec<String>>(&result).unwrap(), ids);
    }
}

const NO_MARGIN: &str = "not enough margin to create the order";
/// A failed transaction whose `event_info` is `info`.
fn tx_failed(info: serde_json::Value) -> String {
    serde_json::json!({"code":200,"status":0,"event_info":info}).to_string()
}

/// The event of a group that ran, as recorded live (2026-12-29), with `ae` under `oe`. A failed
/// group's own event was never recorded: this is its likely shape, not a proven one.
fn group_event(ae: serde_json::Value) -> serde_json::Value {
    let nothing = serde_json::json!({"i": 0, "a": 0});
    serde_json::json!({"ms": 1, "m": 1, "gt": 3, "i": [],
        "oe": {"ms": 1, "m": 1, "t": null, "mo": nothing, "to": nothing, "ae": ae}, "ae": ""})
    .to_string()
    .into()
}

/// Lighter accepts the transaction, lists no row, then reports the refusal on the transaction
/// itself with the code and text of an immediate one (measured live, TEAL-1278).
#[test]
fn a_group_refused_late_gives_lighters_own_reason_and_is_never_resent() {
    let info = serde_json::json!({"code":21739,"message":NO_MARGIN});
    for info in [
        group_event(info.to_string().into()),
        info.clone(),
        info.to_string().into(),
        serde_json::json!({"ae":info}).to_string().into(),
        serde_json::json!({"ae":info.to_string()})
            .to_string()
            .into(),
    ] {
        let failed_tx = tx_failed(info);
        let (mut e, mut timers) = fed();
        let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
        let ids = legs(&sent);
        let (out, now) = settle_by(&mut e, &mut timers, &sent, &[], |now| {
            if now < NOW + 8_000.0 {
                TX_QUEUED.to_owned()
            } else {
                failed_tx.clone()
            }
        });
        let error = failed(&out);
        assert_eq!(
            (error.message.as_str(), error.outcome),
            (
                format!("Lighter did not place the order: {NO_MARGIN}").as_str(),
                Some(Outcome::Rejected)
            ),
            "{failed_tx}: {error:?}"
        );
        assert_eq!(error.venue_code.as_deref(), Some("21739"), "{failed_tx}");
        assert!((NOW + 8_000.0..NOW + 10_000.0).contains(&now), "{now}");
        assert!(ids.iter().all(|id| e.store().order(id).is_none()));
        let later = run(&mut e, &mut timers, NOW + 300_000.0);
        assert!(
            http(&out)
                .iter()
                .chain(&http(&later))
                .all(|r| !r.url.contains("sendTx")),
            "sent once: {out:?} {later:?}"
        );
    }
}

/// The code can be a stop's, and the entry of a group is never reduce-only, so the trader is not
/// told that their entry was.
#[test]
fn a_group_refused_for_a_reduce_only_leg_keeps_lighters_words() {
    let (mut e, mut timers) = fed();
    let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
    let ae = serde_json::json!({"code": 21738, "message": "invalid reduce only direction"});
    let tx = tx_failed(serde_json::json!({"ae": ae.to_string()}).to_string().into());
    let (out, _) = settle(&mut e, &mut timers, &sent, &[], &tx);
    let error = failed(&out);
    assert_eq!(
        (error.message.as_str(), error.outcome, error.cause_code),
        (
            "Lighter did not place the order: invalid reduce only direction",
            Some(Outcome::Rejected),
            None
        )
    );
    assert_eq!(error.venue_code.as_deref(), Some("21738"));
}

/// The entry rests and only its stop is missing: the failed transaction says why.
#[test]
fn a_missing_stop_beside_a_resting_entry_is_explained_by_the_transaction() {
    let info = serde_json::json!({"code":21739,"message":NO_MARGIN}).to_string();
    for info in [info.clone().into(), group_event(info.into())] {
        let (mut e, mut timers) = fed();
        let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
        let ids = legs(&sent);
        let rows = [(ids[0].clone(), "open"), (ids[2].clone(), "pending")];
        let (out, _) = settle(&mut e, &mut timers, &sent, &rows, &tx_failed(info));
        let error = failed(&out);
        assert!(
            error.message.starts_with(&format!(
                "Lighter placed the entry and take profit but not the stop loss: {NO_MARGIN}"
            )),
            "{error:?}"
        );
        assert_eq!(error.venue_code.as_deref(), Some("21739"));
        assert_eq!(error.outcome, None, "known, partly placed: {error:?}");
        assert_eq!(
            journal(&error),
            roles(&[
                ("entry", "placed"),
                ("stopLoss", "notSent"),
                ("takeProfit", "placed")
            ])
        );
        assert!(e.store().order(&ids[0]).is_some());
        assert!(http(&out).is_empty(), "sent once: {out:?}");
    }
}

/// Lighter gave a code and no words: the trader reads the code, and no words are put in its mouth.
#[test]
fn a_group_refused_with_only_a_code_shows_the_code_and_invents_no_words() {
    let (mut e, mut timers) = fed();
    let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
    let tx = tx_failed(group_event(r#"{"code":21739}"#.into()));
    let (out, _) = settle(&mut e, &mut timers, &sent, &[], &tx);
    let error = failed(&out);
    assert_eq!(
        error.message,
        "Lighter did not place the order: Lighter code 21739"
    );
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.venue_code.as_deref(), Some("21739"));
    assert_eq!(error.venue_message.as_deref(), None);
}

/// Only a failed transaction that gives its reason refuses: any other answer, with no rows or
/// with the stop's alone missing, is Unknown at the bound.
#[test]
fn a_transaction_without_a_refusal_reason_leaves_missing_legs_unknown() {
    let mut answers = vec![
        r#"{"code":200,"status":0}"#.to_owned(),
        r#"{"code":200,"status":3}"#.to_owned(),
        r#"{"code":21500,"message":"transaction not found"}"#.to_owned(),
    ];
    for info in ["", "{}", r#"{"a":1,"ae":""}"#, r#"{"code":200}"#, "false"] {
        answers.push(tx_failed(info.into()));
    }
    for info in [true.into(), false.into(), 1.into(), group_event("".into())] {
        answers.push(tx_failed(info));
    }
    for tx in &answers {
        for entry_rests in [false, true] {
            let (mut e, mut timers) = fed();
            let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
            let ids = legs(&sent);
            let rows = [(ids[0].clone(), "open"), (ids[2].clone(), "pending")];
            let rows = if entry_rests { &rows[..] } else { &[] };
            let (out, now) = settle(&mut e, &mut timers, &sent, rows, tx);
            let error = failed(&out);
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{tx}: {error:?}");
            assert_eq!(now, NOW + 10_000.0, "{tx}");
            assert!(error.message.contains(&ids[1]), "{tx}: {error:?}");
            let later = run(&mut e, &mut timers, NOW + 300_000.0);
            assert!(
                http(&out).is_empty() && http(&later).is_empty(),
                "{tx}: no re-send or read: {out:?} {later:?}"
            );
        }
    }
}

#[test]
fn a_group_refused_whole_gives_the_entrys_reason() {
    let failed_tx = r#"{"code":200,"status":0,"event_info":"{\"ae\":\"not enough margin\"}"}"#;
    for by_rows in [true, false] {
        let (mut e, mut timers) = fed();
        let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
        let ids = legs(&sent);
        let rows = [
            (ids[0].clone(), "canceled-margin-not-allowed"),
            (ids[1].clone(), "canceled-child"),
            (ids[2].clone(), "canceled-child"),
        ];
        let rows = if by_rows { &rows[..] } else { &[] };
        let (out, now) = settle(&mut e, &mut timers, &sent, rows, failed_tx);
        let error = failed(&out);
        assert_eq!(
            (error.message.as_str(), error.outcome),
            (
                "Lighter did not place the order: not enough margin",
                Some(Outcome::Rejected)
            ),
            "{error:?}"
        );
        assert_eq!(now, NOW);
        assert!(ids.iter().all(|id| e.store().order(id).is_none()));
        assert!(http(&out).is_empty(), "sent once: {out:?}");
    }
}

/// The transaction ran but reports an error, which does not say whether the entry exists. The
/// group is never refused for it: a trader told "refused" would place the entry again.
#[test]
fn a_group_whose_transaction_ran_with_an_error_is_unconfirmed_never_refused() {
    let nothing = serde_json::json!({"i": 0, "a": 0});
    // Recorded live (2026-12-29): a group's event lists its orders in `i` and nests `to` and `t`.
    let recorded =
        serde_json::json!({"gt": 3, "i": [], "oe": {"to": nothing, "t": null, "ae": ""}});
    // A single order's shape, whose two zeros do refuse a single order.
    let single = serde_json::json!({"to": nothing, "t": {"s": 0}});
    for (mut info, code) in [(recorded, 21738), (single.clone(), 21738), (single, 21739)] {
        info["ae"] = serde_json::json!({"code": code, "message": "a rule of the venue"})
            .to_string()
            .into();
        let tx = serde_json::json!({"code": 200, "status": 2, "event_info": info.to_string()});
        for entry_rests in [false, true] {
            let (mut e, mut timers) = fed();
            let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
            let ids = legs(&sent);
            let rows = [(ids[0].clone(), "open")];
            let rows = if entry_rests { &rows[..] } else { &[] };
            let (out, now) = settle(&mut e, &mut timers, &sent, rows, &tx.to_string());
            let error = failed(&out);
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{tx}: {error:?}");
            assert_eq!(now, NOW + 10_000.0, "{tx}");
            assert!(error.message.contains(&ids[0]), "{tx}: {error:?}");
            assert!(http(&out).is_empty(), "sent once: {out:?}");
        }
    }
}

/// Someone cancelled the accepted entry before the read: its children end with it.
#[test]
fn a_group_cancelled_after_its_entry_rested_was_placed() {
    let (mut e, mut timers) = fed();
    let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
    let ids = legs(&sent);
    let rows = [
        (ids[0].clone(), "canceled"),
        (ids[1].clone(), "canceled-child"),
        (ids[2].clone(), "canceled-child"),
    ];
    let (out, _) = settle(&mut e, &mut timers, &sent, &rows, TX_QUEUED);
    assert!(
        matches!(terminal(&out, 5), Some(Notice::CommandDone { .. })),
        "{out:?}"
    );
}

/// A trader's own cancel of a partly filled entry ends its stops too, and a stop can end while
/// its entry rests: either way the entry stands without them, never "placed". An unreadable
/// fill is no proof of a zero one.
#[test]
fn a_stop_cancelled_beside_a_filled_or_resting_entry_is_not_placed() {
    for entry in [
        "canceled filled 0.1",
        "canceled-too-much-slippage filled 0.1",
        "filled filled 0.2",
        "canceled filled ?",
        "open",
    ] {
        let (mut e, mut timers) = fed();
        let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
        let ids = legs(&sent);
        let rows = [
            (ids[0].clone(), entry),
            (ids[1].clone(), "canceled-child"),
            (ids[2].clone(), "canceled-child"),
        ];
        let (out, _) = settle(&mut e, &mut timers, &sent, &rows, TX_QUEUED);
        let error = failed(&out);
        assert!(
            error.message.starts_with(
                "Lighter placed the entry but not the stop loss and take profit: cancelled by Lighter"
            ),
            "{entry}: {error:?}"
        );
        assert_eq!(
            journal(&error),
            roles(&[
                ("entry", "placed"),
                ("stopLoss", "notSent"),
                ("takeProfit", "notSent")
            ]),
            "{entry}"
        );
        assert!(http(&out).is_empty(), "sent once: {out:?}");
    }
}

/// The entry's refusal decides the group even while a stop's row is behind or missing.
#[test]
fn a_refused_entry_refuses_stops_whose_rows_lag() {
    for stop in [Some("pending"), None] {
        let (mut e, mut timers) = fed();
        let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
        let ids = legs(&sent);
        let mut rows = vec![(ids[0].clone(), "canceled-margin-not-allowed")];
        rows.extend(stop.map(|status| (ids[1].clone(), status)));
        let (out, now) = settle(&mut e, &mut timers, &sent, &rows, TX_QUEUED);
        let error = failed(&out);
        assert_eq!(
            (error.message.as_str(), error.outcome, now),
            (
                "Lighter did not place the order: not enough margin",
                Some(Outcome::Rejected),
                NOW
            ),
            "{stop:?}: {error:?}"
        );
        assert!(ids.iter().all(|id| e.store().order(id).is_none()));
    }
}

/// Lighter as the page sees it. Every transaction is accepted at once.
struct Desk {
    e: Engine<Lighter>,
    timers: Timers,
    now: f64,
    /// What `nextNonce` says. It lags: a test moves it on once Lighter has confirmed something.
    counts: u64,
    /// Lighter lists a placed group as resting, and a cancelled order as cancelled.
    lists_placed: bool,
    lists_cancelled: bool,
    /// Each transaction: type, nonce, and the order a cancel names.
    sent: Vec<(u64, u64, Option<u64>)>,
    ended: Vec<Notice>,
}
impl Desk {
    /// Orders 42, 43 and 44 rest on ETH and 45 on BTC.
    fn new() -> Self {
        let (mut e, mut timers) = page_engine();
        let more = [("43", "ETH"), ("44", "ETH"), ("45", "BTC")].map(|(id, symbol)| Order {
            id: id.into(),
            symbol: symbol.into(),
            ..resting()
        });
        let held = safe_cex_engine::model::Position {
            id: "ETH:long".into(),
            symbol: "ETH".into(),
            side: safe_cex_engine::model::PositionSide::Long,
            entry_price: 90.,
            notional: 90.,
            leverage: 10.,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 0.,
            realized_pnl: None,
            contracts: 1.,
            liquidation_price: 0.,
            margin_size: None,
            last_update: None,
        };
        let frame = source_frame_holding(None, more.into(), vec![held]);
        e.apply_frame(NOW, &frame, true).unwrap();
        run(&mut e, &mut timers, NOW);
        Self {
            e,
            timers,
            now: NOW,
            counts: 10,
            lists_placed: false,
            lists_cancelled: true,
            sent: Vec::new(),
            ended: Vec::new(),
        }
    }
    fn until(&mut self, until: f64) {
        while self.now <= until {
            let actions = run(&mut self.e, &mut self.timers, self.now);
            if actions.is_empty() {
                self.now += 50.0;
            }
            for action in actions {
                match action {
                    Action::Http(r) => self.answer(&r),
                    Action::Notice(
                        end @ (Notice::CommandDone { .. } | Notice::CommandFailed { .. }),
                    ) => self.ended.push(end),
                    _ => {}
                }
            }
        }
    }
    fn later(&mut self, ms: f64) {
        self.until(self.now + ms);
    }
    fn answer(&mut self, r: &HttpRequest) {
        let cancelled = |id: u64| self.sent.iter().any(|(.., named)| *named == Some(id));
        let row = |id: u64, index: u64, status: &str| {
            serde_json::json!({"order_index": index, "client_order_index": id, "status": status,
                "filled_base_amount": "0", "initial_base_amount": "2"})
        };
        let body = if r.url.contains("/nextNonce?") {
            serde_json::json!({"code":200,"nonce":self.counts})
        } else if r.url.contains("/sendTx") {
            let tx = tx_info(r);
            let kind = if tx["Orders"].is_array() { 28 } else { 15 };
            let nonce = tx["Nonce"].as_u64().unwrap();
            self.sent.push((kind, nonce, tx["Index"].as_u64()));
            serde_json::json!({"code":200,"tx_hash":"transaction-hash"})
        } else if r.url.contains("/accountInactiveOrders?") {
            let named = self.sent.iter().filter_map(|(.., named)| *named);
            let rows: Vec<_> = named.map(|id| row(0, id, "canceled")).collect();
            let rows = if self.lists_cancelled { rows } else { vec![] };
            serde_json::json!({"code":200,"orders":rows})
        } else if r.url.contains("/accountOrders?") {
            let asked = proof_ids(r).into_iter().map(|id| id.parse().unwrap());
            let rows: Vec<_> = asked
                .filter_map(|id: u64| {
                    let status = match cancelled(id) {
                        true if self.lists_cancelled => "canceled",
                        _ if self.lists_placed => "open",
                        _ => return None,
                    };
                    Some(row(id, 1, status))
                })
                .collect();
            serde_json::json!({"code":200,"orders":rows})
        } else if r.url.contains("/tx?by=hash") {
            serde_json::json!({"code":200,"status":1})
        } else {
            return;
        };
        reply_at(&mut self.e, self.now, r, 200, &body.to_string());
    }
    fn command(&mut self, command: Command) {
        self.e.handle(self.now, Event::Command(command));
    }
    fn place(&mut self, orders: Vec<PlaceOrderOpts>) {
        self.command(Command::PlaceOrders { command: 5, orders });
        self.later(0.0);
        assert_eq!(self.sent, [(28, 10, None)]);
    }
    fn cancel_all(&mut self, command: u32) {
        let symbol = "ETH".into();
        self.command(Command::CancelSymbolOrders { command, symbol });
    }
    fn end(&self, id: u32) -> Option<Result<(), &safe_cex_engine::VenueError>> {
        self.ended.iter().find_map(|end| match end {
            Notice::CommandDone { command, .. } if *command == id => Some(Ok(())),
            Notice::CommandFailed { command, error } if *command == id => Some(Err(error)),
            _ => None,
        })
    }
    fn cancels(&self) -> Vec<u64> {
        self.sent.iter().filter_map(|(.., named)| *named).collect()
    }
    /// No nonce is used twice, none is left out, and a later transaction has a later one.
    fn nonces_follow(&self) {
        let nonces: Vec<u64> = self.sent.iter().map(|(_, nonce, _)| *nonce).collect();
        let expected: Vec<u64> = (10..10 + nonces.len() as u64).collect();
        assert_eq!(nonces, expected, "{:?}", self.sent);
    }
}

/// TEAL-1284: the resting orders are cancelled while the group is still being confirmed. Lighter's
/// count need not have the group's transaction yet: the cancels still get later nonces. The group's
/// answer arrives while the cancels wait for theirs.
#[test]
fn a_cancel_all_goes_ahead_of_a_group_confirmed_meanwhile() {
    let mut desk = Desk::new();
    desk.lists_cancelled = false;
    desk.place(vec![grouped(90)]);
    desk.cancel_all(9);
    desk.later(600.0);
    assert_eq!(desk.cancels(), [42, 43, 44], "{:?}", desk.sent);
    assert!(desk.end(5).is_none() && desk.end(9).is_none());
    desk.nonces_follow();
    desk.lists_placed = true;
    desk.counts = 14;
    desk.later(2_000.0);
    assert!(matches!(desk.end(5), Some(Ok(()))), "{:?}", desk.ended);
    assert!(desk.end(9).is_none(), "{:?}", desk.ended);
    desk.lists_cancelled = true;
    desk.later(8_000.0);
    assert!(desk.cancels().len() > 3, "the group too: {:?}", desk.sent);
    assert!(matches!(desk.end(9), Some(Ok(()))), "{:?}", desk.ended);
    desk.nonces_follow();
}

/// The group's answer never comes: it ends Unknown at its bound, and so does the cancel-all, which
/// then still tries to cancel it. No nonce is used twice or left out on the way.
#[test]
fn a_cancel_all_goes_ahead_of_a_group_that_is_never_confirmed() {
    let mut desk = Desk::new();
    desk.place(vec![grouped(90)]);
    desk.cancel_all(9);
    desk.later(1_500.0);
    assert_eq!(desk.cancels(), [42, 43, 44], "{:?}", desk.sent);
    assert!(desk.end(5).is_none(), "{:?}", desk.ended);
    desk.counts = 14;
    desk.until(NOW + 10_500.0);
    let unknown = |desk: &Desk, command| {
        let end = desk.end(command);
        let end = end.unwrap_or_else(|| panic!("{command} goes on: {:?}", desk.sent));
        let error = end.expect_err("nothing confirms it");
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    };
    unknown(&desk, 5);
    desk.later(15_000.0);
    unknown(&desk, 9);
    desk.counts = 10 + desk.sent.len() as u64;
    desk.command(Command::CancelOrders {
        command: 11,
        ids: vec!["45".into()],
    });
    desk.later(1_000.0);
    assert!(matches!(desk.end(11), Some(Ok(()))), "{:?}", desk.ended);
    desk.nonces_follow();
}

/// Lighter accepted a later transaction, so the lost group did use its nonce: the next cancel goes on
/// from there and asks for none.
#[test]
fn a_lost_group_does_not_reset_the_nonce_after_a_later_cancel() {
    let mut desk = Desk::new();
    desk.place(vec![grouped(90)]);
    desk.command(Command::CancelOrders {
        command: 9,
        ids: vec!["42".into()],
    });
    desk.counts = 900;
    desk.until(NOW + 10_500.0);
    assert!(matches!(desk.end(5), Some(Err(_))), "{:?}", desk.ended);
    assert!(matches!(desk.end(9), Some(Ok(()))), "{:?}", desk.ended);
    desk.command(Command::CancelOrders {
        command: 11,
        ids: vec!["45".into()],
    });
    desk.later(1_000.0);
    let cancels = [(15, 11, Some(42)), (15, 12, Some(45))];
    assert_eq!(desk.sent[1..], cancels);
}

/// While an entry is being confirmed, a cancel overtakes an opening order queued before it, but never
/// a close or a stop: that one goes as soon as the entry is confirmed, and the cancel after it.
#[test]
fn a_cancel_overtakes_an_opening_order_but_never_a_close_or_stop() {
    let order = |kind: &str, side: &str, price: f64, reduces: bool| -> PlaceOrderOpts {
        serde_json::from_value(serde_json::json!({"symbol":"ETH","type":kind,"side":side,
            "amount":0.2,"price":price,"reduceOnly":reduces}))
        .unwrap()
    };
    for (queued, overtaken) in [
        (order("limit", "sell", 110., true), false),
        (order("stop_market", "sell", 80., true), false),
        (order("limit", "buy", 89., false), true),
    ] {
        let kind = queued.kind;
        let mut desk = Desk::new();
        desk.place(vec![grouped(90)]);
        desk.command(Command::PlaceOrders {
            command: 6,
            orders: vec![queued],
        });
        desk.command(Command::CancelOrders {
            command: 9,
            ids: vec!["42".into()],
        });
        desk.later(600.0);
        let waiting: &[u64] = if overtaken { &[42] } else { &[] };
        assert_eq!(desk.cancels(), waiting, "{kind:?}: {:?}", desk.sent);
        desk.lists_placed = true;
        desk.counts = 11 + waiting.len() as u64;
        desk.later(8_000.0);
        let cancel = desk.sent.iter().position(|(.., named)| *named == Some(42));
        let own = (desk.sent.iter().skip(1)).position(|(.., named)| named.is_none());
        let (cancel, own) = (cancel.expect("the cancel"), own.expect("its order") + 1);
        assert_eq!(cancel < own, overtaken, "{kind:?}: {:?}", desk.sent);
        for command in [5, 6, 9] {
            let end = desk.end(command);
            assert!(matches!(end, Some(Ok(()))), "{kind:?} {command}: {end:?}");
        }
        desk.nonces_follow();
    }
}

/// A cancel-all ends the rest of a ladder and then cancels what was sent of it.
#[test]
fn a_cancel_all_ends_the_rest_of_a_ladder() {
    let mut desk = Desk::new();
    desk.place(vec![grouped(90), grouped(89), grouped(88)]);
    desk.cancel_all(9);
    desk.later(600.0);
    assert_eq!(desk.cancels(), [42, 43, 44], "{:?}", desk.sent);
    desk.lists_placed = true;
    desk.counts = 14;
    desk.later(8_000.0);
    let end = desk.end(5).expect("ended").unwrap_err();
    assert_eq!(
        end.message,
        "Placed 1 of 3 orders. 2 weren’t sent because you cancelled the orders."
    );
    let groups = desk.sent.iter().filter(|(kind, ..)| *kind == 28).count();
    assert_eq!(groups, 1, "{:?}", desk.sent);
    assert!(desk.cancels().len() > 3, "its first too: {:?}", desk.sent);
    assert!(desk.end(9).is_some(), "{:?}", desk.ended);
    desk.nonces_follow();
}

/// A cancel of another order goes between two orders of a ladder, which then goes on.
#[test]
fn a_cancel_by_id_goes_ahead_of_a_ladder_that_goes_on() {
    let mut desk = Desk::new();
    desk.lists_cancelled = false;
    desk.place(vec![grouped(90), grouped(89)]);
    desk.command(Command::CancelOrders {
        command: 9,
        ids: vec!["42".into()],
    });
    desk.later(300.0);
    assert_eq!(desk.sent, [(28, 10, None), (15, 11, Some(42))]);
    desk.lists_placed = true;
    desk.later(3_000.0);
    assert_eq!(
        desk.sent[2..],
        [(28, 12, None)],
        "beside the cancel's proof"
    );
    desk.lists_cancelled = true;
    desk.later(5_000.0);
    for command in [5, 9] {
        let end = desk.end(command);
        assert!(matches!(end, Some(Ok(()))), "{command}: {:?}", desk.ended);
    }
    desk.nonces_follow();
}

#[test]
fn a_group_leg_that_never_shows_up_is_unknown_at_the_bound_and_never_resent() {
    let (mut e, mut timers) = fed();
    let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
    let ids = legs(&sent);
    let rows = [(ids[0].clone(), "open"), (ids[2].clone(), "pending")];
    let (out, now) = settle(&mut e, &mut timers, &sent, &rows, TX_QUEUED);
    let error = failed(&out);
    assert_eq!(now, NOW + 10_000.0);
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(error.message.contains(ENGINE_UNKNOWN_TEXT), "{error:?}");
    assert!(
        error
            .message
            .contains(&format!("unknown order indexes: [\"{}\"]", ids[1])),
        "{error:?}"
    );
    assert!(error.elements.is_none(), "{error:?}");
    let later = run(&mut e, &mut timers, NOW + 300_000.0);
    assert!(
        http(&out).is_empty() && http(&later).is_empty(),
        "no re-send or read: {out:?} {later:?}"
    );
}

/// The proof is this engine's own read, so the data source's release cannot change it: a source
/// that names client order indexes in its rows, one that never did, or no frame at all.
#[test]
fn a_group_settles_the_same_whichever_version_its_source_runs() {
    for client_order_id in [None, Some(true), Some(false)] {
        let (mut e, mut timers) = fed();
        let sent = send_grouped(&mut e, &mut timers, vec![grouped(90)]);
        let ids = legs(&sent);
        if let Some(named) = client_order_id {
            let mut entry = e.store().order(&ids[0]).cloned().unwrap_or_else(|| {
                let mut row = e.store().order("42").cloned().unwrap();
                row.amount = 0.2;
                row.remaining = 0.2;
                row
            });
            entry.id = "900001".into();
            entry.client_order_id = named.then(|| ids[0].clone());
            ingest(&mut e, &mut timers, &source_frame_of(None, vec![entry]));
            assert!(e.store().order("900001").is_some());
        }
        let rows = [
            (ids[0].clone(), "open"),
            (ids[1].clone(), "pending"),
            (ids[2].clone(), "pending"),
        ];
        let (out, now) = settle(&mut e, &mut timers, &sent, &rows, TX_QUEUED);
        assert!(
            matches!(terminal(&out, 5), Some(Notice::CommandDone { .. })) && now == NOW,
            "{client_order_id:?}: {out:?}"
        );
    }
}

/// A scaled order with stops: each rung is its own group, sent once the last is proven, and a
/// refused stop ends the ladder with every leg accounted for.
#[test]
fn a_ladder_with_stops_proves_each_rung_and_stops_at_a_refused_leg() {
    let (mut e, mut timers) = fed();
    let ladder = vec![grouped(90), grouped(89), grouped(88)];
    let first = send_grouped(&mut e, &mut timers, ladder);
    let one = legs(&first);
    let rows: Vec<_> = one.iter().map(|id| (id.clone(), "pending")).collect();
    let rows = [vec![(one[0].clone(), "open")], rows[1..].to_vec()].concat();
    let (out, _) = settle(&mut e, &mut timers, &first, &rows, TX_QUEUED);
    assert!(terminal(&out, 5).is_none(), "{out:?}");
    let second = http(&out);
    assert_eq!(second.len(), 1, "one next rung: {second:?}");
    let two = legs(&second[0]);
    assert!(two.iter().all(|id| !one.contains(id)));
    let rows = [
        (two[0].clone(), "open"),
        (two[1].clone(), "pending"),
        (two[2].clone(), "canceled-reduce-only"),
    ];
    let (out, _) = settle(&mut e, &mut timers, &second[0], &rows, TX_QUEUED);
    let error = failed(&out);
    assert_eq!(
        journal(&error),
        roles(&[
            ("entry", "placed"),
            ("stopLoss", "placed"),
            ("takeProfit", "placed"),
            ("entry", "placed"),
            ("stopLoss", "placed"),
            ("takeProfit", "notSent"),
            ("entry", "notSent"),
            ("stopLoss", "notSent"),
            ("takeProfit", "notSent"),
        ])
    );
    assert_eq!(error.outcome, None);
    assert!(http(&out).is_empty(), "the third rung is not sent: {out:?}");
}

#[test]
fn a_reduce_only_limit_without_an_ingested_position_is_refused_without_a_read() {
    let (mut e, mut timers) = fed();
    let mut order = limit(110.0);
    order.side = OrderSide::Sell;
    order.reduce_only = Some(true);
    place(&mut e, 6, vec![order]);
    let out = run(&mut e, &mut timers, NOW);
    assert!(
        matches!(terminal(&out, 6), Some(Notice::CommandFailed { error, .. })
            if error.outcome == Some(Outcome::NotSent)
                && error.message == safe_cex_engine::error::REDUCE_ONLY_REFUSED),
        "{out:?}"
    );
    assert!(http(&out).is_empty(), "{out:?}");
}

#[test]
fn a_write_before_the_account_index_arrives_is_not_sent() {
    let (mut e, mut timers) = page_engine();
    place(&mut e, 7, vec![limit(90.0)]);
    let out = run(&mut e, &mut timers, NOW);
    assert!(
        matches!(terminal(&out, 7), Some(Notice::CommandFailed { error, .. })
            if error.outcome == Some(Outcome::NotSent) && error.message.contains("not loaded")),
        "{out:?}"
    );
    assert!(http(&out).is_empty(), "{out:?}");
}

#[test]
fn a_local_source_exports_its_resolved_account_index() {
    let (mut source, _) = ready();
    let frame = source.snapshot_frame(NOW).to_vec();
    let (mut e, mut timers) = page_engine();
    e.apply_frame(NOW, &frame, true).unwrap();
    assert!(e.store().order("42").is_some());
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["42".into()],
        }),
    );
    seed_nonce(&mut e, &mut timers);
}

fn tx_info(r: &HttpRequest) -> serde_json::Value {
    let body = r.body.as_deref().unwrap();
    let raw = body
        .split('&')
        .find_map(|p| p.strip_prefix("tx_info="))
        .unwrap();
    let mut out = Vec::new();
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let pair = [bytes.next().unwrap(), bytes.next().unwrap()];
            out.push(u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16).unwrap());
        } else {
            out.push(if b == b'+' { b' ' } else { b });
        }
    }
    serde_json::from_slice(&out).unwrap()
}

fn ingest(e: &mut Engine<Lighter>, timers: &mut Timers, frame: &[u8]) {
    e.apply_frame(NOW, frame, true).unwrap();
    assert!(
        http(&run(e, timers, NOW)).is_empty(),
        "ingest reads nothing"
    );
}

/// Fed at leverage 5, then this engine's own SetLeverage 10 confirmed.
fn fed_then_leverage_ten() -> (Engine<Lighter>, Timers) {
    let (mut e, mut timers) = page_engine();
    ingest(&mut e, &mut timers, &source_frame_with(Some(5.0)));
    e.handle(
        NOW,
        Event::Command(Command::SetLeverage {
            command: 30,
            symbol: "ETH".into(),
            leverage: 10.0,
            side: None,
        }),
    );
    let sent = http(&seed_nonce(&mut e, &mut timers));
    assert_eq!(sent.len(), 1, "{sent:?}");
    let done = ack(&mut e, &mut timers, &sent[0]);
    assert!(
        matches!(terminal(&done, 30), Some(Notice::CommandDone { .. })),
        "{done:?}"
    );
    assert_eq!(e.store().setting("ETH").unwrap().leverage, 10.0);
    (e, timers)
}

/// A page that loads before its data source has read the account waits for that read.
#[test]
fn a_change_made_before_the_first_source_frame_goes_out_with_the_accounts_own_mode() {
    let (mut e, mut timers) = page_engine();
    e.handle(
        NOW,
        Event::Command(Command::SetLeverage {
            command: 30,
            symbol: "ETH".into(),
            leverage: 10.0,
            side: None,
        }),
    );
    let waiting = run(&mut e, &mut timers, NOW);
    assert!(http(&waiting).is_empty() && terminal(&waiting, 30).is_none());
    let mut source = safe_cex_engine::Store::default();
    source.update_setting("ETH", |s| {
        s.leverage = 5.0;
        s.margin_type = Some(MarginType::Isolated);
    });
    e.apply_frame(NOW, &snapshot_frame(&source), true).unwrap();
    let sent = http(&seed_nonce(&mut e, &mut timers));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(tx_info(&sent[0])["MarginMode"], 1);
    assert_eq!(tx_info(&sent[0])["InitialMarginFraction"], 1000);
}

#[test]
fn a_confirmed_leverage_outlasts_a_stale_source_frame() {
    let (mut e, mut timers) = fed_then_leverage_ten();
    ingest(&mut e, &mut timers, &source_frame_with(Some(5.0)));
    assert_eq!(e.store().setting("ETH").unwrap().leverage, 10.0);
    // A margin write composes the held leverage: one transaction at 10x.
    e.handle(
        NOW,
        Event::Command(Command::SetMarginType {
            command: 31,
            symbol: "ETH".into(),
            isolated: true,
        }),
    );
    let sent = http(&run(&mut e, &mut timers, NOW));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.ends_with("/api/v1/sendTx"));
    assert_eq!(tx_info(&sent[0])["InitialMarginFraction"], 1000);
    assert_eq!(tx_info(&sent[0])["MarginMode"], 1);
}

#[test]
fn a_source_frame_with_the_new_leverage_releases_the_hold() {
    let (mut e, mut timers) = fed_then_leverage_ten();
    ingest(&mut e, &mut timers, &source_frame_with(Some(10.0)));
    // Released: the source's next value applies again.
    ingest(&mut e, &mut timers, &source_frame_with(Some(5.0)));
    assert_eq!(e.store().setting("ETH").unwrap().leverage, 5.0);
}

#[test]
fn a_source_refresh_settings_re_reads_the_account_snapshot_and_writes_nothing() {
    let (mut source, _) = ready();
    source.drain_actions().count();
    source.handle(
        NOW,
        Event::Command(Command::Venue {
            command: 50,
            action: safe_cex_engine::VenueAction::RefreshSettings {
                symbol: Some("ETH".into()),
            },
        }),
    );
    let out = safe_cex_engine::test_support::prepared_actions(&mut source, NOW);
    assert!(
        matches!(terminal(&out, 50), Some(Notice::CommandDone { .. })),
        "{out:?}"
    );
    let sent = http(&out);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, safe_cex_engine::Method::Get);
    assert!(
        sent[0]
            .url
            .ends_with("/api/v1/account?by=index&value=718895"),
        "{}",
        sent[0].url
    );
}

#[test]
fn v1_frame_keeps_ordinary_writes_without_inventing_native_stop_provenance() {
    let (mut e, mut timers) = page_engine();
    e.apply_frame(NOW, &source_frame(), true).unwrap();
    e.store_mut().update_order("42", |o| {
        o.kind = OrderType::StopLoss;
        o.price = 80.0;
        o.side = OrderSide::Sell;
        o.reduce_only = true;
    });
    e.store_mut().update_ticker("ETH", |t| t.mark = 100.0);
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 77,
            id: "42".into(),
            price: Some(85.0),
            amount: None,
        }),
    );
    let out = run(&mut e, &mut timers, NOW + 1000.0);
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed{command:77,error}) if error.outcome==Some(Outcome::NotSent)&&error.message.contains("original unavailable"))),"{out:?}");
    assert!(
        out.iter().any(|action| matches!(action,
            Action::Notice(Notice::CommandFailed { command: 77, error })
                if error.cause_code == Some(safe_cex_engine::ErrorCause::ProtectiveAmendRefused)
                    && error.kind == Some(safe_cex_engine::ErrorKind::InvalidInput)
                    && error.protection.is_none() && error.partial.is_none()
        )),
        "{out:?}"
    );
    assert!(
        !out.iter().any(|action| matches!(action,
            Action::Notice(Notice::Event(event))
                if event.level == safe_cex_engine::Level::Error
        )),
        "{out:?}"
    );
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
    e.handle(
        NOW + 1000.0,
        Event::Command(Command::CancelOrders {
            command: 78,
            ids: vec!["42".into()],
        }),
    );
    let out = run(&mut e, &mut timers, NOW + 1000.0);
    assert!(
        out.iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.contains("nextNonce"))),
        "v1 identity remains loaded: {out:?}"
    );
}

/// Claude review on #4024 at 3ca6a08: a frame-fed page's rows come from its source,
/// which records no write against a proven modify, so the page never moves the row
/// itself; the source streams the edit (TEAL-219).
#[test]
fn a_frame_fed_proven_modify_leaves_the_row_to_its_source() {
    let (mut e, mut timers) = fed();
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 79,
            id: "42".into(),
            price: Some(95.0),
            amount: None,
        }),
    );
    let sent = seed_nonce(&mut e, &mut timers);
    let modify = http(&sent)
        .into_iter()
        .find(|r| r.url.ends_with("/api/v1/sendTx"))
        .expect("the modify write");
    reply(&mut e, &modify, 200, r#"{"code":200,"tx_hash":"0xmodify"}"#);
    let out = run(&mut e, &mut timers, NOW);
    let tx = http(&out)
        .into_iter()
        .find(|r| r.url.contains("/api/v1/tx?by=hash&value=0xmodify"))
        .expect("the modify's tx read");
    // The source streams an edit made elsewhere after the tx.
    e.store_mut().update_order("42", |o| o.price = 97.0);
    reply(
        &mut e,
        &tx,
        200,
        r#"{"code":200,"hash":"0xmodify","status":2,"event_info":"{\"ae\":\"\"}","transaction_time":1796213362254877}"#,
    );
    let out = run(&mut e, &mut timers, NOW);
    assert!(terminal(&out, 79).is_some(), "{out:?}");
    assert_eq!(e.store().order("42").unwrap().price, 97.0);
}

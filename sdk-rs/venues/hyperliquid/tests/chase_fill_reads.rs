//! TEAL-1311: a chase reads its cancelled orders' fills before it places again. On an account
//! that kept filling, order re-reads of every builder exchange held that read back past the
//! chaser's 16 s limit.
mod support;
use safe_cex_engine::test_support::{prepared_actions, prepared_now};
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpReadClass, HttpRequest, Notice, Query, Response, SocketId,
    TimerId,
};
use safe_cex_venue_hyperliquid::Hyperliquid;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use support::*;

const BUILDERS: [&str; 10] = [
    "xyz", "flx", "vntl", "hyna", "km", "abcd", "cash", "para", "mkts", "io",
];
/// The chaser's `ANSWER_BOUND_MS`.
const CHASER_LIMIT_MS: f64 = 16_000.;
const ANSWER_MS: f64 = 80.;

/// A chase's fills read.
fn settle(command: u32, ids: &str) -> Command {
    Command::Query {
        command,
        query: Query::Fills {
            symbol: Some("BTC-PERP".into()),
            order_id: Some(ids.into()),
            from_ms: Some(1.),
            to_ms: None,
            limit: None,
        },
    }
}

fn ask(e: &mut Engine<Hyperliquid>, now: f64, command: Command) {
    e.handle_command(now, command, Some(safe_cex_engine::MAX_COMMAND_WAIT_MS))
        .unwrap();
}

fn answer(e: &mut Engine<Hyperliquid>, now: f64, r: &HttpRequest, status: u16, body: &str) {
    e.handle(
        now,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
}

fn field(r: &HttpRequest, name: &str) -> String {
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    body[name].as_str().unwrap_or_default().to_owned()
}

fn open_order(coin: &str, oid: u64) -> String {
    format!(
        r#"{{"coin":"{coin}","oid":{oid},"side":"B","limitPx":"40","origSz":"1","sz":"1","orderType":"Limit","tif":"Gtc","timestamp":900}}"#
    )
}

fn live_fill(e: &mut Engine<Hyperliquid>, socket: SocketId, now: f64, coin: &str, tid: u64) {
    message(
        e,
        socket,
        now,
        &format!(
            r#"{{"channel":"userFills","data":{{"isSnapshot":false,"fills":[{{"coin":"{coin}","side":"B","px":"100","sz":"0.01","time":{now},"tid":{tid},"oid":77,"dir":"Open Long","startPosition":"2"}}]}}}}"#
        ),
    );
}

enum Due {
    Timer(TimerId),
    Reply(HttpRequest),
}

/// The engine beside a venue that answers every read after `ANSWER_MS`.
struct Venue {
    engine: Engine<Hyperliquid>,
    socket: SocketId,
    now: f64,
    due: BTreeMap<(u64, u64), Due>,
    sequence: u64,
    cleared: HashSet<TimerId>,
    /// Open orders by exchange, "" the main one.
    orders: BTreeMap<String, String>,
    /// (time, exchange) of each open-orders read.
    order_reads: Vec<(f64, String)>,
    fills: String,
    fill_reads: usize,
    done: BTreeMap<u32, (f64, String)>,
}

impl Venue {
    fn new() -> Self {
        let (engine, socket) = ready_with_builder_exchanges(&BUILDERS);
        Self {
            engine,
            socket,
            now: 5000.,
            due: BTreeMap::new(),
            sequence: 0,
            cleared: HashSet::new(),
            orders: BTreeMap::new(),
            order_reads: Vec::new(),
            fills: "[]".into(),
            fill_reads: 0,
            done: BTreeMap::new(),
        }
    }
    fn schedule(&mut self, at: f64, due: Due) {
        self.sequence += 1;
        self.due
            .insert(((at * 1000.).ceil() as u64, self.sequence), due);
    }
    fn collect(&mut self) {
        for action in prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(r) => {
                    match kind(&r).as_str() {
                        "frontendOpenOrders" => {
                            self.order_reads.push((self.now, field(&r, "dex")));
                        }
                        "userFillsByTime" => self.fill_reads += 1,
                        _ => {}
                    }
                    self.schedule(self.now + ANSWER_MS, Due::Reply(r));
                }
                Action::SetTimer { timer, at_ms } => {
                    self.schedule(at_ms.max(self.now), Due::Timer(timer));
                }
                Action::ClearTimer { timer } => {
                    self.cleared.insert(timer);
                }
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.done.insert(command, (self.now, result));
                }
                _ => {}
            }
        }
    }
    /// Runs until `until`, answering reads and firing timers.
    fn run(&mut self, until: f64) {
        self.collect();
        for _ in 0..200_000 {
            let Some((&(at, sequence), _)) = self.due.first_key_value() else {
                break;
            };
            let at = at as f64 / 1000.;
            if at > until {
                break;
            }
            self.now = self.now.max(at);
            match self.due.remove(&((at * 1000.).round() as u64, sequence)) {
                Some(Due::Timer(timer)) => {
                    if !self.cleared.contains(&timer) {
                        self.engine.handle(self.now, Event::TimerFired { timer });
                    }
                }
                Some(Due::Reply(r)) => {
                    let body = match kind(&r).as_str() {
                        "frontendOpenOrders" => self
                            .orders
                            .get(&field(&r, "dex"))
                            .cloned()
                            .unwrap_or_else(|| "[]".into()),
                        "userFillsByTime" => self.fills.clone(),
                        "clearinghouseState" if field(&r, "dex").is_empty() => STATE.into(),
                        "clearinghouseState" => r#"{"assetPositions":[],"time":1000}"#.into(),
                        "spotClearinghouseState" => r#"{"balances":[]}"#.into(),
                        "metaAndAssetCtxs" if field(&r, "dex").is_empty() => META.into(),
                        "metaAndAssetCtxs" => HIP3_META.replace("xyz", &field(&r, "dex")),
                        _ => "[]".into(),
                    };
                    answer(&mut self.engine, self.now, &r, 200, &body);
                }
                None => unreachable!("the first key was just read"),
            }
            self.collect();
        }
        self.now = until;
    }
    fn exchanges_read_since(&self, from: f64) -> BTreeSet<&str> {
        self.order_reads
            .iter()
            .filter(|(at, _)| *at >= from)
            .map(|(_, dex)| dex.as_str())
            .collect()
    }
}

#[test]
fn a_chase_reads_its_fills_within_its_limit_while_the_account_keeps_filling() {
    let mut venue = Venue::new();
    let (mut asked, mut command, mut tid) = (None, 1000, 0);
    let (mut worst, mut answered) = (0f64, 0);
    let mut now = 5000.;
    while now < 125_000. {
        if (now as u64).is_multiple_of(2000) {
            tid += 1;
            live_fill(&mut venue.engine, venue.socket, now, "BTC", tid);
        }
        if let Some((id, since)) = asked
            && let Some((at, _)) = venue.done.get(&id)
        {
            worst = worst.max(at - since);
            answered += 1;
            asked = None;
        }
        // Each requote cancels, reads, places and settles for a second.
        if asked.is_none() && (now as u64).is_multiple_of(1200) {
            command += 1;
            ask(&mut venue.engine, now, settle(command, "1"));
            asked = Some((command, now));
        }
        now += 100.;
        venue.run(now);
    }
    if let Some((_, since)) = asked {
        worst = worst.max(now - since);
    }
    println!("{answered} fills reads answered, the slowest after {worst} ms");
    assert!(answered > 50, "{answered} answered");
    assert!(worst < CHASER_LIMIT_MS, "the slowest took {worst} ms");
}

#[test]
fn a_fill_re_reads_only_its_own_exchange_and_an_update_missed_elsewhere_is_still_corrected() {
    let mut venue = Venue::new();
    let stop = open_order("flx:FOO", 41);
    message(
        &mut venue.engine,
        venue.socket,
        5000.,
        &format!(r#"{{"channel":"orderUpdates","data":[{{"order":{stop},"status":"open"}}]}}"#),
    );
    venue.orders.insert("flx".into(), format!("[{stop}]"));
    venue.run(9000.);
    assert!(venue.engine.store().order("41").is_some());

    // On flx, 41 ends and 42 is placed elsewhere; neither update reaches this account.
    venue
        .orders
        .insert("flx".into(), format!("[{}]", open_order("flx:FOO", 42)));
    live_fill(&mut venue.engine, venue.socket, 9000., "BTC", 1);
    venue.run(12_000.);
    assert_eq!(venue.exchanges_read_since(9000.), BTreeSet::from([""]));

    live_fill(&mut venue.engine, venue.socket, 12_000., "xyz:FOO", 2);
    venue.run(15_000.);
    assert_eq!(venue.exchanges_read_since(12_000.), BTreeSet::from(["xyz"]));
    assert!(venue.engine.store().order("41").is_some());

    venue.run(75_000.);
    assert_eq!(
        venue.exchanges_read_since(15_000.).len(),
        BUILDERS.len() + 1,
        "every exchange is re-read after the fills"
    );
    assert!(
        venue.engine.store().order("41").is_none(),
        "the missed end is corrected"
    );
    assert!(
        venue.engine.store().order("42").is_some(),
        "the missed order is found"
    );

    // Owed once, not a poll of an idle account.
    let reads = venue.order_reads.len();
    venue.run(400_000.);
    assert_eq!(venue.order_reads.len(), reads);
}

/// Moving an order ends it and rests it under a new ID, which the stream can tell before the answer
/// does. Each used to cost a read of all eleven exchanges, so after a dozen moves none was left for the
/// next one (live 2027-01-02, TEAL-1600).
#[test]
fn an_order_the_stream_does_not_explain_re_reads_only_its_own_exchange() {
    let mut venue = Venue::new();
    venue.run(9000.);
    // A limit without its time in force, and a reduce-only row that could be a stop.
    for (at, oid, reduce_only) in [(9000., 50, false), (15_000., 51, true)] {
        let row = format!(
            r#"{{"coin":"BTC","oid":{oid},"side":"A","limitPx":"140","origSz":"1","sz":"1","timestamp":900,"reduceOnly":{reduce_only}}}"#
        );
        let frame =
            format!(r#"{{"channel":"orderUpdates","data":[{{"order":{row},"status":"open"}}]}}"#);
        message(&mut venue.engine, venue.socket, at, &frame);
        venue.run(at + 5000.);
        assert_eq!(
            venue.exchanges_read_since(at),
            BTreeSet::from([""]),
            "reduce-only: {reduce_only}"
        );
    }
    venue.run(80_000.);
    assert_eq!(
        venue.exchanges_read_since(20_000.).len(),
        BUILDERS.len() + 1,
        "every exchange still follows"
    );
}

#[test]
fn thirty_orders_are_answered_by_one_read() {
    let mut venue = Venue::new();
    let ids: Vec<String> = (1..=30).map(|n| n.to_string()).collect();
    let rows: Vec<String> = (1..=31)
        .map(|n| {
            format!(
                r#"{{"coin":"BTC","side":"B","px":"100","sz":"0.5","time":4000,"tid":{n},"oid":{n},"fee":"0","closedPnl":"0","crossed":false,"feeToken":"USDC"}}"#
            )
        })
        .collect();
    venue.fills = format!("[{}]", rows.join(","));
    ask(&mut venue.engine, 5000., settle(1, &ids.join(",")));
    venue.run(6000.);
    let (at, result) = &venue.done[&1];
    let rows: Vec<serde_json::Value> = serde_json::from_str(result).unwrap();
    let mut found: Vec<u64> = rows
        .iter()
        .map(|row| row["orderId"].as_str().unwrap().parse().unwrap())
        .collect();
    found.sort_unstable();
    assert_eq!(found, (1..=30).collect::<Vec<_>>(), "31 is not the chase's");
    // The second page only proves there is no more.
    assert_eq!(venue.fill_reads, 2);
    assert!(at - 5000. < 1000.);
}

fn fills_page(first: u64) -> String {
    let rows: Vec<String> = (first..first + 2000)
        .map(|n| {
            format!(
                r#"{{"coin":"BTC","side":"B","px":"100","sz":"1","time":{n},"tid":{n},"oid":5}}"#
            )
        })
        .collect();
    format!("[{}]", rows.join(","))
}

fn next_fills_read(e: &mut Engine<Hyperliquid>, now: &mut f64) -> Result<HttpRequest, Box<Action>> {
    let mut timers: Vec<(TimerId, f64)> = Vec::new();
    for _ in 0..200 {
        for action in prepared_actions(e, *now) {
            match action {
                Action::Http(r) if kind(&r) == "userFillsByTime" => return Ok(r),
                Action::Notice(Notice::CommandDone { .. } | Notice::CommandFailed { .. }) => {
                    return Err(Box::new(action));
                }
                Action::SetTimer { timer, at_ms } => timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => timers.retain(|(id, _)| *id != timer),
                _ => {}
            }
        }
        timers.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (timer, at) = timers.pop().expect("the read is waiting for something");
        *now = now.max(at);
        e.handle(*now, Event::TimerFired { timer });
    }
    panic!("no fills read by {now}");
}

#[test]
fn a_fills_list_cut_off_at_the_venue_s_limit_says_so_instead_of_answering() {
    let (mut e, _) = ready("disabled");
    let mut now = 20_000.;
    ask(&mut e, now, settle(1, "7,8"));
    for page in 0..5 {
        let r = next_fills_read(&mut e, &mut now).expect("another page");
        now += ANSWER_MS;
        answer(&mut e, now, &r, 200, &fills_page(1 + page * 2000));
    }
    let r = next_fills_read(&mut e, &mut now).expect("the page that proves the end");
    answer(&mut e, now, &r, 200, "[]");
    let ended = next_fills_read(&mut e, &mut now).expect_err("the walk is over");
    let Action::Notice(Notice::CommandFailed { error, .. }) = *ended else {
        panic!("a cut-off list must not pass for the whole: {ended:?}");
    };
    assert!(
        error.message.contains("cut its list of fills off"),
        "{error:?}"
    );
}

#[test]
fn a_later_page_that_fails_is_not_answered_with_the_pages_before_it() {
    let (mut e, _) = ready("disabled");
    let mut now = 20_000.;
    ask(&mut e, now, settle(1, "5"));
    let r = next_fills_read(&mut e, &mut now).unwrap();
    now += ANSWER_MS;
    answer(&mut e, now, &r, 200, &fills_page(1));
    let r = next_fills_read(&mut e, &mut now).unwrap();
    answer(&mut e, now, &r, 502, "bad gateway");
    let ended = next_fills_read(&mut e, &mut now).expect_err("the walk is over");
    assert!(
        matches!(*ended, Action::Notice(Notice::CommandFailed { .. })),
        "{ended:?}"
    );
}

#[test]
fn a_stop_s_own_check_still_goes_out_beside_every_fills_read() {
    let (mut e, _) = ready("disabled");
    for command in 100..115 {
        e.handle(2000., Event::Command(settle(command, "1")));
    }
    let sent: Vec<_> = prepared_now(&mut e)
        .into_iter()
        .filter_map(|a| match a {
            Action::Http(r) if kind(&r) == "userFillsByTime" => Some(r),
            _ => None,
        })
        .collect();
    assert!(!sent.is_empty() && sent.len() < 15, "{}", sent.len());
    assert_eq!(
        e.http_read_class(sent[0].id),
        HttpReadClass::Reconciliation,
        "ahead of history, behind the critical reads"
    );
    e.handle(
        2000.,
        Event::Command(Command::Query {
            command: 120,
            query: Query::OrderByClientId {
                symbol: "BTC-PERP".into(),
                client_order_id: "0x00000000000000000000000000000001".into(),
            },
        }),
    );
    let check = prepared_now(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(&r) == "orderStatus" => Some(r),
            _ => None,
        })
        .expect("a critical read is not held behind the fills reads");
    assert_eq!(e.http_read_class(check.id), HttpReadClass::Critical);
}

/// Takes every routine read there is, to the last unit: until not even a read of 2 leaves any more.
fn use_up_routine_reads(e: &mut Engine<Hyperliquid>) {
    let now = safe_cex_engine::test_support::dispatch_now(e).max(2000.);
    for command in 100..160 {
        e.handle(now, Event::Command(settle(command, "1")));
    }
    prepared_now(e);
    for command in 200..400 {
        let query = Query::OrderByClientId {
            symbol: "BTC-PERP".into(),
            client_order_id: format!("0x{command:032x}"),
        };
        e.handle(now, Event::Command(Command::Query { command, query }));
        if !prepared_now(e).iter().any(|a| matches!(a, Action::Http(_))) {
            return;
        }
    }
    panic!("the routine reads stop somewhere");
}
/// The next request the move of order 9 sends, and when. It may wait for the order pacing, which wins
/// back not even one read.
fn next_of_move(e: &mut Engine<Hyperliquid>, what: &str) -> (HttpRequest, f64) {
    let first = prepared_now(e);
    let actions = advance_packet_timers(e, first, 2050.);
    let found = actions.iter().find_map(|a| match a {
        Action::Http(r) if what == "exchange" && r.url.ends_with("/exchange") => Some(r.clone()),
        Action::Http(r)
            if kind(r) == what && (what != "orderStatus" || r.body.as_deref()?.contains(":9}")) =>
        {
            Some(r.clone())
        }
        _ => None,
    });
    let seen = || -> Vec<String> {
        (actions.iter())
            .filter_map(|a| match a {
                Action::Http(r) => Some(kind(r)),
                Action::SetTimer { at_ms, .. } => Some(format!("timer {at_ms}")),
                Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.message.clone()),
                _ => None,
            })
            .collect()
    };
    let found = found.unwrap_or_else(|| panic!("{what} leaves at once: {:?}", seen()));
    (found, safe_cex_engine::test_support::dispatch_now(e))
}
/// Right after a start, or a dozen moves, the routine reads have taken all of theirs. A move still
/// reads the order first, and once it is accepted what of it had filled, instead of failing or
/// warning about an order nothing filled of (TEAL-1600).
fn moves_with_the_routine_reads_used_up(after_the_write: bool) {
    answer_final_by_hand();
    let (mut e, socket) = ready("disabled");
    subscribe_amend_quote(&mut e, socket, 1900.);
    let order = r#"{"coin":"BTC","oid":9,"cloid":"0x00000000000000000000000000000001","side":"B","limitPx":"40","origSz":"1","sz":"1","reduceOnly":false,"orderType":"Limit","tif":"Gtc","isTrigger":false,"children":[],"timestamp":900}"#;
    let frame =
        format!(r#"{{"channel":"orderUpdates","data":[{{"order":{order},"status":"open"}}]}}"#);
    message(&mut e, socket, 1950., &frame);
    prepared_now(&mut e);
    if !after_the_write {
        use_up_routine_reads(&mut e);
    }
    e.handle(
        2000.,
        Event::Command(Command::AmendOrder {
            command: 500,
            id: "9".into(),
            price: Some(41.),
            amount: None,
        }),
    );
    let (read, now) = next_of_move(&mut e, "orderStatus");
    assert_eq!(e.http_read_class(read.id), HttpReadClass::Critical);
    let status = |state: &str| {
        format!(r#"{{"status":"order","order":{{"order":{order},"status":"{state}"}}}}"#)
    };
    answer(&mut e, now, &read, 200, &status("open"));
    let (list, now) = next_of_move(&mut e, "frontendOpenOrders");
    answer(&mut e, now, &list, 200, &format!("[{order}]"));
    let (write, now) = next_of_move(&mut e, "exchange");
    if after_the_write {
        use_up_routine_reads(&mut e);
    }
    let rested = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":12}}]}}}"#;
    answer(&mut e, now, &write, 200, rested);
    let (last, now) = next_of_move(&mut e, "orderStatus");
    answer(&mut e, now, &last, 200, &status("canceled"));
    let actions = prepared_now(&mut e);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 500, .. }))),
        "{actions:?}"
    );
}
#[test]
fn a_moved_order_is_read_though_the_routine_reads_are_used_up() {
    moves_with_the_routine_reads_used_up(false);
}
#[test]
fn what_a_moved_order_had_filled_is_read_though_the_routine_reads_are_used_up() {
    moves_with_the_routine_reads_used_up(true);
}

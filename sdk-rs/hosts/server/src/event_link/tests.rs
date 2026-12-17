//! The link against a local hub socket: `hello`, interest, `positions` at
//! cadence and at once on a change, T1 only when asked, and gaps until acked.
use super::*;
use safe_cex_engine::model::{Position, PositionSide};
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use tealstreet_events::v1::Interest;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

const OWNER: &str = "disrupt:auth0|user";
const TICK: Duration = Duration::from_millis(50);

type Hub = WebSocketStream<TcpStream>;

struct Book {
    contracts: Mutex<f64>,
    /// How long one read takes.
    delay: Mutex<Duration>,
    reads: AtomicU64,
    /// What the emission-time check answers: false once the lease or account moved.
    current: AtomicBool,
}

fn digest() -> String {
    "d".repeat(64)
}

fn source(book: Arc<Book>) -> Source {
    Arc::new(move |owner: String, _selection: Option<Vec<String>>| {
        let book = book.clone();
        Box::pin(async move {
            book.reads.fetch_add(1, Ordering::Relaxed);
            let delay = *book.delay.lock().unwrap();
            tokio::time::sleep(delay).await;
            if owner != OWNER {
                return Vec::new();
            }
            let rows = [Position {
                id: "p".into(),
                symbol: "BTCUSDT".into(),
                side: PositionSide::Long,
                entry_price: 100.0,
                notional: 100.0,
                leverage: 1.0,
                margin_type: None,
                position_mode: None,
                unrealized_pnl: 4.0,
                realized_pnl: None,
                contracts: *book.contracts.lock().unwrap(),
                liquidation_price: 0.0,
                margin_size: None,
                last_update: None,
            }];
            vec![Observation {
                account: AccountRef {
                    digest: digest(),
                    venue: "bybit".into(),
                },
                epoch: "exchange-01:boot:1".into(),
                owner_epoch: 9,
                observed_at: crate::accounts::now_ms(),
                positions: positions::project(&rows, true, |_| None, |_| Some(101.0)),
                current: {
                    let book = book.clone();
                    Box::new(move || book.current.load(Ordering::Relaxed))
                },
            }]
        })
    })
}

async fn start() -> (TcpListener, EventLink, Arc<Book>) {
    start_polling(TICK).await
}

async fn start_polling(tick: Duration) -> (TcpListener, EventLink, Arc<Book>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let host_notify = crate::host_notify::Config::parse(
        Some("http://127.0.0.1:9/internal/host-notifications"),
        Some("box-secret"),
        Some("exchange-01"),
        None,
    )
    .unwrap();
    let config = Config::parse(
        Some(&format!("ws://127.0.0.1:{port}{}", v1::LINK_PATH)),
        host_notify.as_ref(),
    )
    .unwrap()
    .unwrap();
    let book = Arc::new(Book {
        contracts: Mutex::new(0.5),
        delay: Mutex::new(Duration::ZERO),
        reads: AtomicU64::new(0),
        current: AtomicBool::new(true),
    });
    let link = EventLink::start_with(config, source(book.clone()), tick);
    (listener, link, book)
}

/// Accepts the box, checks its credentials, and reads its `hello`.
// tungstenite's handshake callback type fixes the large `Err`.
#[allow(clippy::result_large_err)]
async fn accept(listener: &TcpListener) -> Hub {
    let (stream, _) = listener.accept().await.unwrap();
    let authorized = Arc::new(AtomicBool::new(false));
    let seen = authorized.clone();
    let mut hub = tokio_tungstenite::accept_hdr_async(
        stream,
        move |request: &Request, response: Response| {
            let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok());
            seen.store(
                request.uri().path() == v1::LINK_PATH
                    && header("authorization") == Some("Bearer box-secret")
                    && header("x-tealstreet-box") == Some("exchange-01"),
                Ordering::Relaxed,
            );
            Ok(response)
        },
    )
    .await
    .unwrap();
    assert!(
        authorized.load(Ordering::Relaxed),
        "the host-notify bearer and box header"
    );
    let hello = next(&mut hub).await;
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["box"], "exchange-01");
    assert_eq!(hello["boot"], crate::state::boot_id());
    assert_eq!(hello["protocol"], 1);
    hub
}

async fn next(hub: &mut Hub) -> Value {
    within(Duration::from_secs(3), hub).await.expect("a frame")
}

/// The next frame within `wait`, or `None` only when the live link stayed
/// quiet: a disconnect or a close fails the test.
async fn within(wait: Duration, hub: &mut Hub) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let Ok(message) = tokio::time::timeout_at(deadline, hub.next()).await else {
            return None;
        };
        let message = message
            .expect("the box closed the link")
            .expect("the link failed");
        assert!(
            !matches!(message, Message::Close(_)),
            "the box closed the link"
        );
        if let Message::Text(text) = message {
            let frame: BoxFrame = serde_json::from_str(text.as_str()).unwrap();
            frame.validate().unwrap();
            return Some(serde_json::from_str(text.as_str()).unwrap());
        }
    }
}

async fn tell(hub: &mut Hub, frame: Value) {
    let parsed: HubFrame = serde_json::from_value(frame.clone()).unwrap();
    parsed.validate().unwrap();
    hub.send(Message::text(frame.to_string())).await.unwrap();
}

/// Waits until the source has begun a read after `before` reads.
async fn reading(book: &Book, before: u64) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while book.reads.load(Ordering::Relaxed) <= before {
        assert!(Instant::now() < deadline, "no read began");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn interest(t1: bool, lease_ms: u64) -> Value {
    json!({"type":"interest","owner":OWNER,"account":"*","stream":"positions",
        "cadenceMs":1_000,"t1":t1,"leaseMs":lease_ms})
}

#[tokio::test]
async fn a_cadence_between_polls_is_sent_on_time() {
    // The production 1 s change poll; a 1.5 s cadence must not slip to 2 s.
    let (listener, _link, _book) = start_polling(super::TICK).await;
    let mut hub = accept(&listener).await;
    let mut lease = interest(false, 120_000);
    lease["cadenceMs"] = json!(1_500);
    tell(&mut hub, lease).await;
    next(&mut hub).await;
    let at = Instant::now();
    next(&mut hub).await;
    let waited = at.elapsed();
    assert!(
        (Duration::from_millis(1_400)..Duration::from_millis(1_700)).contains(&waited),
        "{waited:?}"
    );
}

#[tokio::test]
async fn an_observation_no_longer_current_at_emission_is_not_sent() {
    let (listener, _link, book) = start().await;
    let mut hub = accept(&listener).await;
    book.current.store(false, Ordering::Relaxed);
    tell(&mut hub, interest(true, 120_000)).await;
    assert!(
        within(Duration::from_millis(600), &mut hub).await.is_none(),
        "a fenced, moved or retired account sends nothing"
    );
    assert!(
        book.reads.load(Ordering::Relaxed) > 0,
        "it was read, then refused"
    );
    book.current.store(true, Ordering::Relaxed);
    assert_eq!(next(&mut hub).await["type"], "state");
}

#[tokio::test]
async fn a_watched_owners_positions_reach_the_hub_within_cadence() {
    let (listener, _link, book) = start().await;
    let mut hub = accept(&listener).await;
    assert!(
        within(Duration::from_millis(300), &mut hub).await.is_none(),
        "nothing streams without interest"
    );
    assert_eq!(
        book.reads.load(Ordering::Relaxed),
        0,
        "and no store is read"
    );

    tell(&mut hub, interest(false, 120_000)).await;
    let first = next(&mut hub).await;
    let at = Instant::now();
    assert_eq!(first["type"], "state");
    let event = &first["envelope"];
    assert_eq!(event["kind"], "positions");
    assert_eq!(event["class"], "state");
    assert_eq!(event["owner"], OWNER);
    assert_eq!(
        event["account"],
        json!({"digest": digest(), "venue": "bybit"})
    );
    assert_eq!(
        event["stream"],
        json!({"epoch":"exchange-01:boot:1","ownerEpoch":9})
    );
    assert_eq!(
        event["t0"],
        json!({"loaded":true,"rowCount":1,"rows":[{"symbol":"BTCUSDT","side":"long","upnlCurrency":null,"sizeCurrency":null}]})
    );
    assert!(event.get("t1").is_none(), "no T1 interest: no amounts");

    let second = next(&mut hub).await;
    let waited = at.elapsed();
    assert!(
        (Duration::from_millis(800)..Duration::from_millis(1_600)).contains(&waited),
        "at the 1 s cadence: {waited:?}"
    );
    assert_ne!(second["envelope"]["id"], first["envelope"]["id"]);

    tell(&mut hub, interest(true, 120_000)).await;
    let amounts = next(&mut hub).await;
    assert_eq!(amounts["envelope"]["t1"]["rows"][0]["size"], 0.5);
    assert_eq!(amounts["envelope"]["t1"]["rows"][0]["markPrice"], 101.0);
    assert_eq!(
        amounts["envelope"]["t1"]["totals"],
        json!({"upnl": null, "currency": null}),
        "no market names the row's currency, so it cannot be summed"
    );

    let quiet = next(&mut hub).await;
    *book.contracts.lock().unwrap() = 2.0;
    let at = Instant::now();
    let changed = next(&mut hub).await;
    assert!(
        at.elapsed() < Duration::from_millis(500),
        "a size change goes at once"
    );
    assert_eq!(changed["envelope"]["t1"]["rows"][0]["size"], 2.0);
    assert_eq!(quiet["envelope"]["t1"]["rows"][0]["size"], 0.5);

    tell(&mut hub, interest(true, 0)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        within(Duration::from_millis(1_500), &mut hub)
            .await
            .is_none(),
        "a withdrawn lease streams nothing"
    );
}

#[tokio::test]
async fn a_withdrawal_during_a_slow_read_stops_its_frame() {
    let (listener, _link, book) = start().await;
    *book.delay.lock().unwrap() = Duration::from_millis(400);
    let mut hub = accept(&listener).await;
    tell(&mut hub, interest(true, 120_000)).await;
    reading(&book, 0).await;
    tell(&mut hub, interest(true, 0)).await;
    assert!(
        within(Duration::from_millis(900), &mut hub).await.is_none(),
        "the withdrawal lands while the store is read"
    );
}

#[tokio::test]
async fn a_t1_downgrade_during_a_slow_read_sends_no_amounts() {
    let (listener, _link, book) = start().await;
    let mut hub = accept(&listener).await;
    tell(&mut hub, interest(true, 120_000)).await;
    assert!(next(&mut hub).await["envelope"].get("t1").is_some());
    *book.delay.lock().unwrap() = Duration::from_millis(400);
    reading(&book, book.reads.load(Ordering::Relaxed) + 1).await;
    // The slow read now under way reads the new size when its delay ends.
    *book.contracts.lock().unwrap() = 3.0;
    tell(&mut hub, interest(false, 120_000)).await;
    let changed = next(&mut hub).await;
    assert!(
        changed["envelope"].get("t1").is_none(),
        "amounts withdrawn mid-read are not sent"
    );
}

#[tokio::test]
async fn an_owner_this_box_does_not_hold_sends_nothing() {
    let (listener, _link, book) = start().await;
    let mut hub = accept(&listener).await;
    let mut other = interest(true, 120_000);
    other["owner"] = json!("auth0|someone-else");
    tell(&mut hub, other).await;
    assert!(within(Duration::from_millis(500), &mut hub).await.is_none());
    assert!(
        book.reads.load(Ordering::Relaxed) > 0,
        "the box looked and holds none"
    );
}

#[tokio::test]
async fn a_lease_survives_a_same_boot_reconnect() {
    let (listener, _link, _book) = start().await;
    let mut hub = accept(&listener).await;
    tell(&mut hub, interest(true, 120_000)).await;
    assert_eq!(next(&mut hub).await["type"], "state");
    drop(hub);
    let mut hub = accept(&listener).await;
    let resumed = next(&mut hub).await;
    assert_eq!(resumed["type"], "state", "no re-sent interest needed (§8)");
    assert!(
        resumed["envelope"].get("t1").is_some(),
        "under the lease's own terms"
    );
}

#[tokio::test]
async fn a_gap_is_resent_on_each_link_until_acked() {
    let (listener, link, _book) = start().await;
    let mut hub = accept(&listener).await;
    let account = AccountRef {
        digest: digest(),
        venue: "bybit".into(),
    };
    assert!(link.report_gap(OWNER, account, "exchange-01:boot:1", 4, 6, "outboxEvicted"));
    let gap = next(&mut hub).await;
    assert_eq!(gap["type"], "gap");
    assert_eq!(
        (gap["fromSeq"].as_u64(), gap["toSeq"].as_u64()),
        (Some(4), Some(6))
    );
    drop(hub);

    let mut hub = accept(&listener).await;
    let again = next(&mut hub).await;
    assert_eq!(
        again["id"], gap["id"],
        "unacked: sent again on the new link"
    );
    tell(&mut hub, json!({"type":"ack","ids":[gap["id"]]})).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(hub);

    let mut hub = accept(&listener).await;
    assert!(
        within(Duration::from_millis(500), &mut hub).await.is_none(),
        "acked: never sent again"
    );
}

#[test]
fn the_link_rides_on_host_notify_and_can_be_turned_off() {
    let host_notify = crate::host_notify::Config::parse(
        Some("https://news.tealstreet.io/internal/host-notifications?x=1"),
        Some("box-secret"),
        Some("exchange-01"),
        None,
    )
    .unwrap();
    let derived = Config::parse(None, host_notify.as_ref()).unwrap().unwrap();
    assert_eq!(
        derived.url.as_str(),
        "wss://news.tealstreet.io/internal/events"
    );
    assert!(!format!("{derived:?}").contains("box-secret"));
    assert!(
        Config::parse(Some("off"), host_notify.as_ref())
            .unwrap()
            .is_none()
    );
    assert!(
        Config::parse(None, None).unwrap().is_none(),
        "no host notify: no link"
    );
    assert!(Config::parse(Some("wss://hub.example/internal/events"), None).is_err());
    assert!(
        Config::parse(
            Some("wss://hub.example/internal/events"),
            host_notify.as_ref()
        )
        .is_err(),
        "the host-notify bearer goes only to its own host"
    );
    assert!(
        Config::parse(
            Some("wss://news.tealstreet.io/internal/events-canary"),
            host_notify.as_ref()
        )
        .is_ok()
    );
    for bad in [
        "https://news.tealstreet.io/internal/events",
        "ws://news.tealstreet.io/internal/events",
        "wss://user:pass@news.tealstreet.io/internal/events",
    ] {
        assert!(
            Config::parse(Some(bad), host_notify.as_ref()).is_err(),
            "{bad}"
        );
    }
    assert!(
        Config::parse(
            Some("ws://127.0.0.1:9/internal/events"),
            host_notify.as_ref()
        )
        .is_err(),
        "a loopback link is not the host-notify host"
    );
    let loopback = crate::host_notify::Config::parse(
        Some("http://127.0.0.1:9/internal/host-notifications"),
        Some("box-secret"),
        Some("exchange-01"),
        None,
    )
    .unwrap();
    assert!(Config::parse(Some("ws://127.0.0.1:9/internal/events"), loopback.as_ref()).is_ok());
}

/// A link's inbox fed by the test instead of a socket reader.
fn inbox() -> (tokio::sync::mpsc::Sender<Inbound>, Inbox) {
    let (frames, received) = tokio::sync::mpsc::channel(64);
    let mut ping = tokio::time::interval(Duration::from_millis(v1::LINK_PING_MS));
    ping.reset();
    let inbox = Inbox {
        frames: received,
        silence: Box::pin(tokio::time::sleep(Duration::from_millis(
            v1::LINK_SILENT_MS,
        ))),
        ping,
        heard_until: Instant::now() + Duration::from_millis(v1::LINK_SILENT_MS),
        poll_now: true,
    };
    (frames, inbox)
}

fn text(frame: Value) -> Inbound {
    Inbound::Text(frame.to_string(), Instant::now())
}

/// A writer the test holds back: readiness and flush each wait until released.
#[derive(Clone, Default)]
struct Gate(Arc<Mutex<GateState>>);

#[derive(Default)]
struct GateState {
    ready_held: bool,
    flush_held: bool,
    /// Each write's flush takes this long.
    flush_delay: Duration,
    flushing: Option<Pin<Box<tokio::time::Sleep>>>,
    sent: Vec<Message>,
    wakers: Vec<std::task::Waker>,
}

impl Gate {
    fn set(&self, ready_held: bool, flush_held: bool) {
        let mut state = self.0.lock().unwrap();
        (state.ready_held, state.flush_held) = (ready_held, flush_held);
        for waker in state.wakers.drain(..) {
            waker.wake();
        }
    }

    fn states(&self) -> Vec<Value> {
        let state = self.0.lock().unwrap();
        state
            .sent
            .iter()
            .filter_map(|message| match message {
                Message::Text(text) => serde_json::from_str(text.as_str()).ok(),
                _ => None,
            })
            .collect()
    }

    fn pings(&self) -> usize {
        let state = self.0.lock().unwrap();
        state
            .sent
            .iter()
            .filter(|message| matches!(message, Message::Ping(_)))
            .count()
    }

    fn poll(
        &self,
        held: fn(&GateState) -> bool,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), ()>> {
        let mut state = self.0.lock().unwrap();
        if held(&state) {
            state.wakers.push(cx.waker().clone());
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(Ok(()))
        }
    }
}

impl futures_util::Sink<Message> for Gate {
    type Error = ();
    fn poll_ready(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), ()>> {
        self.poll(|state| state.ready_held, cx)
    }
    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), ()> {
        let mut state = self.0.lock().unwrap();
        state.sent.push(message);
        if !state.flush_delay.is_zero() {
            state.flushing = Some(Box::pin(tokio::time::sleep(state.flush_delay)));
        }
        Ok(())
    }
    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), ()>> {
        {
            let mut state = self.0.lock().unwrap();
            if let Some(flushing) = state.flushing.as_mut() {
                if flushing.as_mut().poll(cx).is_pending() {
                    return std::task::Poll::Pending;
                }
                state.flushing = None;
            }
        }
        self.poll(|state| state.flush_held, cx)
    }
    fn poll_close(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), ()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// A socket-like gate for `StreamExt::split`: its read half never yields.
struct Duplex(Gate);

impl futures_util::Stream for Duplex {
    type Item = ();
    fn poll_next(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<()>> {
        std::task::Poll::Pending
    }
}

impl futures_util::Sink<Message> for Duplex {
    type Error = ();
    fn poll_ready(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), ()>> {
        Pin::new(&mut self.0).poll_ready(cx)
    }
    fn start_send(mut self: Pin<&mut Self>, message: Message) -> Result<(), ()> {
        Pin::new(&mut self.0).start_send(message)
    }
    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), ()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), ()>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

/// `count` accounts of the owner, each with one open position.
fn accounts(count: u8) -> Source {
    Arc::new(move |owner: String, _selection: Option<Vec<String>>| {
        Box::pin(async move {
            if owner != OWNER {
                return Vec::new();
            }
            (0..count)
                .map(|n| {
                    let rows = [Position {
                        id: "p".into(),
                        symbol: "BTCUSDT".into(),
                        side: PositionSide::Long,
                        entry_price: 100.0,
                        notional: 100.0,
                        leverage: 1.0,
                        margin_type: None,
                        position_mode: None,
                        unrealized_pnl: 1.0,
                        realized_pnl: None,
                        contracts: 1.0,
                        liquidation_price: 0.0,
                        margin_size: None,
                        last_update: None,
                    }];
                    Observation {
                        account: AccountRef {
                            digest: format!("{n:x}").repeat(64),
                            venue: "bybit".into(),
                        },
                        epoch: format!("exchange-01:boot:{}", n + 1),
                        owner_epoch: 9,
                        observed_at: crate::accounts::now_ms(),
                        positions: positions::project(&rows, true, |_| None, |_| None),
                        current: Box::new(|| true),
                    }
                })
                .collect()
        })
    })
}

/// Runs the link loop over the gate, returning how it ended.
fn drive_gate(
    gate: &Gate,
    book: &Arc<Book>,
    mut inbox: Inbox,
) -> tokio::task::JoinHandle<(&'static str, Leases)> {
    let (mut sink, source) = (gate.clone(), source(book.clone()));
    tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Mutex::new(Gaps::default());
        let end = drive(&mut sink, &mut inbox, &source, &mut leases, &gaps, TICK).await;
        (end, leases)
    })
}

fn book() -> Arc<Book> {
    Arc::new(Book {
        contracts: Mutex::new(0.5),
        delay: Mutex::new(Duration::ZERO),
        reads: AtomicU64::new(0),
        current: AtomicBool::new(true),
    })
}

#[tokio::test(start_paused = true)]
async fn pings_keep_going_while_a_slow_poll_reads_stores() {
    let (gate, book) = (Gate::default(), book());
    *book.delay.lock().unwrap() = Duration::from_secs(40);
    let (frames, inbox) = inbox();
    let link = drive_gate(&gate, &book, inbox);
    frames.send(text(interest(false, 120_000))).await.unwrap();
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(
        book.reads.load(Ordering::Relaxed),
        1,
        "still in the one slow read"
    );
    assert!(gate.states().is_empty());
    assert_eq!(gate.pings(), 2, "15 s pings went out during it");
    link.abort();
}

#[tokio::test(start_paused = true)]
async fn a_held_write_ends_the_link_at_its_timeout() {
    let (gate, book) = (Gate::default(), book());
    gate.set(true, false);
    let (frames, inbox) = inbox();
    let started = Instant::now();
    let link = drive_gate(&gate, &book, inbox);
    frames.send(text(interest(false, 120_000))).await.unwrap();
    let (end, _) = link.await.unwrap();
    assert_eq!(end, "send failed");
    let took = started.elapsed();
    assert!(
        (SEND_TIMEOUT..SEND_TIMEOUT + Duration::from_secs(1)).contains(&took),
        "{took:?}"
    );
    assert!(gate.states().is_empty(), "the held write never went");
}

#[tokio::test(start_paused = true)]
async fn the_link_ends_45s_after_the_hub_was_last_heard_even_mid_poll() {
    let (gate, book) = (Gate::default(), book());
    *book.delay.lock().unwrap() = Duration::from_secs(120);
    let (frames, inbox) = inbox();
    let started = Instant::now();
    let link = drive_gate(&gate, &book, inbox);
    frames.send(text(interest(false, 120_000))).await.unwrap();
    let (end, _) = link.await.unwrap();
    assert_eq!(end, "hub silent");
    let silent = started.elapsed();
    assert!(
        (Duration::from_secs(45)..Duration::from_secs(46)).contains(&silent),
        "{silent:?}"
    );
    assert!(
        gate.pings() >= 2,
        "it kept pinging, and its own pings never count as hearing the hub"
    );
}

#[tokio::test(start_paused = true)]
async fn silence_counts_from_when_a_frame_was_read_not_applied() {
    let (gate, book) = (Gate::default(), book());
    let (frames, inbox) = inbox();
    let link = drive_gate(&gate, &book, inbox);
    tokio::time::sleep(Duration::from_secs(10)).await;
    let read_long_ago = Instant::now() - Duration::from_secs(40);
    frames.send(Inbound::Heard(read_long_ago)).await.unwrap();
    let applied = Instant::now();
    let (end, _) = link.await.unwrap();
    assert_eq!(end, "hub silent");
    let after = applied.elapsed();
    assert!(
        after <= Duration::from_secs(6),
        "no fresh 45 s from late processing: {after:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_while_the_socket_is_busy_stops_the_frame_it_would_send() {
    let (gate, book) = (Gate::default(), book());
    gate.set(true, false);
    let (frames, inbox) = inbox();
    let link = drive_gate(&gate, &book, inbox);
    frames.send(text(interest(true, 120_000))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    frames.send(text(interest(true, 0))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    gate.set(false, false);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        gate.states().is_empty(),
        "built only after the withdrawal: nothing to send"
    );
    link.abort();
}

#[tokio::test(start_paused = true)]
async fn a_t1_downgrade_while_the_socket_is_busy_sends_no_amounts() {
    let (gate, book) = (Gate::default(), book());
    gate.set(true, false);
    let (frames, inbox) = inbox();
    let link = drive_gate(&gate, &book, inbox);
    frames.send(text(interest(true, 120_000))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    frames.send(text(interest(false, 120_000))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    gate.set(false, false);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let states = gate.states();
    assert!(!states.is_empty());
    assert!(
        states[0]["envelope"].get("t1").is_none(),
        "decided under the new terms"
    );
    link.abort();
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_during_a_flush_leaves_no_history_so_a_new_watch_sends_at_once() {
    let (gate, book) = (Gate::default(), book());
    gate.0.lock().unwrap().flush_delay = Duration::from_secs(2);
    let (frames, inbox) = inbox();
    let link = drive_gate(&gate, &book, inbox);
    let mut slow = interest(false, 120_000);
    slow["cadenceMs"] = json!(60_000);
    frames.send(text(slow.clone())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(gate.states().len(), 1, "handed over, still flushing");
    frames.send(text(interest(false, 0))).await.unwrap();
    frames.send(text(slow)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        gate.states().len(),
        2,
        "the rewatch during the flush sends at once, not 60 s later"
    );
    link.abort();
}

#[tokio::test]
async fn a_withdrawal_read_before_the_link_failed_outlives_it() {
    let mut leases = Leases::default();
    let gaps = Mutex::new(Gaps::default());
    let lease: Interest = serde_json::from_value(interest(true, 120_000)).unwrap();
    leases.apply(&lease, Instant::now());
    let (frames, mut inbox) = inbox();
    frames.send(text(interest(true, 0))).await.unwrap();
    frames.send(Inbound::Ended("read ended")).await.unwrap();
    inbox.salvage(&mut leases, &gaps);
    assert!(
        leases.owners().is_empty(),
        "the next link starts without the withdrawn lease"
    );
}

fn grant(registry: &crate::accounts::Registry, epoch: u64) {
    let now = crate::accounts::now_ms();
    registry
        .router_leases
        .accept(&crate::router_lease::Heartbeat {
            r#box: "01".into(),
            issued_at: now,
            users: vec![crate::router_lease::Assertion {
                user_id: "u".into(),
                owner_epoch: epoch,
                sequence: 1,
                not_after: now + 45_000,
            }],
        })
        .unwrap();
}

/// The custody control with real router-lease permits: a resident registered
/// under a grant that was fenced keeps its retired permit, so the owner's new
/// grant never makes it current (`delegated_resident` requires `lease_current`).
#[tokio::test(start_paused = true)]
async fn a_resident_from_a_retired_grant_is_not_current_under_a_new_one() {
    let registry = crate::accounts::Registry::new(
        crate::threads::EngineThreads::start(1).unwrap(),
        Duration::from_millis(1),
        Duration::from_secs(60),
    )
    .with_router_lease(crate::router_lease::Config {
        box_id: Some("01".into()),
        enforce: true,
        ..Default::default()
    });
    grant(&registry, 1);
    let old_resident = crate::algos::Running::default();
    old_resident.attach_lease(registry.router_leases.get("u").unwrap().permit());
    assert!(old_resident.lease_current());
    assert_eq!(
        lease_custody(&registry, "u").map(|(epoch, _)| epoch),
        Some(1)
    );

    tokio::time::advance(Duration::from_secs(46)).await;
    assert_eq!(lease_custody(&registry, "u"), None, "the old grant lapsed");
    grant(&registry, 2);
    assert_eq!(
        lease_custody(&registry, "u").map(|(epoch, _)| epoch),
        Some(2),
        "the owner's new grant is live"
    );
    assert!(
        !old_resident.lease_current(),
        "the old resident's own permit stays retired under it"
    );
    let new_resident = crate::algos::Running::default();
    new_resident.attach_lease(registry.router_leases.get("u").unwrap().permit());
    assert!(
        new_resident.lease_current(),
        "a resident registered under it is current"
    );
}

#[tokio::test(start_paused = true)]
async fn a_frame_read_after_the_hub_fell_silent_ends_the_link() {
    let (gate, book) = (Gate::default(), book());
    let (frames, inbox) = inbox();
    let started = Instant::now();
    let link = drive_gate(&gate, &book, inbox);
    tokio::time::sleep(Duration::from_secs(10)).await;
    frames
        .send(Inbound::Heard(started + Duration::from_secs(46)))
        .await
        .unwrap();
    let (end, _) = link.await.unwrap();
    assert_eq!(
        end, "hub silent",
        "read past its deadline, it revives nothing"
    );
    assert!(started.elapsed() < Duration::from_secs(11));
}

/// Through the real split write half, over a socket still busy with an earlier
/// frame: the split sink's own slot is empty, but the frame is decided only
/// once the socket drained, so a downgrade read meanwhile wins.
#[tokio::test(start_paused = true)]
async fn through_a_real_split_sink_a_downgrade_read_while_the_socket_was_busy_wins() {
    let (gate, book) = (Gate::default(), book());
    gate.set(true, true);
    let (mut sink, _read) = futures_util::StreamExt::split(Duplex(gate.clone()));
    let (frames, mut inbox) = inbox();
    let source = source(book.clone());
    let link = tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Mutex::new(Gaps::default());
        drive(&mut sink, &mut inbox, &source, &mut leases, &gaps, TICK).await
    });
    frames.send(text(interest(true, 120_000))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    frames.send(text(interest(false, 120_000))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    gate.set(false, false);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let states = gate.states();
    assert!(!states.is_empty());
    assert!(
        states[0]["envelope"].get("t1").is_none(),
        "nothing was staged under the old T1 terms"
    );
    link.abort();
}

#[tokio::test(start_paused = true)]
async fn pings_go_out_between_the_writes_of_a_long_batch() {
    let gate = Gate::default();
    gate.0.lock().unwrap().flush_delay = Duration::from_secs(6);
    let (frames, mut inbox) = inbox();
    let (mut sink, source) = (gate.clone(), accounts(5));
    let link = tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Mutex::new(Gaps::default());
        drive(&mut sink, &mut inbox, &source, &mut leases, &gaps, TICK).await
    });
    let mut lease = interest(false, 120_000);
    lease["cadenceMs"] = json!(3_600_000);
    frames.send(text(lease)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(20)).await;
    frames.send(Inbound::Heard(Instant::now())).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(gate.states().len() < 5, "still inside the batch");
    assert!(
        gate.pings() >= 1,
        "the 15 s ping went out between its writes"
    );
    link.abort();
}

/// Shadow (unenforced) leases: `Permit::allowed` stays true across an owner
/// epoch change, but the resident's own grant is no longer current.
#[tokio::test(start_paused = true)]
async fn in_shadow_mode_a_resident_from_an_older_owner_epoch_is_not_current() {
    let registry = crate::accounts::Registry::new(
        crate::threads::EngineThreads::start(1).unwrap(),
        Duration::from_millis(1),
        Duration::from_secs(60),
    )
    .with_router_lease(crate::router_lease::Config {
        box_id: Some("01".into()),
        enforce: false,
        ..Default::default()
    });
    grant(&registry, 1);
    let old_resident = crate::algos::Running::default();
    old_resident.attach_lease(registry.router_leases.get("u").unwrap().permit());
    assert!(old_resident.lease_current());
    grant(&registry, 2);
    assert_eq!(
        lease_custody(&registry, "u").map(|(epoch, _)| epoch),
        Some(2)
    );
    assert!(old_resident.io_allowed(), "shadow mode never fences IO");
    assert!(
        !old_resident.lease_current(),
        "but the old grant is not the owner's current one"
    );
    assert!(
        !crate::algos::Running::default().lease_current(),
        "no grant at all is never current"
    );
}

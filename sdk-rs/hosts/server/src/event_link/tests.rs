//! The link against a local hub socket: `hello`, interest, `positions` at
//! cadence and at once on a change, T1 only when asked, and gaps until acked.
use super::*;
use safe_cex_engine::model::{Position, PositionSide};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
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
    /// What the guarded commit answers: false once the grant moved at the last moment.
    committable: AtomicBool,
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
                commit: {
                    let book = book.clone();
                    Box::new(move |send: &mut dyn FnMut()| {
                        let held = book.committable.load(Ordering::Relaxed);
                        if held {
                            send();
                        }
                        held
                    })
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
        committable: AtomicBool::new(true),
    });
    let link = EventLink::start_with(
        config,
        source(book.clone()),
        Outbox::new("exchange-01"),
        tick,
    );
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

fn transition(key: &str) -> tealstreet_events::v1::AccountEventV1 {
    use tealstreet_events::v1::{AlgoStopCause, AlgoStoppedT0, AlgoType};
    let mut event = crate::host_notify::Draft::new(
        tealstreet_events::v1::AccountBody::AlgoStopped {
            t0: AlgoStoppedT0 {
                algo: AlgoType::Chase,
                cause: AlgoStopCause::Error,
                symbol: Some("BTCUSDT".into()),
                side: None,
            },
            t1: T1::Absent,
        },
        key.into(),
        tealstreet_events::v1::Source::Algo,
    )
    .build(
        &crate::host_notify::Scope::new(OWNER, "bybit", "synthetic-main", "v"),
        false,
        1,
    );
    event.meta.account.as_mut().unwrap().digest = digest();
    event
}

/// Transitions and `epoch` frames go on the link as soon as they are queued,
/// in order, again on each new link until the hub acks or refuses their ids;
/// a `kinds` lease asks for their T1 (§6.5, §7).
#[tokio::test]
async fn transitions_and_epochs_go_until_acked_or_refused() {
    let (listener, link, _book) = start().await;
    let mut hub = accept(&listener).await;
    tell(
        &mut hub,
        json!({"type":"interest","owner":OWNER,"account":"*","kinds":["algo.stopped"],
            "cadenceMs":1_000,"t1":true,"leaseMs":120_000}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let who: Arc<dyn std::any::Any + Send + Sync> = Arc::new(());
    let account = AccountRef {
        digest: digest(),
        venue: "bybit".into(),
    };
    let epoch = link
        .outbox
        .resident(OWNER, account, &who, 2, Some(3), Vec::new)
        .unwrap();
    link.outbox.push(transition("one"), Some(&epoch));
    let start = next(&mut hub).await;
    assert_eq!(start["type"], "epoch");
    assert_eq!(
        (start["status"].as_str(), start["revision"].as_u64()),
        (Some("running"), Some(1))
    );
    let events = next(&mut hub).await;
    assert_eq!(events["type"], "events");
    let event = &events["events"][0];
    assert_eq!(
        event["stream"],
        json!({"epoch": epoch, "ownerEpoch": 3, "seq": 1})
    );
    assert_eq!(
        event["t1"],
        Value::Null,
        "asked for under the lease, not captured"
    );
    link.outbox
        .end(&epoch, tealstreet_events::v1::EpochEnd::Stop, Vec::new(), 9);
    let end = next(&mut hub).await;
    assert_eq!(
        (end["status"].as_str(), end["clean"].as_bool()),
        (Some("ended"), Some(true))
    );
    drop(hub);

    let mut hub = accept(&listener).await;
    let mut resent = Vec::new();
    for _ in 0..3 {
        resent.push(next(&mut hub).await);
    }
    assert_eq!(
        resent.iter().map(|f| f["type"].clone()).collect::<Vec<_>>(),
        vec![json!("epoch"), json!("events"), json!("epoch")],
        "unacked: all again, in order"
    );
    tell(
        &mut hub,
        json!({"type":"ack","ids":[start["id"], event["id"]],
            "refused":[{"id": end["id"], "reason": "epochUnknown"}]}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        link.outbox.flush(Duration::from_millis(10)).await,
        "all retired"
    );
    drop(hub);
    let mut hub = accept(&listener).await;
    assert!(
        within(Duration::from_millis(500), &mut hub).await.is_none(),
        "retired: never sent again"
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

/// The hub side of a fake socket: what the test pushes, the box reads.
#[derive(Clone, Default)]
struct Wire(
    Arc<
        Mutex<(
            std::collections::VecDeque<Message>,
            Option<std::task::Waker>,
        )>,
    >,
);

impl Wire {
    fn push(&self, message: Message) {
        let mut wire = self.0.lock().unwrap();
        wire.0.push_back(message);
        if let Some(waker) = wire.1.take() {
            waker.wake();
        }
    }

    fn tell(&self, frame: Value) {
        self.push(Message::text(frame.to_string()));
    }

    /// Any frame proves the hub is there; a pong is the smallest.
    fn heard(&self) {
        self.push(Message::Pong(Default::default()));
    }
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

/// A fake socket: the box reads what `Wire` pushes and writes through `Gate`.
struct Duplex(Gate, Wire);

impl futures_util::Stream for Duplex {
    type Item = Result<Message, ()>;
    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Message, ()>>> {
        let mut wire = self.1.0.lock().unwrap();
        match wire.0.pop_front() {
            Some(message) => std::task::Poll::Ready(Some(Ok(message))),
            None => {
                wire.1 = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }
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
                        commit: Box::new(|send: &mut dyn FnMut()| {
                            send();
                            true
                        }),
                    }
                })
                .collect()
        })
    })
}

/// Runs a link session over the fake socket, returning how it ended.
fn run(gate: &Gate, wire: &Wire, source: Source) -> tokio::task::JoinHandle<&'static str> {
    run_polling(gate, wire, source, TICK)
}

fn run_polling(
    gate: &Gate,
    wire: &Wire,
    source: Source,
    tick: Duration,
) -> tokio::task::JoinHandle<&'static str> {
    let socket = Duplex(gate.clone(), wire.clone());
    tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Outbox::new("exchange-01");
        Session::new(socket)
            .drive(&source, &mut leases, &gaps, tick)
            .await
    })
}

fn book() -> Arc<Book> {
    Arc::new(Book {
        contracts: Mutex::new(0.5),
        delay: Mutex::new(Duration::ZERO),
        reads: AtomicU64::new(0),
        current: AtomicBool::new(true),
        committable: AtomicBool::new(true),
    })
}

#[tokio::test(start_paused = true)]
async fn pings_keep_going_while_a_slow_poll_reads_stores() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    *book.delay.lock().unwrap() = Duration::from_secs(40);
    let link = run(&gate, &wire, source(book.clone()));
    wire.tell(interest(false, 120_000));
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
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    gate.set(true, false);
    let started = Instant::now();
    let link = run(&gate, &wire, source(book));
    wire.tell(interest(false, 120_000));
    assert_eq!(link.await.unwrap(), "send failed");
    let took = started.elapsed();
    assert!(
        (SEND_TIMEOUT..SEND_TIMEOUT + Duration::from_secs(1)).contains(&took),
        "{took:?}"
    );
    assert!(gate.states().is_empty(), "the held write never went");
}

#[tokio::test(start_paused = true)]
async fn the_link_ends_45s_after_the_hub_was_last_heard_even_mid_poll() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    *book.delay.lock().unwrap() = Duration::from_secs(120);
    let started = Instant::now();
    let link = run(&gate, &wire, source(book));
    wire.tell(interest(false, 120_000));
    assert_eq!(link.await.unwrap(), "hub silent");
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

/// At exactly 45 s the link is silent: a frame read then revives nothing, and a
/// state frame due at that instant is not written.
#[tokio::test(start_paused = true)]
async fn silence_is_inclusive_at_the_deadline_even_with_a_write_due() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    let link = run(&gate, &wire, source(book));
    let mut lease = interest(false, 120_000);
    lease["cadenceMs"] = json!(45_000);
    wire.tell(lease);
    tokio::time::sleep(Duration::from_secs(45)).await;
    wire.heard();
    assert_eq!(link.await.unwrap(), "hub silent");
    assert_eq!(gate.states().len(), 1, "only the first frame, none at 45 s");
}

#[tokio::test(start_paused = true)]
async fn a_frame_read_in_time_keeps_the_link_45s_from_its_receipt() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    let started = Instant::now();
    let link = run(&gate, &wire, source(book));
    tokio::time::sleep(Duration::from_secs(44)).await;
    wire.heard();
    tokio::time::sleep(Duration::from_secs(44)).await;
    assert!(!link.is_finished(), "heard at 44 s: alive at 88 s");
    assert_eq!(link.await.unwrap(), "hub silent");
    let ended = started.elapsed();
    assert!(
        (Duration::from_secs(89)..Duration::from_secs(90)).contains(&ended),
        "{ended:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_while_the_socket_is_busy_stops_the_frame_it_would_send() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    gate.set(true, false);
    let link = run(&gate, &wire, source(book));
    wire.tell(interest(true, 120_000));
    tokio::time::sleep(Duration::from_millis(500)).await;
    wire.tell(interest(true, 0));
    tokio::time::sleep(Duration::from_millis(100)).await;
    gate.set(false, false);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        gate.states().is_empty(),
        "decided once the socket was ready, after the withdrawal: nothing to send"
    );
    link.abort();
}

#[tokio::test(start_paused = true)]
async fn a_t1_downgrade_while_the_socket_is_busy_sends_no_amounts() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    gate.set(true, false);
    let link = run(&gate, &wire, source(book));
    wire.tell(interest(true, 120_000));
    tokio::time::sleep(Duration::from_millis(500)).await;
    wire.tell(interest(false, 120_000));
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
async fn a_rewatch_during_a_flush_still_gets_its_first_frame_at_once() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    gate.0.lock().unwrap().flush_delay = Duration::from_secs(2);
    let link = run(&gate, &wire, source(book));
    let mut slow = interest(false, 120_000);
    slow["cadenceMs"] = json!(60_000);
    wire.tell(slow.clone());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(gate.states().len(), 1, "handed over, still flushing");
    wire.tell(interest(false, 0));
    wire.tell(slow);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        gate.states().len(),
        2,
        "the rewatch sends at once, not 60 s later"
    );
    link.abort();
}

#[tokio::test(start_paused = true)]
async fn pings_go_out_between_the_writes_of_a_long_batch() {
    let (gate, wire) = (Gate::default(), Wire::default());
    gate.0.lock().unwrap().flush_delay = Duration::from_secs(6);
    let link = run(&gate, &wire, accounts(5));
    let mut lease = interest(false, 120_000);
    lease["cadenceMs"] = json!(3_600_000);
    wire.tell(lease);
    tokio::time::sleep(Duration::from_secs(20)).await;
    wire.heard();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(gate.states().len() < 5, "still inside the batch");
    assert!(
        gate.pings() >= 1,
        "the 15 s ping went out between its writes"
    );
    link.abort();
}

/// Hub frames arriving faster than they are applied never hold back a due
/// ping, and a frame decided meanwhile still follows the latest terms.
#[tokio::test(start_paused = true)]
async fn sustained_hub_traffic_never_starves_pings_or_stales_a_decision() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    let link = run(&gate, &wire, source(book));
    wire.tell(interest(true, 120_000));
    tokio::time::sleep(Duration::from_millis(500)).await;
    wire.tell(interest(false, 120_000));
    let flood = {
        let wire = wire.clone();
        tokio::spawn(async move {
            loop {
                for _ in 0..(MAX_READS_PER_POLL * 4) {
                    wire.heard();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(15_100)).await;
    assert!(
        gate.pings() >= 1,
        "the 15 s ping went out on time under the flood"
    );
    let states = gate.states();
    assert!(states.len() >= 2);
    assert!(
        states[1..]
            .iter()
            .all(|state| state["envelope"].get("t1").is_none()),
        "every frame after the downgrade was decided under it"
    );
    flood.abort();
    link.abort();
}

/// The production adapter: tokio-tungstenite over a tiny in-memory pipe, so a
/// frame really blocks while the hub is not reading, and the hub's downgrade
/// really arrives through the socket's read half meanwhile.
#[tokio::test(start_paused = true)]
async fn through_the_real_socket_adapter_a_downgrade_read_while_blocked_wins() {
    use tokio_tungstenite::tungstenite::protocol::Role;
    let (near, far) = tokio::io::duplex(256);
    let box_side = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
    let mut hub = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
    let book = book();
    let source = source(book);
    let link = tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Outbox::new("exchange-01");
        Session::new(box_side)
            .drive(&source, &mut leases, &gaps, TICK)
            .await
    });
    hub.send(Message::text(interest(true, 120_000).to_string()))
        .await
        .unwrap();
    // The first frame outgrows the pipe: its flush blocks until the hub reads.
    tokio::time::sleep(Duration::from_millis(300)).await;
    hub.send(Message::text(interest(false, 120_000).to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut states = Vec::new();
    while states.len() < 2 {
        let message = tokio::time::timeout(Duration::from_secs(3), hub.next())
            .await
            .expect("a frame")
            .expect("open")
            .expect("readable");
        if let Message::Text(text) = message {
            states.push(serde_json::from_str::<Value>(text.as_str()).unwrap());
        }
    }
    assert!(
        states[0]["envelope"].get("t1").is_some(),
        "the first frame was committed before the downgrade"
    );
    assert!(
        states[1]["envelope"].get("t1").is_none(),
        "the next was decided after the downgrade it read while blocked"
    );
    link.abort();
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
        lease_custody(&registry.router_leases, "u").map(|(epoch, _)| epoch),
        Some(1)
    );

    tokio::time::advance(Duration::from_secs(46)).await;
    assert_eq!(
        lease_custody(&registry.router_leases, "u"),
        None,
        "the old grant lapsed"
    );
    grant(&registry, 2);
    assert_eq!(
        lease_custody(&registry.router_leases, "u").map(|(epoch, _)| epoch),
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
        lease_custody(&registry.router_leases, "u").map(|(epoch, _)| epoch),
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

/// A downgrade read just past one poll's read budget, while a write waits on
/// the socket, still decides that write.
#[tokio::test(start_paused = true)]
async fn a_control_past_the_read_budget_still_decides_the_next_write() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    let link = run(&gate, &wire, source(book));
    wire.tell(interest(true, 120_000));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(gate.states().len(), 1);
    gate.set(true, false);
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    for _ in 0..(MAX_READS_PER_POLL + 8) {
        wire.heard();
    }
    wire.tell(interest(false, 120_000));
    gate.set(false, false);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let states = gate.states();
    assert!(states.len() >= 2);
    assert!(
        states[1]["envelope"].get("t1").is_none(),
        "the write waited for the input behind the budget"
    );
    link.abort();
}

/// A hub renewing continuously holds back neither pings nor store polls.
#[tokio::test(start_paused = true)]
async fn continuous_renewals_hold_back_neither_pings_nor_polls() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    let link = run(&gate, &wire, source(book.clone()));
    let renewals = {
        let wire = wire.clone();
        tokio::spawn(async move {
            loop {
                wire.tell(interest(false, 120_000));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(15_100)).await;
    assert!(gate.pings() >= 1, "the 15 s ping went out");
    let polls = book.reads.load(Ordering::Relaxed);
    assert!(
        (100..=400).contains(&polls),
        "stores polled on the 50 ms change poll, not on every renewal: {polls}"
    );
    renewals.abort();
    link.abort();
}

/// A flush that only completes at the write's deadline fails the write.
#[tokio::test(start_paused = true)]
async fn a_flush_finishing_at_the_deadline_fails_the_write() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    gate.0.lock().unwrap().flush_delay = SEND_TIMEOUT;
    let started = Instant::now();
    let link = run(&gate, &wire, source(book));
    wire.tell(interest(false, 120_000));
    assert_eq!(link.await.unwrap(), "send failed");
    assert!(started.elapsed() <= SEND_TIMEOUT + Duration::from_millis(100));
}

/// Lowering `slow` re-arms an idle wake armed far out under the old floor.
#[tokio::test(start_paused = true)]
async fn lowering_slow_re_arms_the_idle_wake() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    let link = run_polling(&gate, &wire, source(book), Duration::from_secs(600));
    let mut lease = interest(false, 120_000);
    lease["cadenceMs"] = json!(1_000);
    wire.tell(json!({"type":"slow","stateFloorMs":300_000}));
    wire.tell(lease);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        gate.states().len(),
        1,
        "the 300 s floor holds the second frame"
    );
    wire.tell(json!({"type":"slow","stateFloorMs":0}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        gate.states().len(),
        2,
        "with the floor lifted the cadence is long past: it goes at once"
    );
    link.abort();
}

/// The final check runs under the resident's grant at the hand-over itself.
#[tokio::test(start_paused = true)]
async fn a_frame_whose_grant_moved_at_the_hand_over_is_not_sent() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    book.committable.store(false, Ordering::Relaxed);
    let link = run(&gate, &wire, source(book.clone()));
    wire.tell(interest(true, 120_000));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        gate.states().is_empty(),
        "refused under the guard: nothing handed over"
    );
    book.committable.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(gate.states().len(), 1);
    link.abort();
}

/// `Running::while_lease_current` with real router permits: the guarded commit
/// runs only while the resident's own grant is current and unexpired.
#[tokio::test(start_paused = true)]
async fn the_commit_guard_runs_only_under_a_current_unexpired_grant() {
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
    let resident = crate::algos::Running::default();
    resident.attach_lease(registry.router_leases.get("u").unwrap().permit());
    assert_eq!(resident.while_lease_current(|| "sent"), Some("sent"));
    tokio::time::advance(Duration::from_secs(46)).await;
    assert_eq!(
        resident.while_lease_current(|| "sent"),
        None,
        "lapsed, even unenforced"
    );
    grant(&registry, 2);
    assert_eq!(
        resident.while_lease_current(|| "sent"),
        None,
        "a newer owner epoch never revives it"
    );
}

/// A socket whose read half is never empty: what the test pushes, then pongs
/// for ever.
struct Endless(Gate, Wire);

impl futures_util::Stream for Endless {
    type Item = Result<Message, ()>;
    fn poll_next(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Message, ()>>> {
        let next = self.1.0.lock().unwrap().0.pop_front();
        std::task::Poll::Ready(Some(Ok(next.unwrap_or(Message::Pong(Default::default())))))
    }
}

impl futures_util::Sink<Message> for Endless {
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

/// Input that never runs dry: store polls and pings still progress, and no
/// state frame is decided while input keeps arriving.
#[tokio::test(start_paused = true)]
async fn a_never_empty_input_queue_starves_neither_polls_nor_pings() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    wire.tell(interest(false, 120_000));
    let socket = Endless(gate.clone(), wire);
    let source = source(book.clone());
    let link = tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Outbox::new("exchange-01");
        Session::new(socket)
            .drive(&source, &mut leases, &gaps, TICK)
            .await
    });
    for _ in 0..20 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }
    assert!(
        book.reads.load(Ordering::Relaxed) >= 2,
        "stores still polled"
    );
    assert!(gate.pings() >= 1, "the 15 s ping still went out");
    assert!(
        gate.states().is_empty(),
        "no state frame is decided while input keeps arriving"
    );
    link.abort();
}

/// A deadline that elapsed and was weighed by an ordinary change poll counts
/// again once a lower `slow` makes it due: it goes at once, not at the next poll.
#[tokio::test(start_paused = true)]
async fn an_elapsed_deadline_goes_once_slow_is_lowered_after_an_ordinary_poll() {
    let (gate, wire, book) = (Gate::default(), Wire::default(), book());
    let link = run_polling(&gate, &wire, source(book.clone()), Duration::from_secs(2));
    let mut lease = interest(false, 120_000);
    lease["cadenceMs"] = json!(1_000);
    wire.tell(json!({"type":"slow","stateFloorMs":300_000}));
    wire.tell(lease);
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert!(
        book.reads.load(Ordering::Relaxed) >= 2,
        "the 2 s change poll weighed the 1 s deadline"
    );
    assert_eq!(gate.states().len(), 1);
    wire.tell(json!({"type":"slow","stateFloorMs":0}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        gate.states().len(),
        2,
        "it goes at once, not at the 4 s change poll"
    );
    link.abort();
}

#[test]
fn the_hand_over_refuses_at_any_boundary_it_reaches() {
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    assert!(hand_over_allowed(now, later, later, Some(Some(later))));
    assert!(
        hand_over_allowed(now, later, later, None),
        "a ping or gap has no lease"
    );
    assert!(
        !hand_over_allowed(now, now, later, None),
        "silent at the deadline"
    );
    assert!(
        !hand_over_allowed(now, later, now, None),
        "the write's deadline is inclusive"
    );
    assert!(
        !hand_over_allowed(now, later, later, Some(Some(now))),
        "the interest (or its T1 tier) lapsed while the guard was awaited"
    );
    assert!(
        !hand_over_allowed(now, later, later, Some(None)),
        "a leased frame with unknown coverage fails closed"
    );
}

/// The production adapter: a write blocked by a hub that is not reading, a hub
/// ping arriving meanwhile (its pong queued behind the frame), and the write's
/// deadline. The link ends at the deadline itself, never later, and does not
/// keep polling the socket past it.
#[tokio::test(start_paused = true)]
async fn through_the_real_adapter_a_blocked_write_ends_at_its_deadline_despite_a_ping() {
    use tokio_tungstenite::tungstenite::protocol::Role;
    let (near, far) = tokio::io::duplex(256);
    let box_side = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
    let mut hub = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
    let source = source(book());
    let started = Instant::now();
    let link = tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Outbox::new("exchange-01");
        Session::new(box_side)
            .drive(&source, &mut leases, &gaps, TICK)
            .await
    });
    hub.send(Message::text(interest(true, 120_000).to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    hub.send(Message::Ping(Default::default())).await.unwrap();
    let ended = link.await.unwrap();
    assert_eq!(ended, "send failed");
    let took = started.elapsed();
    assert!(
        (SEND_TIMEOUT..SEND_TIMEOUT + Duration::from_millis(100)).contains(&took),
        "{took:?}"
    );
}

/// `source` with its polls counted.
fn counted(source: Source, polls: Arc<AtomicU64>) -> Source {
    Arc::new(move |owner: String, selection: Option<Vec<String>>| {
        polls.fetch_add(1, Ordering::Relaxed);
        source(owner, selection)
    })
}

/// Endless input over five watched accounts: one catch-up limit per poll,
/// not one per account, so polls keep their pace and pings still go.
#[tokio::test(start_paused = true)]
async fn endless_input_costs_one_catch_up_limit_per_poll_not_per_account() {
    let (gate, wire) = (Gate::default(), Wire::default());
    wire.tell(interest(false, 120_000));
    let polls = Arc::new(AtomicU64::new(0));
    let socket = Endless(gate.clone(), wire);
    let source = counted(accounts(5), polls.clone());
    let link = tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Outbox::new("exchange-01");
        Session::new(socket)
            .drive(&source, &mut leases, &gaps, TICK)
            .await
    });
    for _ in 0..40 {
        tokio::time::advance(Duration::from_millis(500)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }
    let polls = polls.load(Ordering::Relaxed);
    assert!(
        polls >= 12,
        "about one poll per catch-up limit over 20 s, not one per five: {polls}"
    );
    assert!(gate.pings() >= 1);
    assert!(gate.states().is_empty());
    link.abort();
}

/// A socket whose input arrives in short trickles: each poll finds a few
/// frames and then nothing, so input does catch up and frames are decided.
struct Trickle(Gate, Wire, Arc<AtomicU64>);

impl futures_util::Stream for Trickle {
    type Item = Result<Message, ()>;
    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Message, ()>>> {
        if let Some(message) = self.1.0.lock().unwrap().0.pop_front() {
            return std::task::Poll::Ready(Some(Ok(message)));
        }
        // Three pongs, then a gap the reader sees as caught up.
        if self.2.fetch_add(1, Ordering::Relaxed) % 4 == 3 {
            cx.waker().wake_by_ref();
            return std::task::Poll::Pending;
        }
        std::task::Poll::Ready(Some(Ok(Message::Pong(Default::default()))))
    }
}

impl futures_util::Sink<Message> for Trickle {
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

/// Input that keeps arriving but under the per-poll budget catches up, so
/// state frames are decided and sent: the cutoff applies only to input that
/// never stops.
#[tokio::test(start_paused = true)]
async fn input_under_the_read_budget_still_lets_frames_be_decided() {
    let (gate, wire) = (Gate::default(), Wire::default());
    wire.tell(interest(false, 120_000));
    let socket = Trickle(gate.clone(), wire, Arc::new(AtomicU64::new(0)));
    let source = accounts(3);
    let link = tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Outbox::new("exchange-01");
        Session::new(socket)
            .drive(&source, &mut leases, &gaps, TICK)
            .await
    });
    for _ in 0..10 {
        tokio::time::advance(Duration::from_millis(100)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(gate.states().len(), 3, "every account's first frame went");
    link.abort();
}

/// An `interest` frame as the hub sends it, parsed as the link parses it.
fn lease(frame: Value) -> v1::Interest {
    match serde_json::from_value::<v1::HubFrame>(frame).unwrap() {
        v1::HubFrame::Interest(interest) => interest,
        other => panic!("not an interest: {other:?}"),
    }
}

/// A `StateFrame` decided under real leases carries the expiry of the leases
/// that cover it, the T1 lease's for a T1 frame; before `still` it has none and
/// the hand-over refuses it.
#[tokio::test(start_paused = true)]
async fn a_state_frame_carries_the_expiry_of_the_leases_it_was_decided_under() {
    let observation = accounts(1)(OWNER.into(), None).await.remove(0);
    let digest = observation.account.digest.clone();
    let now = Instant::now();
    let mut leases = Leases::default();
    leases.apply(&lease(interest(false, 120_000)), now);
    let mut frame = StateFrame {
        owner: OWNER,
        observation: &observation,
        decided: None,
        until: None,
    };
    assert!(frame.leased());
    assert!(frame.prepare(&leases).is_some());
    assert!(
        !hand_over_allowed(now, now + TICK, now + TICK, Some(frame.covered_until())),
        "not yet judged by `still`: no coverage, refused"
    );
    assert!(frame.still(&leases));
    assert_eq!(frame.covered_until(), Some(now + Duration::from_secs(120)));

    let mut exact = interest(true, 30_000);
    exact["account"] = json!(digest);
    leases.apply(&lease(exact), now);
    let mut frame = StateFrame {
        owner: OWNER,
        observation: &observation,
        decided: None,
        until: None,
    };
    assert!(frame.prepare(&leases).is_some());
    assert!(frame.still(&leases));
    assert_eq!(
        frame.covered_until(),
        Some(now + Duration::from_secs(30)),
        "a T1 frame is covered only as long as a T1 lease, not the wider T0 one"
    );
}

/// A state frame that reaches the hand-over with no known coverage is refused.
struct Uncovered<'a>(StateFrame<'a>);

impl Outgoing for Uncovered<'_> {
    fn decides(&self) -> bool {
        self.0.decides()
    }
    fn prepare(&mut self, leases: &Leases) -> Option<Message> {
        self.0.prepare(leases)
    }
    fn leased(&self) -> bool {
        self.0.leased()
    }
    fn covered_until(&self) -> Option<Instant> {
        self.0.covered_until()
    }
    fn commit(&self, send: &mut dyn FnMut()) -> bool {
        self.0.commit(send)
    }
}

#[tokio::test(start_paused = true)]
async fn a_leased_frame_without_coverage_fails_closed_at_the_hand_over() {
    let (gate, wire) = (Gate::default(), Wire::default());
    let observation = accounts(1)(OWNER.into(), None).await.remove(0);
    let mut leases = Leases::default();
    leases.apply(&lease(interest(false, 120_000)), Instant::now());
    let gaps = Outbox::new("exchange-01");
    let mut session = Session::new(Duplex(gate.clone(), wire));
    let mut frame = Uncovered(StateFrame {
        owner: OWNER,
        observation: &observation,
        decided: None,
        until: None,
    });
    assert_eq!(
        session.write(&mut leases, &gaps, &mut frame).await,
        Ok(Written::Skipped)
    );
    assert!(gate.states().is_empty());
}

/// Custody that holds at `prepare` and is gone by `still`: nothing is sent.
#[tokio::test(start_paused = true)]
async fn custody_lost_between_prepare_and_still_skips_the_frame() {
    let (gate, wire) = (Gate::default(), Wire::default());
    let mut observation = accounts(1)(OWNER.into(), None).await.remove(0);
    let checks = Arc::new(AtomicU64::new(0));
    observation.current = {
        let checks = checks.clone();
        Box::new(move || checks.fetch_add(1, Ordering::Relaxed) == 0)
    };
    let mut leases = Leases::default();
    leases.apply(&lease(interest(false, 120_000)), Instant::now());
    let gaps = Outbox::new("exchange-01");
    let mut session = Session::new(Duplex(gate.clone(), wire));
    let mut frame = StateFrame {
        owner: OWNER,
        observation: &observation,
        decided: None,
        until: None,
    };
    assert_eq!(
        session.write(&mut leases, &gaps, &mut frame).await,
        Ok(Written::Skipped)
    );
    assert_eq!(
        checks.load(Ordering::Relaxed),
        2,
        "current at prepare, not at still"
    );
    assert!(gate.states().is_empty());
}

/// When the box polled its socket, by kind.
#[derive(Clone, Default)]
struct Polls(Arc<Mutex<Vec<(&'static str, Instant)>>>);

impl Polls {
    fn record(&self, kind: &'static str) {
        self.0.lock().unwrap().push((kind, Instant::now()));
    }

    /// Every poll of `kind`, asserting there was at least one.
    fn of(&self, kind: &str) -> Vec<Instant> {
        let at: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|&(_, at)| at)
            .collect();
        assert!(!at.is_empty(), "no {kind} poll recorded");
        at
    }
}

/// `Duplex`, recording every `poll_next` and `poll_flush`.
struct Recording(Duplex, Polls);

impl futures_util::Stream for Recording {
    type Item = Result<Message, ()>;
    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Message, ()>>> {
        self.1.record("next");
        Pin::new(&mut self.0).poll_next(cx)
    }
}

impl futures_util::Sink<Message> for Recording {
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
        self.1.record("flush");
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), ()>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

fn run_recording(gate: &Gate, wire: &Wire, polls: &Polls) -> tokio::task::JoinHandle<&'static str> {
    let socket = Recording(Duplex(gate.clone(), wire.clone()), polls.clone());
    let source = source(book());
    tokio::spawn(async move {
        let mut leases = Leases::default();
        let gaps = Outbox::new("exchange-01");
        Session::new(socket)
            .drive(&source, &mut leases, &gaps, TICK)
            .await
    })
}

/// At the silence instant, with a ping and a state frame both due then, the
/// socket is not polled at all: silence is judged first.
#[tokio::test(start_paused = true)]
async fn the_socket_is_never_polled_at_or_past_silence() {
    let (gate, wire, polls) = (Gate::default(), Wire::default(), Polls::default());
    let silent = Instant::now() + Duration::from_millis(v1::LINK_SILENT_MS);
    let mut lease = interest(false, 120_000);
    lease["cadenceMs"] = json!(v1::LINK_SILENT_MS);
    wire.tell(lease);
    let link = run_recording(&gate, &wire, &polls);
    assert_eq!(link.await.unwrap(), "hub silent");
    for at in polls.of("next").into_iter().chain(polls.of("flush")) {
        assert!(at < silent, "polled {:?} past silence", at - silent);
    }
}

/// A flush that would complete exactly at the write's deadline is never polled
/// then: the deadline is judged first, so the write fails.
#[tokio::test(start_paused = true)]
async fn the_socket_is_never_polled_at_or_past_a_writes_deadline() {
    let (gate, wire, polls) = (Gate::default(), Wire::default(), Polls::default());
    gate.0.lock().unwrap().flush_delay = SEND_TIMEOUT;
    let deadline = Instant::now() + SEND_TIMEOUT;
    wire.tell(interest(false, 120_000));
    let link = run_recording(&gate, &wire, &polls);
    assert_eq!(link.await.unwrap(), "send failed");
    assert_eq!(gate.states().len(), 1, "handed over, never flushed in time");
    for at in polls.of("next").into_iter().chain(polls.of("flush")) {
        assert!(
            at < deadline,
            "polled {:?} past the deadline",
            at - deadline
        );
    }
}

/// TEAL-1581: the box takes it that an owner gets fill messages unless the hub says otherwise, and
/// only while that lease runs.
#[tokio::test(start_paused = true)]
async fn who_gets_fill_messages_comes_from_the_hub_and_runs_out() {
    let outbox = Outbox::new("exchange-01");
    let mut leases = Leases::default();
    let mut hear = |wanted: bool, lease_ms: u64| {
        let frame = json!({"type":"fills","owner":"u","wanted":wanted,"leaseMs":lease_ms});
        receive(&frame.to_string(), Instant::now(), &mut leases, &outbox);
    };
    assert!(outbox.fills.wanted("u"), "nothing said yet");
    hear(false, 900_000);
    assert!(!outbox.fills.wanted("u") && outbox.fills.wanted("v"));
    hear(true, 900_000);
    assert!(outbox.fills.wanted("u"));
    hear(false, 900_001);
    assert!(
        outbox.fills.wanted("u"),
        "a lease past the longest is dropped"
    );
    hear(false, 60_000);
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(outbox.fills.wanted("u"), "run out");
}

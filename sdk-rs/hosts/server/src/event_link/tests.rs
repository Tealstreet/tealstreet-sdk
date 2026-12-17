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

#[tokio::test]
async fn a_withdrawal_read_before_the_link_failed_outlives_it() {
    let (frames, received) = tokio::sync::mpsc::channel(4);
    let mut leases = Leases::default();
    let gaps = Mutex::new(Gaps::default());
    let lease: Interest = serde_json::from_value(interest(true, 120_000)).unwrap();
    leases.apply(&lease, Instant::now());
    let withdrawal = interest(true, 0).to_string();
    frames
        .send(Inbound::Text(withdrawal, Instant::now()))
        .await
        .unwrap();
    frames.send(Inbound::Ended("read ended")).await.unwrap();
    let mut inbox = Inbox {
        frames: received,
        silence: Box::pin(tokio::time::sleep(Duration::from_secs(45))),
        poll_now: false,
    };
    inbox.salvage(&mut leases, &gaps);
    assert!(
        leases.owners().is_empty(),
        "the next link starts without the withdrawn lease"
    );
}

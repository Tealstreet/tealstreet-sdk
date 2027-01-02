//! TEAL-1578: on every exchange, a new connection that repeats a price unchanged brings it: the
//! engine dates it once, and the page is told nothing. Each exchange's own recorded public session
//! is played to its engine, its connections end, and once it has reconnected its last price
//! message is sent again.
#![cfg(not(target_arch = "wasm32"))]
#[path = "support/prepared.rs"]
mod prepared;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use safe_cex_engine::wire::{section, sections};
use safe_cex_engine::{HttpRequest, SocketChannel, SocketContext, SocketId};
use safe_cex_native::{
    BoundHttp, Events, HostEvent, HttpPrepareFuture, Outgoing, ServerConfig, Transport,
    spawn_venue_account,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// Every recorded exchange a server runs (`hosted_exchanges_are_all_here`).
const VENUES: &[&str] = &[
    "apexomni",
    "asterdex",
    "backpack",
    "binance",
    "binanceinverse",
    "binancespot",
    "bingx",
    "bitget",
    "bitgetusdc",
    "bitrue",
    "bitunix",
    "blofin",
    "bybit",
    "bybitdemo",
    "bybitinverse",
    "bybitspot",
    "cryptocom",
    "derive",
    "grvt",
    "hyperliquid",
    "hyperliquidspot",
    "hyrotrader",
    "kraken",
    "krakenspot",
    "kucoin",
    "kucoinspot",
    "lighter",
    "lighter-robinhood",
    "mexc",
    "okx",
    "okxeu",
    "paradex",
    "phemex",
    "woo",
];
/// Its recording holds order books and no price message, so there is none to repeat.
const NO_PRICES_RECORDED: &[&str] = &["coinbase"];
/// How much of a long recording is played: its start, and its end.
const FIRST: usize = 300;
const LAST: usize = 1_500;
/// How many messages, from the last one back, may be tried for a price.
const TRIED: usize = 300;

/// What an exchange says before its prices on a new connection: a greeting and its answers to the
/// subscriptions. Some adapters take nothing before it.
const HANDSHAKE: &[&str] = &[
    r#""type":"welcome""#,
    r#""type":"ack""#,
    r#""type":"connected""#,
    r#""event":"subscribe""#,
];

struct Reply {
    url: String,
    status: u16,
    headers: String,
    body: Vec<u8>,
}

#[derive(Clone, Debug)]
enum Said {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Default)]
struct Session {
    options: Value,
    replies: Vec<Reply>,
    /// The socket's address and the message.
    messages: Vec<(String, Said)>,
}

/// The host and path: an engine may leave out the port its recording names.
fn bare(url: &str) -> String {
    let url = url.split('?').next().unwrap();
    url.replace(":8443", "")
}

fn session(venue: &str) -> Session {
    let path = format!(
        "{}/../../harness/fixtures/{venue}-public.jsonl.gz",
        env!("CARGO_MANIFEST_DIR")
    );
    let packed = std::fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    let mut text = String::new();
    flate2::read::MultiGzDecoder::new(&packed[..])
        .read_to_string(&mut text)
        .unwrap();
    let mut session = Session {
        options: json!({}),
        ..Session::default()
    };
    for line in text.lines() {
        let mut row: Value = serde_json::from_str(line).unwrap();
        let text_of = |row: &Value, field: &str| row[field].as_str().unwrap_or("").to_owned();
        match row["type"].as_str() {
            Some("config") => session.options = row["options"].take(),
            Some("http") => session.replies.push(Reply {
                url: text_of(&row, "url"),
                status: row["status"].as_u64().unwrap_or(200) as u16,
                headers: text_of(&row, "headers"),
                body: text_of(&row, "body").into_bytes(),
            }),
            Some("ws") => {
                let said = match row["binary"].as_str() {
                    Some(packed) => Said::Binary(BASE64_STANDARD.decode(packed).unwrap()),
                    None => Said::Text(text_of(&row, "text")),
                };
                session.messages.push((bare(&text_of(&row, "url")), said));
            }
            _ => {}
        }
    }
    session.options["publicDataOnly"] = true.into();
    session
}

fn heard(socket: SocketId, said: &Said) -> HostEvent {
    match said {
        Said::Text(text) => HostEvent::WsMessage(socket, text.clone()),
        Said::Binary(bytes) => HostEvent::WsBinary(socket, bytes.clone()),
    }
}

/// Answers from the recording and keeps each socket the engine opens.
#[derive(Clone)]
struct Recorded {
    replies: Arc<Vec<Reply>>,
    asked: Arc<Mutex<HashMap<usize, usize>>>,
    sockets: Arc<Mutex<Vec<(String, SocketId, Events)>>>,
}
impl Recorded {
    /// The recorded answers to this address, oldest first and the last one again after that.
    fn reply(&self, url: &str) -> Option<&Reply> {
        let same: Vec<usize> = (0..self.replies.len())
            .filter(|i| self.replies[*i].url == url)
            .collect();
        let found = if same.is_empty() {
            (0..self.replies.len())
                .filter(|i| bare(&self.replies[*i].url) == bare(url))
                .collect()
        } else {
            same
        };
        let mut asked = self.asked.lock().unwrap();
        let count = asked.entry(*found.first()?).or_default();
        let reply = found.get(*count).or(found.last())?;
        *count += 1;
        Some(&self.replies[*reply])
    }

    fn connected(&self) -> bool {
        !self.sockets.lock().unwrap().is_empty()
    }

    async fn connects(&self) -> Result<(), String> {
        for _ in 0..800 {
            if self.connected() {
                // Its other sockets, and what it subscribes, follow at once.
                tokio::time::sleep(Duration::from_millis(300)).await;
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Err("opened no socket in 20 s".into())
    }

    fn lose_connections(&self) {
        for (_, socket, events) in self.sockets.lock().unwrap().drain(..) {
            let _ = events.send(HostEvent::WsClosed(socket, 1006));
        }
    }

    /// Sends `message` on the socket it was recorded on.
    fn send(&self, (url, said): &(String, Said)) {
        let sockets = self.sockets.lock().unwrap();
        let same = sockets.iter().rev().find(|(open, ..)| bare(open) == *url);
        if let Some((_, socket, events)) = same.or(sockets.last()) {
            let _ = events.send(heard(*socket, said));
        }
    }
}
impl Transport for Recorded {
    fn prepare_http(
        &self,
        request: HttpRequest,
        _: safe_cex_engine::request_context::RoutingIntent,
    ) -> HttpPrepareFuture {
        let (recorded, boundary) = (self.clone(), prepared::Boundary::new(&request));
        Box::pin(async move {
            Ok(boundary?.bind_with(move |packet| Ok(Box::new(RecordedBound { recorded, packet }))))
        })
    }
    fn connect(
        &self,
        socket: SocketId,
        url: String,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        let _ = events.send(HostEvent::WsOpened(socket));
        self.sockets.lock().unwrap().push((url, socket, events));
        // Kept open: what the engine sends is not part of this test.
        let (outgoing, mut sent) = mpsc::unbounded_channel();
        tokio::spawn(async move { while sent.recv().await.is_some() {} });
        outgoing
    }
    fn connect_encoding(
        &self,
        _: bool,
        socket: SocketId,
        url: String,
        _: Vec<(&'static str, String)>,
        _: Option<SocketChannel>,
        _: Option<SocketContext>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        self.connect(socket, url, events)
    }
    fn request(&self, request: HttpRequest, events: Events) {
        let id = request.id;
        let Some(reply) = self.reply(&request.url) else {
            let _ = events.send(HostEvent::HttpFailed(id, "not recorded".into()));
            return;
        };
        let _ = events.send(HostEvent::HttpStart {
            request: id,
            status: reply.status,
            headers: reply.headers.clone(),
        });
        let _ = events.send(HostEvent::HttpChunk(id, reply.body.clone()));
        let _ = events.send(HostEvent::HttpEnd(id));
    }
}

struct RecordedBound {
    recorded: Recorded,
    packet: HttpRequest,
}
impl std::fmt::Debug for RecordedBound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecordedBound")
    }
}
impl BoundHttp for RecordedBound {
    fn ready(&self) -> bool {
        true
    }
    fn dispatch(self: Box<Self>, events: Events) -> tokio::task::AbortHandle {
        self.recorded.request(self.packet, events);
        tokio::spawn(async {}).abort_handle()
    }
}

/// Bid, ask and last as bits, and when the engine last heard one of them.
type Quotes = HashMap<String, ([u64; 3], f64)>;

async fn quotes(handle: &safe_cex_native::AccountHandle) -> Quotes {
    let read = |store: &safe_cex_engine::Store| {
        (store.tickers().iter())
            .map(|row| {
                let prices = [row.bid, row.ask, row.last].map(f64::to_bits);
                let at = store.quoted_at(&row.symbol).unwrap();
                (row.symbol.clone(), (prices, at))
            })
            .collect()
    };
    // Messages and reads come over two queues taken in no fixed order.
    for _ in 0..12 {
        handle.read(|_| ()).await.expect("the engine runs");
    }
    handle.read(read).await.expect("the engine runs")
}

/// The symbol whose price `after` dates anew without changing it.
fn repeated(before: &Quotes, after: &Quotes) -> Option<String> {
    let same = |(symbol, (prices, at)): (&String, &([u64; 3], f64))| {
        let (held, held_at) = before.get(symbol)?;
        (held == prices && at > held_at).then(|| symbol.clone())
    };
    after.iter().find_map(same)
}

async fn check(venue: &str) -> Result<(), String> {
    let Session {
        options,
        replies,
        messages,
    } = session(venue);
    let recorded = Recorded {
        replies: Arc::new(replies),
        asked: Arc::default(),
        sockets: Arc::default(),
    };
    let config = ServerConfig {
        flush_every: Duration::from_millis(5),
        ..ServerConfig::default()
    };
    let options = options.to_string();
    let (handle, _task) = spawn_venue_account(venue, &options, recorded.clone(), None, config)
        .map_err(|error| format!("not built: {error}"))?;
    let mut page = handle.join_with_capacity(1, false, 100_000).await?;
    recorded.connects().await?;
    let skipped = FIRST..messages.len().saturating_sub(LAST).max(FIRST);
    for (i, message) in messages.iter().enumerate() {
        if !skipped.contains(&i) {
            recorded.send(message);
        }
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let ended = recorded.sockets.lock().unwrap().clone();
    recorded.lose_connections();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let before = quotes(&handle).await;
    for (url, said) in messages.iter().rev().take(20) {
        let same = ended.iter().rev().find(|(open, ..)| bare(open) == *url);
        if let Some((_, socket, events)) = same {
            let _ = events.send(heard(*socket, said));
        }
    }
    let late = quotes(&handle).await;
    if let Some(symbol) = repeated(&before, &late) {
        return Err(format!("{symbol} was heard from a connection that ended"));
    }
    recorded.connects().await?;
    for message in &messages {
        let greets = |text: &String| HANDSHAKE.iter().any(|mark| text.contains(mark));
        if matches!(&message.1, Said::Text(text) if greets(text)) {
            recorded.send(message);
        }
    }
    for message in messages.iter().rev().take(TRIED) {
        tokio::time::sleep(Duration::from_millis(12)).await;
        while page.outgoing.try_recv().is_ok() {}
        let before = quotes(&handle).await;
        recorded.send(message);
        let heard = quotes(&handle).await;
        let Some(symbol) = repeated(&before, &heard) else {
            continue;
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let others = heard
            .iter()
            .any(|(symbol, (prices, _))| before.get(symbol).is_none_or(|(held, _)| held != prices));
        if !others && told_of_prices(&mut page) {
            return Err(format!("the page was told of {symbol}'s unchanged price"));
        }
        recorded.send(message);
        let again = quotes(&handle).await;
        if again[&symbol] != heard[&symbol] {
            return Err(format!("{symbol}'s price counted twice: {:?}", message.1));
        }
        handle.dispose();
        return Ok(());
    }
    let quoted = quotes(&handle).await.len();
    Err(format!("no repeated price counted; {quoted} tickers"))
}

/// A recording added for an exchange servers run belongs in `VENUES`.
#[test]
fn hosted_exchanges_are_all_here() {
    let fixtures = format!("{}/../../harness/fixtures", env!("CARGO_MANIFEST_DIR"));
    let missing: Vec<String> = std::fs::read_dir(fixtures)
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter_map(|name| Some(name.strip_suffix("-public.jsonl.gz")?.to_owned()))
        // Second recordings are named after their engine and what they add, which is no venue.
        .filter(|venue| {
            safe_cex_venues::ConstructionContext::Hosted
                .validate_venue(venue)
                .is_ok()
        })
        .filter(|venue| {
            ![VENUES, NO_PRICES_RECORDED]
                .concat()
                .contains(&venue.as_str())
        })
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
}

fn told_of_prices(page: &mut safe_cex_native::ClientLink) -> bool {
    let mut told = false;
    while let Ok(sent) = page.outgoing.try_recv() {
        if let Outgoing::Frame(frame) = sent {
            told |= sections(&frame)
                .any(|(kind, _)| matches!(kind, section::TICKERS | section::TICKER_DELTAS));
        }
    }
    told
}

#[test]
fn an_unchanged_price_counts_on_every_exchange_after_a_reconnect() {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(venue) =
                    VENUES.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    let result = tokio::task::LocalSet::new().block_on(&runtime, check(venue));
                    if let Err(error) = result {
                        failed.lock().unwrap().push(format!("{venue}: {error}"));
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

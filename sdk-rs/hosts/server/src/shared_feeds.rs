//! One public connection per exchange for all its accounts (TEAL-1575): which exchanges share one,
//! and the sources that bring them. Contract: DESIGN.md "Shared public feeds".
//!
//! A source is an engine without an account, on a thread of its own: one that hangs or crashes takes
//! no account with it. Its accounts count their prices as old until the next one has sent everything.
use crate::state::Log;
use crate::threads::EngineThreads;
use safe_cex_engine::Command;
use safe_cex_native::shared_feed::{Board, SILENT, Topics};
use safe_cex_native::{AccountHandle, Outgoing};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::time::Instant;

pub const ENV: &str = "TEALSTREET_SHARED_FEED";
/// The exchanges whose adapter can run without a public connection of its own.
const READY: [&str; 1] = ["bybit"];
/// How long a source runs on once no account reads it: a page that reloads costs hundreds of
/// subscriptions otherwise.
const LINGER: Duration = Duration::from_secs(5 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(60);
/// A source that ran this long starts the waits over.
const STEADY: Duration = Duration::from_secs(5 * 60);
/// The source's only client, which carries what its readers need.
const CLIENT: u64 = 1;
/// Its frames are thrown away; they must only never be thought slow.
const FRAMES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Accounts keep their own connection and count where the shared one differs.
    Shadow,
    On,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::On => "on",
        }
    }
}

/// A running source: its account handle, and the thread it alone runs on.
pub struct Source {
    pub handle: AccountHandle,
    pub thread: EngineThreads,
}

pub type Starting = Pin<Box<dyn Future<Output = Result<Source, String>> + Send>>;
/// Starts a source that brings its data to the board.
pub type Start = Arc<dyn Fn(Arc<Board>) -> Starting + Send + Sync>;

#[derive(Default)]
pub struct SharedFeeds {
    modes: BTreeMap<String, Mode>,
    misconfigured: bool,
    /// By exchange and by the options that shape its public data.
    boards: Mutex<HashMap<(String, String), Weak<Board>>>,
    /// Sources that ended or hung, since the server started.
    lost: Arc<AtomicU64>,
}

impl SharedFeeds {
    /// `TEALSTREET_SHARED_FEED=bybit=shadow`. A value that cannot be read shares nothing, says so in
    /// the log and in `/health`, and never keeps the server from starting.
    pub fn from_env() -> Self {
        let feeds = Self::parse(std::env::var(ENV).ok().as_deref());
        if feeds.misconfigured {
            Log::error_line(&format!(
                "{ENV} is not a list like bybit=shadow: no exchange shares a public connection"
            ));
        }
        feeds
    }

    pub fn parse(value: Option<&str>) -> Self {
        let mut modes = BTreeMap::new();
        let parts = value.unwrap_or_default().split(',').map(str::trim);
        for part in parts.filter(|part| !part.is_empty()) {
            let mode = match part.split_once('=') {
                Some((venue, mode)) if READY.contains(&venue) => match mode {
                    "off" => continue,
                    "shadow" => Some((venue, Mode::Shadow)),
                    "on" => Some((venue, Mode::On)),
                    _ => None,
                },
                _ => None,
            };
            let Some((venue, mode)) = mode else {
                return Self {
                    misconfigured: true,
                    ..Self::default()
                };
            };
            modes.insert(venue.to_owned(), mode);
        }
        Self {
            modes,
            ..Self::default()
        }
    }

    pub fn mode(&self, venue: &str) -> Option<Mode> {
        self.modes.get(venue).copied()
    }

    /// For `/health`, which it never turns red.
    pub fn state(&self) -> serde_json::Value {
        if self.misconfigured {
            return "misconfigured".into();
        }
        let modes = self
            .modes
            .iter()
            .map(|(venue, mode)| (venue.clone(), mode.as_str().into()));
        serde_json::Value::Object(modes.collect())
    }

    /// The board of this exchange's accounts with the same public data, with a keeper for its source
    /// while anybody has the board.
    pub fn board(&self, venue: &str, options: &str, start: Start) -> Arc<Board> {
        let key = (venue.to_owned(), options.to_owned());
        let mut boards = self.boards.lock().unwrap();
        if let Some(board) = boards.get(&key).and_then(Weak::upgrade) {
            return board;
        }
        boards.retain(|_, board| board.strong_count() > 0);
        let board = Arc::new(Board::default());
        boards.insert(key, Arc::downgrade(&board));
        tokio::spawn(keep(
            venue.to_owned(),
            Arc::downgrade(&board),
            start,
            self.lost.clone(),
        ));
        board
    }

    /// For `GET /metrics`: counts only.
    pub fn metrics(&self) -> String {
        let mut by_venue: BTreeMap<String, [u64; 4]> = BTreeMap::new();
        for ((venue, _), board) in &*self.boards.lock().unwrap() {
            let Some(board) = board.upgrade() else {
                continue;
            };
            let count = |count: &AtomicU64| count.load(Ordering::Relaxed);
            let tally = board.tally();
            let counts = by_venue.entry(venue.clone()).or_default();
            counts[0] += board.readers() as u64;
            counts[1] += count(&tally.compared);
            counts[2] += count(&tally.different);
            counts[3] += count(&tally.not_current);
        }
        let mut text = format!(
            "# TYPE exchange_server_shared_feed_sources_lost_total counter\n\
             exchange_server_shared_feed_sources_lost_total {}\n",
            self.lost.load(Ordering::Relaxed)
        );
        let names = [
            ("accounts", "gauge"),
            ("compared_total", "counter"),
            ("different_total", "counter"),
            ("not_current_total", "counter"),
        ];
        for (index, (name, kind)) in names.into_iter().enumerate() {
            text.push_str(&format!(
                "# TYPE exchange_server_shared_feed_{name} {kind}\n"
            ));
            for (venue, counts) in &by_venue {
                let count = counts[index];
                text.push_str(&format!(
                    "exchange_server_shared_feed_{name}{{exchange=\"{venue}\"}} {count}\n"
                ));
            }
        }
        text
    }
}

/// Why a source is no longer wanted or no longer there.
#[derive(Debug, PartialEq)]
enum Over {
    Idle,
    Ended,
    Stuck,
}

/// Keeps one source running while accounts read its board, and ends with the board.
async fn keep(venue: String, board: Weak<Board>, start: Start, lost: Arc<AtomicU64>) {
    let mut retry = FIRST_RETRY;
    loop {
        // Held only while there is somebody to serve, so that the board goes with its last account.
        match board.upgrade().map(|board| board.readers()) {
            None => return,
            Some(0) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Some(_) => {}
        }
        let Some(shared) = board.upgrade() else {
            return;
        };
        let began = Instant::now();
        let over = match start(shared.clone()).await {
            Ok(source) => {
                let over = tend(&shared, &source.handle).await;
                // Its thread ends with it, unless it hangs: then that thread alone is lost.
                source.handle.dispose();
                over
            }
            Err(error) => {
                Log::warn(&format!(
                    "shared feed {venue}: the source did not start: {error}"
                ));
                Over::Ended
            }
        };
        drop(shared);
        if over == Over::Idle {
            continue;
        }
        lost.fetch_add(1, Ordering::Relaxed);
        if began.elapsed() >= STEADY {
            retry = FIRST_RETRY;
        }
        Log::warn(&format!(
            "shared feed {venue}: the source is gone ({over:?}); the next one starts in {}s",
            retry.as_secs()
        ));
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(LAST_RETRY);
    }
}

/// Passes on what the readers need until the source ends, hangs or nobody reads it.
async fn tend(board: &Arc<Board>, source: &AccountHandle) -> Over {
    let Ok(mut link) = source.join_with_capacity(CLIENT, false, FRAMES).await else {
        return Over::Ended;
    };
    let mut asked = board.asked();
    let mut told = Topics::default();
    let mut began = Some(Instant::now());
    let mut unread: Option<Instant> = None;
    let mut look = tokio::time::interval(Duration::from_secs(1));
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        asked.borrow_and_update();
        let wanted = board.wanted();
        if !tell(source, &told, &wanted) {
            return Over::Ended;
        }
        told = wanted;
        loop {
            tokio::select! {
                frame = link.outgoing.recv() => match frame {
                    None => return Over::Ended,
                    Some(Outgoing::Text(text)) if text.contains("subscription limit") => {
                        Log::warn("shared feed: the source took a subscription no more");
                    }
                    Some(_) => {}
                },
                _ = asked.changed() => break,
                _ = look.tick() => {
                    // Until its first sign of life, the time since it was started counts.
                    let last = board.beat().or(began);
                    if board.beat().is_some() {
                        began = None;
                    }
                    if last.is_none_or(|at| at.elapsed() >= SILENT) {
                        return Over::Stuck;
                    }
                    if board.readers() > 0 {
                        unread = None;
                    } else if unread.get_or_insert_with(Instant::now).elapsed() >= LINGER {
                        return Over::Idle;
                    }
                }
            }
        }
    }
}

/// False when the source takes no more commands.
fn tell(source: &AccountHandle, told: &Topics, wanted: &Topics) -> bool {
    let mut commands = Vec::new();
    for symbol in wanted.books.difference(&told.books).cloned() {
        commands.push(Command::SubscribeOrderBook { symbol });
    }
    for symbol in told.books.difference(&wanted.books).cloned() {
        commands.push(Command::UnsubscribeOrderBook { symbol });
    }
    for (symbol, interval) in wanted.candles.difference(&told.candles).cloned() {
        commands.push(Command::SubscribeCandles { symbol, interval });
    }
    for (symbol, interval) in told.candles.difference(&wanted.candles).cloned() {
        commands.push(Command::UnsubscribeCandles { symbol, interval });
    }
    if told.named != wanted.named {
        let symbols = wanted.named.iter().cloned().collect();
        commands.push(Command::SetTickerSymbols { symbols });
    }
    commands
        .into_iter()
        .all(|command| source.command(CLIENT, command))
}

#[cfg(test)]
#[path = "shared_feeds_tests.rs"]
mod tests;

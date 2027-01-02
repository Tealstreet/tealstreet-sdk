use super::*;
use safe_cex_engine::book::Book;
use safe_cex_engine::{Cx, Response, SocketId, TimerId, Venue};
use safe_cex_native::{Host, ServerConfig};

#[test]
fn a_setting_that_cannot_be_read_shares_nothing_and_says_so() {
    let state = |value| SharedFeeds::parse(value).state();
    assert_eq!(state(None), serde_json::json!({}));
    assert_eq!(state(Some("")), serde_json::json!({}));
    assert_eq!(state(Some("bybit=off")), serde_json::json!({}));
    let both = state(Some(" bybit=shadow ,"));
    assert_eq!(both, serde_json::json!({"bybit": "shadow"}));
    assert_eq!(
        SharedFeeds::parse(Some("bybit=on")).mode("bybit"),
        Some(Mode::On)
    );
    for wrong in ["1", "bybit", "bybit=yes", "okx=on", "bybit=on,okx=shadow"] {
        let feeds = SharedFeeds::parse(Some(wrong));
        assert_eq!(feeds.state(), "misconfigured", "{wrong}");
        assert_eq!(feeds.mode("bybit"), None, "{wrong}");
    }
}

/// What a source does to its thread, by the word on the board's first book.
struct Breaks(&'static str);
impl Venue for Breaks {
    type Pending = ();
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        cx.store.set_markets(Vec::new());
        cx.set_timer(200.0);
    }
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {
        match self.0 {
            "crashes" => panic!("the source crashed"),
            // Long enough to be found out, and no longer, so that the test's process can end.
            "hangs" => std::thread::sleep(SILENT + Duration::from_secs(5)),
            _ => {}
        }
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

/// Starts the sources in `kinds` one after the other, then well-behaved ones, and counts them.
fn sources(kinds: &'static [&'static str]) -> (Start, Arc<AtomicU64>) {
    let started = Arc::new(AtomicU64::new(0));
    let count = started.clone();
    let start: Start = Arc::new(move |board| {
        let nth = count.fetch_add(1, Ordering::Relaxed) as usize;
        let kind = kinds.get(nth).copied().unwrap_or("works");
        Box::pin(async move {
            let thread = EngineThreads::start(1).unwrap();
            let (spawned, started) = tokio::sync::oneshot::channel();
            thread.place(move |placement| {
                let engine = safe_cex_engine::test_support::seeded_engine(Breaks(kind));
                let config = ServerConfig {
                    feeds: Some(board),
                    flush_every: Duration::from_millis(10),
                    ..Default::default()
                };
                let host = Host::new(engine, crate::accounts::testing::NoIo);
                let (handle, task) = safe_cex_native::spawn_account(host, config).unwrap();
                tokio::task::spawn_local(async move {
                    let _ = task.await;
                    drop(placement);
                });
                let _ = spawned.send(handle);
            });
            let handle = started.await.map_err(|_| "no start".to_owned())?;
            Ok(Source { handle, thread })
        })
    });
    (start, started)
}

async fn until(what: &str, within: Duration, done: impl Fn() -> bool) {
    let waited = tokio::time::timeout(within, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    assert!(waited.await.is_ok(), "{what}");
}

/// A crash is found at once, and the next source serves the same readers.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_crashes_is_replaced() {
    let feeds = SharedFeeds::parse(Some("bybit=on"));
    let (start, started) = sources(&["crashes"]);
    let board = feeds.board("bybit", "{}", start);
    let mut reader = board.reader();
    until("the second source", Duration::from_secs(20), || {
        started.load(Ordering::Relaxed) == 2 && board.beat().is_some()
    })
    .await;
    assert!(reader.take().is_some_and(|taken| taken.alive));
    assert!(feeds.metrics().contains("sources_lost_total 1\n"));
    assert!(
        feeds
            .metrics()
            .contains("shared_feed_accounts{exchange=\"bybit\"} 1\n")
    );
}

/// A source that hangs blocks its own thread alone: this one goes on, and another takes its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_hangs_is_replaced_and_blocks_nobody() {
    let feeds = SharedFeeds::parse(Some("bybit=on"));
    let (start, started) = sources(&["hangs"]);
    let board = feeds.board("bybit", "{}", start);
    let _reader = board.reader();
    let within = SILENT + Duration::from_secs(30);
    until("the second source", within, || {
        started.load(Ordering::Relaxed) == 2
            && board
                .beat()
                .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
    })
    .await;
}

/// Accounts with the same public data share one board, and it goes with the last of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_board_is_shared_and_goes_with_its_last_account() {
    let feeds = SharedFeeds::parse(Some("bybit=on"));
    let (start, _) = sources(&[]);
    let first = feeds.board("bybit", "{}", start.clone());
    assert!(Arc::ptr_eq(
        &first,
        &feeds.board("bybit", "{}", start.clone())
    ));
    let other = feeds.board("bybit", r#"{"enableSpotMarkets":true}"#, start);
    assert!(!Arc::ptr_eq(&first, &other));
    let gone = Arc::downgrade(&first);
    drop((first, other));
    until("the board's end", Duration::from_secs(10), || {
        gone.strong_count() == 0
    })
    .await;
}

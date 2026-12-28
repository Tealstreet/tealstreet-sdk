//! §10.4 end to end: `AlgoInput::ReplayFills` through a running algo host,
//! against a venue whose fills read is answered as the engine answers a
//! partial one: `history.incomplete`, then `done` with the rows it has.

use super::testing::{HeldLoad, account_sharing, run_algos_notifying};
use super::*;
use safe_cex_engine::history::{Completion, IncompleteReason};
use safe_cex_engine::{Command, Cx, engine::Query};
use std::sync::atomic::AtomicUsize;

const FROM: u64 = 1_700_000_000_000;
const TO: u64 = 1_700_000_600_000;

/// One fills read's answer.
#[derive(Clone, Copy)]
enum Read {
    Rows(&'static [u64], Option<IncompleteReason>),
    Silent,
}

/// Answers each fills read with the next of `reads`.
struct FillHistory {
    load: HeldLoad,
    reads: Vec<Read>,
    asked: Arc<AtomicUsize>,
}

fn row(n: u64) -> Value {
    json!({"id": format!("e{n}"), "timestamp": (FROM + n) as f64 / 1000.0, "symbol": "BTCUSDT",
        "orderId": "o1", "price": 100.5, "qty": 0.25, "side": "buy", "maker": false})
}

impl safe_cex_engine::Venue for FillHistory {
    type Pending = ();
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        self.load.start(cx);
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: safe_cex_engine::SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: safe_cex_engine::SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: safe_cex_engine::SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: safe_cex_engine::Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        let Command::Query {
            command,
            query: Query::Fills { .. },
        } = command
        else {
            if let Some(id) = command.completion_id() {
                cx.done(id, "null".into());
            }
            return;
        };
        let asked = self.asked.fetch_add(1, Ordering::SeqCst);
        if let Read::Rows(ids, gap) = self.reads[asked] {
            let mut completion = Completion::new(command);
            if let Some(reason) = gap {
                completion.incomplete(reason, "history is INCOMPLETE");
            }
            let rows: Vec<Value> = ids.iter().copied().map(row).collect();
            completion.finish(cx, Ok(Value::from(rows).to_string()));
        }
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, ()>, timer: safe_cex_engine::TimerId) {
        self.load.on_timer(cx, timer);
    }
    fn book(&self, _: &str) -> Option<&safe_cex_engine::book::Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &safe_cex_engine::book::Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

/// What one replay did, soon after its first read and long after.
struct Replayed {
    asked: [usize; 2],
    executions: [Vec<u64>; 2],
    warnings: Vec<String>,
}

async fn replay(reads: &[Read]) -> Replayed {
    let reads = reads.to_vec();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let capture = crate::state::log_capture::capture();
            let link = SignerLink::new(7, Arc::new(|_| true));
            let asked = Arc::new(AtomicUsize::new(0));
            let venue = FillHistory {
                load: HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                },
                reads,
                asked: asked.clone(),
            };
            let (account, inbox) = account_sharing(
                venue,
                ("auth0|u1", "main", "bybit"),
                Some(link.clone()),
                String::new(),
                Arc::default(),
                "venue-account".into(),
            );
            let outbox = crate::event_link::Outbox::new("exchange-01");
            let notify = crate::algo_notify::AlgoNotify::new(
                outbox.clone(),
                account.notify_scope(),
                Arc::new(|| true),
                account.held.clone(),
            );
            let account = run_algos_notifying(account, link, inbox, Some(notify));
            tokio::time::sleep(Duration::from_millis(200)).await;
            let input = crate::algos::AlgoInput::ReplayFills {
                from_ms: FROM,
                to_ms: TO,
            };
            assert!(account.algos.as_ref().unwrap().send(input).is_ok());
            let sent = || -> Vec<u64> {
                outbox
                    .queued()
                    .iter()
                    .filter(|event| event.meta.replayed)
                    .map(|event| event.meta.occurred_at.unwrap() - FROM)
                    .collect()
            };
            tokio::time::sleep(Duration::from_secs(1)).await;
            let soon = (asked.load(Ordering::SeqCst), sent());
            tokio::time::sleep(Duration::from_secs(600)).await;
            let late = (asked.load(Ordering::SeqCst), sent());
            let warnings = capture
                .finish()
                .into_iter()
                .filter(|line| line.contains("fill replay"))
                .collect();
            Replayed {
                asked: [soon.0, late.0],
                executions: [soon.1, late.1],
                warnings,
            }
        })
        .await
}

const FAILED: Option<IncompleteReason> = Some(IncompleteReason::LaterPageFailed);

#[tokio::test(start_paused = true)]
async fn a_whole_window_is_read_once_and_warns_of_nothing() {
    let replayed = replay(&[Read::Rows(&[1, 2], None)]).await;
    assert_eq!(replayed.asked, [1, 1]);
    assert_eq!(replayed.executions, [vec![1, 2], vec![1, 2]]);
    assert!(replayed.warnings.is_empty(), "{:?}", replayed.warnings);
}

#[tokio::test(start_paused = true)]
async fn a_partial_window_is_told_and_its_missing_fills_follow_from_one_later_read() {
    let replayed = replay(&[Read::Rows(&[2, 3], FAILED), Read::Rows(&[1, 2, 3], None)]).await;
    assert_eq!(replayed.asked, [1, 2], "read again later, not at once");
    assert_eq!(replayed.executions, [vec![2, 3], vec![2, 3, 1]]);
    assert_eq!(replayed.warnings.len(), 1, "{:?}", replayed.warnings);
    let warning = &replayed.warnings[0];
    assert!(warning.contains("laterPageFailed"), "{warning}");
    assert!(warning.contains("2 fills read"), "{warning}");
}

#[tokio::test(start_paused = true)]
async fn a_window_still_partial_after_its_second_read_is_told_again_and_left() {
    let replayed = replay(&[Read::Rows(&[2], FAILED), Read::Rows(&[2, 3], FAILED)]).await;
    assert_eq!(replayed.asked, [1, 2]);
    assert_eq!(replayed.executions[1], [2, 3]);
    assert_eq!(replayed.warnings.len(), 2, "{:?}", replayed.warnings);
}

#[tokio::test(start_paused = true)]
async fn a_gap_another_read_would_not_cover_is_told_and_not_read_again() {
    let stalled = Some(IncompleteReason::CursorStalled);
    let replayed = replay(&[Read::Rows(&[4], stalled)]).await;
    assert_eq!(replayed.asked, [1, 1]);
    assert_eq!(replayed.executions[1], [4]);
    assert_eq!(replayed.warnings.len(), 1, "{:?}", replayed.warnings);
    assert!(replayed.warnings[0].contains("cursorStalled"));
}

#[tokio::test(start_paused = true)]
async fn a_read_never_answered_ends_with_a_warning() {
    let replayed = replay(&[Read::Silent]).await;
    assert_eq!(replayed.asked, [1, 1]);
    assert!(replayed.executions[1].is_empty());
    assert_eq!(replayed.warnings.len(), 1, "{:?}", replayed.warnings);
    assert!(replayed.warnings[0].contains("read failed"));
}

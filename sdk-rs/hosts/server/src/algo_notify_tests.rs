use super::*;
use crate::host_notify::Scope;
use safe_cex_engine::error::VenueError;
use safe_cex_engine::model::{Order, OrderStatus, OrderType};
use serde_json::json;

/// The orders the fill tests below placed through this account (AGT-196).
const PLACED_HERE: [&str; 8] = [
    "order-secret-1",
    "order-2",
    "o",
    "ioc-removed",
    "ioc-kept",
    "kept-closed",
    "seen-later",
    "vanished",
];

fn tap(delegated: bool, held: bool) -> (Rc<Tap>, Arc<Outbox>) {
    let placements = Placements::default();
    for id in PLACED_HERE {
        placements.lock().unwrap().record("BTCUSDT", id);
    }
    tap_for("auth0|u1", delegated, held, placements)
}

fn tap_for(
    user: &str,
    delegated: bool,
    held: bool,
    placements: Placements,
) -> (Rc<Tap>, Arc<Outbox>) {
    let notifier = Outbox::new("exchange-01");
    let notify = AlgoNotify::new(
        notifier.clone(),
        Scope::new(user, "bybit", "synthetic-main", "venue-account")
            .with_push_account("bybit", "synthetic-main"),
        Arc::new(move || delegated),
        Arc::new(AtomicBool::new(held)),
    );
    (Rc::new(Tap::new(notify, placements)), notifier)
}

fn sent(notifier: &Outbox) -> Vec<Value> {
    notifier
        .queued()
        .iter()
        .map(|notification| serde_json::to_value(notification).unwrap())
        .collect()
}

fn fill(order_id: &str, amount: f64) -> Fill {
    Fill {
        id: Some(format!("exec-{order_id}")),
        order_id: order_id.into(),
        symbol: "BTCUSDT".into(),
        side: OrderSide::Buy,
        price: 65_432.1,
        amount,
    }
}

fn order(id: &str, amount: f64, filled: f64) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 65_432.1,
        amount,
        filled,
        remaining: amount - filled,
        reduce_only: false,
        close: None,
        client_order_id: Some("client-secret".into()),
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn settled(id: &str, amount: f64, filled: f64, status: OrderStatus) -> Order {
    Order {
        status,
        remaining: 0.0,
        ..order(id, amount, filled)
    }
}

fn store(orders: Vec<Order>) -> AlgoStore {
    AlgoStore {
        venue: "bybit".into(),
        orders,
        ..AlgoStore::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_fill_without_a_price_is_counted_and_gives_no_average() {
    let average = |prices: [f64; 2]| {
        let (tap, notifier) = tap(true, false);
        for price in prices {
            let part = Fill {
                price,
                ..fill("part", 0.5)
            };
            tap.record_fills(&[part], &store(Vec::new()));
        }
        let average = {
            let pending = tap.fills.borrow();
            let merged = pending.values().next().unwrap();
            assert_eq!(merged.filled, 1.0);
            merged.average_price()
        };
        tap.flush_fills(&store(Vec::new()), true);
        assert_eq!(sent(&notifier).len(), 1);
        average
    };
    assert_eq!(average([100.0, 110.0]), Some(105.0));
    // Not 50: the missing price is unknown, not zero.
    assert_eq!(average([100.0, 0.0]), None);
    assert_eq!(average([0.0, 0.0]), None);
}

#[tokio::test(start_paused = true)]
async fn fills_aggregate_per_order_after_a_quiet_window_and_report_final_state() {
    let (tap, notifier) = tap(true, false);
    // Recorded after the frame applied; the venue kept the closed row.
    tap.record_fills(
        &[fill("order-secret-1", 0.4)],
        &store(vec![order("order-secret-1", 1.0, 0.4)]),
    );
    tokio::time::advance(Duration::from_millis(1500)).await;
    tap.record_fills(
        &[fill("order-secret-1", 0.6)],
        &store(vec![settled(
            "order-secret-1",
            1.0,
            1.0,
            OrderStatus::Closed,
        )]),
    );
    tap.record_fills(
        &[fill("order-2", 0.1)],
        &store(vec![order("order-2", 1.0, 0.1)]),
    );
    tokio::time::advance(Duration::from_millis(1999)).await;
    tap.flush_fills(&store(vec![order("order-2", 1.0, 0.1)]), false);
    assert!(
        sent(&notifier).is_empty(),
        "each new fill restarts the order's window"
    );
    assert_eq!(
        tap.next_fill_due(),
        Some(Instant::now() + Duration::from_millis(1))
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    tap.flush_fills(&store(vec![order("order-2", 1.0, 0.1)]), false);
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 2);
    let filled = queued.iter().find(|n| n["t0"]["verb"] == "filled").unwrap();
    assert_eq!(
        (
            &filled["t0"]["symbol"],
            &filled["t0"]["side"],
            &filled["t0"]["verb"]
        ),
        (&json!("BTCUSDT"), &json!("buy"), &json!("filled"))
    );
    assert_eq!(filled["kind"], "fill");
    assert!(filled["collapseKey"].as_str().unwrap().starts_with("fill:"));
    let partial = queued
        .iter()
        .find(|n| n["t0"]["verb"] == "partiallyFilled")
        .unwrap();
    assert_ne!(
        partial["collapseKey"], filled["collapseKey"],
        "collapse is per order"
    );
    let text = serde_json::to_string(&queued).unwrap();
    for secret in [
        "order-secret-1",
        "order-2",
        "exec-",
        "client-secret",
        "65432",
        "0.6",
    ] {
        assert!(!text.contains(secret), "{secret} leaked into {text}");
    }
    assert_eq!(tap.next_fill_due(), None);
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_partial_order_is_partially_filled_and_ids_are_stable_per_state() {
    let (tap, notifier) = tap(true, true);
    tap.record_fills(&[fill("o", 0.3)], &store(vec![order("o", 1.0, 0.3)]));
    // The order left the store unfilled (cancelled) before the window closed.
    tap.flush_fills(&store(Vec::new()), true);
    let queued = sent(&notifier);
    assert_eq!(queued[0]["t0"]["verb"], "partiallyFilled");
    assert_eq!(queued[0]["clientPresent"], true);
    let (again, again_notifier) = self::tap(true, true);
    again.record_fills(&[fill("o", 0.3)], &store(vec![order("o", 1.0, 0.3)]));
    again.flush_fills(&store(Vec::new()), true);
    assert_eq!(sent(&again_notifier)[0]["id"], queued[0]["id"]);
}

#[tokio::test(start_paused = true)]
async fn non_delegated_accounts_emit_nothing() {
    let (tap, notifier) = tap(false, false);
    tap.record_fills(&[fill("o", 1.0)], &store(Vec::new()));
    tap.flush_fills(&store(Vec::new()), true);
    tap.observe(
        "chaser:complete",
        &json!({"id":"c","symbol":"BTCUSDT","side":"buy","stopReason":"Failed to place orders after 3 tries"}).to_string(),
    );
    tap.rejected(
        AlgoType::Chase,
        "BTCUSDT",
        OrderSide::Buy,
        (0.5, Some(70_000.0)),
    );
    assert!(sent(&notifier).is_empty());
}

fn slice(id: &str, symbol: &str, side: OrderSide) -> safe_cex_chaser::ActiveChaser {
    safe_cex_chaser::ActiveChaser {
        id: id.into(),
        symbol: symbol.into(),
        size: 1.0,
        side,
        max_attempts: 10.0,
        reduce_only: false,
        attempts: 1,
        is_stopped: false,
        stop_reason: String::new(),
        current_order_ids: Vec::new(),
        origin: None,
        twap_id: Some("t1".into()),
    }
}

fn chase_end(id: &str, reason: &str) -> String {
    json!({"id": id, "clientId": "client-secret", "symbol": "ETHUSDT", "side": "sell",
        "reduceOnly": false, "size": 2.5, "filled": 1.25, "stopReason": reason})
    .to_string()
}

#[test]
fn chase_ends_classify_client_stops_finishes_and_errors() {
    let (tap, notifier) = tap(true, false);
    for reason in CLIENT_CHASE_STOPS {
        tap.observe("chaser:complete", &chase_end("c0", reason));
    }
    assert!(
        sent(&notifier).is_empty(),
        "explicit client stops never notify"
    );
    tap.observe("chaser:complete", &chase_end("c1", "Completed"));
    tap.observe(
        "chaser:complete",
        &chase_end("c2", "Failed to place orders after 3 tries"),
    );
    tap.set_chases(Box::new(|| {
        vec![slice("slice", "ETHUSDT", OrderSide::Sell)]
    }));
    tap.observe(
        "chaser:complete",
        &chase_end("slice", "Failed to cancel orders"),
    );
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 2, "a TWAP slice reports through its TWAP");
    assert_eq!(queued[0]["kind"], "algo.stopped");
    assert_eq!(
        queued[0]["t0"],
        json!({"algo":"chase","cause":"finished","symbol":"ETHUSDT","side":"sell"})
    );
    assert_eq!(
        queued[1]["t0"],
        json!({"algo":"chase","cause":"error","symbol":"ETHUSDT","side":"sell"})
    );
    let text = serde_json::to_string(&queued).unwrap();
    assert!(!text.contains("client-secret") && !text.contains("2.5") && !text.contains("Failed"));
    tap.end();
    tap.observe(
        "chaser:complete",
        &chase_end("c3", "Failed to cancel orders"),
    );
    assert_eq!(
        sent(&notifier).len(),
        2,
        "disposal stops are not ordinary ends"
    );
}

fn chase(id: &str, is_stopped: bool) -> safe_cex_chaser::ActiveChaser {
    safe_cex_chaser::ActiveChaser {
        is_stopped,
        twap_id: None,
        ..slice(id, "ETHUSDT", OrderSide::Sell)
    }
}

fn twap_row(id: &str, symbol: &str, status: &str) -> Value {
    json!({"id": id, "accountName": "synthetic-main", "activeMarket": {"symbol": symbol},
        "symbol": symbol, "side": "buy", "size": 3.0, "status": status, "ordersExecuted": 1})
}

#[test]
fn a_box_stop_reports_each_running_chase_and_twap_as_a_server_restart() {
    let (tap, notifier) = tap(true, false);
    tap.observe("twap:stateUpdate", &twap_state(&[("t-client", "XRPUSDT")]));
    tap.client_stop("t-client");
    tap.end();
    let chases = [
        chase("c-running", false),
        chase("c-cancelling", true),
        slice("slice", "BTCUSDT", OrderSide::Buy),
    ];
    let twaps = [
        twap_row("t1", "BTCUSDT", "running"),
        twap_row("t-paused", "SOLUSDT", "paused"),
        twap_row("t-client", "XRPUSDT", "running"),
    ];
    tap.server_stopped(&chases, &twaps);
    let queued = sent(&notifier);
    assert_eq!(
        queued.len(),
        2,
        "stopping chases, slices, paused TWAPs and client stops are not reported: {queued:?}"
    );
    for notification in &queued {
        assert_eq!(notification["kind"], "algo.stopped");
    }
    assert_eq!(
        queued[0]["t0"],
        json!({"algo":"chase","cause":"serverRestart","symbol":"ETHUSDT","side":"sell"})
    );
    assert_eq!(
        queued[1]["t0"],
        json!({"algo":"twap","cause":"serverRestart","symbol":"BTCUSDT","side":"buy"})
    );

    // A chase is never restored, so its box stop and ordinary end share one id and
    // the gateway keeps one. A TWAP is restored under its id: its later real end
    // must not be dropped as a duplicate of the stop, so only the collapse key matches.
    let (ordinary, ordinary_notifier) = self::tap(true, false);
    ordinary.observe(
        "chaser:complete",
        &chase_end("c-running", "Failed to place orders after 3 tries"),
    );
    ordinary.observe("twap:stateUpdate", &twap_state(&[("t1", "BTCUSDT")]));
    ordinary.observe("twap:stateUpdate", &twap_state(&[]));
    let ends = sent(&ordinary_notifier);
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0]["id"], queued[0]["id"], "chase");
    assert_ne!(ends[1]["id"], queued[1]["id"], "TWAP");
    for (end, stop) in ends.iter().zip(&queued) {
        assert_eq!(end["collapseKey"], stop["collapseKey"]);
    }

    let (cosigned, cosigned_notifier) = self::tap(false, false);
    cosigned.server_stopped(&chases, &twaps);
    assert!(sent(&cosigned_notifier).is_empty());
}

fn grid(id: &str, side: GridSide, paused: bool) -> GridJob {
    GridJob {
        id: id.into(),
        symbol: "BTC".into(),
        side,
        paused,
        settling: false,
    }
}

fn grid_state(id: &str, status: &str, reason: &str) -> String {
    json!({"grids": [{"id": id, "symbol": "BTC", "side": "short", "status": status, "reason": reason}]})
        .to_string()
}

#[test]
fn a_grid_reports_every_pause_and_end_the_user_did_not_ask_for() {
    let (tap, notifier) = tap(true, false);
    // Restored paused, resumed and paused by the user: all of it known to them.
    tap.observe("grid:stateUpdate", &grid_state("g", "paused", "ownerMoved"));
    tap.observe("grid:stateUpdate", &grid_state("g", "running", ""));
    tap.observe("grid:stateUpdate", &grid_state("g", "paused", "user"));
    tap.observe("grid:stateUpdate", &grid_state("g", "running", ""));
    assert!(sent(&notifier).is_empty());
    tap.observe(
        "grid:stateUpdate",
        &grid_state("g", "paused", "positionMismatch"),
    );
    tap.observe(
        "grid:stateUpdate",
        &grid_state("g", "paused", "positionMismatch"),
    );
    assert_eq!(sent(&notifier).len(), 1, "one per pause");
    let end = |reason: &str| {
        json!({"id": "g", "symbol": "BTC", "side": "short", "reason": reason}).to_string()
    };
    tap.observe("grid:complete", &end("user"));
    tap.observe("grid:complete", &end("duration"));
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 2);
    let shown = |n: usize| (&queued[n]["t0"]["algo"], &queued[n]["t0"]["side"]);
    assert_eq!(shown(0), (&json!("grid"), &json!("sell")));
    assert_ne!(queued[0]["t0"]["cause"], queued[1]["t0"]["cause"]);
}

#[test]
fn an_account_stop_reports_only_the_grids_still_trading() {
    let grids = [
        grid("g", GridSide::Long, false),
        grid("p", GridSide::Short, true),
    ];
    let (tap, notifier) = tap(true, false);
    tap.end();
    tap.grids_stopped(&grids, Some(StopReason::NoClient48h));
    tap.grids_stopped(&grids, None);
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 2, "{queued:?}");
    assert_eq!(queued[0]["t0"]["side"], "buy");
    let jobs = grid_jobs(&grids);
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        (jobs[0].job_id.as_str(), jobs[0].side),
        ("g", Some(Side::Buy))
    );

    let (cosigned, notifier) = self::tap(false, false);
    cosigned.grids_stopped(&grids, Some(StopReason::ServerRestart));
    assert!(sent(&notifier).is_empty());
}

/// A tap whose account names its resident's epochs in `outbox`.
fn tap_with_epochs(delegated: bool) -> (Rc<Tap>, Arc<Outbox>) {
    let (tap, outbox) = tap(delegated, false);
    let who: Arc<dyn std::any::Any + Send + Sync> = Arc::new(());
    let scope = Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account");
    let account = tealstreet_events::v1::AccountRef {
        digest: scope.account_digest.clone(),
        venue: scope.venue.clone(),
    };
    let epochs: Epochs = {
        let outbox = outbox.clone();
        Arc::new(move |start: Option<Vec<EpochJob>>| match start {
            Some(jobs) => outbox.resident("auth0|u1", account.clone(), &who, 2, Some(4), || jobs),
            None => outbox.lookup("auth0|u1", &account.digest, &who, 2),
        })
    };
    let mut tap = Rc::try_unwrap(tap).ok().unwrap();
    tap.notify = tap.notify.clone().with_epochs(epochs);
    (Rc::new(tap), outbox)
}

#[test]
fn a_resident_lists_its_running_jobs_once_per_change_and_never_after_its_end() {
    let (tap, outbox) = tap_with_epochs(true);
    let chases = [
        chase("c1", false),
        slice("slice", "BTCUSDT", OrderSide::Buy),
    ];
    let twaps = [
        twap_row("t1", "BTCUSDT", "running"),
        twap_row("t2", "SOLUSDT", "paused"),
    ];
    let jobs = epoch_jobs(&chases, &twaps);
    assert_eq!(
        jobs.iter()
            .map(|job| job.job_id.as_str())
            .collect::<Vec<_>>(),
        ["c1", "t1"],
        "a TWAP once, never its slices; a paused TWAP is not running"
    );
    tap.list(jobs.clone());
    tap.list(jobs.clone());
    tap.list(Vec::new());
    tap.end();
    tap.list(jobs.clone());
    tap.epoch_end(EpochEnd::Fence, jobs);
    let frames = outbox.pending_epochs();
    let shape: Vec<_> = frames
        .iter()
        .map(|frame| (frame.revision, frame.job_count, frame.end))
        .collect();
    assert_eq!(
        shape,
        [(1, 2, None), (2, 0, None), (3, 2, Some(EpochEnd::Fence))],
        "the start lists its jobs; a slice or a repeat is no change; nothing lists after the Tap ends"
    );
    assert_eq!(frames[2].clean, Some(false), "a fence that found jobs");
    assert_eq!(frames[0].owner_epoch, Some(4));

    let (cosigned, cosigned_outbox) = tap_with_epochs(false);
    cosigned.list(Vec::new());
    assert!(
        cosigned_outbox.pending_epochs().is_empty(),
        "§22: no COSIGNED epochs"
    );
}

/// §7: a failed algo feed ends the algos and leaves the account running: one
/// `algo.stopped {error}` per listed job, a TWAP's under an id minted for this
/// stop, then the emptied list, all after the Tap ended.
#[test]
fn a_failed_feed_stops_each_listed_job_then_empties_the_list() {
    let (tap, outbox) = tap_with_epochs(true);
    let chases = [chase("c1", false), chase("c-stopping", true)];
    let twaps = [twap_row("t1", "BTCUSDT", "running")];
    tap.list(epoch_jobs(&chases, &twaps));
    tap.end();
    tap.feed_failed(&chases, &twaps);
    let queued = sent(&outbox);
    assert_eq!(queued.len(), 2, "{queued:?}");
    assert!(
        queued
            .iter()
            .all(|n| n["kind"] == "algo.stopped" && n["t0"]["cause"] == "error")
    );
    assert_eq!(queued[0]["correlation"], json!({"jobId": "c1"}));
    assert_eq!(
        queued
            .iter()
            .map(|n| n["stream"]["seq"].clone())
            .collect::<Vec<_>>(),
        [json!(1), json!(2)]
    );
    let (ordinary, ordinary_outbox) = self::tap(true, false);
    ordinary.observe("twap:stateUpdate", &twap_state(&[("t1", "BTCUSDT")]));
    ordinary.observe("twap:stateUpdate", &twap_state(&[]));
    assert_ne!(
        sent(&ordinary_outbox)[0]["id"],
        queued[1]["id"],
        "the TWAP's later real end never collides with this stop"
    );
    let frames = outbox.pending_epochs();
    assert_eq!(frames.last().unwrap().job_count, 0, "then the emptied list");
    assert_eq!(frames.last().unwrap().end, None, "the account runs on");
}

fn twap_state(rows: &[(&str, &str)]) -> String {
    let mut state = serde_json::Map::new();
    for (id, symbol) in rows {
        state.insert(
            (*id).into(),
            json!({"options": {"accountName":"synthetic-main","activeMarket":{"symbol":symbol},
                "size": 3.0, "side":"buy"}, "state": {"status":"running","ordersExecuted":1}}),
        );
    }
    Value::Object(state).to_string()
}

#[test]
fn twap_ends_are_seen_when_they_leave_the_state_map() {
    let (tap, notifier) = tap(true, false);
    tap.observe(
        "twap:stateUpdate",
        &twap_state(&[("t1", "BTCUSDT"), ("t2", "SOLUSDT"), ("t3", "ETHUSDT")]),
    );
    tap.observe(
        "error",
        &json!("TWAP SOLUSDT slice failed: insufficient balance").to_string(),
    );
    tap.client_stop("t3");
    tap.observe("twap:stateUpdate", &twap_state(&[]));
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 2, "a client twap:stop never notifies");
    let by_symbol = |symbol: &str| {
        queued
            .iter()
            .find(|n| n["t0"]["symbol"] == symbol)
            .unwrap()
            .clone()
    };
    assert_eq!(
        by_symbol("BTCUSDT")["t0"],
        json!({"algo":"twap","cause":"finished","symbol":"BTCUSDT","side":"buy"})
    );
    assert_eq!(by_symbol("SOLUSDT")["t0"]["cause"], "error");
    assert!(
        !serde_json::to_string(&queued)
            .unwrap()
            .contains("insufficient")
    );
    tap.observe("twap:stateUpdate", &twap_state(&[("t4", "XRPUSDT")]));
    tap.observe(
        "error",
        &json!("TWAPs stopped: authenticated connection binding changed").to_string(),
    );
    tap.observe("twap:stateUpdate", "{}");
    let rebind = sent(&notifier);
    assert_eq!(rebind.len(), 3);
    assert_eq!(
        rebind[2]["t0"]["cause"], "error",
        "an owner rebind is not a finish"
    );
}

struct Venue {
    store: RefCell<AlgoStore>,
    outcome: Cell<Option<Outcome>>,
    /// Commands that arrived carrying a host authority, or as an algo's own placement.
    authorized: Cell<usize>,
}

impl AccountPort for Venue {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.store.borrow()
    }
    fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<Change> {
        tokio::sync::mpsc::unbounded_channel().1
    }
    fn next_command_id(&self) -> CommandId {
        1
    }
    fn command(&self, _: Command) -> CommandFuture {
        let outcome = self.outcome.get();
        Box::pin(async move {
            let mut error = VenueError::new("venue refusal text: balance 123.45");
            error.outcome = outcome;
            Err(error)
        })
    }
    /// As a venue that answers first and refuses afterwards (TEAL-1287).
    fn place(&self, command: Command) -> CommandFuture {
        self.authorized.set(self.authorized.get() + 1);
        self.command(command)
    }
    fn command_with_authority(
        &self,
        command: Command,
        _: safe_cex_engine::CommandAuthority,
    ) -> CommandFuture {
        self.authorized.set(self.authorized.get() + 1);
        self.command(command)
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities::BASE
    }
    fn emit(&self, _: &str, _: String) {}
}

fn place() -> Command {
    Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_value(json!({"symbol":"BTCUSDT","type":"limit","side":"sell","amount":0.5,"price":70000.0}))
                .unwrap(),
        ],
    }
}

#[tokio::test(start_paused = true)]
async fn algo_child_rejections_notify_once_per_window_and_other_failures_never() {
    let (mut tap, notifier) = tap(true, false);
    // This epoch makes the first hashed notification id contain "70000".
    // Advance wall time with Tokio's paused clock, including the repeat window.
    const EPOCH_MS: u64 = 1_800_000_013_915;
    Rc::get_mut(&mut tap).unwrap().notify.wall_clock = Some((EPOCH_MS, Instant::now()));
    let venue = Rc::new(Venue {
        store: RefCell::new(store(Vec::new())),
        outcome: Cell::new(Some(Outcome::Rejected)),
        authorized: Cell::new(0),
    });
    let port = RejectTap {
        port: venue.clone(),
        tap: tap.clone(),
        algo: AlgoType::Chase,
    };
    let _ = port.command(place()).await;
    let _ = port.command(place()).await;
    venue.outcome.set(Some(Outcome::Unknown));
    tokio::time::advance(REJECT_REPEAT).await;
    let _ = port.command(place()).await;
    venue.outcome.set(Some(Outcome::NotSent));
    let _ = port.command(place()).await;
    let cancel = Command::CancelOrders {
        command: 2,
        ids: vec!["o".into()],
    };
    venue.outcome.set(Some(Outcome::Rejected));
    let _ = port.command(cancel).await;
    let queued = sent(&notifier);
    assert_eq!(
        queued.len(),
        1,
        "one per window; unknown, notSent and cancels never"
    );
    let _ = port.command(place()).await;
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 2, "a new window notifies again");
    let expected_ids = [
        "e988d22b477e63de4e70000936de5ca66a441f43227bc55d98c61f1fabeb5e08",
        "7ff4474469a1d22d73a2d73fe1e2597d2482de216d166115478a50b986f76d5b",
    ];
    for (index, notification) in queued.iter().enumerate() {
        // Exact field allowlists reject prices, sizes and venue text in either
        // the envelope or fields, without treating opaque hashes as payloads.
        assert_eq!(
            notification,
            &json!({
                "owner": "auth0|u1",
                "v": 1,
                "id": expected_ids[index],
                "class": "transition",
                "account": {
                    "digest": "09c821ff6d2bb2f5089165c10c7a2587c96e362da3100ba10e2283a73516ceac",
                    "venue": "bybit"
                },
                "observedAt": EPOCH_MS + index as u64 * REJECT_REPEAT.as_millis() as u64,
                "source": "algo",
                "clientPresent": false,
                "collapseKey": "orderRejected:09c821ff6d2bb2f5",
                "kind": "order.rejected",
                "t0": {
                    "symbol": "BTCUSDT",
                    "side": "sell",
                    "reason": "venueRejected",
                    "algo": "chase"
                }
            }),
            "rejection notification must contain only the public contract"
        );
    }
}

/// TEAL-872 (Claude r1 1): a placement sent under a host authority (the DELEGATED resident's)
/// reaches the venue with it and still reports its rejection, as one sent without does.
#[tokio::test(start_paused = true)]
async fn a_placement_under_an_authority_still_reports_its_rejection() {
    let (tap, notifier) = tap(true, false);
    let venue = Rc::new(Venue {
        store: RefCell::new(store(Vec::new())),
        outcome: Cell::new(Some(Outcome::Rejected)),
        authorized: Cell::new(0),
    });
    let port = RejectTap {
        port: venue.clone(),
        tap: tap.clone(),
        algo: AlgoType::Chase,
    };
    let authority: safe_cex_engine::CommandAuthority =
        std::sync::Arc::new(|| Some(Box::new(()) as safe_cex_engine::AuthorityGuard));
    let result = port.command_with_authority(place(), authority).await;
    assert_eq!(result.unwrap_err().outcome, Some(Outcome::Rejected));
    assert_eq!(venue.authorized.get(), 1, "forwarded with its authority");
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 1, "its rejection is reported");
    assert_eq!(queued[0]["kind"], "order.rejected");
}

#[test]
fn retried_cancel_suffixes_keep_client_stops_silent() {
    let (tap, notifier) = tap(true, false);
    for reason in [
        "User cancelled; retrying the cancel of order o1. Cancel it on the venue to stop now.",
        "User cancelled; order o1 is cancelled, nothing filled",
        "Stopped by nuke; order o1 filled 0.5",
        "Client disconnected while chase was active; order o1 is cancelled after filling 0.2",
        "User cancelled, kept order in book; retrying",
    ] {
        tap.observe("chaser:complete", &chase_end("c", reason));
    }
    assert!(
        sent(&notifier).is_empty(),
        "a retried client cancel is still a client stop"
    );
    tap.observe(
        "chaser:complete",
        &chase_end("done", "Completed; order o2 filled 1"),
    );
    tap.observe(
        "chaser:complete",
        &chase_end("bad", "Failed to cancel orders; order o3 filled 1"),
    );
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0]["t0"]["cause"], "finished");
    assert_eq!(queued[1]["t0"]["cause"], "error");
}

#[test]
fn a_refused_or_unknown_client_stop_never_hides_a_later_twap_end() {
    let (tap, notifier) = tap(true, false);
    tap.client_stop("t1");
    tap.observe(
        "twap:stateUpdate",
        &twap_state(&[("t1", "BTCUSDT"), ("t2", "ETHUSDT")]),
    );
    tap.client_stop("t2");
    tap.client_stop_refused("t2");
    tap.observe("twap:stateUpdate", &twap_state(&[]));
    let queued = sent(&notifier);
    assert_eq!(
        queued.len(),
        2,
        "neither an unseen nor a refused stop suppresses the end"
    );
}

#[tokio::test(start_paused = true)]
async fn twap_slice_chase_rejections_report_the_twap() {
    let (tap, notifier) = tap(true, false);
    tap.set_chases(Box::new(|| vec![slice("s1", "BTCUSDT", OrderSide::Sell)]));
    let venue = Rc::new(Venue {
        store: RefCell::new(store(Vec::new())),
        outcome: Cell::new(Some(Outcome::Rejected)),
        authorized: Cell::new(0),
    });
    let port = RejectTap {
        port: venue,
        tap: tap.clone(),
        algo: AlgoType::Chase,
    };
    let _ = port.command(place()).await;
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["t0"]["algo"], "twap");
}

#[tokio::test(start_paused = true)]
async fn an_ioc_partial_cancelled_in_the_fill_batch_is_never_reported_filled() {
    let (tap, notifier) = tap(true, false);
    // Remainder cancelled in the same batch: removed, or kept as a canceled row.
    tap.record_fills(&[fill("ioc-removed", 0.4)], &store(Vec::new()));
    tap.record_fills(
        &[fill("ioc-kept", 0.4)],
        &store(vec![settled("ioc-kept", 1.0, 0.4, OrderStatus::Canceled)]),
    );
    tap.flush_fills(&store(Vec::new()), true);
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 2);
    assert!(
        queued.iter().all(|n| n["t0"]["verb"] == "partiallyFilled"),
        "{queued:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn filled_needs_the_order_record_to_show_its_size_met() {
    let (tap, notifier) = tap(true, false);
    tap.record_fills(
        &[fill("kept-closed", 1.0)],
        &store(vec![settled("kept-closed", 1.0, 1.0, OrderStatus::Closed)]),
    );
    // Proof read at flush time from the current store also counts.
    tap.record_fills(&[fill("seen-later", 1.0)], &store(Vec::new()));
    // A full fill whose row vanished in its own batch is unproven: partial wording.
    tap.record_fills(&[fill("vanished", 1.0)], &store(Vec::new()));
    tap.flush_fills(
        &store(vec![settled("seen-later", 2.0, 2.0, OrderStatus::Closed)]),
        true,
    );
    let verbs: HashMap<String, String> = sent(&notifier)
        .iter()
        .map(|n| {
            (
                n["id"].as_str().unwrap().to_owned(),
                n["t0"]["verb"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let id = |order: &str, key: &str| {
        crate::host_notify::notification_id(
            "auth0|u1",
            &Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account").account_digest,
            tealstreet_events::v1::AccountKind::Fill,
            &format!("BTCUSDT\0{order}\0{key}"),
        )
    };
    assert_eq!(verbs[&id("kept-closed", "filled")], "filled");
    assert_eq!(verbs[&id("seen-later", "filled")], "filled");
    assert_eq!(
        verbs[&id("vanished", "partiallyFilled\x001")],
        "partiallyFilled"
    );
}

/// AGT-196: two Tealstreet users connected to ONE venue account each run their
/// own resident, and both private streams carry every fill on that account.
/// Both still report it (the box never withholds); each carries the same
/// user-independent key, and only the placer claims it, so the gateway can
/// withhold the other user's push.
#[tokio::test(start_paused = true)]
async fn a_shared_venue_accounts_fill_carries_one_key_and_only_the_placer_claims_it() {
    let placer_orders = Placements::default();
    placer_orders
        .lock()
        .unwrap()
        .record("BTCUSDT", "shared-order");
    let (placer, placer_sent) = tap_for("auth0|placer", true, false, placer_orders);
    let (other, other_sent) = tap_for("auth0|other", true, false, Placements::default());
    let venue_account = store(vec![order("shared-order", 1.0, 1.0)]);
    for tap in [&placer, &other] {
        tap.record_fills(&[fill("shared-order", 1.0)], &venue_account);
        tokio::time::advance(FILL_DEBOUNCE).await;
        tap.flush_fills(&venue_account, false);
    }
    let (placer_sent, other_sent) = (sent(&placer_sent), sent(&other_sent));
    assert_eq!(
        (placer_sent.len(), other_sent.len()),
        (1, 1),
        "neither is withheld here"
    );
    assert_eq!(placer_sent[0]["t0"]["placedHere"], true);
    assert_eq!(other_sent[0]["t0"]["placedHere"], false);
    let key = placer_sent[0]["t0"]["fillKey"].as_str().unwrap();
    assert_eq!(key.len(), 64);
    assert_eq!(
        other_sent[0]["t0"]["fillKey"], key,
        "one key per venue order, whoever saw it"
    );
    assert!(!key.contains("shared-order"));
    assert_ne!(
        placer_sent[0]["collapseKey"], other_sent[0]["collapseKey"],
        "collapse stays per account"
    );
}

/// A fill nobody placed through Tealstreet (venue UI, bot, liquidation, ADL) is
/// still reported, unclaimed, so it reaches the user exactly as before.
#[tokio::test(start_paused = true)]
async fn an_unplaced_fill_such_as_a_liquidation_is_still_reported_unclaimed() {
    let (tap, notifier) = tap_for("auth0|u1", true, false, Placements::default());
    tap.record_fills(&[fill("liquidation-1", 1.0)], &store(Vec::new()));
    tap.flush_fills(&store(Vec::new()), true);
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["t0"]["placedHere"], false);
    assert_eq!(queued[0]["kind"], "fill");
}

/// An order placed here is claimed by its client order id (the dispatch
/// receipt), its parent, or its own id once the native host linked it to an
/// algo placed here (an OKX triggered stop files under a new `ordId`).
#[tokio::test(start_paused = true)]
async fn placed_here_covers_client_ids_parents_and_linked_triggered_children() {
    let placements = Placements::default();
    for id in ["client-secret", "entry", "algo9"] {
        placements.lock().unwrap().record("BTCUSDT", id);
    }
    placements
        .lock()
        .unwrap()
        .link("BTCUSDT", "900", &["algo9".into()]);
    let (tap, notifier) = tap_for("auth0|u1", true, false, placements);
    let mut by_client = order("venue-assigned", 1.0, 1.0);
    by_client.client_order_id = Some("client-secret".into());
    let mut leg = order("venue-leg", 1.0, 1.0);
    leg.client_order_id = None;
    leg.parent_id = Some("entry".into());
    let mut foreign = order("foreign", 1.0, 1.0);
    foreign.client_order_id = Some("someone-else".into());
    // The triggered child "900" has no row: it filled in its first frame.
    let rows = store(vec![by_client, leg, foreign]);
    let ids = ["venue-assigned", "venue-leg", "900", "foreign"];
    tap.record_fills(&ids.map(|id| fill(id, 1.0)), &rows);
    tap.flush_fills(&rows, true);
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 4, "every fill is reported");
    let claimed: Vec<bool> = ids
        .iter()
        .map(|id| {
            let key = crate::host_notify::fill_key(
                &Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account"),
                "BTCUSDT",
                id,
            );
            queued
                .iter()
                .find(|n| n["t0"]["fillKey"] == key.as_str())
                .unwrap()["t0"]["placedHere"]
                .as_bool()
                .unwrap()
        })
        .collect();
    assert_eq!(claimed, [true, true, true, false]);
}

/// Review B finding 2: Binance USDⓈ-M order ids repeat across symbols. This
/// resident's BTCUSDT order 7 does not claim another login's ETHUSDT order 7,
/// nor lend that order its BTCUSDT row's client id.
#[tokio::test(start_paused = true)]
async fn a_claim_never_crosses_symbols() {
    let placements = Placements::default();
    placements.lock().unwrap().record("BTCUSDT", "7");
    placements
        .lock()
        .unwrap()
        .record("BTCUSDT", "client-secret");
    let (tap, notifier) = tap_for("auth0|u1", true, false, placements);
    let mine = order("7", 1.0, 1.0);
    let mut theirs = order("7", 1.0, 1.0);
    theirs.symbol = "ETHUSDT".into();
    theirs.client_order_id = Some("theirs".into());
    let mut theirs_by_client = order("8", 1.0, 1.0);
    theirs_by_client.symbol = "ETHUSDT".into();
    let rows = store(vec![mine, theirs, theirs_by_client]);
    let on = |symbol: &str, id: &str| Fill {
        symbol: symbol.into(),
        ..fill(id, 1.0)
    };
    let fills = [on("BTCUSDT", "7"), on("ETHUSDT", "7"), on("ETHUSDT", "8")];
    tap.record_fills(&fills, &rows);
    tap.flush_fills(&rows, true);
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 3, "one report per (symbol, order)");
    let scope = Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account");
    let claimed: Vec<bool> = fills
        .iter()
        .map(|fill| {
            let key = crate::host_notify::fill_key(&scope, &fill.symbol, &fill.order_id);
            queued
                .iter()
                .find(|n| n["t0"]["fillKey"] == key.as_str())
                .unwrap()["t0"]["placedHere"]
                .as_bool()
                .unwrap()
        })
        .collect();
    assert_eq!(claimed, [true, false, false]);
}

/// Review B (1acdf351b7): Binance spot and portfolio margin key orders by a
/// client id a later order may reuse. Two orders reusing `desk` on one symbol
/// must not share a key, or a claim on the first withholds the second; the key
/// is the venue's own order id from the fill's frame.
#[tokio::test(start_paused = true)]
async fn orders_reusing_one_client_id_get_different_fill_keys() {
    let placements = Placements::default();
    let (tap, notifier) = tap_for("auth0|u1", true, false, placements.clone());
    let scope = Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account");
    let mut keys = Vec::new();
    for native in ["111", "222"] {
        placements
            .lock()
            .unwrap()
            .note_native_id("BTCUSDT", "desk", native, Some("exec-desk"));
        tap.record_fills(&[fill("desk", 1.0)], &store(Vec::new()));
        tap.flush_fills(&store(Vec::new()), true);
        let sent = sent(&notifier);
        let key = sent.last().unwrap()["t0"]["fillKey"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(key, crate::host_notify::fill_key(&scope, "BTCUSDT", native));
        keys.push(key);
    }
    assert_ne!(keys[0], keys[1]);
    assert_ne!(
        keys[0],
        crate::host_notify::fill_key(&scope, "BTCUSDT", "desk")
    );
}

/// Review B (10e8ae20c6) item 5: a closed caller id claims by its native id,
/// so this login's late fills of its own `desk` claim and another order
/// reusing `desk` (another native id) does not.
#[tokio::test(start_paused = true)]
async fn a_client_keyed_fill_claims_by_its_native_id() {
    let placements = Placements::default();
    placements.lock().unwrap().record("BTCUSDT", "n-1");
    let (tap, notifier) = tap_for("auth0|u1", true, false, placements.clone());
    let mut claimed = Vec::new();
    for native in ["n-1", "n-2"] {
        placements
            .lock()
            .unwrap()
            .note_native_id("BTCUSDT", "desk", native, Some("exec-desk"));
        tap.record_fills(&[fill("desk", 1.0)], &store(Vec::new()));
        tap.flush_fills(&store(Vec::new()), true);
        claimed.push(
            sent(&notifier).last().unwrap()["t0"]["placedHere"]
                .as_bool()
                .unwrap(),
        );
    }
    assert_eq!(claimed, [true, false]);
}

/// One `desk` fill with its own trade id.
fn desk_fill(trade: &str) -> Fill {
    Fill {
        id: Some(trade.into()),
        ..fill("desk", 1.0)
    }
}

/// Review A and B (2750605102): A's `desk` (native n-a) fills and B reuses
/// `desk` (native n-b) inside one 2 s debounce, both before any flush. Each
/// fill's native id is resolved from its own trade id when recorded, so they
/// stay two notifications with two keys, and each login claims only its own:
/// neither is withheld from its placer.
#[tokio::test(start_paused = true)]
async fn two_orders_sharing_a_client_id_in_one_debounce_keep_their_own_keys_and_claims() {
    let scope = Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account");
    let mut claims = Vec::new();
    for (user, own) in [("auth0|a", "n-a"), ("auth0|b", "n-b")] {
        let placements = Placements::default();
        placements.lock().unwrap().record("BTCUSDT", own);
        {
            let mut ledger = placements.lock().unwrap();
            ledger.note_native_id("BTCUSDT", "desk", "n-a", Some("t-a"));
            ledger.note_native_id("BTCUSDT", "desk", "n-b", Some("t-b"));
        }
        let (tap, notifier) = tap_for(user, true, false, placements);
        tap.record_fills(&[desk_fill("t-a"), desk_fill("t-b")], &store(Vec::new()));
        tap.flush_fills(&store(Vec::new()), true);
        let sent = sent(&notifier);
        assert_eq!(sent.len(), 2, "{user}: two orders, two notifications");
        let scope = Scope::new(user, "bybit", "synthetic-main", "venue-account");
        let by_native: Vec<(String, bool)> = ["n-a", "n-b"]
            .iter()
            .map(|native| {
                let key = crate::host_notify::fill_key(&scope, "BTCUSDT", native);
                let n = sent
                    .iter()
                    .find(|n| n["t0"]["fillKey"] == key.as_str())
                    .unwrap_or_else(|| panic!("{user}: {native}'s own key"));
                (
                    (*native).to_owned(),
                    n["t0"]["placedHere"].as_bool().unwrap(),
                )
            })
            .collect();
        claims.push(by_native);
    }
    assert_eq!(
        claims,
        [
            vec![("n-a".to_owned(), true), ("n-b".to_owned(), false)],
            vec![("n-a".to_owned(), false), ("n-b".to_owned(), true)],
        ]
    );
    assert_eq!(
        crate::host_notify::fill_key(&scope, "BTCUSDT", "n-a"),
        crate::host_notify::fill_key(
            &Scope::new("auth0|b", "bybit", "synthetic-main", "venue-account"),
            "BTCUSDT",
            "n-a"
        ),
        "one key per order across logins"
    );
}

/// A client-keyed fill without its own trade id can only be matched to the
/// latest order under its client id. It is claimed when any native id seen
/// under that client id is this login's: a duplicate push, never a withheld
/// one.
#[tokio::test(start_paused = true)]
async fn a_client_keyed_fill_without_a_trade_id_is_claimed_if_any_order_could_be_ours() {
    let placements = Placements::default();
    {
        let mut ledger = placements.lock().unwrap();
        ledger.record("BTCUSDT", "n-a");
        ledger.note_native_id("BTCUSDT", "desk", "n-a", Some("t-a"));
        ledger.note_native_id("BTCUSDT", "desk", "n-b", Some("t-b"));
    }
    let (tap, notifier) = tap_for("auth0|a", true, false, placements);
    let anonymous = Fill {
        id: None,
        ..fill("desk", 1.0)
    };
    tap.record_fills(&[anonymous], &store(Vec::new()));
    tap.flush_fills(&store(Vec::new()), true);
    assert_eq!(sent(&notifier)[0]["t0"]["placedHere"], true);
}

/// CodeRabbit (0562b1e5b2): Binance USDⓈ-M order ids repeat across symbols.
/// BTCUSDT order 7 and ETHUSDT order 7 filling on one account are two
/// notifications with distinct ids and collapse keys, so the gateway never
/// drops one as a duplicate of the other.
#[tokio::test(start_paused = true)]
async fn equal_order_ids_on_two_symbols_are_two_notifications() {
    let (tap, notifier) = tap_for("auth0|u1", true, false, Placements::default());
    let fills = ["BTCUSDT", "ETHUSDT"].map(|symbol| Fill {
        symbol: symbol.into(),
        ..fill("7", 1.0)
    });
    tap.record_fills(&fills, &store(Vec::new()));
    tap.flush_fills(&store(Vec::new()), true);
    let sent = sent(&notifier);
    assert_eq!(sent.len(), 2);
    assert_ne!(sent[0]["id"], sent[1]["id"]);
    assert_ne!(sent[0]["collapseKey"], sent[1]["collapseKey"]);
}

/// One fill's key on a tap for `user` connected to `venue_account`.
async fn fill_key_on(user: &str, venue_account: &str, fill: Fill) -> Value {
    let notifier = Outbox::new("exchange-01");
    let notify = AlgoNotify::new(
        notifier.clone(),
        Scope::new(user, "bybit", "synthetic-main", venue_account),
        Arc::new(|| true),
        Arc::new(AtomicBool::new(false)),
    );
    let tap = Tap::new(notify, Placements::default());
    tap.record_fills(std::slice::from_ref(&fill), &store(Vec::new()));
    tap.flush_fills(&store(Vec::new()), true);
    sent(&notifier)[0]["t0"]["fillKey"].clone()
}

/// AGT-196 review: the key names the VENUE account, so every Tealstreet user
/// connected to it computes the same one, and unrelated accounts never collide
/// on per-symbol order ids (Binance USDⓈ-M) or caller-chosen ids (PM).
#[tokio::test(start_paused = true)]
async fn a_fill_key_is_shared_on_one_venue_account_and_distinct_across_accounts() {
    let on = |user: &'static str, account: &'static str, symbol: &'static str| {
        let mut fill = fill("7", 1.0);
        fill.symbol = symbol.into();
        fill_key_on(user, account, fill)
    };
    let shared = on("auth0|a", "venue-account-1", "BTCUSDT").await;
    assert_eq!(
        on("auth0|b", "venue-account-1", "BTCUSDT").await,
        shared,
        "two users, one venue account"
    );
    assert_ne!(
        on("auth0|c", "venue-account-2", "BTCUSDT").await,
        shared,
        "another venue account, same order id and symbol"
    );
    assert_ne!(
        on("auth0|a", "venue-account-1", "ETHUSDT").await,
        shared,
        "the same id on another symbol is another order"
    );
}

fn tokens_of(notification: &Value) -> Vec<String> {
    notification["push"]["fillTokens"]
        .as_array()
        .expect("fillTokens")
        .iter()
        .map(|token| token.as_str().unwrap().to_owned())
        .collect()
}

fn push_account(exchange: &str, account: &str) -> crate::host_notify::PushAccount {
    crate::host_notify::PushAccount {
        exchange: exchange.into(),
        account: account.into(),
    }
}

fn token(user: &str, fill: &Fill) -> String {
    crate::host_notify::fill_push_token(user, &push_account("bybit", "synthetic-main"), fill)
}

/// TEAL-160: the token is the phone's, byte for byte. The mobile client pins the same vector.
#[test]
fn the_fill_push_token_matches_the_mobile_client() {
    let fill = Fill {
        id: Some("exec-1".into()),
        order_id: "order-1".into(),
        symbol: "BTCUSDT".into(),
        side: OrderSide::Buy,
        price: 97_000.5,
        amount: 0.001,
    };
    let main = push_account("bybit", "main");
    assert_eq!(
        crate::host_notify::fill_push_token("auth0|u1", &main, &fill),
        "e863bfd8802f9797f8f6a2c89ba28ad9"
    );
    // A fill without its own id is framed under its order id, and hashed so.
    let order_only = Fill {
        id: None,
        ..fill.clone()
    };
    let framed = Fill {
        id: Some("order-1".into()),
        ..fill.clone()
    };
    assert_eq!(token("auth0|u1", &order_only), token("auth0|u1", &framed));
    assert_ne!(token("auth0|u2", &fill), token("auth0|u1", &fill));
}

/// Order and execution ids repeat across venues and accounts (Binance spot client ids
/// and USD-M order ids): identical fill fields on two accounts are two tokens (review).
#[test]
fn identical_fills_on_two_accounts_or_venues_are_two_tokens() {
    let fill = fill("7", 1.0);
    let tokens = [
        push_account("binance", "spot"),
        push_account("binance", "futures"),
        push_account("binancespot", "spot"),
    ]
    .map(|account| crate::host_notify::fill_push_token("auth0|u1", &account, &fill));
    assert_ne!(tokens[0], tokens[1]);
    assert_ne!(tokens[0], tokens[2]);
    assert_ne!(tokens[1], tokens[2]);
}

/// A scope that never learned the init's account names sends no tokens, so its pushes show.
#[tokio::test(start_paused = true)]
async fn a_scope_without_the_init_account_sends_no_tokens() {
    let notifier = Outbox::new("exchange-01");
    let notify = AlgoNotify::new(
        notifier.clone(),
        Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account"),
        Arc::new(|| true),
        Arc::new(AtomicBool::new(false)),
    );
    let tap = Tap::new(notify, Placements::default());
    tap.record_fills(&[fill("order-2", 0.1)], &store(Vec::new()));
    tap.flush_fills(&store(Vec::new()), true);
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 1);
    assert!(queued[0].get("fillTokens").is_none(), "{}", queued[0]);
}

/// TEAL-160: a debounced burst lists one token per fill it covers, in order.
#[tokio::test(start_paused = true)]
async fn a_debounced_burst_carries_one_push_token_per_fill() {
    let (tap, notifier) = tap(true, false);
    let fills = [0.1, 0.2, 0.3].map(|amount| fill("order-2", amount));
    for fill in &fills {
        tap.record_fills(std::slice::from_ref(fill), &store(Vec::new()));
    }
    tap.flush_fills(&store(Vec::new()), true);
    let sent = sent(&notifier);
    assert_eq!(sent.len(), 1);
    let expected: Vec<String> = fills.iter().map(|fill| token("auth0|u1", fill)).collect();
    assert_eq!(tokens_of(&sent[0]), expected);
}

/// A fill without its own execution id can share its token with another partial of
/// the same order, so any such fill in a burst withholds every token (Codex review).
#[tokio::test(start_paused = true)]
async fn a_fill_without_an_execution_id_withholds_the_bursts_tokens() {
    for id in [None, Some("order-2".to_string())] {
        let (tap, notifier) = tap(true, false);
        let loose = Fill {
            id,
            ..fill("order-2", 0.5)
        };
        tap.record_fills(&[fill("order-2", 0.1), loose], &store(Vec::new()));
        tap.flush_fills(&store(Vec::new()), true);
        let queued = sent(&notifier);
        assert_eq!(queued.len(), 1);
        assert!(queued[0].get("fillTokens").is_none(), "{}", queued[0]);
    }
}

/// Two partials with distinct execution ids but equal size and price are two tokens.
#[tokio::test(start_paused = true)]
async fn equal_partials_with_execution_ids_list_two_tokens() {
    let (tap, notifier) = tap(true, false);
    let first = Fill {
        id: Some("exec-a".into()),
        ..fill("order-2", 0.5)
    };
    let second = Fill {
        id: Some("exec-b".into()),
        ..first.clone()
    };
    tap.record_fills(&[first.clone(), second.clone()], &store(Vec::new()));
    tap.flush_fills(&store(Vec::new()), true);
    let tokens = tokens_of(&sent(&notifier)[0]);
    assert_eq!(tokens.len(), 2);
    assert_ne!(tokens[0], tokens[1]);
}

/// Past the cap a push lists no tokens, so the phone always shows it.
#[tokio::test(start_paused = true)]
async fn a_burst_past_the_token_cap_carries_none() {
    let (over, notifier) = tap(true, false);
    let fills: Vec<Fill> = (0..=crate::host_notify::MAX_FILL_TOKENS)
        .map(|n| Fill {
            id: Some(format!("exec-{n}")),
            ..fill("order-2", 0.01)
        })
        .collect();
    over.record_fills(&fills, &store(Vec::new()));
    over.flush_fills(&store(Vec::new()), true);
    let queued = sent(&notifier);
    assert_eq!(queued.len(), 1);
    assert!(queued[0].get("fillTokens").is_none(), "{}", queued[0]);

    let (capped, capped_notifier) = tap(true, false);
    capped.record_fills(
        &fills[..crate::host_notify::MAX_FILL_TOKENS],
        &store(Vec::new()),
    );
    capped.flush_fills(&store(Vec::new()), true);
    assert_eq!(
        tokens_of(&sent(&capped_notifier)[0]).len(),
        crate::host_notify::MAX_FILL_TOKENS
    );
}

/// Only fills carry tokens.
#[test]
fn other_kinds_carry_no_push_tokens() {
    let scope = Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account");
    let notification = crate::host_notify::shutdown_warning(
        false,
        1_795_103_600_000,
        crate::host_notify::WARNING_LEADS[0],
    )
    .build(&scope, false, 1);
    assert!(
        serde_json::to_value(&notification)
            .unwrap()
            .get("push")
            .is_none()
    );
}

fn replayed(
    order_id: &str,
    execution_id: &str,
    at: u64,
) -> crate::event_link::replay::ReplayedFill {
    crate::event_link::replay::ReplayedFill {
        symbol: "BTCUSDT".into(),
        order_id: order_id.into(),
        execution_id: execution_id.into(),
        occurred_at: at,
        side: tealstreet_events::v1::OrderSide::Sell,
        qty: 0.5,
        price: 64_000.0,
        fee: Some(0.2),
        realized_pnl: Some(3.0),
    }
}

#[test]
fn replayed_fills_go_once_each_marked_replayed_with_the_live_claim() {
    let (tap, outbox) = tap_with_epochs(true);
    tap.replay_fills(vec![
        replayed("order-2", "e1", 1_700_000_000_000),
        replayed("order-2", "e2", 1_700_000_001_000),
        replayed("foreign", "e3", 1_700_000_002_000),
    ]);
    let events = outbox.queued();
    assert_eq!(events.len(), 3, "one fill per execution");
    let scope = Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account");
    for (event, (order, execution, at, placed)) in events.iter().zip([
        ("order-2", "e1", 1_700_000_000_000, true),
        ("order-2", "e2", 1_700_000_001_000, true),
        ("foreign", "e3", 1_700_000_002_000, false),
    ]) {
        event.validate().unwrap();
        assert!(event.meta.replayed);
        assert_eq!(event.meta.client_present, None, "a replay was never shown");
        assert_eq!(event.meta.occurred_at, Some(at));
        assert!(event.push.is_none(), "a replayed fill is never pushed");
        assert_eq!(
            event.meta.id,
            tealstreet_events::v1::event_id(
                "auth0|u1",
                &scope.account_digest,
                tealstreet_events::v1::AccountKind::Fill,
                &tealstreet_events::v1::replayed_fill_key("BTCUSDT", order, execution),
            )
        );
        let AccountBody::Fill { t0, .. } = &event.body else {
            panic!("a fill");
        };
        assert_eq!(
            t0.fill_key,
            crate::host_notify::fill_key(&scope, "BTCUSDT", order)
        );
        assert_eq!(t0.placed_here, placed);
        assert_eq!(t0.verb, FillVerb::PartiallyFilled);
        assert!(
            event.meta.stream.as_ref().and_then(|s| s.seq).is_some(),
            "on the epoch's stream"
        );
    }
}

#[test]
fn a_non_delegated_account_replays_nothing() {
    let (tap, outbox) = tap(false, false);
    tap.replay_fills(vec![replayed("order-2", "e1", 1_700_000_000_000)]);
    assert!(outbox.queued().is_empty());
}

fn auto_stop_failed() -> AccountBody {
    use tealstreet_events::v1::{PositionSide, RiskAutoStopFailedT0, RiskAutoStopFailedT1};
    AccountBody::RiskAutoStopFailed {
        t0: RiskAutoStopFailedT0 {
            symbol: "BTCUSDT".into(),
            side: PositionSide::Long,
            reason: "venueRejected".into(),
        },
        t1: T1::Present(RiskAutoStopFailedT1 {
            stop_price: Some(59_000.0),
        }),
    }
}

// TEAL-984: a risk event goes once over the event link, as a v1 envelope named by the account's
// digest and venue, with no `clientPresent` (§10.2), its own id, and no collapse key, so one side's
// failure never replaces another's. It waits in the outbox until the hub acks it.
#[tokio::test]
async fn a_risk_event_goes_once_over_the_event_link_and_waits_for_its_ack() {
    let (tap, outbox) = tap(true, true);
    tap.notify.push_risk(Source::AutoStop, auto_stop_failed());
    tap.notify.push_risk(Source::AutoStop, auto_stop_failed());
    let frames = outbox.unsent();
    let [tealstreet_events::v1::BoxFrame::Events { events }] = frames.as_slice() else {
        panic!("one events frame");
    };
    assert_eq!(events.len(), 2);
    assert_ne!(events[0].meta.id, events[1].meta.id);
    assert_eq!(events[0].validate(), Ok(()));
    let wire = serde_json::to_value(&events[0]).unwrap();
    assert_eq!(wire["kind"], "risk.autoStop.failed");
    assert_eq!(wire["class"], "transition");
    assert_eq!(wire["source"], "autoStop");
    assert_eq!(wire["owner"], "auth0|u1");
    assert_eq!(
        wire["account"]["digest"],
        json!(tap.notify.scope.account_digest)
    );
    assert_eq!(wire["account"]["venue"], "bybit");
    assert_eq!(
        wire["t0"],
        json!({"symbol": "BTCUSDT", "side": "long", "reason": "venueRejected"})
    );
    assert!(wire.get("clientPresent").is_none());
    assert!(wire.get("collapseKey").is_none());
    assert!(outbox.unsent().is_empty(), "sent once per link");
    assert!(
        !outbox.flush(Duration::from_millis(1)).await,
        "still owed until acked"
    );
    let ids: Vec<String> = events.iter().map(|event| event.meta.id.clone()).collect();
    outbox.ack(&ids, &[]);
    assert!(outbox.flush(Duration::from_millis(1)).await);
}

#[test]
fn a_risk_event_of_an_account_no_longer_delegated_is_not_queued() {
    let (tap, outbox) = tap(false, false);
    tap.notify.push_risk(Source::AutoStop, auto_stop_failed());
    assert!(outbox.queued().is_empty());
}

// §7 outbox: `risk.autoStop.failed` ranks with the priority kinds when the user's queue is full.
#[test]
fn a_risk_event_outlives_a_full_queue_of_fills() {
    /// `event_link::outbox::MAX_USER_OUTBOX`.
    const MAX_USER_OUTBOX: usize = 200;
    let (tap, outbox) = tap(true, false);
    tap.notify.push_risk(Source::AutoStop, auto_stop_failed());
    let fill = |key: usize| {
        Draft::new(
            AccountBody::Fill {
                t0: FillT0 {
                    symbol: "BTCUSDT".into(),
                    side: Side::Buy,
                    verb: FillVerb::Filled,
                    algo: None,
                    fill_key: "f".repeat(64),
                    placed_here: true,
                },
                t1: T1::Absent,
            },
            key.to_string(),
            Source::Venue,
        )
    };
    for key in 0..=MAX_USER_OUTBOX {
        tap.notify.emit(fill(key));
    }
    let queued = outbox.queued();
    assert_eq!(queued.len(), MAX_USER_OUTBOX);
    assert!(matches!(
        queued[0].body,
        AccountBody::RiskAutoStopFailed { .. }
    ));
}

const AUTO_STOP: &str = "0x74736173aaaaaaaaaaaaaaaaaaaaaaaa";

/// A marked notice as the engine raises it.
fn refused_notice(id: &str, client: Option<&str>, kind: &str, why: TriggerRefusal) -> LogEvent {
    let mut fields = vec![
        ("symbol", "BTCUSDT".into()),
        ("orderId", id.into()),
        ("orderType", kind.into()),
        ("side", "sell".into()),
        ("status", "venueWords".into()),
    ];
    fields.extend(safe_cex_engine::refused_trigger::mark(why, true));
    fields.extend(client.map(|client| ("clientOrderId", client.into())));
    LogEvent {
        level: safe_cex_engine::Level::Warn,
        code: "child_leg.failed",
        message: "Your BTCUSDT stop loss was triggered, but the venue refused it.".into(),
        fields,
    }
}

/// An account whose lists are current: a long of `contracts`, and `orders`.
fn current(contracts: f64, orders: Vec<Order>) -> AlgoStore {
    let position = safe_cex_engine::model::Position {
        id: "p".into(),
        symbol: "BTCUSDT".into(),
        side: Held::Long,
        entry_price: 60_000.0,
        notional: 0.0,
        leverage: 1.0,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    };
    AlgoStore {
        positions: if contracts == 0.0 {
            Vec::new()
        } else {
            vec![position]
        },
        loaded: Some(safe_cex_engine::model::Loaded {
            balance: true,
            orders: true,
            markets: true,
            tickers: true,
            positions: true,
            positions_complete: true,
            orders_stale: false,
            positions_stale: false,
        }),
        ..store(orders)
    }
}

fn auto_stop_order(id: &str) -> Order {
    Order {
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        client_order_id: Some(AUTO_STOP.into()),
        ..order(id, 1.0, 0.0)
    }
}

/// TEAL-1318: a refused stop is told after its wait, once, in our words and without the venue's.
#[tokio::test(start_paused = true)]
async fn a_stop_refused_as_it_triggered_is_told_once() {
    let (tap, notifier) = tap(true, false);
    let open = current(1.0, Vec::new());
    let below = TriggerRefusal::BelowMinimum(Some(10.0));
    let small = refused_notice("7", None, "stop_market", below);
    tap.hear(&small);
    tap.hear(&refused_notice(
        "8",
        None,
        "take_profit_market",
        TriggerRefusal::InsufficientMargin,
    ));
    tap.hear(&refused_notice(
        "9",
        None,
        "stop_market",
        TriggerRefusal::Other,
    ));
    // A stop and target in one order, without the side that triggered.
    let mut pair = refused_notice("10", None, "", TriggerRefusal::Other);
    pair.fields.retain(|(name, _)| *name != "orderType");
    tap.hear(&pair);
    tokio::time::advance(REFUSED_STOP_WAIT - Duration::from_millis(1)).await;
    tap.flush(&open, false);
    assert!(sent(&notifier).is_empty(), "the position may still close");
    assert_eq!(
        tap.next_due(),
        Some(Instant::now() + Duration::from_millis(1))
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    tap.flush(&open, false);
    tap.flush(&open, true);
    assert_eq!(tap.next_due(), None);

    let told = sent(&notifier);
    let t0: Vec<&Value> = told.iter().map(|event| &event["t0"]).collect();
    let expected = |stop: &str, reason: &str| json!({"symbol": "BTCUSDT", "side": "long", "stop": stop, "reason": reason, "autoStop": false});
    let mut first = expected("stopLoss", "belowMinimum");
    first["minimumValue"] = json!(10.0);
    assert_eq!(
        t0,
        [
            &first,
            &expected("takeProfit", "insufficientMargin"),
            &expected("stopLoss", "other"),
            &expected("pair", "other")
        ]
    );
    for event in &told {
        assert_eq!(event["kind"], "stop.refused");
        let text = event.to_string();
        assert!(
            !text.contains("venueWords") && !text.contains("orderId"),
            "{text}"
        );
    }
    // The same order keeps its event id, so a repeat is told once; another order has its own.
    let (again, repeated) = super::tests::tap(true, false);
    again.hear(&small);
    again.flush(&open, true);
    assert_eq!(sent(&repeated)[0]["id"], told[0]["id"]);
    assert_ne!(told[0]["id"], told[2]["id"]);
}

/// The gateway leaves browser push, Telegram and the missed list out for an event a client saw. One
/// that connects while the refusal waits never got the live warning, so it does not count.
#[tokio::test(start_paused = true)]
async fn a_refused_stop_counts_only_a_client_present_at_the_refusal() {
    for (at_refusal, when_told) in [(false, true), (true, false), (false, false), (true, true)] {
        for (client, wait) in [
            (None, REFUSED_STOP_WAIT),
            (Some(AUTO_STOP), REFUSED_AUTO_STOP_WAIT),
        ] {
            let (tap, notifier) = tap(true, at_refusal);
            tap.hear(&refused_notice(
                "7",
                client,
                "stop_market",
                TriggerRefusal::Other,
            ));
            tokio::time::advance(Duration::from_secs(2)).await;
            tap.notify.held.store(when_told, Ordering::Relaxed);
            tokio::time::advance(wait).await;
            tap.flush(&current(1.0, Vec::new()), false);
            let told = sent(&notifier);
            assert_eq!(told.len(), 1);
            assert_eq!(
                told[0]["clientPresent"], at_refusal,
                "{client:?}: {at_refusal} at the refusal, {when_told} when told"
            );
        }
    }
}

/// Silence needs proof: a current, complete list without the position. Anything less is told.
#[tokio::test(start_paused = true)]
async fn a_refused_stop_is_silent_only_when_the_position_is_proven_closed() {
    let flat = || current(0.0, Vec::new());
    let changed = |change: fn(&mut safe_cex_engine::model::Loaded)| {
        let mut store = flat();
        change(store.loaded.as_mut().unwrap());
        store
    };
    let mut short = current(1.0, Vec::new());
    short.positions[0].side = Held::Short;
    for (case, store, told) in [
        ("open", current(1.0, Vec::new()), true),
        ("closed", flat(), false),
        ("only the other side is open", short, false),
        ("nothing read yet", store(Vec::new()), true),
        (
            "not loaded",
            changed(|loaded| loaded.positions = false),
            true,
        ),
        (
            "incomplete",
            changed(|loaded| loaded.positions_complete = false),
            true,
        ),
        (
            "stale",
            changed(|loaded| loaded.positions_stale = true),
            true,
        ),
    ] {
        let (tap, notifier) = tap(true, false);
        tap.hear(&refused_notice(
            "7",
            None,
            "stop_market",
            TriggerRefusal::Other,
        ));
        tokio::time::advance(REFUSED_STOP_WAIT).await;
        tap.flush(&store, false);
        assert_eq!(sent(&notifier).len(), usize::from(told), "{case}");
    }
}

/// Auto SL gets longer to replace its own stop. One it did not replace is told as Auto SL's.
#[tokio::test(start_paused = true)]
async fn a_refused_auto_stop_is_told_unless_another_took_its_place() {
    let with = |order: Order| current(1.0, vec![order]);
    let mut cancelled = auto_stop_order("new");
    cancelled.status = OrderStatus::Canceled;
    let mut traders = auto_stop_order("new");
    traders.client_order_id = Some("mine".into());
    let mut stale = with(auto_stop_order("new"));
    stale.loaded.as_mut().unwrap().orders_stale = true;
    for (case, store, told) in [
        ("none", current(1.0, Vec::new()), true),
        ("replaced", with(auto_stop_order("new")), false),
        ("the refused one itself", with(auto_stop_order("7")), true),
        ("another that ended", with(cancelled), true),
        ("the trader's own", with(traders), true),
        ("a list that may be old", stale, true),
    ] {
        let (tap, notifier) = tap(true, false);
        tap.hear(&refused_notice(
            "7",
            Some(AUTO_STOP),
            "stop_market",
            TriggerRefusal::Other,
        ));
        tokio::time::advance(REFUSED_STOP_WAIT).await;
        tap.flush(&store, false);
        assert!(
            sent(&notifier).is_empty(),
            "{case}: Auto SL may still place one"
        );
        tokio::time::advance(REFUSED_AUTO_STOP_WAIT - REFUSED_STOP_WAIT).await;
        tap.flush(&store, false);
        let told_as = sent(&notifier);
        assert_eq!(told_as.len(), usize::from(told), "{case}");
        assert!(told_as.iter().all(|event| event["t0"]["autoStop"] == true));
    }
    // Auto SL's stop does not make up for the trader's own.
    let (tap, notifier) = tap(true, false);
    let traders = refused_notice("7", Some("mine"), "stop_market", TriggerRefusal::Other);
    tap.hear(&traders);
    tap.flush(&with(auto_stop_order("new")), true);
    assert_eq!(sent(&notifier)[0]["t0"]["autoStop"], false);
}

/// Only the venue's own refusal counts, and only for a DELEGATED account.
#[tokio::test(start_paused = true)]
async fn an_unmarked_end_an_entry_and_a_cosigned_account_raise_no_alert() {
    let marked = refused_notice("7", None, "stop_market", TriggerRefusal::Other);
    let mut unmarked = marked.clone();
    unmarked.fields.retain(|(name, _)| *name != "fired");
    let mut entry = marked.clone();
    entry.fields.retain(|(name, _)| *name != "reduceOnly");
    entry.fields.push(("reduceOnly", false.into()));
    for (notice, delegated, told) in [
        (&unmarked, true, 0),
        (&entry, true, 0),
        (&marked, false, 0),
        (&marked, true, 1),
    ] {
        let (tap, notifier) = tap(delegated, false);
        tap.hear(notice);
        tap.flush(&current(1.0, Vec::new()), true);
        assert_eq!(sent(&notifier).len(), told);
    }
}

/// TEAL-1287: an algo's placement goes through the port that waits for the venue's decision, and
/// its late refusal is reported like any other.
#[tokio::test(start_paused = true)]
async fn a_late_refusal_of_an_algos_placement_is_reported() {
    let (tap, notifier) = tap(true, false);
    let venue = Rc::new(Venue {
        store: RefCell::new(store(Vec::new())),
        outcome: Cell::new(Some(Outcome::Rejected)),
        authorized: Cell::new(0),
    });
    let port = RejectTap {
        port: venue.clone(),
        tap,
        algo: AlgoType::Twap,
    };
    assert!(port.place(place()).await.is_err());
    assert_eq!(venue.authorized.get(), 1, "through the port's own place");
    assert_eq!(sent(&notifier).len(), 1);
}

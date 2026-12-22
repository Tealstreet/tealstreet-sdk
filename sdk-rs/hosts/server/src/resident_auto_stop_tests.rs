use super::*;
use safe_cex_algos::{Change, CommandFuture};
use safe_cex_engine::engine::CommandId;
use safe_cex_engine::error::{Partial, VenueError};
use safe_cex_engine::model::{Loaded, Ticker};
use std::cell::{Ref, RefCell};

const ACCOUNT: &str = "main";
const SYMBOL: &str = "BTCUSDT";

/// How the venue answers a command.
type Answer = Box<dyn Fn(&Command) -> Result<String, VenueError>>;

/// An account that records every command; a placement gets one id unless `answer` says otherwise.
struct Venue {
    store: RefCell<AlgoStore>,
    sent: RefCell<Vec<Command>>,
    next: Cell<CommandId>,
    answer: RefCell<Option<Answer>>,
    /// Runs after each command is recorded (a client attaching mid-round).
    after_send: RefCell<Option<Box<dyn Fn()>>>,
    /// Never answers: a command whose answer is lost.
    silent: Cell<bool>,
    /// Store reads, for the idle cost measurement.
    reads: Cell<usize>,
    subscribers: RefCell<Vec<mpsc::UnboundedSender<Change>>>,
}

impl AccountPort for Venue {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.reads.set(self.reads.get() + 1);
        self.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscribers.borrow_mut().push(tx);
        rx
    }
    fn next_command_id(&self) -> CommandId {
        self.next.set(self.next.get() + 1);
        self.next.get()
    }
    fn command(&self, command: Command) -> CommandFuture {
        let reply = match self.answer.borrow().as_ref() {
            Some(answer) => answer(&command),
            None => Ok(match &command {
                Command::PlaceOrders { .. } => r#"["auto-1"]"#.to_owned(),
                _ => "null".to_owned(),
            }),
        };
        self.sent.borrow_mut().push(command);
        if let Some(after) = self.after_send.borrow().as_ref() {
            after();
        }
        if self.silent.get() {
            return Box::pin(std::future::pending());
        }
        Box::pin(async move { reply })
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities::BASE
    }
    fn emit(&self, _: &str, _: String) {}
}

fn market() -> engine::Market {
    engine::Market {
        id: SYMBOL.into(),
        symbol: SYMBOL.into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: engine::Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: engine::Limits {
            amount: engine::MinMax {
                min: 0.001,
                max: 100.0,
            },
            leverage: engine::MinMax {
                min: 1.0,
                max: 100.0,
            },
            price: None,
        },
        contract_size: Some(1.0),
        is_expiring: None,
        is_inverse: Some(false),
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: true,
        taker_fee: Some(0.0005),
        maker_fee: None,
    }
}

/// A long of 0.1 BTC at 60,000 with no stop, the market at 60,000, on Bybit.
fn venue() -> Rc<Venue> {
    Rc::new(Venue {
        store: RefCell::new(long_store()),
        sent: RefCell::default(),
        next: Cell::new(0),
        answer: RefCell::default(),
        after_send: RefCell::default(),
        silent: Cell::new(false),
        reads: Cell::new(0),
        subscribers: RefCell::default(),
    })
}

/// The fixture's store: a long of 0.1 BTC at 60,000 with no stop, the market at 60,000.
pub(crate) fn long_store() -> AlgoStore {
    let mut store = AlgoStore {
        venue: "bybit".into(),
        ..AlgoStore::default()
    };
    store.markets.insert(SYMBOL.into(), market());
    store.tickers.insert(
        SYMBOL.into(),
        Ticker {
            symbol: SYMBOL.into(),
            last: 60_000.0,
            bid: 59_999.9,
            ask: 60_000.1,
            ..Ticker::default()
        },
    );
    store.positions.push(engine::Position {
        id: format!("{SYMBOL}:long"),
        symbol: SYMBOL.into(),
        side: engine::PositionSide::Long,
        entry_price: 60_000.0,
        notional: 6_000.0,
        leverage: 10.0,
        margin_type: None,
        position_mode: Some(engine::PositionMode::Oneway),
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts: 0.1,
        liquidation_price: f64::NAN,
        margin_size: None,
        last_update: None,
    });
    store.balance = Some(engine::Balance {
        used: 0.0,
        free: 10_000.0,
        total: 10_000.0,
        upnl: 0.0,
    });
    store.loaded = Some(Loaded {
        balance: true,
        orders: true,
        markets: true,
        tickers: true,
        positions: true,
        positions_complete: true,
        orders_stale: false,
    });
    store
}

pub(crate) fn delivery(revision: u64, auto_stop_loss: bool) -> Delivery {
    Delivery {
        revision,
        mode: json!({
            "enabled": true,
            "maxLoss": {"kind": "amount", "value": 100},
            "bufferBps": 5,
            "accountOverrides": {},
            "autoStopLoss": auto_stop_loss,
        }),
        ..Delivery::default()
    }
}

struct World {
    venue: Rc<Venue>,
    resident: Resident,
    delegated: Arc<std::sync::atomic::AtomicBool>,
    /// The account's newest delivered revision, as `Account::deliver_risk_policy` publishes it.
    delivered: Arc<std::sync::atomic::AtomicU64>,
    held: Rc<Cell<bool>>,
    /// The holding client said it stands its maintainer down (TEAL-838).
    stands_down: Rc<Cell<bool>>,
    /// Holds ever recorded for a client that maintains (`Presence::maintaining_holds`).
    maintaining_holds: Rc<Cell<u64>>,
    stopped: Rc<Cell<bool>>,
    frames: Rc<RefCell<Vec<Value>>>,
    /// Command ids the resident marked as its own on the port.
    marked: Rc<RefCell<Vec<CommandId>>>,
}

fn world() -> World {
    world_holding(Holds::default())
}

/// The fixture whose resident shares `holds`, as a rebuilt account's does.
fn world_holding(holds: Holds) -> World {
    let delegated = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let delivered = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut world = world_gated(Gate {
        may_write: {
            let delegated = delegated.clone();
            Arc::new(move || delegated.load(std::sync::atomic::Ordering::SeqCst))
        },
        admit: {
            let (delegated, delivered) = (delegated.clone(), delivered.clone());
            Arc::new(move |revision, enqueue| {
                (delegated.load(std::sync::atomic::Ordering::SeqCst)
                    && delivered.load(std::sync::atomic::Ordering::SeqCst) <= revision)
                    .then(|| {
                        enqueue();
                        Box::new(()) as WriteHold
                    })
            })
        },
        delivered: {
            let delivered = delivered.clone();
            Arc::new(move || delivered.load(std::sync::atomic::Ordering::SeqCst))
        },
        holds,
    });
    world.delegated = delegated;
    world.delivered = delivered;
    world
}

/// The fixture under a caller's gate, so registry tests can drive a real account's gate.
fn world_gated(gate: Gate) -> World {
    let venue = venue();
    let held = Rc::new(Cell::new(false));
    let stands_down = Rc::new(Cell::new(false));
    let maintaining_holds = Rc::new(Cell::new(0));
    let frames = Rc::new(RefCell::new(Vec::new()));
    let stopped = Rc::new(Cell::new(false));
    let marked = Rc::new(RefCell::new(Vec::new()));
    let resident = Resident::new(
        venue.clone(),
        ACCOUNT,
        "user-1",
        gate,
        {
            let (held, stands_down, maintaining) =
                (held.clone(), stands_down.clone(), maintaining_holds.clone());
            Box::new(move || Presence {
                live: held.get(),
                writing: held.get() && !stands_down.get(),
                maintaining_holds: maintaining.get(),
            })
        },
        {
            let frames = frames.clone();
            Box::new(move |frame: String| {
                frames
                    .borrow_mut()
                    .push(serde_json::from_str(&frame).unwrap())
            })
        },
        stopped.clone(),
        {
            let marked = marked.clone();
            Box::new(move |id| marked.borrow_mut().push(id))
        },
    );
    World {
        venue,
        resident,
        delegated: Arc::default(),
        delivered: Arc::default(),
        held,
        stands_down,
        maintaining_holds,
        stopped,
        frames,
        marked,
    }
}

/// How many stops a resident under `gate` places for the fixture's long once a policy arrives
/// and no client holds the account.
pub(crate) async fn placements_under(gate: Gate) -> usize {
    let mut world = world_gated(gate);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    world.venue.sent.borrow().len()
}

impl World {
    fn placed(&self) -> Vec<PlaceOrderOpts> {
        self.venue
            .sent
            .borrow()
            .iter()
            .filter_map(|command| match command {
                Command::PlaceOrders { orders, .. } => Some(orders.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// The round's own settle of its shown holds, on the resident's policy.
    fn settle_shown(&mut self) {
        let resident = &mut self.resident;
        let _ = settle_shown(
            &resident.unresolved,
            &resident.port.store(),
            &resident.account,
            &mut resident.policy.as_mut().unwrap().state,
        );
    }

    fn writes(&self) -> Vec<&'static str> {
        self.venue
            .sent
            .borrow()
            .iter()
            .map(|command| match command {
                Command::PlaceOrders { .. } => "place",
                Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => "cancel",
                _ => "amend",
            })
            .collect()
    }

    /// The holds records sent to live holders (`auto-stop-owned`, TEAL-875).
    fn owned_frames(&self) -> Vec<Value> {
        self.frames
            .borrow()
            .iter()
            .filter(|frame| frame["d"]["op"] == "auto-stop-owned")
            .map(|frame| frame["d"]["data"]["autoStopOwned"].clone())
            .collect()
    }

    /// A client joins and hears the holds record, as the client saves it into the ownership
    /// record; it leaves again, so the resident may write.
    async fn joined_record(&mut self) -> Value {
        self.held.set(true);
        self.resident.take_input(Input::Joined);
        self.resident.round(false).await;
        self.held.set(false);
        self.owned_frames()
            .pop()
            .expect("the joiner hears the holds record")
    }

    fn writers(&self) -> Vec<Value> {
        self.frames
            .borrow()
            .iter()
            .filter(|frame| frame["d"]["op"] == "auto-stop-writer")
            .map(|frame| frame["d"]["data"]["autoStopWriter"].clone())
            .collect()
    }
}

#[tokio::test]
async fn sends_nothing_and_says_nothing_before_a_policy_arrives() {
    let mut world = world();
    world.resident.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
    assert!(world.writers().is_empty());
}

#[tokio::test]
async fn places_the_missing_auto_stop_once_the_policy_arrives_and_no_client_holds() {
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    let placed = world.placed();
    assert_eq!(placed.len(), 1, "{:?}", world.venue.sent.borrow());
    let stop = &placed[0];
    assert_eq!(stop.symbol, SYMBOL);
    assert_eq!(stop.kind, engine::OrderType::StopLoss);
    assert_eq!(stop.side, engine::OrderSide::Sell);
    assert_eq!(stop.reduce_only, Some(true));
    assert_eq!(stop.amount, 0.0, "Bybit keeps a Full stop");
    let trigger = stop.trigger_price.unwrap();
    assert!(trigger < 60_000.0 && trigger > 58_000.0, "{trigger}");
    assert_eq!(stop.price, Some(trigger));
    assert_eq!(world.writers(), vec![json!("resident")]);
}

#[tokio::test]
async fn leaves_auto_stop_off_accounts_alone() {
    let mut world = world();
    world.resident.deliver(&delivery(1, false));
    world.resident.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
}

#[tokio::test]
async fn yields_while_a_client_holds_the_account() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
    assert!(
        world.writers().is_empty(),
        "never the writer, so nothing changed"
    );

    // the last client left: the resident says it writes at once, and writes once a placement
    // that client had in flight has had the takeover settle to show
    world.held.set(false);
    world.resident.round(false).await;
    assert!(world.placed().is_empty());
    clock.0.set(1_002_100.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    world.held.set(true);
    world.resident.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident"), json!("client")]);
    set_current(previous);
}

#[tokio::test]
async fn keeps_writing_while_the_only_client_stands_down() {
    let mut world = world();
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.deliver(&delivery(1, true));
    world.resident.take_input(Input::Joined);
    world.resident.round(true).await;
    assert_eq!(
        world.placed().len(),
        1,
        "a standing-down client is no writer"
    );
    assert_eq!(world.writers(), vec![json!("resident")]);
    // it still hears the holds record, like any live holder
    world.resident.take_input(Input::Joined);
    world.resident.round(false).await;
    assert_eq!(world.writers(), vec![json!("resident"), json!("resident")]);
}

#[tokio::test]
async fn a_joiner_hears_the_writer_even_when_it_did_not_change() {
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident")]);
    world.resident.round(false).await;
    assert_eq!(
        world.writers(),
        vec![json!("resident")],
        "no join, no resend"
    );
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.take_input(Input::Joined);
    world.resident.round(false).await;
    assert_eq!(world.writers(), vec![json!("resident"), json!("resident")]);
    assert_eq!(world.placed().len(), 1);
}

#[tokio::test]
async fn yields_when_a_client_that_maintains_joins_beside_one_that_stands_down() {
    let mut world = world();
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    // an older build attaches: it maintains, so the resident yields and says so
    world.stands_down.set(false);
    world.resident.take_input(Input::Joined);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    assert_eq!(world.writers(), vec![json!("resident"), json!("client")]);
}

// TEAL-838: a page that runs the account LOCAL never attaches, so the resident cannot see it and it
// keeps its own maintainer. Its pre-entry tighten moves the resident's stop closer; the resident must
// not loosen it back for 15 s, or the page's entry is priced against a stop that is no longer there.
#[tokio::test]
async fn a_tighten_by_a_page_it_cannot_see_holds_loosening_for_15_s() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    world
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    clock.0.set(1_030_000.0);
    world.resident.round(true).await;
    let settled = world.venue.sent.borrow().len();
    assert_eq!(settled, 1, "{:?}", world.venue.sent.borrow());

    // the LOCAL page's tighten lands: the stop sits 300 closer to the market
    world.venue.store.borrow_mut().orders[0].price = trigger + 300.0;
    for at in [1_031_000.0, 1_038_000.0, 1_044_000.0] {
        clock.0.set(at);
        world.resident.round(true).await;
        assert_eq!(
            world.venue.sent.borrow().len(),
            settled,
            "loosened within the hold: {:?}",
            world.venue.sent.borrow()
        );
    }
    // the hold ends 15 s after the tighten was seen: the resident moves the stop back
    clock.0.set(1_047_000.0);
    world.resident.round(true).await;
    assert_eq!(
        world.venue.sent.borrow().len(),
        settled + 1,
        "loosens once the hold ends: {:?}",
        world.venue.sent.borrow()
    );
    set_current(previous);
}

#[tokio::test]
async fn an_idle_wake_only_rechecks_the_writer() {
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    // the fake venue never shows the stop, so a second maintained round would place another
    world.resident.round(false).await;
    assert_eq!(world.placed().len(), 1);
}

#[tokio::test]
async fn writes_nothing_once_the_account_leaves_delegated() {
    let mut world = world();
    world
        .delegated
        .store(false, std::sync::atomic::Ordering::SeqCst);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
    assert!(
        !world.writers().contains(&json!("resident")),
        "Claude r2 R1: it never says it writes"
    );
}

#[tokio::test]
async fn keeps_the_highest_revision() {
    let mut world = world();
    world.resident.deliver(&delivery(2, false));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(
        world.venue.sent.borrow().is_empty(),
        "an older delivery is ignored"
    );
    world.resident.deliver(&delivery(3, true));
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
}

#[test]
fn a_delivery_reads_the_settings_members_it_names() {
    let parsed: Delivery = serde_json::from_value(json!({
        "revision": 7,
        "mode": {"enabled": true},
        "plannedStops": {"main": {"BTCUSDT": {"long": 59000}}},
    }))
    .unwrap();
    assert_eq!(parsed.revision, 7);
    assert_eq!(parsed.planned_stops["main"]["BTCUSDT"].long, Some(59_000.0));
    assert!(parsed.frozen.is_null() && parsed.owned.is_null());
}

fn refusal(outcome: Option<Outcome>, ids: &[&str]) -> VenueError {
    let mut error = VenueError::new("refused");
    error.outcome = outcome;
    if !ids.is_empty() {
        error.partial = Some(Box::new(Partial {
            order_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
            total: None,
            failed_index: None,
        }));
    }
    error
}

// B-F1: TS mayHaveTakenEffect. Only a proven refusal with no kept order did nothing.
#[test]
fn only_a_proven_refusal_with_no_kept_order_took_no_effect() {
    assert!(!may_have_taken_effect(&refusal(
        Some(Outcome::NotSent),
        &[]
    )));
    assert!(!may_have_taken_effect(&refusal(
        Some(Outcome::Rejected),
        &[]
    )));
    assert!(may_have_taken_effect(&refusal(Some(Outcome::Unknown), &[])));
    assert!(may_have_taken_effect(&refusal(None, &[])));
    assert!(may_have_taken_effect(&refusal(
        Some(Outcome::Rejected),
        &["leg-1"]
    )));
    assert!(may_have_taken_effect(&refusal(
        Some(Outcome::NotSent),
        &["leg-1"]
    )));
}

#[tokio::test]
async fn a_rejected_stop_backs_off_instead_of_retrying_every_round() {
    let mut world = world();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    world.resident.round(true).await;
    assert_eq!(
        world.placed().len(),
        1,
        "a venue refusal waits out its backoff"
    );
    assert!(
        !world.resident.rechecks.is_empty(),
        "and schedules its retry"
    );
}

#[tokio::test]
async fn blofin_duplicate_whole_stop_waits_for_the_slot_to_be_seen_free() {
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    for visible_at_refusal in [true, false] {
        let mut world = world();
        let trader_stop = full_stop_at("91", 57_000.0);
        {
            let mut store = world.venue.store.borrow_mut();
            store.venue = "blofin".into();
            if visible_at_refusal {
                store.orders = vec![trader_stop.clone()];
            }
        }
        *world.venue.answer.borrow_mut() = Some(Box::new(|_| {
            Err(refusal(Some(Outcome::Rejected), &[]).venue_code("102114"))
        }));
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        if visible_at_refusal {
            assert!(world.venue.sent.borrow().is_empty());
            clock.0.set(
                clock.0.get() + safe_cex_enforced_risk::host::state::OWNERSHIP_GIVE_UP_MS + 1.0,
            );
            world.resident.rechecks.retain(|_, at| *at > clock.0.get());
            world.resident.round(true).await;
        }
        assert_eq!(world.placed().len(), 1);
        assert_eq!(world.placed()[0].amount, 0.0);
        assert!(world.resident.rechecks.is_empty(), "no timed retry");

        for _ in 0..8 {
            clock.0.set(clock.0.get() + 180_001.0);
            world.resident.round(true).await;
            assert_eq!(world.venue.sent.borrow().len(), 1);
        }
        world.venue.store.borrow_mut().orders = vec![trader_stop];
        world.resident.round(true).await;
        assert_eq!(world.venue.sent.borrow().len(), 1, "keep the trader's stop");

        {
            let mut store = world.venue.store.borrow_mut();
            store.orders.clear();
            store.loaded.as_mut().unwrap().orders_stale = true;
        }
        world.resident.round(true).await;
        assert_eq!(world.placed().len(), 1, "a stale empty list proves nothing");
        world
            .venue
            .store
            .borrow_mut()
            .loaded
            .as_mut()
            .unwrap()
            .orders_stale = false;
        *world.venue.answer.borrow_mut() = None;
        world.resident.round(true).await;
        assert_eq!(world.placed().len(), 2, "resume once the slot is free");
    }
    executor::set_current(previous);
}

#[tokio::test]
async fn blofin_reconnect_relist_releases_an_unseen_duplicate_stop() {
    let refused_at = 1_000_000.0;
    let clock = Rc::new(Clock(Cell::new(refused_at)));
    let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    for canceled_row in [false, true] {
        clock.0.set(refused_at);
        replay_blofin_reconnect_relist(&clock, refused_at, canceled_row).await;
    }
    executor::set_current(previous);
}

async fn replay_blofin_reconnect_relist(clock: &Clock, refused_at: f64, canceled_row: bool) {
    let mut world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        store.venue = "blofin".into();
        store.account_orders_read_at = Some(refused_at - 20.0);
        assert!(store.orders.is_empty());
    }
    *world.venue.answer.borrow_mut() = Some(Box::new(hosted_blofin_refusal));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);

    // The blocked order never appeared locally. Aging a retained empty view
    // or receiving a late answer for a read started before the refusal is insufficient.
    clock.0.set(refused_at + 180_001.0);
    world.resident.round(true).await;
    world.venue.store.borrow_mut().account_orders_read_at = Some(refused_at - 1.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);

    // The trader cancels the stop during the stream gap. The reconnect may
    // carry the same empty rows before the account relist finishes.
    world
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .orders_stale = true;
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    {
        let mut store = world.venue.store.borrow_mut();
        store.account_orders_read_at = Some(clock.0.get());
        let loaded = store.loaded.as_mut().unwrap();
        loaded.orders = false;
        loaded.orders_stale = false;
    }
    world.resident.round(true).await;
    assert_eq!(
        world.placed().len(),
        1,
        "an incomplete view cannot release the hold"
    );

    let change = Change {
        orders: canceled_row,
        orders_read: true,
        ..Change::default()
    };
    clock.0.set(clock.0.get() + 1.0);
    {
        let mut store = world.venue.store.borrow_mut();
        assert!(
            store.orders.is_empty(),
            "the blocker never appeared as open"
        );
        if canceled_row {
            let mut canceled = full_stop_at("91", 57_000.0);
            canceled.status = engine::OrderStatus::Canceled;
            store.orders.push(canceled);
        }
        store.loaded.as_mut().unwrap().orders = true;
        store.account_orders_read_at = Some(clock.0.get());
    }
    *world.venue.answer.borrow_mut() = None;
    assert!(
        world.resident.wakes(&change),
        "relist coverage wakes unchanged rows"
    );
    world.resident.round(world.resident.wakes(&change)).await;
    assert_eq!(
        world.placed().len(),
        2,
        "resume after the complete post-refusal relist"
    );
    assert_eq!(world.venue.sent.borrow().len(), 2);
}

#[tokio::test]
async fn blofin_whole_take_profit_holds_the_duplicate_stop_across_relists() {
    let start = 1_000_000.0;
    let clock = Rc::new(Clock(Cell::new(start)));
    let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    let mut take_profit = full_stop_at("91__take_profit", 70_000.0);
    take_profit.kind = engine::OrderType::TakeProfit;
    {
        let mut store = world.venue.store.borrow_mut();
        store.venue = "blofin".into();
        store.account_orders_read_at = Some(start - 20.0);
        store.orders = vec![take_profit];
    }
    *world.venue.answer.borrow_mut() = Some(Box::new(hosted_blofin_refusal));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);

    // BloFin relists pending orders every 10 s; the take profit still fills the slot.
    let change = Change {
        orders_read: true,
        ..Change::default()
    };
    for _ in 0..30 {
        clock.0.set(clock.0.get() + 10_000.0);
        world.venue.store.borrow_mut().account_orders_read_at = Some(clock.0.get());
        world.resident.round(world.resident.wakes(&change)).await;
    }
    assert_eq!(
        world.placed().len(),
        1,
        "a whole take profit fills the slot"
    );

    clock.0.set(clock.0.get() + 10_000.0);
    {
        let mut store = world.venue.store.borrow_mut();
        store.orders.clear();
        store.account_orders_read_at = Some(clock.0.get());
    }
    *world.venue.answer.borrow_mut() = None;
    world.resident.round(world.resident.wakes(&change)).await;
    assert_eq!(world.placed().len(), 2, "resume once the slot is free");
    executor::set_current(previous);
}

fn hosted_blofin_refusal(command: &Command) -> Result<String, VenueError> {
    let Command::PlaceOrders { command, .. } = command else {
        panic!("expected a placement");
    };
    let detail = VenueError::new("TP/SL orders for the entire position are already set.")
        .kind(safe_cex_engine::ErrorKind::Rejected)
        .outcome(Outcome::Rejected)
        .venue_code("102114");
    crate::algos::resident_completion(&serde_json::json!({
        "type": "done",
        "command": command,
        "error": detail.legacy_text(),
        "detail": detail,
    }))
}

#[tokio::test]
async fn blofin_cancellation_alone_releases_an_unseen_duplicate_stop() {
    let refused_at = 1_000_000.0;
    let clock = Rc::new(Clock(Cell::new(refused_at)));
    let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        store.venue = "blofin".into();
        store.account_orders_read_at = Some(refused_at - 20.0);
        assert!(store.orders.is_empty());
    }
    *world.venue.answer.borrow_mut() = Some(Box::new(hosted_blofin_refusal));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    assert!(world.resident.rechecks.is_empty());

    clock.0.set(refused_at + 100.0);
    let mut canceled = full_stop_at("91__stop_loss", 57_000.0);
    canceled.status = engine::OrderStatus::Canceled;
    canceled.last_update = refused_at - 1.0;
    let change = Change {
        orders: true,
        ..Change::default()
    };
    world.venue.store.borrow_mut().orders = vec![canceled.clone()];
    world.resident.round(world.resident.wakes(&change)).await;
    assert_eq!(world.placed().len(), 1, "a replay predating the refusal");

    canceled.last_update = clock.0.get();
    canceled.side = engine::OrderSide::Buy;
    let mut opposite = canceled.clone();
    opposite.id = "92__stop_loss".into();
    world.venue.store.borrow_mut().orders.push(opposite);
    world.resident.round(world.resident.wakes(&change)).await;
    assert_eq!(world.placed().len(), 1, "a stop on the opposite side");

    canceled.side = engine::OrderSide::Sell;
    world.venue.store.borrow_mut().orders = vec![canceled];
    *world.venue.answer.borrow_mut() = None;
    world.resident.round(world.resident.wakes(&change)).await;
    assert_eq!(world.placed().len(), 2, "the cancellation freed the slot");
    assert_eq!(
        world.venue.store.borrow().account_orders_read_at,
        Some(refused_at - 20.0),
        "no replacement list"
    );
    executor::set_current(previous);
}

#[tokio::test]
async fn an_unreadable_placement_answer_is_not_a_placement_with_no_ids() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok("not json".to_owned())));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    world.resident.round(true).await;
    assert_eq!(
        world.placed().len(),
        1,
        "it may rest, so it is not placed again at once"
    );
    // Claude r2 R7: nor past a refusal's backoff
    clock.0.set(1_200_000.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1, "it holds its side");
    set_current(previous);
}

// B-F2: a newer revision carries the trader's TEAL-600 exclusion.
#[tokio::test]
async fn a_newer_delivery_applies_the_traders_exclusion() {
    let mut world = world();
    let mut excluded = delivery(2, true);
    excluded.excluded = json!({ ACCOUNT: { SYMBOL: { "long": true } } });
    world.resident.deliver(&delivery(1, true));
    world.resident.deliver(&excluded);
    world.resident.round(true).await;
    assert!(
        world.venue.sent.borrow().is_empty(),
        "{:?}",
        world.venue.sent.borrow()
    );
}

// CodeRabbit r4972462420: the exclusion arrives in a newer revision while a client holds the
// account; once the hold ends the resident still places nothing. Without the exclusion the same
// release places the stop (`yields_while_a_client_holds_the_account`).
#[tokio::test]
async fn an_exclusion_delivered_while_a_client_holds_survives_the_release() {
    let mut world = world();
    let mut excluded = delivery(2, true);
    excluded.excluded = json!({ ACCOUNT: { SYMBOL: { "long": true } } });
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    world.resident.deliver(&excluded);
    world.resident.round(true).await;
    world.held.set(false);
    world.resident.round(false).await;
    world.resident.round(true).await;
    assert!(
        world.venue.sent.borrow().is_empty(),
        "{:?}",
        world.venue.sent.borrow()
    );
    assert_eq!(
        world.writers(),
        vec![json!("resident")],
        "it did become the writer"
    );
}

// B-F3: disposal stops writes at once, mid-round included.
#[tokio::test]
async fn writes_nothing_once_disposal_begins() {
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    world.stopped.set(true);
    world.resident.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
}

/// Two own (tagged) partial stops past the auto price: a round writes more than once.
fn with_two_own_stops(world: &World) {
    let mut store = world.venue.store.borrow_mut();
    for id in ["a", "b"] {
        let mut stop = CancelOrderRef {
            id: id.into(),
            symbol: SYMBOL.into(),
        }
        .limit_stand_in();
        stop.kind = engine::OrderType::StopLoss;
        stop.side = engine::OrderSide::Sell;
        stop.price = 57_000.0;
        stop.amount = 0.05;
        stop.remaining = 0.05;
        stop.reduce_only = true;
        stop.client_order_id = Some(format!("tsasl{id}aaaaaaaaaaaaaaa"));
        store.orders.push(stop);
    }
}

#[tokio::test]
async fn a_client_attaching_mid_round_stops_the_rest_of_it() {
    let mut control = world();
    with_two_own_stops(&control);
    control.resident.deliver(&delivery(1, true));
    control.resident.round(true).await;
    let unattached = control.venue.sent.borrow().len();
    assert!(
        unattached > 1,
        "the control round writes more than once: {unattached}"
    );

    let mut world = world();
    with_two_own_stops(&world);
    let held = world.held.clone();
    *world.venue.after_send.borrow_mut() = Some(Box::new(move || held.set(true)));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(
        world.venue.sent.borrow().len(),
        1,
        "the attach after the first write ends the round"
    );
}

// B-F4: the task itself, fed through its input channel as the algo host feeds it.
#[tokio::test]
async fn run_maintains_on_a_delivery_and_ends_on_stop() {
    let world = world();
    let venue = world.venue.clone();
    let sent = world.venue.clone();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let task = tokio::task::spawn_local(world.resident.run(rx));
            tx.send(Input::Deliver(Box::new(delivery(1, true))))
                .unwrap();
            while venue.sent.borrow().is_empty() {
                tokio::task::yield_now().await;
            }
            tx.send(Input::Stop).unwrap();
            task.await.unwrap();
        })
        .await;
    assert_eq!(sent.sent.borrow().len(), 1);
}

// CodeRabbit, Codex: a trade the resident did not see start is priced with the freeze the client
// delivered for it, not the one an earlier revision carried.
#[tokio::test]
async fn a_newer_delivery_replaces_the_frozen_max_loss() {
    let frozen = |revision, value: f64| {
        let mut delivery = delivery(revision, true);
        delivery.frozen = json!({ ACCOUNT: { SYMBOL: { "long": {
            "value": value,
            "from": { "kind": "amount", "value": 100 },
        } } } });
        delivery
    };
    async fn stop_price(deliveries: &[Delivery]) -> f64 {
        let mut world = world();
        for delivery in deliveries {
            world.resident.deliver(delivery);
        }
        world.resident.round(true).await;
        let placed = world.placed();
        assert_eq!(placed.len(), 1, "{:?}", world.venue.sent.borrow());
        placed[0].price.unwrap()
    }
    let unfrozen = stop_price(&[delivery(1, true)]).await;
    let first = stop_price(&[frozen(1, 25.0)]).await;
    let replaced = stop_price(&[frozen(1, 25.0), frozen(2, 60.0)]).await;
    assert!(
        first > unfrozen,
        "a 25 freeze stops closer than the 100 max loss"
    );
    assert!(
        unfrozen < replaced && replaced < first,
        "{unfrozen} < {replaced} < {first}: the newer freeze prices the stop"
    );
}

fn tickers_only() -> Change {
    Change {
        orders: false,
        orders_read: false,
        positions: false,
        tickers: true,
        fills: Vec::new(),
        resync: false,
    }
}

// CodeRabbit: a position seen before its symbol's first price is maintained once the price comes.
#[tokio::test]
async fn the_ticker_that_first_prices_a_held_symbol_wakes_the_maintainer() {
    let mut world = world();
    world
        .venue
        .store
        .borrow_mut()
        .tickers
        .get_mut(SYMBOL)
        .unwrap()
        .last = 0.0;
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(world.placed().is_empty(), "no price, no stop");
    assert!(
        !world.resident.wakes(&tickers_only()),
        "a ticker without a price does not wake"
    );

    world
        .venue
        .store
        .borrow_mut()
        .tickers
        .get_mut(SYMBOL)
        .unwrap()
        .last = 60_000.0;
    assert!(world.resident.wakes(&tickers_only()));
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    assert!(
        !world.resident.wakes(&tickers_only()),
        "once priced, tickers stop waking it"
    );
}

/// The algo clock the test moves; tasks and sleeps stay tokio's.
struct Clock(Cell<f64>);

impl executor::Executor for Clock {
    fn spawn(&self, task: executor::LocalFuture<()>) -> executor::TaskHandle {
        executor::TaskHandle::new(tokio::task::spawn_local(task).abort_handle())
    }
    fn sleep(&self, ms: f64) -> executor::LocalFuture<()> {
        Box::pin(tokio::time::sleep(Duration::from_secs_f64(
            ms.max(0.0) / 1000.0,
        )))
    }
    fn monotonic_ms(&self) -> f64 {
        self.0.get()
    }
    fn now_ms(&self) -> f64 {
        self.0.get()
    }
}

// review A (e), Codex 1: an unknown placement may rest, so its side never places again, past
// the crate's 10 s frame hold too, until the store shows the stop. A refusal's backoff, run over
// the same clock, does place again: the control that the clock moved past the hold.
#[tokio::test]
async fn an_unknown_placement_is_never_placed_again_until_its_stop_shows() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let answered = |outcome| {
        let mut world = world();
        *world.venue.answer.borrow_mut() =
            Some(Box::new(move |_| Err(refusal(Some(outcome), &[]))));
        world.resident.deliver(&delivery(1, true));
        world
    };
    let mut refused = answered(Outcome::Rejected);
    let mut unknown = answered(Outcome::Unknown);
    refused.resident.round(true).await;
    unknown.resident.round(true).await;
    clock.0.set(1_200_000.0);
    refused.resident.round(true).await;
    unknown.resident.round(true).await;
    assert_eq!(refused.placed().len(), 2, "control: past its backoff");
    assert_eq!(
        unknown.placed().len(),
        1,
        "an unknown placement is never re-sent"
    );

    // Codex r2 1: nothing ties a new same-side stop to it (the trader's own, an optimistic
    // row), so no row ends the hold: that side stays the client's
    unknown
        .venue
        .store
        .borrow_mut()
        .orders
        .push(resting_stop("late"));
    unknown.resident.round(true).await;
    unknown.venue.store.borrow_mut().orders.clear();
    clock.0.set(1_400_000.0);
    unknown.resident.round(true).await;
    assert_eq!(
        unknown.placed().len(),
        1,
        "a row that came and went ends nothing"
    );
    assert!(!unknown.resident.held().is_empty());
    set_current(previous);
}

// Claude r2: the plan moving after an unknown placement opens no second one. Its stop landing
// later at the old price is still not the resident's to correlate, so the side stays held.
#[tokio::test]
async fn an_unknown_placement_holds_its_side_through_a_plan_that_drifts() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let answered = |outcome| {
        let mut world = world();
        *world.venue.answer.borrow_mut() =
            Some(Box::new(move |_| Err(refusal(Some(outcome), &[]))));
        world.resident.deliver(&delivery(1, true));
        world
    };
    let mut refused = answered(Outcome::Rejected);
    let mut unknown = answered(Outcome::Unknown);
    let log = crate::state::log_capture::capture();
    refused.resident.round(true).await;
    unknown.resident.round(true).await;
    let reported: Vec<_> = log
        .finish()
        .into_iter()
        .filter(|line| line.contains(r#""kind":"resident_auto_stop.unresolved""#))
        .collect();
    assert_eq!(
        reported.len(),
        1,
        "the unresolved side is reported, the refusal is not"
    );
    assert!(reported[0].contains(r#""level":"error""#), "{reported:?}");
    let first = unknown.placed()[0].trigger_price.unwrap();
    for world in [&refused, &unknown] {
        world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    }
    clock.0.set(1_200_000.0);
    refused.resident.round(true).await;
    unknown.resident.round(true).await;
    let moved = refused.placed()[1].trigger_price.unwrap();
    assert!(
        moved < first,
        "control: the plan moved ({first} -> {moved})"
    );
    assert_eq!(unknown.placed().len(), 1, "nothing placed at the new price");

    let mut landed = resting_stop("late");
    landed.price = first;
    unknown.venue.store.borrow_mut().orders.push(landed);
    clock.0.set(1_400_000.0);
    unknown.resident.round(true).await;
    assert_eq!(unknown.placed().len(), 1, "its stop landing adds none");
    assert!(
        !unknown.resident.held().is_empty(),
        "that side stays the client's"
    );
    set_current(previous);
}

// Codex r3 2 (#4417): after an unknown placement the side is the client's. A trader's stop that
// shows at the sent price is not taken as the resident's, so the plan moving never amends it. The
// control is an acknowledged stop: shown under its id, the same drift moves it.
#[tokio::test]
async fn an_unknown_placement_never_moves_a_stop_at_its_price() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let drifted = async |answer: Answer, shown: &str| {
        clock.0.set(1_000_000.0);
        let mut world = world();
        *world.venue.answer.borrow_mut() = Some(answer);
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        let landed = full_stop_at(shown, world.placed()[0].trigger_price.unwrap());
        world.venue.store.borrow_mut().orders.push(landed);
        clock.0.set(1_001_000.0);
        world.resident.round(true).await;
        world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
        clock.0.set(1_200_000.0);
        world.resident.round(true).await;
        world.writes()
    };
    let acknowledged = drifted(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())), "auto-1").await;
    assert!(
        acknowledged.len() > 1 && !acknowledged[1..].contains(&"place"),
        "control: its own stop moves ({acknowledged:?})"
    );
    let unknown = drifted(
        Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))),
        "trader-canary",
    )
    .await;
    assert_eq!(unknown, vec!["place"], "the trader's stop is left alone");
    set_current(previous);
}

// Codex r3 2 (#4417): an acknowledged stop and a trader's stop at the same price show together;
// the resident owns only the one under its id, so the plan moving never touches the trader's.
#[tokio::test]
async fn an_acknowledged_stop_never_takes_a_traders_stop_at_its_price() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    {
        let mut store = world.venue.store.borrow_mut();
        store.orders.push(full_stop_at("trader-canary", trigger));
        store.orders.push(full_stop_at("auto-1", trigger));
    }
    clock.0.set(1_001_000.0);
    world.resident.round(true).await;
    world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    clock.0.set(1_200_000.0);
    world.resident.round(true).await;
    let touched: Vec<String> = world
        .venue
        .sent
        .borrow()
        .iter()
        .flat_map(|command| match command {
            Command::AmendOrder { id, .. } => vec![id.clone()],
            Command::CancelOrders { ids, .. } => ids.clone(),
            Command::CancelOrdersWithSymbols { orders, .. } => {
                orders.iter().map(|order| order.id.clone()).collect()
            }
            _ => Vec::new(),
        })
        .collect();
    assert!(
        touched.contains(&"auto-1".to_owned()),
        "control: {touched:?}"
    );
    assert!(
        !touched.contains(&"trader-canary".to_owned()),
        "{touched:?}"
    );
    set_current(previous);
}

// Codex r3 2 (#4417): nothing on a held side is moved or cancelled, not even a stop the resident
// owns: with an unknown placement on it, that side is the client's. The control is the same
// account with no hold, whose maintainer moves that stop.
#[tokio::test]
async fn nothing_on_a_held_side_is_moved_or_cancelled() {
    let writes = async |held: bool| {
        let holds = Holds::default();
        if held {
            let mut first = world_holding(holds.clone());
            *first.venue.answer.borrow_mut() =
                Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
            first.resident.deliver(&delivery(1, true));
            first.resident.round(true).await;
            assert_eq!(first.resident.held().len(), 1);
        }
        let mut world = world_holding(holds);
        let mut own = resting_stop("own-1");
        own.client_order_id = Some("tsaslown1aaaaaaaaaaaaaaa".into());
        world.venue.store.borrow_mut().orders.push(own);
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        world.writes()
    };
    let control = writes(false).await;
    assert!(
        control.iter().any(|write| *write != "place"),
        "control: its own stop is moved ({control:?})"
    );
    assert_eq!(writes(true).await, Vec::<&str>::new());
}

// Codex r3 1 (#4417): a successor that inherits an acknowledged hold owns that stop once the store
// shows it, so when the plan moves it moves that stop rather than placing a second.
#[tokio::test]
async fn a_successor_moves_its_predecessors_stop_rather_than_placing_another() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    first.resident.deliver(&delivery(1, true));
    first.resident.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();

    let mut successor = world_holding(holds);
    let landed = full_stop_at("auto-1", trigger);
    successor.venue.store.borrow_mut().orders.push(landed);
    successor.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    clock.0.set(1_200_000.0);
    successor.resident.deliver(&delivery(1, true));
    successor.resident.round(true).await;
    let writes = successor.writes();
    assert!(
        !writes.is_empty() && !writes.contains(&"place"),
        "{writes:?}: {:?}",
        successor.venue.sent.borrow()
    );
    assert!(successor.resident.held().is_empty());
    set_current(previous);
}

// TEAL-936: Orderly answers a placement with its group's id and lists the stop under its own, with
// the group as its parent. The resident takes that stop as its own and moves it.
#[tokio::test]
async fn a_stop_shown_under_its_answered_group_is_the_residents_own() {
    use engine::StopScope::{Position, Standalone};
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    for (group, scope, own) in [
        ("group-1", Some(Standalone), true),
        ("group-2", Some(Standalone), false),
        ("group-1", Some(Position), false),
        ("group-1", None, false),
    ] {
        clock.0.set(1_000_000.0);
        let mut world = world();
        *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["group-1"]"#.to_owned())));
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        let mut leg = full_stop_at("leg-1", world.placed()[0].trigger_price.unwrap());
        leg.parent_id = Some(group.into());
        leg.extra = scope.map(|scope| engine::OrderExtra {
            stop_scope: Some(scope),
            ..Default::default()
        });
        world.venue.store.borrow_mut().orders.push(leg);
        clock.0.set(1_001_000.0);
        world.resident.round(true).await;
        assert_eq!(world.resident.held().is_empty(), own, "{group} {scope:?}");
        world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
        clock.0.set(1_200_000.0);
        world.resident.round(true).await;
        let moved = world
            .venue
            .sent
            .borrow()
            .iter()
            .any(|command| matches!(command, Command::AmendOrder { id, .. } if id == "leg-1"));
        assert_eq!(moved, own, "{group} {scope:?}: {:?}", world.writes());
        assert_eq!(world.placed().len(), 1, "{group} {scope:?}");
    }
    set_current(previous);
}

// TEAL-959: Bitunix lists the resident's stop as `<order>__<position>__sl` once a take profit
// joins it; the hold its placement left ends on that name too, so the side is maintained again.
#[tokio::test]
async fn a_bitunix_stop_shown_beside_a_take_profit_settles_its_hold() {
    let mut world = world();
    world.venue.store.borrow_mut().venue = "bitunix".into();
    *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["77"]"#.to_owned())));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(!world.resident.held().is_empty());
    let shown = full_stop_at("77__9__sl", world.placed()[0].trigger_price.unwrap());
    world.venue.store.borrow_mut().orders.push(shown);
    world.resident.round(true).await;
    assert!(world.resident.held().is_empty());
    assert_eq!(world.placed().len(), 1);
}

// TEAL-959 (review of #4463): the trader cancels only the take profit sharing their Bitunix stop's
// order while a client writes, then leaves; the resident taking over in the gap still waits 5 s
// for the venue to put that stop back, as the web notes it on every frame.
#[tokio::test]
async fn a_resident_taking_over_waits_for_a_bitunix_stop_put_back() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.venue.store.borrow_mut().venue = "bitunix".into();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    world
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("R__9__sl", 57_000.0));
    world.resident.round(true).await;
    world.venue.store.borrow_mut().orders.clear();
    world.resident.round(true).await;
    world.held.set(false);
    clock.0.set(1_001_000.0);
    world.resident.round(true).await;
    assert!(world.placed().is_empty(), "{:?}", world.writes());
    clock.0.set(1_005_500.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// Codex r3 7 (#4417): the unresolved signal names no account, symbol or order: its journal line
// and its Sentry event carry only the closed fields other server events do.
#[tokio::test]
async fn the_unresolved_signal_names_no_account_symbol_or_order() {
    let mut world = world();
    world.resident.account = "review-account-canary".into();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
    world.resident.deliver(&delivery(1, true));
    let log = crate::state::log_capture::capture();
    world.resident.round(true).await;
    let reports = log.reports();
    let reported: Vec<String> = log
        .finish()
        .into_iter()
        .filter(|line| line.contains("resident_auto_stop.unresolved"))
        .collect();
    assert_eq!(reported.len(), 1);
    // Codex r4 8, r5: the report actually emitted, every field, so none can carry the symbol
    assert_eq!(
        reports,
        [format!(
            "kind=resident_auto_stop.unresolved summary=resident auto stop placement unresolved; \
             its side is held user_id=Some(\"user-1\") user_tag={:?} venue=Some(\"bybit\") \
             target=None error_kind=None venue_code=None startup_unloaded=None \
             startup_refused=None route=None endpoint_class=None cause=None running_jobs=None \
             paused_jobs=None pending_work=None",
            Some(crate::accounts::user_tag("user-1"))
        )]
    );
    for sink in [&reported[0], &reports[0]] {
        for canary in ["review-account-canary", SYMBOL, "BTC"] {
            assert!(!sink.contains(canary), "{canary} in {sink}");
        }
    }
    assert!(reported[0].contains("venue=bybit"), "{}", reported[0]);
}

// Codex r4 2: a hold ends only on an authoritative read of the orders showing its stop working.
// While the orders read is not authoritative, or the row is in a transitional state, the side
// stays held; a cancelled row ends it.
#[tokio::test]
async fn a_hold_ends_only_on_an_authoritative_read_of_a_working_stop() {
    use engine::OrderStatus::{Canceled, Canceling, Creating, Updating};
    let mut world = world();
    *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    for status in [Creating, Updating, Canceling] {
        let mut row = full_stop_at("auto-1", trigger);
        row.status = status;
        world.venue.store.borrow_mut().orders = vec![row];
        world.settle_shown();
        assert!(
            !world.resident.held().is_empty(),
            "{status:?} is not yet protection"
        );
    }
    world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-1", trigger)];
    world
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .orders = false;
    world.settle_shown();
    assert!(
        !world.resident.held().is_empty(),
        "the orders read is not authoritative"
    );
    world
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .orders = true;
    world.settle_shown();
    assert!(world.resident.held().is_empty(), "control: shown working");

    let mut cancelled = world_holding(Holds::default());
    *cancelled.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    cancelled.resident.deliver(&delivery(1, true));
    cancelled.resident.round(true).await;
    let mut row = full_stop_at("auto-1", trigger);
    row.status = Canceled;
    cancelled.venue.store.borrow_mut().orders = vec![row];
    cancelled.settle_shown();
    assert!(
        cancelled.resident.held().is_empty(),
        "cancelled: nothing of it is live"
    );
}

// Codex r4 8: the side is reserved inside the admission step, before the write reaches the port.
#[tokio::test]
async fn the_side_is_reserved_before_its_write_reaches_the_port() {
    let holds = Holds::default();
    let mut world = world_holding(holds.clone());
    let reserved = Rc::new(Cell::new(None));
    *world.venue.after_send.borrow_mut() = Some(Box::new({
        let reserved = reserved.clone();
        move || {
            reserved.set(Some(
                holds
                    .lock()
                    .unwrap()
                    .contains_key(&side_key(SYMBOL, engine::OrderSide::Sell)),
            ))
        }
    }));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(reserved.get(), Some(true));
}

// Codex r4 8: nothing on a held side is cancelled either. A Full stop of its own at the auto price
// and a farther partial would have the partial consolidated away; with an inherited hold on that
// side nothing is written.
#[tokio::test]
async fn a_held_sides_stops_are_never_cancelled() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let trigger = {
        let mut world = world();
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        world.placed()[0].trigger_price.unwrap()
    };
    let writes = async |held: bool| {
        clock.0.set(1_000_000.0);
        let holds = Holds::default();
        if held {
            let mut first = world_holding(holds.clone());
            *first.venue.answer.borrow_mut() =
                Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
            first.resident.deliver(&delivery(1, true));
            first.resident.round(true).await;
        }
        let mut world = world_holding(holds);
        let mut full = full_stop_at("a", trigger);
        full.client_order_id = Some("tsaslaaaaaaaaaaaaaaaaaaa".into());
        let mut partial = resting_stop("b");
        partial.amount = 0.05;
        partial.remaining = 0.05;
        partial.client_order_id = Some("tsaslbaaaaaaaaaaaaaaaaaa".into());
        world.venue.store.borrow_mut().orders = vec![full, partial];
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        clock.0.set(1_010_000.0);
        world.resident.round(true).await;
        world.writes()
    };
    let control = writes(false).await;
    assert!(control.contains(&"cancel"), "control: {control:?}");
    assert_eq!(writes(true).await, Vec::<&str>::new());
    set_current(previous);
}

// Claude r3 (late): a placement whose task is cut short before its answer is reported unresolved,
// and its warning about a held side is said once, not every round.
#[tokio::test(start_paused = true)]
async fn a_write_cut_short_is_reported_and_a_held_side_warns_once() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    first.venue.silent.set(true);
    first.resident.deliver(&delivery(1, true));
    let log = crate::state::log_capture::capture();
    {
        let round = first.resident.round(true);
        tokio::pin!(round);
        let waiting = tokio::time::timeout(Duration::from_secs(1), &mut round).await;
        assert!(waiting.is_err(), "still waiting for its answer");
    }
    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery(1, true));
    // past the maintainer's frame hold each time, so each round plans that placement again
    for at in [1_000_000.0, 1_200_000.0, 1_400_000.0] {
        clock.0.set(at);
        successor.resident.round(true).await;
    }
    let lines = log.finish();
    let count = |needle: &str| lines.iter().filter(|line| line.contains(needle)).count();
    assert_eq!(count("resident_auto_stop.unresolved"), 1, "{lines:?}");
    assert_eq!(count("may rest; not placing another"), 1, "{lines:?}");
    assert!(successor.placed().is_empty());
    set_current(previous);
}

/// The Full stop the resident places on Bybit, resting at `price`.
fn full_stop_at(id: &str, price: f64) -> engine::Order {
    let mut stop = resting_stop(id);
    stop.price = price;
    stop.amount = 0.0;
    stop.remaining = 0.0;
    stop
}

fn resting_stop(id: &str) -> engine::Order {
    let mut stop = CancelOrderRef {
        id: id.into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    stop.kind = engine::OrderType::StopLoss;
    stop.side = engine::OrderSide::Sell;
    stop.price = 57_000.0;
    stop.amount = 0.1;
    stop.remaining = 0.1;
    stop.reduce_only = true;
    stop
}

// Codex r2 2: an acknowledged stop the store has not shown holds its side past the crate's 10 s
// frame hold, as an empty acknowledgement does, until the store shows one of its ids or it fills.
#[tokio::test]
async fn an_acknowledged_stop_holds_its_side_until_the_store_shows_it() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let acked = |reply: &'static str| {
        let mut world = world();
        *world.venue.answer.borrow_mut() = Some(Box::new(move |_| Ok(reply.to_owned())));
        world.resident.deliver(&delivery(1, true));
        world
    };
    let mut shown = acked(r#"["auto-1"]"#);
    let mut absent = acked(r#"["auto-1"]"#);
    let mut empty = acked("[]");
    for world in [&mut shown, &mut absent, &mut empty] {
        world.resident.round(true).await;
    }
    clock.0.set(1_200_000.0);
    for world in [&mut absent, &mut empty] {
        world.resident.round(true).await;
    }
    assert_eq!(
        absent.placed().len(),
        1,
        "an absent acknowledged stop is not doubled"
    );
    assert_eq!(
        empty.placed().len(),
        1,
        "an empty acknowledgement holds like an unknown"
    );
    assert!(!empty.resident.held().is_empty());

    // one of its ids shows: the hold ends and the maintainer reads that row as its own
    shown
        .venue
        .store
        .borrow_mut()
        .orders
        .push(resting_stop("auto-1"));
    shown.settle_shown();
    assert!(shown.resident.held().is_empty(), "its id showed");

    // Claude r2 N4/N5: a stop the store shows under another id (the trader's, either side) is
    // not the one it placed
    for side in [engine::OrderSide::Sell, engine::OrderSide::Buy] {
        let mut trader = resting_stop("trader-1");
        trader.side = side;
        absent.venue.store.borrow_mut().orders.push(trader);
    }
    absent.settle_shown();
    assert!(
        !absent.resident.held().is_empty(),
        "another id ends nothing"
    );

    // Codex r3 6: its id on another symbol's row, the other side's or a row that is no stop is
    // not it either: ids are not unique across a venue's symbols
    let mut other_symbol = resting_stop("auto-1");
    other_symbol.symbol = "ETHUSDT".into();
    let mut other_side = resting_stop("auto-1");
    other_side.side = engine::OrderSide::Buy;
    let mut no_stop = resting_stop("auto-1");
    no_stop.kind = engine::OrderType::Limit;
    no_stop.reduce_only = false;
    for row in [other_symbol, other_side, no_stop] {
        absent.venue.store.borrow_mut().orders.push(row);
        absent.settle_shown();
        assert!(!absent.resident.held().is_empty());
        absent.venue.store.borrow_mut().orders.pop();
    }
    for (symbol, side) in [
        ("ETHUSDT", engine::OrderSide::Sell),
        (SYMBOL, engine::OrderSide::Buy),
    ] {
        absent.resident.settle_filled(&[Fill {
            id: None,
            order_id: "auto-1".into(),
            symbol: symbol.into(),
            side,
            price: 3_000.0,
            amount: 1.0,
        }]);
        assert!(!absent.resident.held().is_empty(), "{symbol} {side:?}");
    }

    // Codex r4 5: its fill ends it only once an authoritative read shows no row of it live and
    // the position it guarded flat; a partial fill of a stop not yet shown stays held
    absent.resident.settle_filled(&[Fill {
        id: None,
        order_id: "auto-1".into(),
        symbol: SYMBOL.into(),
        side: engine::OrderSide::Sell,
        price: 57_000.0,
        amount: 0.01,
    }]);
    absent.settle_shown();
    assert!(!absent.resident.held().is_empty(), "the long is still open");
    absent.venue.store.borrow_mut().positions[0].contracts = 0.0;
    absent
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .positions = false;
    absent.settle_shown();
    assert!(
        !absent.resident.held().is_empty(),
        "flat, but the positions read is not authoritative"
    );
    absent
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .positions = true;
    // Claude r5 M4c: flat after its fill, but a row of it still updating or cancelling may yet
    // rest, so it stays held until that row ends
    for status in [
        engine::OrderStatus::Updating,
        engine::OrderStatus::Canceling,
    ] {
        let mut live = resting_stop("auto-1");
        live.status = status;
        absent.venue.store.borrow_mut().orders.push(live);
        absent.settle_shown();
        assert!(
            !absent.resident.held().is_empty(),
            "{status:?} is still live"
        );
        absent.venue.store.borrow_mut().orders.pop();
    }
    absent.settle_shown();
    assert!(absent.resident.held().is_empty(), "filled in full: flat");
    set_current(previous);
}

// Claude r5 (#4417): every resident write is marked as the resident's before the port sees it,
// so the port reads the account's answers to it as the resident's (pre-dispatch refusals,
// kept-order evidence; `a_resident_write_is_answered_as_the_residents_through_the_port`).
#[tokio::test]
async fn a_resident_write_is_marked_before_the_port_sees_it() {
    let mut world = world();
    let checked = Rc::new(Cell::new(0));
    *world.venue.after_send.borrow_mut() = Some(Box::new({
        let (venue, marked, checked) = (
            Rc::downgrade(&world.venue),
            world.marked.clone(),
            checked.clone(),
        );
        move || {
            let venue = venue.upgrade().unwrap();
            let id = venue.sent.borrow().last().unwrap().completion_id().unwrap();
            assert!(
                marked.borrow().contains(&id),
                "{id} reached the port unmarked"
            );
            checked.set(checked.get() + 1);
        }
    }));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(checked.get(), 1, "one write, checked as the port saw it");
}

// A write the account never answers must not hold the signer past a bounded wait, or a return
// to COSIGNED stays busy for good. The placement may still rest, so its side stays held.
#[tokio::test(start_paused = true)]
async fn an_unanswered_write_releases_its_signer_and_keeps_its_side_held() {
    let holds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    struct Held(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Held {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let counted = holds.clone();
    let mut world = world_gated(Gate {
        may_write: Arc::new(|| true),
        admit: Arc::new(move |_, enqueue| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            enqueue();
            Some(Box::new(Held(counted.clone())) as WriteHold)
        }),
        delivered: Arc::new(|| 0),
        holds: Holds::default(),
    });
    world.venue.silent.set(true);
    world.resident.deliver(&delivery(1, true));
    {
        let round = world.resident.round(true);
        tokio::pin!(round);
        let waiting = tokio::time::timeout(Duration::from_secs(30), &mut round).await;
        assert!(waiting.is_err(), "still waiting for its answer");
        assert_eq!(
            holds.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Claude r2 N8/N9: the write holds the signer while it waits"
        );
        let round = tokio::time::timeout(Duration::from_secs(600), round).await;
        assert!(round.is_ok(), "the round ends without an answer");
    }
    assert_eq!(world.placed().len(), 1);
    assert_eq!(
        holds.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no hold outlives it"
    );
    assert!(!world.resident.held().is_empty(), "its side stays held");
}

// TEAL-873 (c): a revision published to the account but not yet read by its host holds a round
// on the older one back, and one published mid-round ends it before its next write.
#[tokio::test]
async fn a_newer_published_revision_holds_the_older_round_back() {
    let mut idle = world();
    idle.resident.deliver(&delivery(1, true));
    idle.delivered.store(2, std::sync::atomic::Ordering::SeqCst);
    idle.resident.round(true).await;
    assert!(
        idle.venue.sent.borrow().is_empty(),
        "revision 2 is on its way"
    );

    let mut busy = world();
    with_two_own_stops(&busy);
    let delivered = busy.delivered.clone();
    *busy.venue.after_send.borrow_mut() = Some(Box::new(move || {
        delivered.store(2, std::sync::atomic::Ordering::SeqCst)
    }));
    busy.resident.deliver(&delivery(1, true));
    busy.resident.round(true).await;
    assert_eq!(
        busy.venue.sent.borrow().len(),
        1,
        "published mid-round, before the host read it"
    );
}

// TEAL-875 (e, same box): a rebuilt account's resident shares its predecessor's holds, so a side
// an earlier placement may rest on is not placed again by the successor.
#[tokio::test]
async fn a_rebuilt_resident_keeps_its_predecessors_held_placements() {
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
    first.resident.deliver(&delivery(1, true));
    first.resident.round(true).await;
    assert_eq!(first.placed().len(), 1);

    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery(1, true));
    successor.resident.round(true).await;
    assert!(
        successor.placed().is_empty(),
        "{:?}",
        successor.venue.sent.borrow()
    );
    let mut fresh = world();
    fresh.resident.deliver(&delivery(1, true));
    fresh.resident.round(true).await;
    assert_eq!(
        fresh.placed().len(),
        1,
        "control: an unrelated account places"
    );
}

// CodeRabbit (#4417): a resident cut short after queueing its stop (a same-box rebuild ends its
// task mid-write) leaves that side held, so its successor does not place a second stop.
#[tokio::test(start_paused = true)]
async fn a_write_cut_short_after_it_is_queued_keeps_its_side_held() {
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    first.venue.silent.set(true);
    first.resident.deliver(&delivery(1, true));
    {
        let round = first.resident.round(true);
        tokio::pin!(round);
        let waiting = tokio::time::timeout(Duration::from_secs(1), &mut round).await;
        assert!(waiting.is_err(), "still waiting for its answer");
    }
    assert_eq!(first.placed().len(), 1, "queued, then cut short");

    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery(1, true));
    successor.resident.round(true).await;
    assert!(
        successor.placed().is_empty(),
        "{:?}",
        successor.venue.sent.borrow()
    );
}

// CodeRabbit (#4417): a write refused before dispatch (`NotSent`) leaves no provisional hold, so
// the side is placed again once the account accepts writes.
#[tokio::test]
async fn a_write_refused_before_dispatch_leaves_its_side_free() {
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::NotSent), &[]))));
    first.resident.deliver(&delivery(1, true));
    first.resident.round(true).await;
    assert_eq!(first.placed().len(), 1);
    assert!(first.resident.held().is_empty());

    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery(1, true));
    successor.resident.round(true).await;
    assert_eq!(successor.placed().len(), 1);
}

// CodeRabbit (#4417): TS bounds a stop by the liquidation price of its own symbol's position
// (`book.positions`). Another symbol's position, listed first, must not move this one's stop.
#[tokio::test]
async fn another_symbols_liquidation_price_never_bounds_the_stop() {
    let trigger = |other: bool| async move {
        let mut world = world();
        if other {
            let mut store = world.venue.store.borrow_mut();
            store.markets.insert(
                "ETHUSDT".into(),
                engine::Market {
                    id: "ETHUSDT".into(),
                    symbol: "ETHUSDT".into(),
                    base: "ETH".into(),
                    ..market()
                },
            );
            let btc = store.positions[0].clone();
            store.positions.insert(
                0,
                engine::Position {
                    id: "ETHUSDT:long".into(),
                    symbol: "ETHUSDT".into(),
                    liquidation_price: 59_500.0,
                    ..btc
                },
            );
        }
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        world
            .placed()
            .iter()
            .find(|stop| stop.symbol == SYMBOL)
            .and_then(|stop| stop.trigger_price)
    };
    let alone = trigger(false).await.expect("control: the BTC stop");
    assert!(
        alone < 59_500.0,
        "control: the ETH liquidation would bound it ({alone})"
    );
    assert_eq!(trigger(true).await, Some(alone));
}

// Codex 3: a delivery queued while a round awaits the venue ends that round before its next
// write, and the next round runs on it.
#[tokio::test]
async fn a_delivery_queued_mid_round_ends_the_round_before_its_next_write() {
    let mut world = world();
    with_two_own_stops(&world);
    let (tx, rx) = mpsc::unbounded_channel();
    world.resident.inputs = Some(rx);
    let mut excluded = delivery(2, true);
    excluded.excluded = json!({ ACCOUNT: { SYMBOL: { "long": true } } });
    let newer = std::cell::Cell::new(Some(excluded));
    *world.venue.after_send.borrow_mut() = Some(Box::new(move || {
        if let Some(delivery) = newer.take() {
            tx.send(Input::Deliver(Box::new(delivery))).unwrap();
        }
    }));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(
        world.venue.sent.borrow().len(),
        1,
        "the round that saw a newer delivery stops"
    );
    assert!(world.resident.apply_queued());
    assert_eq!(world.resident.policy.as_ref().unwrap().revision, 2);
}

// Codex 3: an idle resident takes every queued delivery before it maintains, so an exclusion
// queued behind the first delivery is in force for the first round.
#[tokio::test]
async fn run_takes_every_queued_delivery_before_it_maintains() {
    let world = world();
    let venue = world.venue.clone();
    let (tx, rx) = mpsc::unbounded_channel();
    let mut excluded = delivery(2, true);
    excluded.excluded = json!({ ACCOUNT: { SYMBOL: { "long": true } } });
    tx.send(Input::Deliver(Box::new(delivery(1, true))))
        .unwrap();
    tx.send(Input::Deliver(Box::new(excluded))).unwrap();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let task = tokio::task::spawn_local(world.resident.run(rx));
            // a single delivery is maintained within a few polls (`run_maintains_on_a_delivery_and_ends_on_stop`)
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            tx.send(Input::Stop).unwrap();
            task.await.unwrap();
        })
        .await;
    assert!(venue.sent.borrow().is_empty(), "{:?}", venue.sent.borrow());
}

/// This thread's (CPU ns, times scheduled), from `/proc/thread-self/schedstat`.
fn thread_cost() -> (u64, u64) {
    let stat = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap();
    let mut fields = stat
        .split_whitespace()
        .map(|field| field.parse::<u64>().unwrap());
    let cpu = fields.next().unwrap();
    let _waited = fields.next();
    (cpu, fields.next().unwrap())
}

/// Measures the resident's cost before any policy arrives: `n` residents on one runtime thread
/// for `seconds`, with a ticker change per resident every `ticker_ms` (0: none).
async fn idle_cost(n: usize, seconds: u64, ticker_ms: u64) -> String {
    let gate_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worlds: Vec<World> = (0..n)
        .map(|_| {
            let (may, admit, delivered) =
                (gate_calls.clone(), gate_calls.clone(), gate_calls.clone());
            world_gated(Gate {
                may_write: Arc::new(move || {
                    may.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    true
                }),
                admit: Arc::new(move |_, _| {
                    admit.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    None
                }),
                delivered: Arc::new(move || {
                    delivered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    0
                }),
                holds: Holds::default(),
            })
        })
        .collect();
    let venues: Vec<Rc<Venue>> = worlds.iter().map(|world| world.venue.clone()).collect();
    let local = tokio::task::LocalSet::new();
    let (cost, inputs) = local
        .run_until(async move {
            let mut inputs = Vec::new();
            for world in worlds {
                let (tx, rx) = mpsc::unbounded_channel();
                inputs.push(tx);
                tokio::task::spawn_local(world.resident.run(rx));
            }
            tokio::task::yield_now().await;
            let start = (thread_cost(), std::time::Instant::now());
            let until = std::time::Instant::now() + Duration::from_secs(seconds);
            if ticker_ms == 0 {
                tokio::time::sleep_until(until.into()).await;
            } else {
                let mut tick = tokio::time::interval(Duration::from_millis(ticker_ms));
                while std::time::Instant::now() < until {
                    tick.tick().await;
                    for venue in &venues {
                        for subscriber in venue.subscribers.borrow().iter() {
                            let _ = subscriber.send(tickers_only());
                        }
                    }
                }
            }
            let end = thread_cost();
            let elapsed = start.1.elapsed().as_secs_f64();
            (
                (end.0 - start.0.0, end.1 - start.0.1, elapsed, venues),
                inputs,
            )
        })
        .await;
    drop(inputs);
    let (cpu_ns, scheduled, elapsed, venues) = cost;
    let commands: usize = venues.iter().map(|venue| venue.sent.borrow().len()).sum();
    let reads: usize = venues.iter().map(|venue| venue.reads.get()).sum();
    let minutes = elapsed / 60.0;
    format!(
        "n={n} ticker_ms={ticker_ms} over {elapsed:.1}s: cpu {:.3} ms/min total, {:.4} ms/min per resident; thread scheduled {:.0}/min; venue commands {commands}; store reads {reads} ({:.2}/min per resident); gate calls {}",
        cpu_ns as f64 / 1e6 / minutes,
        if n == 0 {
            0.0
        } else {
            cpu_ns as f64 / 1e6 / minutes / n as f64
        },
        scheduled as f64 / minutes,
        if n == 0 {
            0.0
        } else {
            reads as f64 / minutes / n as f64
        },
        gate_calls.load(std::sync::atomic::Ordering::Relaxed),
    )
}

// Measurement, not a check: the resident's cost on a box before any policy arrives.
// RESIDENT_IDLE_N / RESIDENT_IDLE_SECONDS override 1000 residents for 60 s.
#[tokio::test]
#[ignore = "measurement; run explicitly"]
async fn measure_the_idle_resident() {
    let n = std::env::var("RESIDENT_IDLE_N").map_or(1000, |n| n.parse().unwrap());
    let seconds = std::env::var("RESIDENT_IDLE_SECONDS").map_or(60, |s| s.parse().unwrap());
    for (count, ticker_ms) in [(0, 0), (n, 0), (0, 100), (n, 100)] {
        println!("{}", idle_cost(count, seconds, ticker_ms).await);
    }
}

/// The fixture's policy carrying the ownership record a client saved.
fn delivery_with(record: &Value) -> Delivery {
    Delivery {
        owned: record.clone(),
        ..delivery(1, true)
    }
}

// TEAL-875: an unknown placement's hold reaches the client in the holds record, and a resident
// built after a box restart (no shared holds) restores it from the policy the client delivers,
// so it never places a second stop beside one that may rest. Control: the same restart with a
// record that never heard the hold places.
#[tokio::test]
async fn a_restarted_resident_restores_an_unknown_placement_from_the_record() {
    let mut first = world();
    *first.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
    first.resident.deliver(&delivery(1, true));
    first.resident.round(true).await;
    assert_eq!(first.placed().len(), 1);
    assert!(
        first.owned_frames().is_empty(),
        "nobody holds the account live to hear it"
    );
    let record = first.joined_record().await;
    first.held.set(true);
    first.resident.round(false).await;
    assert_eq!(
        first.owned_frames().len(),
        1,
        "an unchanged record is not resent"
    );

    let mut restarted = world();
    restarted.resident.deliver(&delivery_with(&record));
    restarted.resident.round(true).await;
    assert!(
        restarted.placed().is_empty(),
        "{record} {:?}",
        restarted.venue.sent.borrow()
    );
    assert_eq!(restarted.resident.held().len(), 1);

    let mut control = world();
    control.resident.deliver(&delivery(1, true));
    control.resident.round(true).await;
    assert_eq!(
        control.placed().len(),
        1,
        "control: no record, so it places"
    );
}

// TEAL-875: a hold the box saw end is released in the record, so the restarted resident places;
// the record saved while it was still held restores it, so the restarted resident does not.
#[tokio::test]
async fn a_released_hold_saved_to_the_record_restores_nothing() {
    let mut first = world();
    *first.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    first.resident.deliver(&delivery(1, true));
    first.resident.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();
    let while_held = first.joined_record().await;
    let mut row = full_stop_at("auto-1", trigger);
    row.status = engine::OrderStatus::Canceled;
    first.venue.store.borrow_mut().orders = vec![row];
    let released = first.joined_record().await;
    assert!(first.resident.held().is_empty());

    let restart = |record: &Value| {
        let mut world = world();
        world.resident.deliver(&delivery_with(record));
        world
    };
    let mut after_release = restart(&released);
    after_release.resident.round(true).await;
    assert_eq!(after_release.placed().len(), 1, "{released}");
    let mut still_held = restart(&while_held);
    still_held.resident.round(true).await;
    assert!(still_held.placed().is_empty(), "{while_held}");
}

// TEAL-875: a record a client saved before the box released a hold never revives it on that box
// (a rebuilt account delivering the client's stale copy): the box's own release is later.
#[tokio::test]
async fn a_stale_record_never_revives_a_hold_the_box_released() {
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    first.resident.deliver(&delivery(1, true));
    first.resident.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();
    let stale = first.joined_record().await;
    let mut row = full_stop_at("auto-1", trigger);
    row.status = engine::OrderStatus::Canceled;
    first.venue.store.borrow_mut().orders = vec![row];
    first.resident.round(false).await;
    assert!(holds.lock().unwrap().is_empty());

    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery_with(&stale));
    successor.resident.round(true).await;
    assert_eq!(successor.placed().len(), 1, "the box released it");
    let mut elsewhere = world();
    elsewhere.resident.deliver(&delivery_with(&stale));
    elsewhere.resident.round(true).await;
    assert!(
        elsewhere.placed().is_empty(),
        "control: another box restores it"
    );
}

// TEAL-875: an id-less restored hold ends only once its write is past its answer bound and an
// authoritative read shows no live protective stop of its side under any id; then it places.
#[tokio::test]
async fn a_restored_hold_ends_once_nothing_of_its_side_can_rest() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut first = world();
    *first.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
    first.resident.deliver(&delivery(1, true));
    first.resident.round(true).await;
    let record = first.joined_record().await;

    let mut restarted = world();
    restarted.resident.deliver(&delivery_with(&record));
    restarted.resident.round(true).await;
    assert!(restarted.placed().is_empty(), "within its answer bound");

    clock.0.set(1_000_000.0 + WRITE_ANSWER.as_millis() as f64);
    restarted
        .venue
        .store
        .borrow_mut()
        .orders
        .push(resting_stop("unknown"));
    restarted.resident.round(true).await;
    assert!(
        !restarted.resident.held().is_empty(),
        "a stop on its side may be it"
    );
    for status in [
        engine::OrderStatus::Creating,
        engine::OrderStatus::Updating,
        engine::OrderStatus::Canceling,
    ] {
        restarted.venue.store.borrow_mut().orders[0].status = status;
        restarted.resident.round(true).await;
        assert!(
            !restarted.resident.held().is_empty(),
            "a stop {status:?} may still rest"
        );
    }
    // an ended row is no evidence that anything rests
    restarted.venue.store.borrow_mut().orders[0].status = engine::OrderStatus::Canceled;
    restarted
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .orders = false;
    restarted.resident.round(true).await;
    assert!(
        !restarted.resident.held().is_empty(),
        "the orders read is not authoritative"
    );
    restarted
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .orders = true;
    restarted.resident.round(true).await;
    assert!(restarted.resident.held().is_empty(), "nothing can rest");
    // the maintainer's own backoff on the refused placements above, then it places
    clock.0.set(1_400_000.0);
    restarted.resident.round(true).await;
    assert_eq!(
        restarted.placed().len(),
        1,
        "control: the side is maintained again"
    );
    set_current(previous);
}

// TEAL-875: every socket that joins hears the record, changed or not, so a client that missed it
// can still save it.
#[tokio::test]
async fn each_joining_client_hears_an_unchanged_record() {
    let mut world = world();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    let first = world.joined_record().await;
    world.held.set(true);
    world.resident.round(false).await;
    assert_eq!(world.owned_frames().len(), 1, "control: not resent alone");
    let second = world.joined_record().await;
    assert_eq!(world.owned_frames().len(), 2);
    assert_eq!(first, second);
}

/// A record holding `slot-1` on the fixture's sell side since `at`, with the trader's own claim to
/// that id at `disowned`.
fn held_and_disowned(world: &World, at: f64, disowned: f64) -> Value {
    let account = world.resident.account.as_str();
    json!({
        "holds": { account: {
            json!([SYMBOL, "sell"]).to_string(): { "at": at, "held": true, "ids": ["slot-1"] }
        } },
        "disowned": { account: { "slot-1": disowned } },
    })
}

// A remembered venue id can name the trader's new stop in the same slot.
#[tokio::test]
async fn a_restored_hold_never_claims_a_stop_the_trader_took_since() {
    for (disowned, moved) in [(true, false), (false, true)] {
        let mut world = world();
        world.venue.store.borrow_mut().orders = vec![full_stop_at("slot-1", 57_000.0)];
        let mut record = held_and_disowned(&world, 1_000.0, 2_000.0);
        if !disowned {
            record.as_object_mut().unwrap().remove("disowned");
        }
        world.resident.deliver(&delivery_with(&record));
        for _ in 0..3 {
            world.resident.round(true).await;
        }
        assert!(
            world
                .resident
                .held()
                .values()
                .all(|hold| !hold.ids().contains("slot-1")),
            "the resting row settled the remembered hold"
        );
        assert_eq!(world.writes().contains(&"amend"), moved, "{record}");
    }
}

#[tokio::test]
async fn a_rebuilt_account_respects_the_traders_claim_on_a_local_hold() {
    let holds = Holds::default();
    let first = world_holding(holds.clone());
    first.resident.held().hold(
        side_key(SYMBOL, engine::OrderSide::Sell),
        Unresolved::new(
            SYMBOL,
            engine::OrderSide::Sell,
            BTreeSet::from(["slot-1".into()]),
        ),
        1_000.0,
    );
    drop(first);
    let mut rebuilt = world_holding(holds);
    rebuilt.venue.store.borrow_mut().orders = vec![full_stop_at("slot-1", 57_000.0)];
    let record = json!({ "disowned": { rebuilt.resident.account.as_str(): { "slot-1": 2_000 } } });
    rebuilt.resident.deliver(&delivery_with(&record));
    rebuilt.resident.round(true).await;
    assert!(
        rebuilt
            .resident
            .held()
            .values()
            .all(|hold| !hold.ids().contains("slot-1"))
    );
    assert!(
        rebuilt.writes().iter().all(|write| *write == "place"),
        "{:?}",
        rebuilt.writes()
    );
}

#[tokio::test]
async fn repeated_or_older_revisions_merge_ownership_without_replacing_policy() {
    for revision in [1, 2] {
        let mut world = world();
        world.venue.store.borrow_mut().orders = vec![full_stop_at("slot-1", 57_000.0)];
        world.resident.deliver(&Delivery {
            owned: json!({ "ids": { "another-account": { "slot-1": 3_000 } } }),
            ..delivery(2, true)
        });
        assert!(
            world
                .resident
                .policy
                .as_ref()
                .unwrap()
                .state
                .owned()
                .ids
                .is_none()
        );
        let mut record = held_and_disowned(&world, 1_000.0, 2_000.0);
        record["disowned"]["another-account"] = json!({ "slot-1": 3_000 });
        world.resident.deliver(&Delivery {
            owned: record,
            ..delivery(revision, false)
        });
        assert_eq!(world.resident.held().len(), 1);
        let policy = world.resident.policy.as_ref().unwrap();
        assert_eq!(policy.revision, 2);
        assert!(policy.state.mode.auto_stop_loss);
        assert_eq!(policy.state.owned().disowned.as_ref().unwrap().len(), 1);
        world.resident.deliver(&delivery(3, true)); // a copy without the claim cannot erase it
        world.resident.round(true).await;
        assert!(
            world
                .resident
                .held()
                .values()
                .all(|hold| !hold.ids().contains("slot-1"))
        );
        assert!(
            world.writes().iter().all(|write| *write == "place"),
            "revision {revision}: {:?}",
            world.writes()
        );
    }
}

#[tokio::test]
async fn a_slow_browser_claim_beats_a_remembered_hold_and_its_acknowledgement() {
    let mut world = world();
    world.venue.store.borrow_mut().orders = vec![full_stop_at("slot-1", 57_000.0)];
    let record = held_and_disowned(&world, 1_000_000.0, 700_000.0);
    world.resident.deliver(&delivery_with(&record));
    // The placement acknowledgement may already have recorded ownership in memory.
    let account = world.resident.account.clone();
    world
        .resident
        .policy
        .as_mut()
        .unwrap()
        .state
        .remember_own_auto_stop("slot-1", &account, 1_000_001.0);
    world.resident.round(true).await;
    assert!(
        world
            .resident
            .held()
            .values()
            .all(|hold| !hold.ids().contains("slot-1"))
    );
    assert!(
        world.writes().iter().all(|write| *write == "place"),
        "{:?}",
        world.writes()
    );
}

#[tokio::test]
async fn a_slow_browser_claim_survives_settlement_and_out_of_order_ownership() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    for claim_first in [false, true] {
        clock.0.set(1_000_000.0);
        let mut world = world();
        world.held.set(true);
        world.venue.store.borrow_mut().orders = vec![full_stop_at("slot-1", 57_000.0)];
        let mut hold = held_and_disowned(&world, 999_000.0, 700_000.0);
        let later = if claim_first {
            // A save from before the claim can arrive after a hold settled with that claim.
            json!({ "ids": { world.resident.account.as_str(): { "slot-1": 999_500.0 } } })
        } else {
            let claim = hold.as_object_mut().unwrap().remove("disowned").unwrap();
            json!({ "disowned": claim })
        };
        world.resident.deliver(&delivery_with(&hold));
        world.resident.round(true).await;
        assert!(world.resident.held().is_empty(), "the hold already settled");
        assert!(world.writes().is_empty(), "the client is still the writer");

        world.resident.deliver(&delivery_with(&later));
        world.held.set(false);
        world.resident.round(true).await;
        clock
            .0
            .set(1_000_000.0 + TAKEOVER_SETTLE.as_millis() as f64);
        world.resident.round(true).await;
        assert!(
            world.writes().iter().all(|write| *write == "place"),
            "claim arrived first: {claim_first}, writes: {:?}",
            world.writes()
        );
    }
    set_current(previous);
}

#[tokio::test]
async fn settling_a_claimed_stop_during_write_preflight_discards_the_amend() {
    let mut world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        store.markets.insert(
            "ETHUSDT".into(),
            engine::Market {
                id: "ETHUSDT".into(),
                symbol: "ETHUSDT".into(),
                base: "ETH".into(),
                ..market()
            },
        );
        let mut ticker = store.tickers[SYMBOL].clone();
        ticker.symbol = "ETHUSDT".into();
        store.tickers.insert(ticker.symbol.clone(), ticker);
        let mut position = store.positions[0].clone();
        position.id = "ETHUSDT:long".into();
        position.symbol = "ETHUSDT".into();
        store.positions.insert(0, position);
        let mut stop = full_stop_at("slot-1", 57_000.0);
        stop.extra = Some(engine::OrderExtra {
            stop_scope: Some(engine::StopScope::Position),
            ..Default::default()
        });
        store.orders = vec![stop];
        store.loaded.as_mut().unwrap().orders = false;
    }
    let venue = Rc::downgrade(&world.venue);
    *world.venue.after_send.borrow_mut() = Some(Box::new(move || {
        venue
            .upgrade()
            .unwrap()
            .store
            .borrow_mut()
            .loaded
            .as_mut()
            .unwrap()
            .orders = true;
    }));
    let mut record = held_and_disowned(&world, 1_000.0, 500.0);
    record["ids"] = json!({ world.resident.account.as_str(): { "slot-1": 1_001.0 } });
    world.resident.deliver(&delivery_with(&record));
    world.resident.round(true).await;
    assert_eq!(world.placed()[0].symbol, "ETHUSDT");
    assert!(
        !world
            .resident
            .held()
            .contains_key(&side_key(SYMBOL, engine::OrderSide::Sell))
    );
    assert_eq!(
        world.writes(),
        ["place"],
        "the other symbol can still place its stop"
    );
}

#[tokio::test]
async fn a_hold_rerecorded_after_another_box_releases_reaches_connected_apps() {
    let mut first_box = world();
    let account = first_box.resident.account.clone();
    let side = json!([SYMBOL, "sell"]).to_string();
    first_box.resident.held().hold(
        side_key(SYMBOL, engine::OrderSide::Sell),
        Unresolved::new(
            SYMBOL,
            engine::OrderSide::Sell,
            BTreeSet::from(["slot-1".into()]),
        ),
        1_000.0,
    );
    let first = first_box.joined_record().await;
    assert_eq!(first["holds"][&account][&side]["ids"], json!(["slot-1"]));
    first_box.held.set(true);
    let released = json!({
        "holds": { &account: { &side: { "at": 2_000.0, "held": false, "ids": [] } } },
    });
    first_box.resident.deliver(&delivery_with(&released));
    // No fresh order snapshot can settle the hold before the second broadcast.
    first_box.venue.store.borrow_mut().loaded = None;
    first_box.resident.round(false).await;
    let frames = first_box.owned_frames();
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frames[1]["holds"][&account][&side],
        json!({ "at": 2_001.0, "held": true, "ids": [] }),
    );

    // The second frame alone is safe to restore even before the trader claim arrives.
    let mut restarted = world();
    restarted.venue.store.borrow_mut().orders = vec![full_stop_at("slot-1", 57_000.0)];
    restarted.resident.deliver(&delivery_with(&frames[1]));
    restarted.resident.round(true).await;
    assert!(restarted.writes().is_empty(), "{:?}", restarted.writes());
}

// TEAL-875: an account that moved away and back. This box still holds an id-less placement, and
// the other box saw it end, or held one of its own since. Either way the record it comes back with
// lets this hold end on the evidence a restored one needs. Controls: a hold still within its
// answer bound stays, and so does this box's own with nothing from another box.
#[tokio::test]
async fn a_hold_another_box_wrote_after_can_end_here() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    for (other_box, ends) in [
        (Some((5_000_000, false)), true),
        (Some((5_000_000, true)), true),
        (Some((9_000_000, true)), false),
        (None, false),
    ] {
        clock.0.set(1_000_000.0);
        let mut world = world();
        *world.venue.answer.borrow_mut() =
            Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        assert_eq!(world.resident.held().len(), 1);

        clock.0.set(9_000_000.0);
        let account = world.resident.account.clone();
        let record = other_box.map_or(Value::Null, |(at, held)| {
            json!({ "holds": { account: {
                json!([SYMBOL, "sell"]).to_string(): { "at": at, "held": held, "ids": [] }
            } } })
        });
        world.resident.deliver(&Delivery {
            revision: 2,
            ..delivery_with(&record)
        });
        world.resident.round(false).await;
        assert_eq!(world.resident.held().is_empty(), ends, "{record}");
    }
    set_current(previous);
}

// TEAL-838 review: a resident that stops hands Auto SL back to the clients standing down for it.
#[tokio::test]
async fn a_stopping_resident_tells_its_clients_they_write_again() {
    let world = world();
    let venue = world.venue.clone();
    let frames = world.frames.clone();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let task = tokio::task::spawn_local(world.resident.run(rx));
            tx.send(Input::Deliver(Box::new(delivery(1, true))))
                .unwrap();
            while venue.sent.borrow().is_empty() {
                tokio::task::yield_now().await;
            }
            tx.send(Input::Stop).unwrap();
            task.await.unwrap();
        })
        .await;
    let writers: Vec<Value> = frames
        .borrow()
        .iter()
        .filter(|frame| frame["d"]["op"] == "auto-stop-writer")
        .map(|frame| frame["d"]["data"]["autoStopWriter"].clone())
        .collect();
    assert_eq!(writers, vec![json!("resident"), json!("client")]);
}

// review of 03b3879f: a page joining while a write waits on the venue (up to 60 s) is answered at
// once; the box already counts it as stood down, so a late answer meant two writers.
#[tokio::test]
async fn a_joiner_is_answered_while_a_write_waits_on_the_venue() {
    let world = world();
    world.venue.silent.set(true);
    let (venue, frames, held, stands_down) = (
        world.venue.clone(),
        world.frames.clone(),
        world.held.clone(),
        world.stands_down.clone(),
    );
    let writers = move || {
        frames
            .borrow()
            .iter()
            .filter(|frame| frame["d"]["op"] == "auto-stop-writer")
            .map(|frame| frame["d"]["data"]["autoStopWriter"].clone())
            .collect::<Vec<Value>>()
    };
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let task = tokio::task::spawn_local(world.resident.run(rx));
            tx.send(Input::Deliver(Box::new(delivery(1, true))))
                .unwrap();
            while venue.sent.borrow().is_empty() {
                tokio::task::yield_now().await;
            }
            assert_eq!(writers(), vec![json!("resident")]);
            // the placement's answer never comes; a standing-down page joins meanwhile
            held.set(true);
            stands_down.set(true);
            tx.send(Input::Joined).unwrap();
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(writers(), vec![json!("resident"), json!("resident")]);
            task.abort();
        })
        .await;
}

// review of 03b3879f: a client that maintained until just now may have a placement in flight, so
// the resident waits 2 s before its first write (the web's takeover settle).
#[tokio::test]
async fn takes_over_from_a_maintaining_client_only_after_the_settle() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(world.placed().is_empty(), "a maintaining client writes");
    // it stands down: the resident is the writer and says so, but writes nothing yet
    world.stands_down.set(true);
    clock.0.set(1_000_500.0);
    world.resident.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident")]);
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_600.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// review of 617a586463: the settle starts when the resident takes over, not at the last round that
// saw the client writing; a client that left 4 s after that round may still have a stop in flight.
#[tokio::test]
async fn the_settle_starts_when_the_writing_client_is_seen_gone() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(world.placed().is_empty(), "a maintaining client writes");
    // it leaves at 4 s; the resident's next idle round comes at 5 s
    world.held.set(false);
    clock.0.set(1_005_000.0);
    world.resident.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident")]);
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_007_100.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// review of 617a586463: a standing-down page told `client` (no policy yet) maintains; when the
// policy arrives and the resident takes over, it waits out the settle too.
#[tokio::test]
async fn takes_over_from_a_page_told_client_only_after_the_settle() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.take_input(Input::Joined);
    assert_eq!(world.writers(), vec![json!("client")]);
    clock.0.set(1_000_100.0);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(world.writers(), vec![json!("client"), json!("resident")]);
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// review of 617a586463: a stop taken while a write waits on the venue says `client` once that
// write settles (here at the 60 s answer deadline), not before: a page told earlier could place a
// stop beside the unanswered one. An aborted task (algo host dispose, router fence) says it at once.
#[tokio::test(start_paused = true)]
async fn a_stop_mid_send_says_client_once_the_write_settles_and_an_abort_at_once() {
    for abort in [false, true] {
        let world = world();
        world.venue.silent.set(true);
        let (venue, frames) = (world.venue.clone(), world.frames.clone());
        let writers = move || {
            frames
                .borrow()
                .iter()
                .filter(|frame| frame["d"]["op"] == "auto-stop-writer")
                .map(|frame| frame["d"]["data"]["autoStopWriter"].clone())
                .collect::<Vec<Value>>()
        };
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::task::LocalSet::new()
            .run_until(async move {
                let task = tokio::task::spawn_local(world.resident.run(rx));
                tx.send(Input::Deliver(Box::new(delivery(1, true))))
                    .unwrap();
                while venue.sent.borrow().is_empty() {
                    tokio::task::yield_now().await;
                }
                if abort {
                    task.abort();
                    let _ = task.await;
                } else {
                    tx.send(Input::Stop).unwrap();
                    for _ in 0..10 {
                        tokio::task::yield_now().await;
                    }
                    assert_eq!(writers(), vec![json!("resident")], "the write is pending");
                    tokio::time::sleep(WRITE_ANSWER + Duration::from_secs(1)).await;
                    task.abort();
                }
                assert_eq!(
                    writers(),
                    vec![json!("resident"), json!("client")],
                    "abort={abort}"
                );
            })
            .await;
    }
}

// shepherd on 617a586463: a client that maintains Auto SL itself (an older build) joining while a
// resident write waits hears "resident" until that write settles, then "client"; a stood-down page
// never sees "client" while the resident's stop is unanswered.
#[tokio::test(start_paused = true)]
async fn a_maintaining_joiner_mid_write_hears_resident_until_the_write_settles() {
    let world = world();
    world.venue.silent.set(true);
    let (venue, frames, held) = (
        world.venue.clone(),
        world.frames.clone(),
        world.held.clone(),
    );
    let writers = move || {
        frames
            .borrow()
            .iter()
            .filter(|frame| frame["d"]["op"] == "auto-stop-writer")
            .map(|frame| frame["d"]["data"]["autoStopWriter"].clone())
            .collect::<Vec<Value>>()
    };
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let task = tokio::task::spawn_local(world.resident.run(rx));
            tx.send(Input::Deliver(Box::new(delivery(1, true))))
                .unwrap();
            while venue.sent.borrow().is_empty() {
                tokio::task::yield_now().await;
            }
            // a maintaining client (no stand-down flag) joins while the placement is unanswered
            held.set(true);
            tx.send(Input::Joined).unwrap();
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(writers(), vec![json!("resident"), json!("resident")]);
            tokio::time::sleep(WRITE_ANSWER + Duration::from_secs(1)).await;
            assert_eq!(
                writers(),
                vec![json!("resident"), json!("resident"), json!("client")]
            );
            assert_eq!(
                venue.sent.borrow().len(),
                1,
                "no write after the client joined"
            );
            task.abort();
        })
        .await;
}

// lead on #4456: a holder leaving tells the resident at once (Input::Left), so it takes over and
// starts the settle then, not at the next idle round; the page was last seen in a round well over
// 2 s before it left, and the resident still waits the full settle from the departure.
#[tokio::test(start_paused = true)]
async fn a_departing_client_is_taken_over_at_once_and_after_the_settle() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let world = world();
    world.held.set(true);
    let (venue, frames, held, clock_in) = (
        world.venue.clone(),
        world.frames.clone(),
        world.held.clone(),
        clock.clone(),
    );
    let writers = move || {
        frames
            .borrow()
            .iter()
            .filter(|frame| frame["d"]["op"] == "auto-stop-writer")
            .map(|frame| frame["d"]["data"]["autoStopWriter"].clone())
            .collect::<Vec<Value>>()
    };
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let task = tokio::task::spawn_local(world.resident.run(rx));
            tx.send(Input::Deliver(Box::new(delivery(1, true))))
                .unwrap();
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(
                venue.sent.borrow().is_empty(),
                "a maintaining client writes"
            );
            // the page leaves 4 s after the round that last saw it
            clock_in.0.set(1_004_000.0);
            held.set(false);
            tx.send(Input::Left).unwrap();
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                writers(),
                vec![json!("resident")],
                "told at once, no idle wait"
            );
            assert!(venue.sent.borrow().is_empty(), "within the settle");
            clock_in.0.set(1_006_100.0);
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_eq!(
                venue.sent.borrow().len(),
                1,
                "writes once the settle passed"
            );
            task.abort();
        })
        .await;
    set_current(previous);
}

// reviews of 3ecdc784ad: `client` told outside a round (a maintaining joiner) makes the next
// takeover one, so it waits out the settle even though no round acted as the client.
#[tokio::test]
async fn a_client_told_outside_a_round_still_gets_the_settle() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.resident.deliver(&delivery(1, false));
    world.resident.round(true).await;
    // a maintaining client joins between rounds and is told `client`; it leaves again
    world.held.set(true);
    world.resident.take_input(Input::Joined);
    assert_eq!(world.writers(), vec![json!("resident"), json!("client")]);
    world.held.set(false);
    clock.0.set(1_000_100.0);
    world.resident.deliver(&delivery(2, true));
    world.resident.round(true).await;
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// reviews of 3ecdc784ad: a maintaining client that joins during a write hears `client` only after
// the write's hold is published, and one that then leaves at once still costs the settle.
#[tokio::test]
async fn a_client_joining_during_a_write_hears_client_after_the_hold_then_settles() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    let held = world.held.clone();
    *world.venue.after_send.borrow_mut() = Some(Box::new(move || held.set(true)));
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    let frames: Vec<String> = world
        .frames
        .borrow()
        .iter()
        .map(|frame| frame["d"]["op"].as_str().unwrap_or_default().to_owned())
        .collect();
    let owned = frames.iter().position(|op| op == "auto-stop-owned");
    let client = frames.iter().rposition(|op| op == "auto-stop-writer");
    assert_eq!(world.writers(), vec![json!("resident"), json!("client")]);
    assert!(
        owned.is_some_and(|owned| Some(owned) < client),
        "{frames:?}"
    );
    // the client leaves half a second later: the resident takes over only after the settle
    *world.venue.after_send.borrow_mut() = None;
    world.held.set(false);
    clock.0.set(1_000_500.0);
    world.venue.sent.borrow_mut().clear();
    world.resident.round(true).await;
    assert!(world.venue.sent.borrow().is_empty(), "within the settle");
    set_current(previous);
}

#[tokio::test]
async fn places_the_auto_stop_on_mark_where_the_venue_offers_it() {
    for (venue, source) in [
        ("bybit", Some(engine::StopTriggerType::MarkPrice)),
        ("blofin", Some(engine::StopTriggerType::MarkPrice)),
        ("apexomni", None),
        ("hyperliquid", None),
        ("kucoin", None),
    ] {
        let mut world = world();
        world.venue.store.borrow_mut().venue = venue.into();
        world.resident.deliver(&delivery(1, true));
        world.resident.round(true).await;
        let placed = world.placed();
        assert_eq!(placed.len(), 1, "{venue}: {:?}", world.venue.sent.borrow());
        assert_eq!(placed[0].sl_trigger_type, source, "{venue}");
        assert_eq!(placed[0].trigger_type, None, "{venue}");
        assert_eq!(placed[0].tp_trigger_type, None, "{venue}");
    }
}

// #4464 review: a maintaining page that joins and leaves inside one resident write (told
// "resident", since the write waits) may have placed its own stop: the resident waits out the
// settle before its next write, though it never stopped acting as the writer.
#[tokio::test]
async fn a_client_joining_and_leaving_inside_one_write_still_costs_the_settle() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.resident.deliver(&delivery(1, false));
    world.resident.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident")]);
    // a write waits; a maintaining page joins, is told "resident", and leaves before it settles
    world.resident.writing_out = true;
    world.held.set(true);
    world.resident.take_input(Input::Joined);
    world.held.set(false);
    world.resident.writing_out = false;
    world.resident.after_write();
    assert_eq!(world.writers(), vec![json!("resident"), json!("resident")]);
    clock.0.set(1_000_100.0);
    world.resident.deliver(&delivery(2, true));
    world.resident.round(true).await;
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// review of 576ad351d2: a client that maintains, held and released before the resident ever read
// it live (its join and leave both raced the resident's inputs), still costs the settle: the
// account counts every such hold.
#[tokio::test]
async fn a_maintaining_client_never_seen_live_still_costs_the_settle() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.resident.deliver(&delivery(1, false));
    world.resident.round(true).await;
    world.maintaining_holds.set(1);
    clock.0.set(1_000_100.0);
    world.resident.deliver(&delivery(2, true));
    world.resident.round(true).await;
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// TEAL-838: a maintaining client that held and left before the resident's first read still
// costs the settle: the count starts from zero, not from the first read.
#[tokio::test]
async fn a_maintaining_client_gone_before_the_first_read_still_costs_the_settle() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.maintaining_holds.set(1);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.resident.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

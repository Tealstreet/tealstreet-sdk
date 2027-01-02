// The protected signer store is Linux-only, so tests that need it are Linux-only too.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
use super::*;
use safe_cex_algos::{Change, CommandFuture};
use safe_cex_engine::engine::CommandId;
use safe_cex_engine::error::{Partial, VenueError};
use safe_cex_engine::model::{Loaded, Ticker};
use std::cell::{Ref, RefCell};

const ACCOUNT: &str = "main";
const SYMBOL: &str = "BTCUSDT";

/// Hears an ask for the orders list.
type Refresh = Box<dyn Fn(&Command)>;

/// How the venue answers a command.
type Answer = Box<dyn Fn(&Command) -> Result<String, VenueError>>;

/// An account that records every command; a placement gets one id unless `answer` says otherwise.
struct Venue {
    /// Itself, for a command whose authority is read once it is awaited.
    me: std::rc::Weak<Venue>,
    store: RefCell<AlgoStore>,
    sent: RefCell<Vec<Command>>,
    next: Cell<CommandId>,
    answer: RefCell<Option<Answer>>,
    /// Runs after each command is recorded (a client attaching mid-round).
    after_send: RefCell<Option<Box<dyn Fn()>>>,
    /// Answers wait for it.
    settles: RefCell<Option<Rc<tokio::sync::Notify>>>,
    /// Never answers: a command whose answer is lost.
    silent: Cell<bool>,
    /// The venue's engine cannot fence its writes, so it refuses each of the resident's.
    unfenced: Cell<bool>,
    /// Runs on each ask for Coinbase's orders list, which is no write and is not in `sent`.
    on_refresh: RefCell<Option<Refresh>>,
    refreshes: Cell<usize>,
    /// Store reads, for the idle cost measurement.
    reads: Cell<usize>,
    /// The venue has a `readPositions` command.
    fresh_positions: Cell<bool>,
    /// An attached stop starts only once its entry has filled whole (TEAL-1292).
    late_stops: Cell<bool>,
    subscribers: RefCell<Vec<mpsc::UnboundedSender<Change>>>,
    /// How the venue answers an orders read, and the tokens asked for (TEAL-1002).
    orders_read: Cell<ReadAnswer>,
    asked: RefCell<Vec<String>>,
    /// Rows the next covering read brings in: what the store had not shown.
    unseen: RefCell<Vec<engine::Order>>,
    /// The warnings sent to clients.
    warned: RefCell<Vec<String>>,
}

/// How the fixture answers an orders read.
#[derive(Clone, Copy, PartialEq)]
enum ReadAnswer {
    /// It lands at once: the store holds its rows and cover.
    Covers,
    Hangs,
    Refused,
    /// The venue's engine cannot prove a read (`Venue::refreshes_orders` false).
    Unsupported,
    /// It lands, and an order row changing anywhere withdraws its cover before the next pass.
    Withdrawn,
}

impl Venue {
    /// A read asked for under `token` lands: its rows and its cover, in one store change.
    fn cover(&self, symbols: Option<Vec<String>>, token: String) {
        {
            let mut store = self.store.borrow_mut();
            store.orders.append(&mut self.unseen.borrow_mut());
            store
                .orders_read_covers
                .push(OrdersReadCover { token, symbols });
        }
        self.subscribers.borrow_mut().retain(|tx| {
            tx.send(Change {
                orders_read: true,
                ..Change::default()
            })
            .is_ok()
        });
    }

    /// The latest read asked for lands.
    fn cover_last(&self) {
        let token = self.asked.borrow().last().expect("a read").clone();
        self.cover(Some(vec![SYMBOL.into()]), token);
    }

    /// A round, and the one the cover of a read it asked for wakes.
    async fn round(&self, resident: &mut Resident, woken: bool) {
        let asked = self.asked.borrow().len();
        resident.round(woken).await;
        if self.asked.borrow().len() > asked && self.orders_read.get() == ReadAnswer::Covers {
            resident.round(true).await;
        }
    }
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
        // elsewhere the resident asks for a lost stop's list, which its test reads in `sent`
        if self.store.borrow().venue == "coinbase"
            && matches!(
                &command,
                Command::Venue {
                    action: VenueAction::RefreshOrders { .. },
                    ..
                }
            )
        {
            self.refreshes.set(self.refreshes.get() + 1);
            if let Some(refresh) = self.on_refresh.borrow().as_ref() {
                refresh(&command);
            }
            return Box::pin(async { Ok("null".to_owned()) });
        }
        if let Command::Venue {
            action: VenueAction::RefreshOrdersWithToken { symbols, token },
            ..
        } = command
        {
            self.asked.borrow_mut().push(token.clone());
            return match self.orders_read.get() {
                ReadAnswer::Covers => {
                    self.cover(symbols, token);
                    Box::pin(async { Ok("null".to_owned()) })
                }
                ReadAnswer::Unsupported => Box::pin(async {
                    Err(refusal(Some(Outcome::NotSent), &[]).kind(ErrorKind::Unsupported))
                }),
                ReadAnswer::Withdrawn => {
                    self.cover(symbols, token);
                    self.store.borrow_mut().orders_read_covers.clear();
                    Box::pin(async { Ok("null".to_owned()) })
                }
                ReadAnswer::Hangs => Box::pin(async { Ok("null".to_owned()) }),
                ReadAnswer::Refused => {
                    Box::pin(async { Err(refusal(Some(Outcome::NotSent), &[])) })
                }
            };
        }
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
        let settles = self.settles.borrow().clone();
        Box::pin(async move {
            if let Some(settles) = settles {
                settles.notified().await;
            }
            reply
        })
    }
    fn fences_commands(&self) -> bool {
        !self.unfenced.get()
    }
    fn command_with_authority(
        &self,
        command: Command,
        authority: safe_cex_algos::CommandAuthority,
    ) -> CommandFuture {
        // read once the write is awaited, as the engine reads it after the command is queued:
        // the admission step that queues it holds the locks a real authority takes
        let me = self.me.clone();
        Box::pin(async move {
            let venue = me.upgrade().expect("the fixture's venue");
            match authority() {
                Some(_guard) => venue.command(command).await,
                None => Err(VenueError::new("authority ended").outcome(Outcome::NotSent)),
            }
        })
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            fresh_positions: self.fresh_positions.get(),
            attached_stop_starts_when_whole: self.late_stops.get(),
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    fn emit(&self, op: &str, data: String) {
        assert_eq!(op, "warning");
        let text = serde_json::from_str(&data).expect("a notice is a JSON string");
        self.warned.borrow_mut().push(text);
    }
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
    Rc::new_cyclic(|me| Venue {
        me: me.clone(),
        store: RefCell::new(long_store()),
        sent: RefCell::default(),
        next: Cell::new(0),
        answer: RefCell::default(),
        after_send: RefCell::default(),
        settles: RefCell::default(),
        silent: Cell::new(false),
        unfenced: Cell::new(false),
        on_refresh: RefCell::default(),
        refreshes: Cell::new(0),
        reads: Cell::new(0),
        fresh_positions: Cell::new(false),
        late_stops: Cell::new(false),
        subscribers: RefCell::default(),
        orders_read: Cell::new(ReadAnswer::Covers),
        asked: RefCell::default(),
        unseen: RefCell::default(),
        warned: RefCell::default(),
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
        positions_stale: false,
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
    /// The account's private connection is up.
    private_live: Rc<Cell<bool>>,
    /// The holding client said it stands its maintainer down (TEAL-838).
    stands_down: Rc<Cell<bool>>,
    /// Holds ever recorded for a client that maintains (`Presence::maintaining_holds`).
    maintaining_holds: Arc<std::sync::atomic::AtomicU64>,
    stopped: Rc<Cell<bool>>,
    frames: Rc<RefCell<Vec<Value>>>,
    /// Command ids the resident marked as its own on the port.
    marked: Rc<RefCell<Vec<CommandId>>>,
    /// The `risk.*` event bodies it sent (TEAL-984).
    risk: Rc<RefCell<Vec<AccountBody>>>,
    /// The account's private connection is up.
    connected: Rc<Cell<bool>>,
}

fn world() -> World {
    world_holding(Holds::default())
}

/// The fixture whose resident shares `holds`, as a rebuilt account's does.
fn world_holding(holds: Holds) -> World {
    let delegated = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let delivered = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let maintaining_holds = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut world = world_gated_counting(
        Gate {
            may_write: {
                let delegated = delegated.clone();
                Arc::new(move || delegated.load(std::sync::atomic::Ordering::SeqCst))
            },
            admit: {
                let (delegated, delivered, holds) = (
                    delegated.clone(),
                    delivered.clone(),
                    maintaining_holds.clone(),
                );
                Arc::new(move |revision, maintaining, enqueue| {
                    (delegated.load(std::sync::atomic::Ordering::SeqCst)
                        && delivered.load(std::sync::atomic::Ordering::SeqCst) <= revision
                        && holds.load(std::sync::atomic::Ordering::SeqCst) <= maintaining)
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
            authority: crate::resident_auto_stop::authorizing(),
            holds,
        },
        maintaining_holds,
    );
    world.delegated = delegated;
    world.delivered = delivered;
    world
}

/// The fixture under a caller's gate, so registry tests can drive a real account's gate.
fn world_gated(gate: Gate) -> World {
    world_gated_counting(gate, Arc::default())
}

/// `world_gated` whose clients' maintaining holds are counted in `maintaining_holds`.
fn world_gated_counting(gate: Gate, maintaining_holds: Arc<std::sync::atomic::AtomicU64>) -> World {
    let counted = maintaining_holds.clone();
    let mut world = world_reading(
        gate,
        Box::new(move || counted.load(std::sync::atomic::Ordering::SeqCst)),
    );
    world.maintaining_holds = maintaining_holds;
    world
}

/// `world_gated` reading its clients' maintaining holds from `maintaining`: a real account's
/// count, where its gate compares against it.
fn world_reading(gate: Gate, maintaining: Box<dyn Fn() -> u64>) -> World {
    let venue = venue();
    let held = Rc::new(Cell::new(false));
    let stands_down = Rc::new(Cell::new(false));
    let private_live = Rc::new(Cell::new(true));
    let frames = Rc::new(RefCell::new(Vec::new()));
    let stopped = Rc::new(Cell::new(false));
    let marked = Rc::new(RefCell::new(Vec::new()));
    let risk = Rc::new(RefCell::new(Vec::new()));
    let connected = Rc::new(Cell::new(true));
    let resident = Resident::new(
        venue.clone(),
        ACCOUNT,
        "user-1",
        gate,
        {
            let (held, stands_down) = (held.clone(), stands_down.clone());
            Box::new(move || Presence {
                live: held.get(),
                writing: held.get() && !stands_down.get(),
                maintaining_holds: maintaining(),
            })
        },
        {
            let private_live = private_live.clone();
            Box::new(move || private_live.get())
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
            Box::new(move |id| {
                marked.borrow_mut().push(id);
                Box::new(()) as Mark
            })
        },
        Some(Box::new(|| Box::pin(async { true }))),
        {
            let risk = risk.clone();
            Box::new(move |body| risk.borrow_mut().push(body))
        },
        {
            let connected = connected.clone();
            Box::new(move || Connection {
                connected: connected.get(),
                closes: 0,
            })
        },
    );
    World {
        venue,
        resident,
        delegated: Arc::default(),
        delivered: Arc::default(),
        held,
        private_live,
        stands_down,
        maintaining_holds: Arc::default(),
        stopped,
        frames,
        marked,
        risk,
        connected,
    }
}

/// How many stops a resident under `gate` places for the fixture's long once a policy arrives
/// and no client holds the account, reading its clients' maintaining holds from `maintaining`:
/// a real account counts its parked holder's, so it rounds again once that settle has passed.
pub(crate) async fn placements_under(gate: Gate, maintaining: impl Fn() -> u64 + 'static) -> usize {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world_reading(gate, Box::new(maintaining));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    clock.set(1_000_000.0 + TAKEOVER_SETTLE.as_millis() as f64 + 200.0);
    world.round(true).await;
    world.venue.sent.borrow().len()
}

impl World {
    async fn round(&mut self, woken: bool) {
        self.venue.round(&mut self.resident, woken).await;
    }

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
            executor::now_ms(),
            resident.coverage,
            &mut resident.failed,
        );
    }

    fn writes(&self) -> Vec<&'static str> {
        self.venue
            .sent
            .borrow()
            .iter()
            .filter_map(|command| match command {
                Command::PlaceOrders { .. } => Some("place"),
                Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                    Some("cancel")
                }
                // a read, not a write
                Command::Venue {
                    action: VenueAction::RefreshOrders { .. } | VenueAction::ReadTicker { .. },
                    ..
                } => None,
                _ => Some("amend"),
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
        self.round(false).await;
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
    world.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
    assert!(world.writers().is_empty());
}

#[tokio::test]
async fn places_the_missing_auto_stop_once_the_policy_arrives_and_no_client_holds() {
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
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

/// The fixture's resident telling `outbox` which stops it places.
fn telling(world: World, outbox: &std::sync::Arc<crate::event_link::Outbox>) -> World {
    let teller = crate::event_link::CoverTeller::new(outbox.clone(), "user-1");
    World {
        resident: world.resident.telling(Some(teller)),
        ..world
    }
}

fn delivery_known_as(lease: &str, revision: u64, auto_stop_loss: bool) -> Delivery {
    Delivery {
        lease: Some(lease.to_owned()),
        ..delivery(revision, auto_stop_loss)
    }
}

// TEAL-1248: a page that never attaches to this box hears which stops it places, and may have had one
// on its way when that starts
#[tokio::test]
async fn says_which_stops_it_places_and_settles_before_its_first() {
    let clock = ClockGuard::at(1_000_000.0);
    let outbox = crate::event_link::Outbox::new("box-1");
    let mut world = telling(world(), &outbox);
    world.round(true).await;
    assert!(outbox.said_covers().is_empty(), "no policy yet");
    let covers = vec![("asl:one".to_owned(), vec![StopCover::AutoStop])];
    world
        .resident
        .deliver(&delivery_known_as("asl:one", 1, true));
    world.round(true).await;
    assert_eq!(outbox.said_covers(), covers);
    assert!(world.placed().is_empty(), "it says so first");
    clock.set(1_000_000.0 + TAKEOVER_SETTLE.as_millis() as f64 + 200.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);

    // an older client's report names no key: the one known stays
    world.resident.deliver(&delivery(2, true));
    world.round(true).await;
    assert_eq!(outbox.said_covers(), covers);
    // Auto SL off places none, so it covers none
    world.resident.deliver(&delivery(3, false));
    world.round(true).await;
    assert!(outbox.said_covers().is_empty());
    world.resident.deliver(&delivery(4, true));
    world.round(true).await;
    assert_eq!(outbox.said_covers(), covers);
    // a client that maintains took it back
    world.held.set(true);
    world.round(false).await;
    assert!(outbox.said_covers().is_empty());
    world.held.set(false);
    world.round(false).await;
    assert_eq!(outbox.said_covers(), covers);
    drop(world);
    assert!(outbox.said_covers().is_empty(), "nor once it is gone");
}

// TEAL-1292, TEAL-1248: where a partly filled entry's own stop does not work, the resident gives that part
// one with Auto SL on or off, and says so. While it cannot, a page that does is left to it.
#[tokio::test]
async fn says_it_places_the_filled_parts_stops_with_auto_stop_on_and_off() {
    for on in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let outbox = crate::event_link::Outbox::new("box-1");
        let mut world = telling(world(), &outbox);
        world.venue.late_stops.set(true);
        world.resident.deliver(&delivery_known_as("asl:one", 1, on));
        world.round(true).await;
        let covers = match on {
            true => vec![StopCover::AutoStop, StopCover::FilledPart],
            false => vec![StopCover::FilledPart],
        };
        let said = vec![("asl:one".to_owned(), covers.clone())];
        assert_eq!(outbox.said_covers(), said, "on {on}");

        set_orders_stale(&world, true);
        world.round(true).await;
        clock.set(1_000_100.0 + COVER_KEPT_MS);
        world.round(true).await;
        assert!(outbox.said_covers().is_empty(), "on {on}");
        hear_page(&outbox, &covers, 8_000);
        world.round(true).await;
        assert!(world.resident.yielding, "on {on}");
        set_orders_stale(&world, false);
        world.round(true).await;
        assert_eq!(outbox.said_covers(), said, "on {on}");
    }
}

#[tokio::test]
async fn a_page_that_covers_filled_parts_keeps_the_resident_from_them() {
    let clock = ClockGuard::at(1_000_000.0);
    let outbox = crate::event_link::Outbox::new("box-1");
    let mut world = telling(world(), &outbox);
    part_due(&world, false, None);
    set_orders_stale(&world, true);
    world
        .resident
        .deliver(&delivery_known_as("asl:one", 1, false));
    world.round(true).await;
    clock.set(1_000_100.0 + COVER_KEPT_MS);
    world.round(true).await;
    hear_page(&outbox, &[StopCover::FilledPart], 60_000);
    for step in 1..4 {
        clock.set(1_000_100.0 + COVER_KEPT_MS + 5_000.0 * f64::from(step));
        world.round(true).await;
    }
    assert_eq!(covers(&world), 0);
}

/// The hub's answer while the resident cannot place: what the page holding the lease places.
fn hear_page(outbox: &crate::event_link::Outbox, covers: &[StopCover], expires_in_ms: u64) {
    let page = tealstreet_events::v1::StopPage {
        owner: "user-1".to_owned(),
        lease: "asl:one".to_owned(),
        covers: covers.to_vec(),
        expires_in_ms,
    };
    outbox.hear_pages(vec![page], tokio::time::Instant::now());
}

/// The fixture telling `outbox` its stops under `asl:one`, its order list out of date from the start.
fn waiting_world(outbox: &std::sync::Arc<crate::event_link::Outbox>) -> World {
    let mut world = telling(world(), outbox);
    set_orders_stale(&world, true);
    world
        .resident
        .deliver(&delivery_known_as("asl:one", 1, true));
    world
}

/// The stop a page on another device placed, as the venue lists it: Bybit's whole stop in the position's
/// slot, or a sized one with the page's tag where a venue keeps it.
fn page_stop(venue: &str) -> engine::Order {
    let mut stop = full_stop_at("page-1", 59_000.0);
    if venue == "bybit" {
        stop.extra.get_or_insert_default().stop_scope = Some(engine::StopScope::Position);
    } else {
        stop.amount = 0.1;
        stop.remaining = 0.1;
        stop.client_order_id = auto_stop_tag(venue, 0.1, 100.0);
    }
    stop
}

fn set_orders_stale(world: &World, stale: bool) {
    let mut store = world.venue.store.borrow_mut();
    store.loaded.as_mut().unwrap().orders_stale = stale;
}

// TEAL-1248: a gap a reconnect leaves never flips who places the stops
#[tokio::test]
async fn a_short_wait_for_a_current_list_keeps_the_cover() {
    let clock = ClockGuard::at(1_000_000.0);
    let outbox = crate::event_link::Outbox::new("box-1");
    let mut world = waiting_world(&outbox);
    world.round(true).await;
    clock.set(1_000_000.0 + COVER_KEPT_MS - 100.0);
    world.round(true).await;
    assert_eq!(outbox.said_covers().len(), 1);
    assert!(outbox.asked_pages().is_empty());
    assert!(world.placed().is_empty());
    set_orders_stale(&world, false);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    clock.set(1_000_000.0 + COVER_KEPT_MS + 100.0);
    world.round(false).await;
    assert_eq!(outbox.said_covers().len(), 1, "that wait is over");
}

#[tokio::test]
async fn a_long_wait_drops_the_cover_and_the_pages_stop_is_the_one_left() {
    for venue in ["bybit", "bitget"] {
        let clock = ClockGuard::at(1_000_000.0);
        let outbox = crate::event_link::Outbox::new("box-1");
        let mut world = waiting_world(&outbox);
        world.venue.store.borrow_mut().venue = venue.into();
        world.round(true).await;
        let due = world.resident.cover_due(1_000_000.0);
        assert_eq!(due, Some(1_000_000.0 + COVER_KEPT_MS), "it wakes for it");
        clock.set(1_000_000.0 + COVER_KEPT_MS);
        world.round(false).await;
        assert!(outbox.said_covers().is_empty());
        assert_eq!(outbox.asked_pages(), ["asl:one"]);
        // the page takes over and places its stop
        hear_page(&outbox, &[StopCover::AutoStop], 8_000);
        clock.set(1_010_000.0);
        world.round(true).await;
        assert!(world.resident.yielding);
        let stop = page_stop(venue);
        world.venue.store.borrow_mut().orders.push(stop);
        // the list is current again: the resident says so first, and settles
        set_orders_stale(&world, false);
        world.round(true).await;
        assert_eq!(outbox.said_covers().len(), 1);
        assert!(world.writes().is_empty(), "{:?}", world.writes());
        for step in 1..5 {
            clock.set(1_010_000.0 + 5_000.0 * f64::from(step));
            world.round(true).await;
        }
        let writes = world.writes();
        assert!(
            !writes.contains(&"place") && !writes.contains(&"cancel"),
            "{venue}: the page's stop is the only one ({writes:?})"
        );
    }
}

// With no page open the server places as soon as it can. The control hears nothing from the hub, so
// a page it cannot see may have a stop on its way.
#[tokio::test]
async fn after_a_long_wait_with_no_page_open_it_places_at_once() {
    for hub_answers in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let outbox = crate::event_link::Outbox::new("box-1");
        let mut world = waiting_world(&outbox);
        world.round(true).await;
        clock.set(1_020_000.0);
        world.round(false).await;
        assert_eq!(outbox.asked_pages(), ["asl:one"]);
        if hub_answers {
            hear_page(&outbox, &[], 0);
        }
        set_orders_stale(&world, false);
        world.round(true).await;
        assert_eq!(outbox.said_covers().len(), 1);
        assert_eq!(world.placed().len(), usize::from(hub_answers));
        clock.set(1_022_100.0);
        world.round(true).await;
        assert_eq!(world.placed().len(), 1);
    }
}

#[tokio::test]
async fn a_refused_placement_drops_the_cover_and_is_tried_until_a_page_places() {
    let clock = ClockGuard::at(1_000_000.0);
    let outbox = crate::event_link::Outbox::new("box-1");
    let mut world = telling(world(), &outbox);
    *world.venue.answer.borrow_mut() = Some(refused_answer());
    world
        .resident
        .deliver(&delivery_known_as("asl:one", 1, true));
    world.round(true).await;
    clock.set(1_002_100.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    world.round(false).await;
    assert!(outbox.said_covers().is_empty());
    assert_eq!(outbox.asked_pages(), ["asl:one"]);
    // no page places them, or the one there does not say so: it keeps trying
    hear_page(&outbox, &[], 8_000);
    clock.set(1_200_000.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 2);
    // a page does: it writes nothing more
    hear_page(&outbox, &[StopCover::AutoStop], 8_000);
    clock.set(1_400_000.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 2);
    // that page is gone, and may have had a stop on its way
    hear_page(&outbox, &[], 0);
    *world.venue.answer.borrow_mut() = None;
    world.round(false).await;
    assert_eq!(world.placed().len(), 2);
    clock.set(1_402_200.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 3);
    world.round(false).await;
    assert_eq!(outbox.said_covers().len(), 1, "it places them again");
}

// A rate limit, the venue's or the engine's own, passes by itself: a burst never flips the maintainer.
#[tokio::test]
async fn rate_limited_placements_keep_the_cover_for_its_eight_seconds() {
    for outcome in [Outcome::Rejected, Outcome::NotSent] {
        let clock = ClockGuard::at(1_000_000.0);
        let outbox = crate::event_link::Outbox::new("box-1");
        let mut world = telling(world(), &outbox);
        *world.venue.answer.borrow_mut() = Some(Box::new(move |_| {
            Err(refusal(Some(outcome), &[]).kind(ErrorKind::RateLimited))
        }));
        world
            .resident
            .deliver(&delivery_known_as("asl:one", 1, true));
        world.round(true).await;
        for step in 0..8 {
            clock.set(1_002_100.0 + 1_000.0 * f64::from(step));
            world.round(true).await;
            world.round(false).await;
            assert!(!world.placed().is_empty());
            assert_eq!(outbox.said_covers().len(), 1, "{outcome:?} {step}");
            assert!(outbox.asked_pages().is_empty());
        }
        clock.set(1_002_100.0 + COVER_KEPT_MS);
        world.round(false).await;
        assert!(outbox.said_covers().is_empty(), "{outcome:?}");
        assert_eq!(outbox.asked_pages(), ["asl:one"]);
    }
}

fn set_positions_stale(world: &World, stale: bool) {
    let mut store = world.venue.store.borrow_mut();
    store.loaded.as_mut().unwrap().positions_stale = stale;
}

// The stream is down: any list out of date counts, also where the resident still plans on it.
#[tokio::test]
async fn any_list_out_of_date_for_eight_seconds_drops_the_cover() {
    for (coverage, positions) in [
        (OrderCoverage::Current, true),
        (OrderCoverage::Loaded, true),
        (OrderCoverage::Loaded, false),
    ] {
        let clock = ClockGuard::at(1_000_000.0);
        let outbox = crate::event_link::Outbox::new("box-1");
        let mut world = telling(world(), &outbox);
        world.resident.coverage = coverage;
        if coverage == OrderCoverage::Loaded {
            world.resident.check_order_view = None;
        }
        world.venue.store.borrow_mut().positions.clear();
        world
            .resident
            .deliver(&delivery_known_as("asl:one", 1, true));
        world.round(true).await;
        clock.set(1_010_000.0);
        world.round(false).await;
        assert_eq!(outbox.said_covers().len(), 1, "control: lists are current");
        if positions {
            set_positions_stale(&world, true);
        } else {
            set_orders_stale(&world, true);
        }
        world.round(false).await;
        clock.set(1_010_000.0 + COVER_KEPT_MS - 100.0);
        world.round(false).await;
        assert_eq!(outbox.said_covers().len(), 1);
        clock.set(1_010_000.0 + COVER_KEPT_MS);
        world.round(false).await;
        assert!(outbox.said_covers().is_empty());
        assert_eq!(outbox.asked_pages(), ["asl:one"]);
    }
}

// Only a page can see a position opened while the stream is down. The control has no page.
#[tokio::test]
async fn a_position_opened_elsewhere_while_blind_gets_its_stop_from_the_page() {
    for (venue, page_open) in [
        ("bybit", true),
        ("bitget", true),
        ("bybit", false),
        ("bitget", false),
    ] {
        let clock = ClockGuard::at(1_000_000.0);
        let outbox = crate::event_link::Outbox::new("box-1");
        let mut world = telling(world(), &outbox);
        world.venue.store.borrow_mut().venue = venue.into();
        let position = world.venue.store.borrow_mut().positions.remove(0);
        set_positions_stale(&world, true);
        world
            .resident
            .deliver(&delivery_known_as("asl:one", 1, true));
        world.round(true).await;
        clock.set(1_000_000.0 + COVER_KEPT_MS);
        world.round(false).await;
        assert_eq!(outbox.asked_pages(), ["asl:one"]);
        if page_open {
            hear_page(&outbox, &[StopCover::AutoStop], 8_000);
            world.round(false).await;
            assert!(world.resident.yielding);
            let stop = page_stop(venue);
            world.venue.store.borrow_mut().orders.push(stop);
        }
        world.venue.store.borrow_mut().positions.push(position);
        set_positions_stale(&world, false);
        for step in 2..6 {
            clock.set(1_000_000.0 + 5_000.0 * f64::from(step));
            world.round(true).await;
        }
        assert_eq!(outbox.said_covers().len(), 1);
        let writes = world.writes();
        let places = writes.iter().filter(|write| **write == "place").count();
        assert_eq!(places, usize::from(!page_open), "{venue} {writes:?}");
        assert!(!writes.contains(&"cancel"), "{venue} {writes:?}");
    }
}

#[tokio::test]
async fn an_unknown_placement_keeps_the_cover_until_a_read_settles_it() {
    use engine::OrderStatus::Open;
    let clock = ClockGuard::at(1_000_000.0);
    let outbox = crate::event_link::Outbox::new("box-1");
    let mut world = telling(world_on("bitget", unknown_answer()), &outbox);
    world
        .resident
        .deliver(&delivery_known_as("asl:one", 2, true));
    world.round(true).await;
    clock.set(1_002_100.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    clock.set(1_002_100.0 + COVER_KEPT_MS - 100.0);
    world.round(false).await;
    assert_eq!(outbox.said_covers().len(), 1);
    clock.set(1_002_100.0 + COVER_KEPT_MS);
    world.round(false).await;
    assert!(outbox.said_covers().is_empty());
    // it rested after all
    let tag = world.placed()[0].client_order_id.clone();
    let row = placed_row(&world, "v-1", tag, Open);
    world.venue.store.borrow_mut().orders = vec![row];
    world.round(true).await;
    assert_eq!(outbox.said_covers().len(), 1);
    assert_eq!(world.placed().len(), 1);
}

// Coinbase US futures enforce no reduce-only, and a page takes the resident's untagged stop for the trader's:
// it never cancels it, so the resident still does once nothing is behind it.
#[tokio::test]
async fn while_a_page_places_the_stops_only_its_own_orphan_is_cancelled() {
    const OTHER: &str = "ETHUSDT";
    for (venue, closed, fresh, cancels) in [
        ("coinbase", true, true, true),
        ("coinbase", false, true, false),
        ("coinbase", true, false, false),
        ("bybit", true, true, false),
    ] {
        let case = format!("{venue} closed {closed} fresh {fresh}");
        let clock = ClockGuard::at(1_000_000.0);
        let outbox = crate::event_link::Outbox::new("box-1");
        let mut world = telling(world(), &outbox);
        world.venue.store.borrow_mut().venue = venue.into();
        world
            .resident
            .deliver(&delivery_known_as("asl:one", 1, true));
        world.round(true).await;
        clock.set(1_002_100.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place"], "{case}");
        // it rests beside one of the trader's
        let own = placed_row(&world, "auto-1", None, engine::OrderStatus::Open);
        let trader = engine::Order {
            id: "trader-1".into(),
            price: 50_000.0,
            ..own.clone()
        };
        {
            let mut store = world.venue.store.borrow_mut();
            store.orders = vec![own, trader];
            store.account_orders_read_at = Some(1_002_500.0);
            let other = engine::Position {
                id: format!("{OTHER}:long"),
                symbol: OTHER.into(),
                ..store.positions[0].clone()
            };
            store.positions.push(other);
        }
        clock.set(1_003_000.0);
        world.round(true).await;
        assert_eq!(world.resident.held().confirmed().len(), 1, "{case}");
        // the other side's stop is refused, and a page places the account's stops
        let refused = (OTHER.to_owned(), true);
        let resident = &mut world.resident;
        resident.failed.insert(refused.clone(), BTreeSet::new());
        resident.unplaced.insert(refused, 1_003_000.0);
        world.round(false).await;
        assert_eq!(outbox.asked_pages(), ["asl:one"], "{case}");
        hear_page(&outbox, &[StopCover::AutoStop], 8_000);
        let before = world.writes().len();
        if closed {
            let mut store = world.venue.store.borrow_mut();
            store.positions.retain(|position| position.symbol != SYMBOL);
        }
        for step in 1..6 {
            clock.set(1_003_000.0 + 3_000.0 * f64::from(step));
            world.round(true).await;
            assert!(world.resident.yielding, "{case}");
            if step == 1 {
                assert_eq!(
                    world.writes().len(),
                    before,
                    "{case}: not on the list it has"
                );
            }
            if fresh {
                let mut store = world.venue.store.borrow_mut();
                store.positions_undated += 1;
                store.account_orders_read_at = Some(executor::now_ms() + 1.0);
            }
        }
        let sent = world.venue.sent.borrow();
        let cancelled: BTreeSet<String> = sent
            .iter()
            .flat_map(|command| match command {
                Command::CancelOrders { ids, .. } => ids.clone(),
                Command::CancelOrdersWithSymbols { orders, .. } => {
                    orders.iter().map(|order| order.id.clone()).collect()
                }
                _ => Vec::new(),
            })
            .collect();
        let expected: &[&str] = if cancels { &["auto-1"] } else { &[] };
        assert!(cancelled.iter().eq(expected), "{case}: {cancelled:?}");
        drop(sent);
        let added = &world.writes()[before..];
        assert!(
            added.iter().all(|write| *write == "cancel"),
            "{case}: {added:?}"
        );
    }
}

// The round that waits for the answer says nothing itself
#[tokio::test(start_paused = true)]
async fn an_unanswered_placement_drops_the_cover_while_it_waits() {
    let clock = ClockGuard::at(1_000_000.0);
    let outbox = crate::event_link::Outbox::new("box-1");
    let mut world = telling(world(), &outbox);
    world.venue.silent.set(true);
    world
        .resident
        .deliver(&delivery_known_as("asl:one", 1, true));
    world.round(true).await;
    clock.set(1_002_100.0);
    let round = world.round(true);
    tokio::pin!(round);
    let within = Duration::from_secs(7);
    assert!(tokio::time::timeout(within, &mut round).await.is_err());
    assert_eq!(outbox.said_covers().len(), 1);
    let within = Duration::from_secs(2);
    assert!(tokio::time::timeout(within, &mut round).await.is_err());
    assert!(outbox.said_covers().is_empty());
    assert_eq!(outbox.asked_pages(), ["asl:one"]);
}

// Control: no client named the account's key, so no page can be told and none is waited for.
#[tokio::test]
async fn without_the_accounts_key_it_says_nothing_and_places_at_once() {
    let outbox = crate::event_link::Outbox::new("box-1");
    let mut world = telling(world(), &outbox);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(outbox.said_covers().is_empty());
    assert_eq!(world.placed().len(), 1);
}

#[tokio::test]
async fn leaves_auto_stop_off_accounts_alone() {
    let mut world = world();
    world.resident.deliver(&delivery(1, false));
    world.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
}

#[tokio::test]
async fn business_gap_waits_for_current_orders_before_resident_writes() {
    let mut world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        store.venue = "okx".into();
        store.loaded.as_mut().unwrap().orders_stale = true;
    }
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(
        world.placed().is_empty(),
        "the stale book can omit an existing stop"
    );
    assert_eq!(world.writers(), vec![json!("resident")]);
    assert!(!world.resident.wakes(&Change::default()));

    world
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .orders_stale = false;
    assert!(
        world.resident.wakes(&Change::default()),
        "freshness alone wakes the round"
    );
    world.round(true).await;
    assert_eq!(
        world.placed().len(),
        1,
        "the current empty list permits placement"
    );
}

#[tokio::test]
async fn a_gap_during_a_resident_send_waits_for_a_freshness_only_frame() {
    let mut world = world();
    let venue = Rc::downgrade(&world.venue);
    world.venue.after_send.replace(Some(Box::new(move || {
        let venue = venue.upgrade().unwrap();
        venue
            .store
            .borrow_mut()
            .loaded
            .as_mut()
            .unwrap()
            .orders_stale = true;
    })));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    assert!(world.resident.waiting_for_orders.is_some());
    assert!(!world.resident.wakes(&Change::default()));

    world
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .orders_stale = false;
    assert!(world.resident.wakes(&Change::default()));
    world.venue.after_send.take();
    world.round(true).await;
    assert_eq!(
        world.placed().len(),
        1,
        "the acknowledged stop still holds its side"
    );
}

#[tokio::test]
async fn yields_while_a_client_holds_the_account() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
    assert!(
        world.writers().is_empty(),
        "never the writer, so nothing changed"
    );

    // the last client left: the resident says it writes at once, and writes once a placement
    // that client had in flight has had the takeover settle to show
    world.held.set(false);
    world.round(false).await;
    assert!(world.placed().is_empty());
    clock.0.set(1_002_100.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    world.held.set(true);
    world.round(true).await;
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
    world.round(true).await;
    assert_eq!(
        world.placed().len(),
        1,
        "a standing-down client is no writer"
    );
    assert_eq!(world.writers(), vec![json!("resident")]);
    // it still hears the holds record, like any live holder
    world.resident.take_input(Input::Joined);
    world.round(false).await;
    assert_eq!(world.writers(), vec![json!("resident"), json!("resident")]);
}

#[tokio::test]
async fn a_joiner_hears_the_writer_even_when_it_did_not_change() {
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident")]);
    world.round(false).await;
    assert_eq!(
        world.writers(),
        vec![json!("resident")],
        "no join, no resend"
    );
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.take_input(Input::Joined);
    world.round(false).await;
    assert_eq!(world.writers(), vec![json!("resident"), json!("resident")]);
    assert_eq!(world.placed().len(), 1);
}

#[tokio::test]
async fn yields_when_a_client_that_maintains_joins_beside_one_that_stands_down() {
    let mut world = world();
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    // an older build attaches: it maintains, so the resident yields and says so
    world.stands_down.set(false);
    world.resident.take_input(Input::Joined);
    world.round(true).await;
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
    world.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    world
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    clock.0.set(1_030_000.0);
    world.round(true).await;
    let settled = world.venue.sent.borrow().len();
    assert_eq!(settled, 1, "{:?}", world.venue.sent.borrow());

    // the LOCAL page's tighten lands: the stop sits 300 closer to the market
    world.venue.store.borrow_mut().orders[0].price = trigger + 300.0;
    for at in [1_031_000.0, 1_038_000.0, 1_044_000.0] {
        clock.0.set(at);
        world.round(true).await;
        assert_eq!(
            world.venue.sent.borrow().len(),
            settled,
            "loosened within the hold: {:?}",
            world.venue.sent.borrow()
        );
    }
    // the hold ends 15 s after the tighten was seen: the resident moves the stop back
    clock.0.set(1_047_000.0);
    world.round(true).await;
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
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    // the fake venue never shows the stop, so a second maintained round would place another
    world.round(false).await;
    assert_eq!(world.placed().len(), 1);
}

#[tokio::test]
async fn writes_nothing_once_the_account_leaves_delegated() {
    let mut world = world();
    world
        .delegated
        .store(false, std::sync::atomic::Ordering::SeqCst);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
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
    world.round(true).await;
    assert!(
        world.venue.sent.borrow().is_empty(),
        "an older delivery is ignored"
    );
    world.resident.deliver(&delivery(3, true));
    world.round(true).await;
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
    world.round(true).await;
    world.round(true).await;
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
    use safe_cex_enforced_risk::host::maintainer::PUT_BACK_MS;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    for visible_before_refusal in [true, false] {
        let mut world = world();
        let trader_stop = full_stop_at("91", 57_000.0);
        {
            let mut store = world.venue.store.borrow_mut();
            store.venue = "blofin".into();
            if visible_before_refusal {
                store.orders = vec![trader_stop.clone()];
            }
        }
        *world.venue.answer.borrow_mut() = Some(Box::new(|_| {
            Err(refusal(Some(Outcome::Rejected), &[]).venue_code("102114"))
        }));
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        if visible_before_refusal {
            // nothing is sent beside the trader's own whole stop (TEAL-939)
            clock.0.set(
                clock.0.get() + safe_cex_enforced_risk::host::state::OWNERSHIP_GIVE_UP_MS + 1.0,
            );
            world.round(true).await;
            assert!(world.venue.sent.borrow().is_empty());
            // it leaves the list while it still rests at the venue
            world.venue.store.borrow_mut().orders.clear();
            world.round(true).await;
            clock.0.set(clock.0.get() + PUT_BACK_MS + 200.0);
            world.resident.rechecks.clear();
            world.round(true).await;
        }
        assert_eq!(world.placed().len(), 1);
        assert_eq!(world.placed()[0].amount, 0.0);
        assert_eq!(
            world.resident.rechecks.len(),
            2,
            "the refusal's backoff, and the pass retry that sends nothing"
        );

        for _ in 0..8 {
            clock.0.set(clock.0.get() + 180_001.0);
            world.round(true).await;
            assert_eq!(world.venue.sent.borrow().len(), 1);
        }
        world.venue.store.borrow_mut().orders = vec![trader_stop];
        world.round(true).await;
        assert_eq!(world.venue.sent.borrow().len(), 1, "keep the trader's stop");

        {
            let mut store = world.venue.store.borrow_mut();
            store.orders.clear();
            store.loaded.as_mut().unwrap().orders_stale = true;
        }
        world.round(true).await;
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
        world.round(true).await;
        clock.0.set(clock.0.get() + PUT_BACK_MS + 200.0);
        world.round(true).await;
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
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);

    // The blocked order never appeared locally. Aging a retained empty view
    // or receiving a late answer for a read started before the refusal is insufficient.
    clock.0.set(refused_at + 180_001.0);
    world.round(true).await;
    world.venue.store.borrow_mut().account_orders_read_at = Some(refused_at - 1.0);
    world.round(true).await;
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
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    {
        let mut store = world.venue.store.borrow_mut();
        store.account_orders_read_at = Some(clock.0.get());
        let loaded = store.loaded.as_mut().unwrap();
        loaded.orders = false;
        loaded.orders_stale = false;
    }
    world.round(true).await;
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
    world.round(world.resident.wakes(&change)).await;
    assert_eq!(
        world.placed().len(),
        2,
        "resume after the complete post-refusal relist"
    );
    assert_eq!(world.venue.sent.borrow().len(), 2);
}

#[tokio::test]
async fn blofin_places_a_sized_stop_beside_a_whole_take_profit() {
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
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    let amounts = |world: &World| -> Vec<f64> { world.placed().iter().map(|o| o.amount).collect() };
    assert_eq!(amounts(&world), vec![0.1], "BloFin refuses a whole one");
    {
        // the stop shows under its pair's row id
        let placed = world.placed().remove(0);
        let mut store = world.venue.store.borrow_mut();
        let mut own = full_stop_at("auto-1__stop_loss", 0.0);
        (own.price, own.amount, own.remaining) =
            (placed.trigger_price.unwrap(), placed.amount, placed.amount);
        store.orders.push(own);
    }

    // BloFin relists pending orders every 10 s; the take profit still fills the slot.
    let change = Change {
        orders_read: true,
        ..Change::default()
    };
    for _ in 0..30 {
        clock.0.set(clock.0.get() + 10_000.0);
        world.venue.store.borrow_mut().account_orders_read_at = Some(clock.0.get());
        world.round(world.resident.wakes(&change)).await;
    }
    assert_eq!(
        world.venue.sent.borrow().len(),
        1,
        "its own sized stop is kept"
    );

    clock.0.set(clock.0.get() + 10_000.0);
    {
        let mut store = world.venue.store.borrow_mut();
        store.orders.remove(0);
        store.account_orders_read_at = Some(clock.0.get());
    }
    world.round(true).await;
    assert_eq!(
        amounts(&world),
        vec![0.1, 0.0],
        "a whole stop once the slot is free"
    );
    executor::set_current(previous);
}

// TEAL-995 item 2: BloFin refuses while its relists never list the blocker; each relist used to
// release the hold and resend (31 sends in 300 s).
#[tokio::test]
async fn blofin_unlisted_blocker_backs_off_across_relists() {
    let start = 1_000_000.0;
    let clock = Rc::new(Clock(Cell::new(start)));
    let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        store.venue = "blofin".into();
        store.account_orders_read_at = Some(start - 20.0);
    }
    *world.venue.answer.borrow_mut() = Some(Box::new(hosted_blofin_refusal));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);

    let change = Change {
        orders_read: true,
        ..Change::default()
    };
    for _ in 0..30 {
        clock.0.set(clock.0.get() + 10_000.0);
        world.venue.store.borrow_mut().account_orders_read_at = Some(clock.0.get());
        world.round(world.resident.wakes(&change)).await;
    }
    let sent = world.placed().len();
    assert!((3..=6).contains(&sent), "{sent} sends in 300 s");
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
    crate::algos::completion_with_partial_effects(
        &serde_json::json!({
            "type": "done",
            "command": command,
            "error": detail.legacy_text(),
            "detail": detail,
        }),
        false,
    )
}

/// TEAL-956 review B: an Orderly rebuild refused and its pair put back is answered as the venue
/// replays it (`venues/orderly/tests/data`), and backs off rather than rebuilding every 10 s.
fn orderly_refused_rebuild_put_back(command: &Command) -> Result<String, VenueError> {
    let Command::PlaceOrders { command, .. } = command else {
        panic!("expected a placement");
    };
    let detail: Value = serde_json::from_str(include_str!(
        "../../../venues/orderly/tests/data/refused_rebuild_put_back.json"
    ))
    .unwrap();
    crate::algos::completion_with_partial_effects(
        &json!({
            "type": "done",
            "command": command,
            "error": detail["message"],
            "detail": detail,
        }),
        false,
    )
}

/// Orderly's first stop: its engine refuses the orders read a first stop waits on (TEAL-1002), so the
/// stop goes at the next look, 0.6 s after `at`.
async fn orderly_first_stop(world: &mut World, clock: &ClockGuard, at: f64) {
    world.venue.store.borrow_mut().venue = "woofi".into();
    world.venue.orders_read.set(ReadAnswer::Unsupported);
    world.resident.deliver(&delivery(1, true));
    clock.set(at);
    world.round(true).await;
    assert!(world.placed().is_empty(), "the read was refused just now");
    clock.set(at + 600.0);
    world.round(true).await;
}

#[tokio::test]
async fn an_orderly_rebuild_refused_and_put_back_backs_off_across_rounds() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    *world.venue.answer.borrow_mut() = Some(Box::new(orderly_refused_rebuild_put_back));
    orderly_first_stop(&mut world, &clock, 1_000_000.0).await;
    assert_eq!(world.placed().len(), 1);
    // refused at 0, then backing off 10, 20 and 40 s: 0, 10, 30 and 70 s. Without an outcome it
    // is held as unconfirmed instead (one send here), and no refusal backoff ever starts.
    for step in 1..=14 {
        let now = 1_000_600.0 + f64::from(step) * 5_000.0;
        clock.set(now);
        world.venue.store.borrow_mut().account_orders_read_at = Some(now);
        world.round(true).await;
    }
    assert_eq!(world.placed().len(), 4, "70 s of refusals backs off");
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
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);

    clock.0.set(refused_at + 100.0);
    let mut canceled = full_stop_at("91__stop_loss", 57_000.0);
    canceled.status = engine::OrderStatus::Canceled;
    canceled.last_update = refused_at - 1.0;
    let change = Change {
        orders: true,
        ..Change::default()
    };
    world.venue.store.borrow_mut().orders = vec![canceled.clone()];
    world.round(world.resident.wakes(&change)).await;
    assert_eq!(world.placed().len(), 1, "a replay predating the refusal");

    canceled.last_update = clock.0.get();
    canceled.side = engine::OrderSide::Buy;
    let mut opposite = canceled.clone();
    opposite.id = "92__stop_loss".into();
    world.venue.store.borrow_mut().orders.push(opposite);
    world.round(world.resident.wakes(&change)).await;
    assert_eq!(world.placed().len(), 1, "a stop on the opposite side");

    canceled.side = engine::OrderSide::Sell;
    world.venue.store.borrow_mut().orders = vec![canceled];
    *world.venue.answer.borrow_mut() = None;
    world.round(world.resident.wakes(&change)).await;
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
    world.round(true).await;
    world.round(true).await;
    assert_eq!(
        world.placed().len(),
        1,
        "it may rest, so it is not placed again at once"
    );
    // Claude r2 R7: nor past a refusal's backoff
    clock.0.set(1_200_000.0);
    world.round(true).await;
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
    world.round(true).await;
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
    world.round(true).await;
    world.resident.deliver(&excluded);
    world.round(true).await;
    world.held.set(false);
    world.round(false).await;
    world.round(true).await;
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
    world.round(true).await;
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

/// Whether the symbol has a current price. It was quoted a minute ago, and is once `set(true)`.
struct PriceIs(Rc<Venue>);

impl PriceIs {
    fn old(world: &World) -> Self {
        let mut store = world.venue.store.borrow_mut();
        store.price_link = safe_cex_algos::PriceLink::new(|| safe_cex_algos::PriceState::Up);
        drop(store);
        let price = Self(world.venue.clone());
        price.set(false);
        price
    }

    fn set(&self, current: bool) {
        let at = if current {
            940_000.0
        } else {
            f64::NEG_INFINITY
        };
        let mut store = self.0.store.borrow_mut();
        store.quoted_at.insert(SYMBOL.into(), at);
    }
}

// TEAL-1577: a side without a stop asks for its price once, then gets its stop whatever came back
#[tokio::test]
async fn a_first_stop_on_an_old_price_goes_after_one_try_to_read_it() {
    let clock = ClockGuard::at(1_000_000.0);
    for answered in [true, false] {
        let mut world = world();
        let _price = PriceIs::old(&world);
        if !answered {
            *world.venue.answer.borrow_mut() = Some(Box::new(|command| match command {
                Command::Venue { .. } => Err(refusal(Some(Outcome::NotSent), &[])),
                _ => Ok(r#"["auto-1"]"#.to_owned()),
            }));
        }
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        let reads = |world: &World| {
            let sent = world.venue.sent.borrow();
            let read = |command: &&Command| {
                matches!(
                    command,
                    Command::Venue {
                        action: VenueAction::ReadTicker { .. },
                        ..
                    }
                )
            };
            sent.iter().filter(read).count()
        };
        assert_eq!((reads(&world), world.placed().len()), (1, 0));
        assert!(world.resident.rechecks.contains_key(PRICE_RECHECK));
        clock.set(1_000_100.0);
        world.round(true).await;
        assert_eq!((reads(&world), world.placed().len()), (1, 1));
        clock.set(1_000_000.0);
    }
}

// TEAL-1577: a resting stop stays where it is until the price is current, however long, and the trader is told once
#[tokio::test]
async fn a_resting_stop_moves_only_on_a_current_price() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    with_two_own_stops(&world);
    let price = PriceIs::old(&world);
    world.resident.deliver(&delivery(1, true));
    for second in 0..600 {
        let now = 1_000_000.0 + 1_000.0 * f64::from(second);
        clock.set(now);
        world.round(true).await;
        assert_eq!(world.writes(), [""; 0]);
        let next = world.resident.rechecks.values().copied();
        assert!(
            next.fold(f64::MAX, f64::min) <= now + 1_100.0,
            "it looks again"
        );
    }
    let told = world.venue.warned.borrow().clone();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("can't move your stop"), "{told:?}");
    price.set(true);
    world.round(true).await;
    assert!(world.writes().contains(&"amend"), "{:?}", world.writes());
}

// TEAL-1577: where a stop is moved by placing the new one first, that one waits too
#[tokio::test]
async fn a_move_that_places_first_waits_for_a_current_price_and_then_cancels_the_old_stop() {
    let clock = ClockGuard::at(1_000_000.0);
    for venue in ["hyperliquid", "bitrue"] {
        clock.set(1_000_000.0);
        let (mut world, trigger) = placed_auto_1(venue).await;
        let row = |id: &str, at: f64| {
            let mut row = if venue == "bitrue" {
                resting_stop(id)
            } else {
                full_stop_at(id, at)
            };
            row.price = at;
            row
        };
        world.venue.store.borrow_mut().orders = vec![row("auto-1", trigger)];
        world.settle_shown();
        let first = world.placed()[0].clone();
        world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
        *world.venue.answer.borrow_mut() = Some(Box::new(|command| match command {
            Command::PlaceOrders { .. } => Ok(r#"["auto-2"]"#.to_owned()),
            _ => Ok("null".to_owned()),
        }));
        let price = PriceIs::old(&world);
        for at in [1_200_000.0, 1_201_000.0, 1_400_000.0] {
            clock.set(at);
            world.round(true).await;
            assert_eq!(world.writes(), ["place"], "{venue}: it stays where it is");
        }
        price.set(true);
        clock.set(1_401_000.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place", "place"], "{venue}");
        let moved = world.placed()[1].clone();
        assert!(
            moved.trigger_price.unwrap() < trigger,
            "{venue}: for the new entry price"
        );
        assert_eq!(moved.amount, first.amount, "{venue}");
        let mut shown = row("auto-2", moved.trigger_price.unwrap());
        shown.client_order_id = moved.client_order_id.clone();
        world.venue.store.borrow_mut().orders.push(shown);
        clock.set(1_601_000.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place", "place", "cancel"], "{venue}");
    }
}

// TEAL-1049: a refused move is due again on its own, and a retry already due stays when it was
#[tokio::test]
async fn a_refused_move_is_retried_without_a_frame() {
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    with_two_own_stops(&world);
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    let due = |world: &World| {
        world
            .resident
            .rechecks
            .values()
            .copied()
            .collect::<Vec<_>>()
    };
    assert_eq!(due(&world), vec![1_002_100.0]);
    world.round(true).await;
    assert_eq!(due(&world), vec![1_002_100.0]);
    // the trade closes: its retry goes with it
    {
        let mut store = world.venue.store.borrow_mut();
        store.orders.clear();
        store.positions.clear();
    }
    world.resident.follow_trades(false); // as `run` does before each round
    world.round(true).await;
    assert!(due(&world).is_empty());
    executor::set_current(previous);
}

// TEAL-1049: Auto SL turned off and on again before the resident's next round still ends the wait
#[tokio::test]
async fn a_turn_off_taken_with_its_turn_on_forgets_the_moves_wait() {
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    with_two_own_stops(&world);
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    let wait = |world: &World| {
        let due = world.resident.rechecks.values().copied();
        due.fold(f64::INFINITY, f64::min) - clock.0.get()
    };
    for expected in [2_100.0, 4_100.0, 8_100.0] {
        world.resident.rechecks.clear();
        world.round(true).await;
        assert_eq!(wait(&world), expected);
        clock.0.set(clock.0.get() + expected);
    }
    for (revision, on) in [(2, false), (3, true)] {
        world
            .resident
            .take_input(Input::Deliver(Box::new(delivery(revision, on))));
    }
    assert!(world.resident.apply_queued());
    assert!(world.resident.rechecks.is_empty());
    world.round(true).await;
    assert_eq!(wait(&world), 2_100.0);
    executor::set_current(previous);
}

// TEAL-1049: the side's other recheck (a refused first stop's, up to 180 s) neither delays a retry nor is lost
#[tokio::test]
async fn a_long_recheck_never_holds_back_a_moves_retry() {
    let mut world = world();
    let after = |event: Event, world: &mut World| world.resident.on_event(event, 0.0);
    let k = || "k".to_owned();
    let mut due = Vec::new();
    for retry_first in [false, true] {
        world.resident.rechecks.clear();
        let mut events = vec![
            Event::RecheckAfter {
                k: k(),
                delay_ms: 180_000.0,
            },
            Event::RetryAfter {
                k: k(),
                delay_ms: 2_000.0,
            },
        ];
        if retry_first {
            events.reverse();
        }
        for event in events {
            after(event, &mut world);
        }
        due.push(
            world
                .resident
                .rechecks
                .values()
                .copied()
                .fold(f64::INFINITY, f64::min),
        );
        after(Event::CancelRetry { k: k() }, &mut world);
        assert_eq!(world.resident.rechecks.get("k"), Some(&180_100.0));
    }
    assert_eq!(due, vec![2_100.0, 2_100.0]);
}

// Each refused move has its own wait, so a side's nearest retry is the one that counts (TEAL-1176)
#[tokio::test]
async fn a_later_retry_never_puts_off_a_nearer_one() {
    let mut world = world();
    for delays in [[2_000.0, 60_000.0], [60_000.0, 2_000.0]] {
        world.resident.rechecks.clear();
        for delay_ms in delays {
            let k = "k".to_owned();
            let retry = Event::RetryAfter { k, delay_ms };
            world.resident.on_event(retry, 0.0);
        }
        let due: Vec<f64> = world.resident.rechecks.values().copied().collect();
        assert_eq!(due, vec![2_100.0]);
    }
}

// TS recheckAfter: a side's earliest wait wins, whichever was asked for last (TEAL-1086)
#[tokio::test]
async fn a_later_recheck_never_puts_off_a_nearer_one() {
    let mut world = world();
    for delays in [[2_000.0, 180_000.0], [180_000.0, 2_000.0]] {
        world.resident.rechecks.clear();
        for delay_ms in delays {
            let k = "k".to_owned();
            world
                .resident
                .on_event(Event::RecheckAfter { k, delay_ms }, 0.0);
        }
        assert_eq!(world.resident.rechecks.get("k"), Some(&2_100.0));
    }
}

// The same through the resident: a first stop refused until its backoff is 180 s, then a move that fails
#[tokio::test]
async fn a_refused_first_stop_never_holds_back_a_failed_move() {
    for (venue, code) in [("bybit", None), ("blofin", Some("102114"))] {
        let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
        let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
        let mut world = world();
        world.venue.store.borrow_mut().venue = venue.into();
        *world.venue.answer.borrow_mut() = Some(Box::new(move |_| {
            let error = refusal(Some(Outcome::Rejected), &[]);
            Err(match code {
                Some(code) => error.venue_code(code),
                None => error,
            })
        }));
        world.resident.deliver(&delivery(1, true));
        // six refusals, each round run when it is due as `run` does: the last leaves a recheck minutes away
        while world.placed().len() < 6 {
            world.venue.store.borrow_mut().account_orders_read_at = Some(clock.0.get());
            world.round(true).await;
            clock.0.set(clock.0.get() + 2_200.0);
            let now = clock.0.get();
            world.resident.rechecks.retain(|_, at| *at > now);
            assert!(now < 2_000_000.0, "{venue}: {}", world.placed().len());
        }
        // past the look 3.1 s after BloFin's refusal, for the orders read it asks for (TEAL-1011)
        clock.0.set(clock.0.get() + 1_000.0);
        let now = clock.0.get();
        world.resident.rechecks.retain(|_, at| *at > now);
        world.round(true).await;
        with_two_own_stops(&world);
        let sent = world.venue.sent.borrow().len();
        world.round(true).await;
        assert_eq!(world.venue.sent.borrow().len(), sent + 1, "{venue}: a move");
        let due = world
            .resident
            .rechecks
            .values()
            .copied()
            .fold(f64::INFINITY, f64::min);
        assert_eq!(due - now, 2_100.0, "{venue}");
        executor::set_current(previous);
    }
}

#[tokio::test]
async fn a_client_attaching_mid_round_stops_the_rest_of_it() {
    let mut control = world();
    with_two_own_stops(&control);
    control.resident.deliver(&delivery(1, true));
    control.round(true).await;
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
    world.round(true).await;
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

// TEAL-1150: a part-filled entry's filled lots are in the position, so the stop is the one its unfilled rest calls
// for, whichever of its row, its fill and the position came first.
#[tokio::test]
async fn a_part_filled_entry_counts_once_whatever_arrives_first() {
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Row,
        Fill,
        Frame,
    }
    let entry = |amount: f64, filled: f64| {
        let mut row = engine::CancelOrderRef {
            id: "entry".into(),
            symbol: SYMBOL.into(),
        }
        .limit_stand_in();
        row.side = engine::OrderSide::Buy;
        row.price = 59_900.0;
        row.amount = amount;
        row.filled = filled;
        row.remaining = amount - filled;
        row
    };
    async fn stop_after(first: engine::Order, held: f64, steps: &[(Step, engine::Order)]) -> f64 {
        let world = world();
        let venue = world.venue.clone();
        {
            let mut store = venue.store.borrow_mut();
            store.orders = vec![first];
            store.positions[0].contracts = held;
            store.positions[0].notional = held * 60_000.0;
        }
        let steps = steps.to_vec();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::task::LocalSet::new()
            .run_until(async move {
                let task = tokio::task::spawn_local(world.resident.run(rx));
                while venue.subscribers.borrow().is_empty() {
                    tokio::task::yield_now().await;
                }
                for (step, row) in steps {
                    let mut change = Change::default();
                    match step {
                        Step::Row => {
                            change.orders = true;
                            venue.store.borrow_mut().orders = vec![row];
                        }
                        Step::Fill => change.fills.push(Fill {
                            id: None,
                            order_id: row.id,
                            symbol: SYMBOL.into(),
                            side: row.side,
                            price: row.price,
                            amount: row.filled,
                        }),
                        Step::Frame => {
                            change.positions = true;
                            let mut store = venue.store.borrow_mut();
                            store.positions[0].contracts += row.filled;
                            store.positions[0].notional += row.filled * 60_000.0;
                        }
                    }
                    for subscriber in venue.subscribers.borrow().iter() {
                        let _ = subscriber.send(change.clone());
                    }
                    for _ in 0..5 {
                        tokio::task::yield_now().await;
                    }
                }
                tx.send(Input::Deliver(Box::new(delivery(1, true))))
                    .unwrap();
                while venue.sent.borrow().is_empty() {
                    tokio::task::yield_now().await;
                }
                tx.send(Input::Stop).unwrap();
                task.await.unwrap();
                match &venue.sent.borrow()[0] {
                    Command::PlaceOrders { orders, .. } => orders[0].price.unwrap(),
                    other => panic!("expected a stop: {other:?}"),
                }
            })
            .await
    }
    let right = stop_after(entry(0.06, 0.0), 0.14, &[]).await;
    use Step::{Fill as Heard, Frame, Row};
    for order in [
        [Row, Heard, Frame],
        [Row, Frame, Heard],
        [Heard, Row, Frame],
        [Heard, Frame, Row],
        [Frame, Row, Heard],
        [Frame, Heard, Row],
    ] {
        let steps = order.map(|step| (step, entry(0.1, 0.04)));
        let stop = stop_after(entry(0.1, 0.0), 0.1, &steps).await;
        assert_eq!(stop, right, "{order:?}");
    }
    // nothing says the position holds what a row already showed filled: it counts, and the stop sits nearer
    let unproven = stop_after(entry(0.1, 0.04), 0.14, &[]).await;
    assert!(unproven > right, "{unproven} against {right}");
}

// TEAL-1099: a dropped private stream changes no row, and a gap the tracker never saw would be taken for a move
#[tokio::test]
async fn a_positions_list_going_out_of_date_reaches_the_landed_fills_with_no_row_changed() {
    let _clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    for stale in [false, true, false] {
        set_loaded(&world, |loaded| loaded.positions_stale = stale);
        world.resident.note_landed(&Change::default());
        assert_eq!(world.resident.landed.out_of_date(), stale);
    }
}

// TEAL-1150: an order from elsewhere shows in the position before its own fill, and ours is taken for it. The stop
// placed for all three stays, however long that lasts, until a read asked for after the fill agrees.
#[tokio::test]
async fn a_count_that_may_be_low_never_loosens_the_stop_before_proof() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.venue.fresh_positions.set(true);
    let frame = Change {
        orders: true,
        positions: true,
        ..Change::default()
    };
    let mut row = engine::CancelOrderRef {
        id: "entry".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    row.side = engine::OrderSide::Buy;
    row.price = 59_900.0;
    row.amount = 0.1;
    row.remaining = 0.1;
    let hold = |world: &World, size: f64| {
        let mut store = world.venue.store.borrow_mut();
        store.positions[0].contracts = size;
        store.positions[0].notional = size * 60_000.0;
    };
    hold(&world, 0.1);
    world.venue.store.borrow_mut().orders = vec![row];
    world.resident.note_landed(&frame);
    hold(&world, 0.2);
    world.resident.note_landed(&frame);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();

    world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-1", trigger)];
    world.settle_shown();
    let fill = Fill {
        id: None,
        order_id: "entry".into(),
        symbol: SYMBOL.into(),
        side: engine::OrderSide::Buy,
        price: 59_900.0,
        amount: 0.1,
    };
    assert!(world.resident.note_landed(&Change {
        fills: vec![fill],
        ..frame.clone()
    }));
    let writes = world.writes().len();
    assert_eq!(world.resident.counts_due(), Some(1_001_500.0));
    for at in [1_001_500.0, 1_016_000.0, 1_090_000.0] {
        clock.set(at);
        world.resident.ask_exchange();
        world.resident.note_landed(&frame);
        world.round(true).await;
    }
    assert_eq!(world.venue.asked(), 3);
    let asked = world.venue.asked();
    assert_eq!(world.venue.sent.borrow().len(), writes + asked);

    world.venue.store.borrow_mut().positions_requested_at = Some(1_090_000.0);
    assert!(world.resident.note_landed(&frame));
    world.round(true).await;
    assert_eq!(
        world.venue.sent.borrow().len(),
        writes + asked + 1,
        "{:?}",
        world.venue.sent.borrow()
    );
    assert_eq!(world.resident.counts_due(), None);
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
        world.round(true).await;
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

impl Venue {
    /// A frame that brought these positions, on a list never proven complete.
    fn show(&self, positions: Vec<engine::Position>) {
        self.list(positions, false);
    }

    /// The position closed: a complete list no longer has its row (TEAL-1258).
    fn close(&self) {
        self.list(Vec::new(), true);
    }

    /// A list that misses only a position on each market of `names` (TEAL-1258).
    fn show_missing(&self, positions: Vec<engine::Position>, names: &[&str]) {
        let names = names.iter().map(|name| (*name).into()).collect();
        self.store.borrow_mut().positions_except = names;
        self.show(positions);
    }

    fn list(&self, positions: Vec<engine::Position>, complete: bool) {
        {
            let mut store = self.store.borrow_mut();
            store.positions = positions;
            store.update_ids.positions += 1;
            store.loaded.as_mut().unwrap().positions_complete = complete;
        }
        for subscriber in self.subscribers.borrow().iter() {
            let _ = subscriber.send(Change {
                positions: true,
                ..Change::default()
            });
        }
    }

    fn asked(&self) -> usize {
        let sent = self.sent.borrow();
        sent.iter()
            .filter(|command| {
                matches!(
                    command,
                    Command::Venue {
                        action: VenueAction::ReadPositions,
                        ..
                    }
                )
            })
            .count()
    }
}

/// A policy whose open long is frozen at a max loss of 25, where the setting is 100.
fn frozen_long(revision: u64) -> Delivery {
    let mut delivery = delivery(revision, true);
    delivery.frozen = json!({ ACCOUNT: { SYMBOL: { "long": {
        "value": 25.0,
        "from": { "kind": "amount", "value": 100 },
    } } } });
    delivery
}

fn frozen_value(resident: &Resident) -> Option<f64> {
    let state = &resident.policy.as_ref().unwrap().state;
    state.frozen()[ACCOUNT][SYMBOL]["long"]["value"].as_f64()
}

// TEAL-1071: a trade that ends while a client writes, or on an out-of-date order list, ends here too, and
// the next delivery of settings that still carry it does not bring it back.
#[tokio::test]
async fn a_closed_trades_max_loss_goes_whoever_writes() {
    for held in [false, true] {
        let mut world = world();
        let long = world.venue.store.borrow().positions.clone();
        world.held.set(held);
        world.resident.deliver(&frozen_long(1));
        assert!(!world.resident.follow_trades(true));
        assert_eq!(frozen_value(&world.resident), Some(25.0));
        world
            .venue
            .store
            .borrow_mut()
            .loaded
            .as_mut()
            .unwrap()
            .orders_stale = true;
        world.venue.show(vec![]);
        assert!(!world.resident.follow_trades(false), "not complete");
        world.venue.close();
        assert!(world.resident.follow_trades(false), "held {held}");
        assert_eq!(frozen_value(&world.resident), None);
        world.venue.show(long);
        world.resident.deliver(&frozen_long(2));
        world.resident.follow_trades(true);
        assert_eq!(frozen_value(&world.resident), None);
    }
}

// TEAL-1071: a restarted resident never saw the trade, so the exchange says whether its max loss still counts.
#[tokio::test]
async fn a_restarted_resident_asks_the_exchange_about_a_trade_it_never_saw() {
    async fn stop_after(open: &'static str) -> f64 {
        let world = world();
        let venue = world.venue.clone();
        let long = venue.store.borrow().positions.clone();
        venue.show(vec![]);
        venue.fresh_positions.set(true);
        *venue.answer.borrow_mut() = Some(Box::new(move |command| {
            Ok(match command {
                Command::PlaceOrders { .. } => r#"["auto-1"]"#.to_owned(),
                _ => format!(r#"{{"skipped":["OTHERUSDT"],"open":[{open}]}}"#),
            })
        }));
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::task::LocalSet::new()
            .run_until(async move {
                let task = tokio::task::spawn_local(world.resident.run(rx));
                tx.send(Input::Deliver(Box::new(frozen_long(1)))).unwrap();
                while venue.asked() == 0 {
                    tokio::task::yield_now().await;
                }
                // the answer is taken before the row comes
                for _ in 0..10 {
                    tokio::task::yield_now().await;
                }
                venue.show(long);
                while venue.sent.borrow().len() < 2 {
                    tokio::task::yield_now().await;
                }
                tx.send(Input::Stop).unwrap();
                task.await.unwrap();
                assert_eq!(venue.asked(), 1);
                match &venue.sent.borrow()[1] {
                    Command::PlaceOrders { orders, .. } => orders[0].price.unwrap(),
                    other => panic!("expected a stop: {other:?}"),
                }
            })
            .await
    }
    let flat = stop_after("").await;
    let open = stop_after(r#"{"symbol":"BTCUSDT","side":"long","contracts":0.1}"#).await;
    let other = stop_after(r#"{"symbol":"BTCUSDT","side":"short","contracts":0.1}"#).await;
    assert_eq!(flat, other, "only the long's own row keeps it");
    assert!(open > flat, "25 stops closer than the 100 set now");
}

// TEAL-1571: one left resting would close the next position at the old price. BloFin itself must say the side is flat.
#[tokio::test]
async fn a_blofin_stop_left_after_a_close_goes_once_the_exchange_says_flat() {
    let open = r#"{"symbol":"BTCUSDT","side":"long","contracts":0.1}"#;
    for (answer, goes) in [
        (Some(""), true),
        (Some(open), false),
        // no such read
        (None, false),
    ] {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = world();
        world.venue.store.borrow_mut().venue = "blofin".into();
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        let trigger = world.placed()[0].trigger_price.unwrap();
        world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-1__stop_loss", trigger)];
        world.settle_shown();
        world.round(true).await;
        world.venue.fresh_positions.set(answer.is_some());
        let reply = format!(
            r#"{{"skipped":[],"open":[{}]}}"#,
            answer.unwrap_or_default()
        );
        *world.venue.answer.borrow_mut() = Some(Box::new(move |command| {
            Ok(match command {
                Command::Venue {
                    action: VenueAction::ReadPositions,
                    ..
                } => reply.clone(),
                _ => "null".to_owned(),
            })
        }));
        world.venue.close();
        world.venue.sent.borrow_mut().clear();
        world.round(true).await;
        assert!(world.writes().is_empty(), "it waits first");
        clock.set(1_004_000.0);
        world.round(true).await;
        assert_eq!(world.venue.asked(), usize::from(answer.is_some()));
        let writes = world.writes();
        let cancelled = writes.iter().filter(|write| **write == "cancel").count();
        assert_eq!(cancelled, usize::from(goes), "{answer:?}");
    }
}

// TEAL-1071: a restarted box holds the settings before its engine has read a list. Where the exchange has no
// positions read, the first complete list asked for after them ends a trade that closed meanwhile; time never does.
#[tokio::test]
async fn the_first_complete_list_after_a_restart_ends_an_unseen_trade_where_there_is_no_read() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    let loaded = |world: &World, positions, asked: Option<f64>| {
        let mut store = world.venue.store.borrow_mut();
        store.positions.clear();
        store.positions_requested_at = asked;
        let loaded = store.loaded.as_mut().unwrap();
        loaded.positions = positions;
        loaded.positions_complete = asked.is_some();
    };
    loaded(&world, false, None);
    world.resident.deliver(&frozen_long(1));
    assert!(!world.resident.follow_trades(true));
    clock.set(4_600_000.0);
    assert!(!world.resident.follow_trades(true));
    world.resident.ask_exchange();
    assert_eq!(world.venue.asked(), 0);
    assert_eq!(
        world.resident.closed_trades_due(),
        None,
        "nothing to wait for"
    );
    assert_eq!(frozen_value(&world.resident), Some(25.0));

    loaded(&world, true, Some(1_000_001.0));
    world.private_live.set(false);
    assert!(!world.resident.follow_trades(false), "not live");
    world.private_live.set(true);
    assert!(
        world.resident.follow_trades(false),
        "the connection wakes it"
    );
    assert_eq!(frozen_value(&world.resident), None);
}

/// An account with a position on a market the SDK doesn't list, and what its lists miss besides.
const ONE_UNLISTED: [(&[&str], bool); 3] = [
    (&["NEW-PERP"], true),
    (&["NEW-PERP", SYMBOL], false),
    (&[], false),
];

// TEAL-1258: with one unlisted position the list is never complete. It still ends the trades it covers after a load:
// one that closed before the engine read its first list, and one that closes later.
#[tokio::test]
async fn one_unlisted_position_holds_back_no_other_trades_end_after_a_load() {
    let _clock = ClockGuard::at(1_000_000.0);
    for (names, covered) in ONE_UNLISTED {
        let left = if covered { None } else { Some(25.0) };
        let mut world = world();
        {
            let mut store = world.venue.store.borrow_mut();
            store.positions.clear();
            store.loaded.as_mut().unwrap().positions = false;
        }
        world.resident.deliver(&frozen_long(1));
        assert!(!world.resident.follow_trades(true));
        {
            let mut store = world.venue.store.borrow_mut();
            store.positions_requested_at = Some(1_000_001.0);
            store.loaded.as_mut().unwrap().positions = true;
        }
        world.venue.show_missing(vec![], names);
        assert_eq!(world.resident.follow_trades(false), covered, "{names:?}");
        assert_eq!(frozen_value(&world.resident), left, "{names:?}");

        let mut world = self::world();
        let long = world.venue.store.borrow().positions.clone();
        world.venue.show_missing(long, names);
        world.resident.deliver(&frozen_long(1));
        assert!(!world.resident.follow_trades(true));
        world.venue.show_missing(vec![], names);
        assert_eq!(world.resident.follow_trades(false), covered, "{names:?}");
        assert_eq!(frozen_value(&world.resident), left, "{names:?}");
    }
}

// TEAL-1258: the same after a reconnect. A named market waits for a newer list that covers it, or the exchange.
#[tokio::test]
async fn one_unlisted_position_holds_back_no_other_trades_end_after_a_reconnect() {
    let _clock = ClockGuard::at(1_000_000.0);
    for (names, covered) in ONE_UNLISTED {
        let mut world = world();
        let stale = |world: &World, stale| {
            let mut store = world.venue.store.borrow_mut();
            store.loaded.as_mut().unwrap().positions_stale = stale;
        };
        let long = world.venue.store.borrow().positions.clone();
        world.venue.show_missing(long, names);
        world.resident.deliver(&frozen_long(1));
        assert!(!world.resident.follow_trades(true));
        stale(&world, true);
        world.venue.show_missing(vec![], names);
        assert!(!world.resident.follow_trades(false), "out of date");
        stale(&world, false);
        assert_eq!(world.resident.follow_trades(false), covered, "{names:?}");
        if !covered {
            assert_eq!(frozen_value(&world.resident), Some(25.0), "{names:?}");
            world.venue.show_missing(vec![], &["NEW-PERP"]);
            assert!(world.resident.follow_trades(false), "a newer list");
        }
        assert_eq!(frozen_value(&world.resident), None);
    }
}

// TEAL-1099: a list the private stream missed changes to is no proof that the trade is over.
#[tokio::test]
async fn an_out_of_date_list_ends_no_unseen_trade() {
    let _clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    // held before the engine has read a list, as after a restart
    world.venue.store.borrow_mut().positions.clear();
    world
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .positions = false;
    world.resident.deliver(&frozen_long(1));
    assert!(!world.resident.follow_trades(true));
    let show = |world: &World, orders_stale, positions_stale| {
        let mut store = world.venue.store.borrow_mut();
        store.positions_requested_at = Some(1_000_001.0);
        let loaded = store.loaded.as_mut().unwrap();
        loaded.positions = true;
        (loaded.orders_stale, loaded.positions_stale) = (orders_stale, positions_stale);
    };
    for (orders_stale, positions_stale) in [(false, true), (true, false)] {
        show(&world, orders_stale, positions_stale);
        assert!(!world.resident.follow_trades(true));
        assert_eq!(frozen_value(&world.resident), Some(25.0));
    }
    show(&world, false, false);
    assert!(world.resident.follow_trades(true));
    assert_eq!(frozen_value(&world.resident), None);
}

// TEAL-1071: a list on its way before the settings came may be older than the trade, however long ago it landed. The
// next one asked for counts.
#[tokio::test]
async fn a_list_asked_for_before_the_settings_came_ends_nothing() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    let land = |world: &World, asked: f64| {
        let mut store = world.venue.store.borrow_mut();
        store.positions_requested_at = Some(asked);
        store.loaded.as_mut().unwrap().positions_complete = true;
    };
    world.venue.show(vec![]);
    world.resident.deliver(&frozen_long(1));
    land(&world, 999_999.0);
    assert!(!world.resident.follow_trades(true));
    clock.set(4_600_000.0);
    assert!(!world.resident.follow_trades(true));
    assert_eq!(frozen_value(&world.resident), Some(25.0));
    land(&world, 4_599_900.0);
    assert!(world.resident.follow_trades(false));
    assert_eq!(frozen_value(&world.resident), None);
}

// TEAL-1071: a rebuilt account's resident knows what its predecessor did: a trade in doubt stays in doubt, though
// its row is in the first list there, and one that ended stays over, though the settings still carry it.
#[tokio::test]
async fn a_rebuilt_resident_keeps_what_its_predecessor_knew_of_the_trades() {
    let after = |ended: bool| {
        let holds = Holds::default();
        let mut first = world_holding(holds.clone());
        let long = first.venue.store.borrow().positions.clone();
        if !ended {
            first.venue.show(vec![]);
        }
        first.resident.deliver(&frozen_long(1));
        first.resident.follow_trades(true);
        if ended {
            first.venue.close();
        } else {
            first.venue.show(long);
        }
        first.resident.follow_trades(false);
        drop(first);
        holds
    };
    let successor = |holds: Holds| {
        let mut world = world_holding(holds);
        world.resident.deliver(&frozen_long(1));
        world.resident.follow_trades(true);
        let state = &world.resident.policy.as_ref().unwrap().state;
        let doubted = state.may_be_next_trade(ACCOUNT, SYMBOL, PositionSide::Long);
        (frozen_value(&world.resident), doubted)
    };
    assert_eq!(successor(Holds::default()), (Some(25.0), false), "control");
    assert_eq!(successor(after(false)), (Some(25.0), true));
    assert_eq!(successor(after(true)), (None, false));
}

// TEAL-1071: a list no request dates, as a stream's, ends an unseen trade once it lands 2 s on, and wakes the follower.
#[tokio::test]
async fn an_undated_complete_list_ends_an_unseen_trade_when_it_lands_later() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.venue.show(vec![]);
    let land = |world: &World| world.venue.store.borrow_mut().positions_undated += 1;
    let complete = |world: &World| {
        let mut store = world.venue.store.borrow_mut();
        store.loaded.as_mut().unwrap().positions_complete = true;
    };
    complete(&world);
    land(&world);
    world.resident.deliver(&frozen_long(1));
    assert!(!world.resident.follow_trades(true));
    clock.set(1_001_000.0);
    land(&world);
    assert!(!world.resident.follow_trades(false));
    clock.set(1_005_000.0);
    assert!(!world.resident.follow_trades(true));
    land(&world);
    assert!(world.resident.follow_trades(false));
    assert_eq!(frozen_value(&world.resident), None);
}

// TEAL-1071: a restarted engine's empty list, published before it has read its balance, is no close.
#[tokio::test]
async fn an_empty_list_with_no_balance_read_ends_nothing() {
    let mut world = world();
    let long = world.venue.store.borrow().positions.clone();
    let balance = |world: &World, loaded| {
        let mut store = world.venue.store.borrow_mut();
        store.loaded.as_mut().unwrap().balance = loaded;
    };
    world.resident.deliver(&frozen_long(1));
    world.resident.follow_trades(true);
    balance(&world, false);
    world.venue.show(vec![]);
    assert!(!world.resident.follow_trades(false));
    world.round(true).await;
    balance(&world, true);
    world.venue.show(long);
    assert!(!world.resident.follow_trades(false));
    assert_eq!(frozen_value(&world.resident), Some(25.0));
}

/// A resident that saw the frozen long, whose row is then gone from a loaded list while the balance
/// reads NaN. Its stop still rests, so the symbol is still planned.
fn closed_on_a_nan_balance(frozen: &Delivery) -> World {
    let mut world = world();
    let stop = full_stop_at("auto-1", 59_700.0);
    world.venue.store.borrow_mut().orders.push(stop);
    world.resident.deliver(frozen);
    world.resident.follow_trades(true);
    let mut store = world.venue.store.borrow_mut();
    store.balance.as_mut().unwrap().total = f64::NAN;
    drop(store);
    world.venue.close();
    assert_eq!(frozen_value(&world.resident), Some(25.0));
    world
}

// TEAL-1058: a balance of NaN still proves the list was read, as on the page: the account-wide check
// ends the closed trade's max loss
#[tokio::test]
async fn a_nan_balance_does_not_keep_a_closed_trades_max_loss() {
    let mut frozen = percent_delivery(1, json!({}));
    frozen.frozen = json!({ ACCOUNT: { SYMBOL: { "long": {
        "value": 25.0,
        "from": { "kind": "percentOfAdjustedBalance", "value": 1 },
    } } } });
    let mut world = closed_on_a_nan_balance(&frozen);
    assert!(world.resident.follow_trades(false));
    assert_eq!(frozen_value(&world.resident), None);
}

// TEAL-1058: so does a pass over the symbol that comes first, which else forgets it saw the trade. Under a
// percentage the pass waits for the balance before it looks, so the max loss is a fixed one here
#[tokio::test]
async fn a_pass_on_a_nan_balance_ends_a_closed_trades_max_loss_too() {
    let mut world = closed_on_a_nan_balance(&frozen_long(1));
    world.round(true).await;
    assert_eq!(frozen_value(&world.resident), None);
}

// TEAL-1071: while a client writes, the exchange is not asked, and nor does the resident wake itself to ask.
#[tokio::test]
async fn the_exchange_is_asked_only_while_the_resident_writes() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.venue.fresh_positions.set(true);
    world.venue.show(vec![]);
    world.held.set(true);
    world.resident.deliver(&frozen_long(1));
    world.resident.follow_trades(true);
    clock.set(1_300_000.0);
    world.resident.ask_exchange();
    assert_eq!(
        (world.venue.asked(), world.resident.closed_trades_due()),
        (0, None)
    );
    world.held.set(false);
    for (at, asked) in [
        (1_300_000.0, 1),
        (1_314_999.0, 1),
        (1_315_000.0, 2),
        (1_344_999.0, 2),
        (1_345_000.0, 3),
    ] {
        clock.set(at);
        world.resident.ask_exchange();
        assert_eq!(world.venue.asked(), asked, "at {at}");
    }
    assert_eq!(world.resident.closed_trades_due(), Some(1_405_000.0));
    assert_eq!(frozen_value(&world.resident), Some(25.0));
}

// TEAL-1071: one that closes and gives way to another while a write is out is over all the same.
#[tokio::test(start_paused = true)]
async fn a_trade_that_closes_during_a_write_is_over() {
    let mut world = world();
    let venue = world.venue.clone();
    let long = venue.store.borrow().positions.clone();
    world.resident.deliver(&frozen_long(1));
    world.resident.follow_trades(true);
    venue.silent.set(true);
    let (_tx, rx) = mpsc::unbounded_channel();
    world.resident.inputs = Some(rx);
    tokio::task::LocalSet::new()
        .run_until(async {
            tokio::task::spawn_local(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                assert_eq!(venue.sent.borrow().len(), 1, "the write is out");
                venue.close();
                tokio::time::sleep(Duration::from_secs(1)).await;
                venue.show(long);
            });
            world.round(true).await;
        })
        .await;
    assert_ne!(frozen_value(&world.resident), Some(25.0));
    assert!(world.resident.rechecks.contains_key(REPLAN_RECHECK));
}

// CodeRabbit (#4495): the web runs a round on every frame, the resident only on rows. A gone entry's
// record waits 15 s on an out-of-date order list, so the resident wakes itself when that wait ends.
// That wait is the crate's on a venue whose resident plans on a stale list (`OrderCoverage::Loaded`);
// one that tells its unreadable orders waits for a current list instead (TEAL-935).
#[tokio::test]
async fn a_stale_order_list_wakes_the_resident_when_its_wait_ends() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    for stale in [true, false] {
        clock.0.set(1_000_000.0);
        let mut world = world();
        world.resident.coverage = OrderCoverage::Loaded;
        world.resident.check_order_view = None;
        {
            let mut store = world.venue.store.borrow_mut();
            store.positions.clear();
            store.loaded.as_mut().unwrap().orders_stale = stale;
        }
        let mut resting = delivery(1, true);
        resting.frozen = json!({ ACCOUNT: { SYMBOL: { "long": {
            "value": 60.0,
            "from": { "kind": "amount", "value": 100 },
            "resting": true,
        } } } });
        world.resident.deliver(&resting);
        let kept = |world: &World| {
            let policy = world.resident.policy.as_ref().unwrap();
            policy.state.frozen()[ACCOUNT][SYMBOL]["long"].is_object()
        };
        assert!(kept(&world));
        world.round(true).await;
        assert_eq!(kept(&world), stale);
        let own = [(STALE_ORDERS_RECHECK.to_owned(), 1_015_000.0)];
        let own: BTreeMap<_, _> = own.into_iter().filter(|_| stale).collect();
        assert_eq!(world.resident.rechecks, own, "its own wake-up alone");
        let due = own.values().copied().next();
        if let Some(due) = due {
            clock.0.set(due);
            world.resident.rechecks.clear();
            world.round(true).await;
            assert!(kept(&world), "no wait proves the entry gone (TEAL-1099)");
            assert!(world.resident.rechecks.is_empty(), "it wakes once");
        }
    }
    set_current(previous);
}

// TEAL-1099: a list can come up to date with no row changed, and what waited for it goes then, not at the next entry
#[tokio::test]
async fn a_list_back_up_to_date_wakes_the_resident_to_drop_a_resting_record() {
    let _clock = ClockGuard::at(1_000_000.0);
    for (orders_stale, positions_stale) in [(true, false), (false, true)] {
        let mut world = world();
        let set = |world: &World, orders_stale, positions_stale| {
            let mut store = world.venue.store.borrow_mut();
            store.positions.clear();
            let loaded = store.loaded.as_mut().unwrap();
            (loaded.orders_stale, loaded.positions_stale) = (orders_stale, positions_stale);
        };
        set(&world, orders_stale, positions_stale);
        let mut resting = frozen_long(1);
        resting.frozen[ACCOUNT][SYMBOL]["long"]["resting"] = json!(true);
        world.resident.deliver(&resting);
        world.round(true).await;
        assert_eq!(frozen_value(&world.resident), Some(25.0));
        assert!(
            !world.resident.wakes(&Change::default()),
            "still out of date"
        );
        set(&world, false, false);
        assert!(world.resident.wakes(&Change::default()));
        world.round(true).await;
        assert_eq!(frozen_value(&world.resident), None);
        assert!(!world.resident.wakes(&Change::default()), "it wakes once");
    }
}

// TEAL-1099: what waits on the positions alone does not wait for an order list that is still out of date
#[tokio::test]
async fn a_positions_list_back_up_to_date_wakes_the_resident_once_beside_a_stale_order_list() {
    let _clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    set_loaded(&world, |loaded| {
        (loaded.orders_stale, loaded.positions_stale) = (true, true);
    });
    world.round(true).await;
    assert!(!world.resident.wakes(&Change::default()));
    set_loaded(&world, |loaded| loaded.positions_stale = false);
    assert!(world.resident.wakes(&Change::default()));
    world.round(true).await;
    assert!(!world.resident.wakes(&Change::default()), "it wakes once");
}

// TS staleOrdersWaited: the list asked for on a reconnect gets its own wait, and with no row to wake it
// the resident wakes when that one ends (TEAL-1060). That wait is the crate's where the resident plans
// on a stale list (`OrderCoverage::Loaded`); a venue that tells its unreadable orders waits (TEAL-935).
#[tokio::test]
async fn a_reconnect_starts_the_wait_on_a_stale_order_list_over() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.resident.coverage = OrderCoverage::Loaded;
    world.resident.check_order_view = None;
    {
        let mut store = world.venue.store.borrow_mut();
        store.positions.clear();
        store.loaded.as_mut().unwrap().orders_stale = true;
    }
    let due = |world: &World| world.resident.rechecks.get(STALE_ORDERS_RECHECK).copied();
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(due(&world), Some(1_015_000.0));
    clock.set(1_002_000.0);
    world.connected.set(false);
    world.resident.note_connection();
    clock.set(1_022_000.0);
    world.connected.set(true);
    world.resident.rechecks.clear();
    assert!(!world.resident.note_connection());
    assert_eq!(due(&world), Some(1_037_000.0));
}

fn tickers_only() -> Change {
    Change {
        tickers: true,
        ..Change::default()
    }
}

fn balance_frame() -> Change {
    Change {
        balance: true,
        ..Change::default()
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
    world.round(true).await;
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
    world.round(true).await;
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
    refused.round(true).await;
    unknown.round(true).await;
    clock.0.set(1_200_000.0);
    refused.round(true).await;
    unknown.round(true).await;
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
    unknown.round(true).await;
    unknown.venue.store.borrow_mut().orders.clear();
    clock.0.set(1_400_000.0);
    unknown.round(true).await;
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
    refused.round(true).await;
    unknown.round(true).await;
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
    refused.round(true).await;
    unknown.round(true).await;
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
    unknown.round(true).await;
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
        world.round(true).await;
        let landed = full_stop_at(shown, world.placed()[0].trigger_price.unwrap());
        world.venue.store.borrow_mut().orders.push(landed);
        clock.0.set(1_001_000.0);
        world.round(true).await;
        world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
        clock.0.set(1_200_000.0);
        world.round(true).await;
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
    world.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    {
        let mut store = world.venue.store.borrow_mut();
        store.orders.push(full_stop_at("trader-canary", trigger));
        store.orders.push(full_stop_at("auto-1", trigger));
    }
    clock.0.set(1_001_000.0);
    world.round(true).await;
    world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    clock.0.set(1_200_000.0);
    world.round(true).await;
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
            first.round(true).await;
            assert_eq!(first.resident.held().len(), 1);
        }
        let mut world = world_holding(holds);
        let mut own = resting_stop("own-1");
        own.client_order_id = Some("tsaslown1aaaaaaaaaaaaaaa".into());
        world.venue.store.borrow_mut().orders.push(own);
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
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
    first.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();

    let mut successor = world_holding(holds);
    let landed = full_stop_at("auto-1", trigger);
    successor.venue.store.borrow_mut().orders.push(landed);
    successor.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    clock.0.set(1_200_000.0);
    successor.resident.deliver(&delivery(1, true));
    successor.round(true).await;
    let writes = successor.writes();
    assert!(
        !writes.is_empty() && !writes.contains(&"place"),
        "{writes:?}: {:?}",
        successor.venue.sent.borrow()
    );
    assert!(successor.resident.held().is_empty());
    set_current(previous);
}

// #4464 review H: an inherited hold's stop that shows while the round waits on another side's
// write ends the hold, and the placement planned before it showed is planned again, not sent
// beside it: whether this side's own send ends it or another resident sharing the holds does
// (review I). ADA's position is listed first, so its write goes first.
#[tokio::test]
async fn a_hold_ended_mid_round_replans_its_side_rather_than_placing_beside_it() {
    for elsewhere in [false, true] {
        hold_ended_mid_round(elsewhere).await;
    }
}

async fn hold_ended_mid_round(elsewhere: bool) {
    let clock = ClockGuard::at(1_000_000.0);
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    first.resident.deliver(&delivery(1, true));
    first.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();

    clock.set(1_200_000.0);
    let mut successor = world_holding(holds.clone());
    {
        let mut store = successor.venue.store.borrow_mut();
        let mut ada = market();
        ada.id = "ADAUSDT".into();
        ada.symbol = "ADAUSDT".into();
        ada.base = "ADA".into();
        store.markets.insert("ADAUSDT".into(), ada);
        let mut ticker = store.tickers[SYMBOL].clone();
        ticker.symbol = "ADAUSDT".into();
        store.tickers.insert("ADAUSDT".into(), ticker);
        let mut position = store.positions[0].clone();
        position.id = "ADAUSDT:long".into();
        position.symbol = "ADAUSDT".into();
        store.positions.insert(0, position);
    }
    let venue = Rc::downgrade(&successor.venue);
    *successor.venue.answer.borrow_mut() = Some(Box::new(move |command| match command {
        Command::PlaceOrders { orders, .. } if orders[0].symbol == "ADAUSDT" => {
            if let Some(venue) = venue.upgrade() {
                venue
                    .store
                    .borrow_mut()
                    .orders
                    .push(full_stop_at("auto-1", trigger));
            }
            if elsewhere {
                // a predecessor's round saw it show and ended the shared hold
                let key = side_key(SYMBOL, engine::OrderSide::Sell);
                holds.lock().unwrap().release(&key, executor::now_ms());
            }
            Ok(r#"["ada-own"]"#.to_owned())
        }
        _ => Ok(r#"["auto-2"]"#.to_owned()),
    }));
    successor.resident.deliver(&delivery(1, true));
    successor.round(true).await;
    let symbols: Vec<String> = successor
        .placed()
        .iter()
        .map(|order| order.symbol.clone())
        .collect();
    assert_eq!(
        symbols,
        ["ADAUSDT"],
        "no BTC stop beside auto-1 ({elsewhere})"
    );
    assert!(
        !successor
            .resident
            .held()
            .contains_key(&side_key(SYMBOL, engine::OrderSide::Sell)),
        "the shown stop ended its hold"
    );
}

// #4464 review J1: a write's answer settles only the holds it took. Here another resident sharing
// the holds saw the amend show, ended its hold and took the side for its own write before the
// answer came: that hold stays. The control is the write's own hold, which the answer ends.
#[tokio::test]
async fn a_late_answer_leaves_another_writes_hold_on_its_side() {
    for replaced in [false, true] {
        let clock = ClockGuard::at(1_000_000.0);
        let holds = Holds::default();
        let trigger = confirmed_auto_1(&holds, &clock).await;
        clock.set(1_200_000.0);
        let mut world = world_holding(holds.clone());
        {
            let mut store = world.venue.store.borrow_mut();
            store.orders.push(full_stop_at("auto-1", trigger));
            store.positions[0].entry_price = 59_500.0;
        }
        let key = side_key(SYMBOL, engine::OrderSide::Sell);
        let shared = holds.clone();
        let answered = key.clone();
        *world.venue.answer.borrow_mut() = Some(Box::new(move |_| {
            if replaced {
                let mut held = shared.lock().unwrap();
                held.release(&answered, executor::now_ms());
                let other = Unresolved::new(SYMBOL, engine::OrderSide::Sell, ids(&["b-1"]));
                held.hold(answered.clone(), other, executor::now_ms());
            }
            Ok("null".to_owned())
        }));
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        assert_eq!(world.writes(), ["amend"], "{replaced}");
        let held = holds.lock().unwrap();
        assert_eq!(
            held.get(&key).map(|placement| placement.ids.clone()),
            replaced.then(|| ids(&["b-1"])),
            "{replaced}"
        );
    }
}

fn ids(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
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
        world.round(true).await;
        let mut leg = full_stop_at("leg-1", world.placed()[0].trigger_price.unwrap());
        leg.parent_id = Some(group.into());
        leg.extra = scope.map(|scope| engine::OrderExtra {
            stop_scope: Some(scope),
            ..Default::default()
        });
        world.venue.store.borrow_mut().orders.push(leg);
        clock.0.set(1_001_000.0);
        world.round(true).await;
        assert_eq!(world.resident.held().is_empty(), own, "{group} {scope:?}");
        world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
        clock.0.set(1_200_000.0);
        world.round(true).await;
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

#[tokio::test]
async fn orderly_stop_filled_before_listing_releases_its_side() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    for (own, show_closed) in [(false, false), (false, true), (true, false), (true, true)] {
        clock.0.set(1_000_000.0);
        let mut world = world();
        world.venue.store.borrow_mut().venue = "woofi".into();
        *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["group-1"]"#.to_owned())));
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        assert_eq!(world.placed().len(), 1);
        assert!(!world.resident.held().is_empty());

        let mut leg = full_stop_at("leg-1", world.placed()[0].trigger_price.unwrap());
        leg.parent_id = Some(if own { "group-1" } else { "trader-group" }.into());
        leg.status = engine::OrderStatus::Closed;
        leg.filled = 0.1;
        if show_closed {
            let mut inherited = leg.clone();
            inherited.extra.get_or_insert_default().stop_scope =
                Some(engine::StopScope::Standalone);
            world.venue.store.borrow_mut().orders.push(inherited);
            world.round(true).await;
            assert!(
                !world.resident.held().is_empty(),
                "a group row can inherit the root's status"
            );
            world.venue.store.borrow_mut().orders.pop();
        }
        let group = engine::FilledStopGroup {
            group_id: leg.parent_id.clone().unwrap(),
            symbol: SYMBOL.into(),
            side: engine::OrderSide::Sell,
        };
        {
            let mut store = world.venue.store.borrow_mut();
            if show_closed {
                store.orders.push(leg);
            }
        }
        if show_closed {
            world.resident.settle_filled(&[Fill {
                id: None,
                order_id: "leg-1".into(),
                symbol: SYMBOL.into(),
                side: engine::OrderSide::Sell,
                price: 57_000.0,
                amount: 0.1,
            }]);
        }
        clock.0.set(1_100_000.0);
        world.round(true).await;
        assert!(
            !world.resident.held().is_empty(),
            "the position still reads open"
        );
        assert_eq!(
            world.placed().len(),
            1,
            "no write against pre-fill exposure"
        );

        let mut native = safe_cex_engine::Store::default();
        native.set_filled_stop_groups([group].into());
        {
            let mut store = world.venue.store.borrow_mut();
            store.filled_stop_groups = native.filled_stop_groups();
            store.positions[0].contracts = 0.0;
        }
        if own {
            let mut pending = full_stop_at("other-leg", 57_000.0);
            pending.parent_id = Some("group-1".into());
            pending.status = engine::OrderStatus::Updating;
            world.venue.store.borrow_mut().orders.push(pending);
            world.round(true).await;
            assert!(!world.resident.held().is_empty());
            world.venue.store.borrow_mut().orders.pop();
        }
        if own && !show_closed {
            world.venue.store.borrow_mut().positions[0].contracts = 0.2;
            *world.venue.answer.borrow_mut() =
                Some(Box::new(|_| Ok(r#"["next-group"]"#.to_owned())));
            clock.0.set(1_200_000.0);
            world.round(false).await;
            assert_eq!(
                world.placed().len(),
                2,
                "the grouped fill wakes maintenance"
            );
            continue;
        }
        world.round(true).await;
        assert_eq!(
            world.resident.held().is_empty(),
            own,
            "own={own} show_closed={show_closed}"
        );

        world.venue.store.borrow_mut().positions[0].contracts = 0.2;
        *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["next-group"]"#.to_owned())));
        clock.0.set(1_200_000.0);
        world.round(true).await;
        assert_eq!(world.placed().len(), if own { 2 } else { 1 });
    }
    set_current(previous);
}

#[test]
fn orderly_group_row_closed_by_its_root_requires_native_terminal_evidence() {
    let mut store = long_store();
    store.venue = "woofi".into();
    let held = Unresolved::new(
        SYMBOL,
        engine::OrderSide::Sell,
        BTreeSet::from(["root".into()]),
    );
    let mut child = resting_stop("child");
    child.parent_id = Some("root".into());
    child.extra.get_or_insert_default().stop_scope = Some(engine::StopScope::Standalone);
    child.status = engine::OrderStatus::Closed;
    child.filled = child.amount / 4.0;
    child.remaining = child.amount - child.filled;
    store.orders.push(child);
    assert!(held.reconciled(&store, OrderCoverage::Current).is_none());

    store.positions.clear();
    assert!(held.reconciled(&store, OrderCoverage::Current).is_none());

    store.orders[0].filled = store.orders[0].amount;
    store.orders[0].remaining = 0.0;
    assert!(held.reconciled(&store, OrderCoverage::Current).is_none());

    store.orders[0].filled = 0.0;
    store.orders[0].status = engine::OrderStatus::Canceled;
    assert!(matches!(
        held.reconciled(&store, OrderCoverage::Current),
        Some(Reconciled::Ended)
    ));
}

// TEAL-959: Bitunix lists the resident's stop as `<order>__<position>__sl` once a take profit
// joins it; the hold its placement left ends on that name too, so the side is maintained again.
#[tokio::test]
async fn a_bitunix_stop_shown_beside_a_take_profit_settles_its_hold() {
    let mut world = world();
    world.venue.store.borrow_mut().venue = "bitunix".into();
    *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["77"]"#.to_owned())));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(!world.resident.held().is_empty());
    let shown = full_stop_at("77__9__sl", world.placed()[0].trigger_price.unwrap());
    world.venue.store.borrow_mut().orders.push(shown);
    world.round(true).await;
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
    world.round(true).await;
    world.venue.store.borrow_mut().orders.clear();
    world.round(true).await;
    world.held.set(false);
    clock.0.set(1_001_000.0);
    world.round(true).await;
    assert!(world.placed().is_empty(), "{:?}", world.writes());
    clock.0.set(1_005_500.0);
    world.round(true).await;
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
    world.round(true).await;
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
    world.round(true).await;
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
    cancelled.round(true).await;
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
    world.round(true).await;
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
        world.round(true).await;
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
            first.round(true).await;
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
        world.round(true).await;
        clock.0.set(1_010_000.0);
        world.round(true).await;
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
        let round = first.round(true);
        tokio::pin!(round);
        let waiting = tokio::time::timeout(Duration::from_secs(1), &mut round).await;
        assert!(waiting.is_err(), "still waiting for its answer");
    }
    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery(1, true));
    // past the maintainer's frame hold each time, so each round plans that placement again
    for at in [1_000_000.0, 1_200_000.0, 1_400_000.0] {
        clock.0.set(at);
        successor.round(true).await;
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

pub(crate) fn resting_stop(id: &str) -> engine::Order {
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
        world.round(true).await;
    }
    clock.0.set(1_200_000.0);
    for world in [&mut absent, &mut empty] {
        world.round(true).await;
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
    // TEAL-898 1: flat is `side_open`'s, zero contracts and zero notional
    absent.venue.store.borrow_mut().positions[0].contracts = 0.0;
    absent.venue.store.borrow_mut().positions[0].notional = 0.0;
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
    world.round(true).await;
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
        admit: Arc::new(move |_, _, enqueue| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            enqueue();
            Some(Box::new(Held(counted.clone())) as WriteHold)
        }),
        delivered: Arc::new(|| 0),
        authority: crate::resident_auto_stop::authorizing(),
        holds: Holds::default(),
    });
    world.venue.silent.set(true);
    world.resident.deliver(&delivery(1, true));
    {
        let round = world.round(true);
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
    idle.round(true).await;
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
    busy.round(true).await;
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
    first.round(true).await;
    assert_eq!(first.placed().len(), 1);

    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery(1, true));
    successor.round(true).await;
    assert!(
        successor.placed().is_empty(),
        "{:?}",
        successor.venue.sent.borrow()
    );
    let mut fresh = world();
    fresh.resident.deliver(&delivery(1, true));
    fresh.round(true).await;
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
        let round = first.round(true);
        tokio::pin!(round);
        let waiting = tokio::time::timeout(Duration::from_secs(1), &mut round).await;
        assert!(waiting.is_err(), "still waiting for its answer");
    }
    assert_eq!(first.placed().len(), 1, "queued, then cut short");

    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery(1, true));
    successor.round(true).await;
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
    first.round(true).await;
    assert_eq!(first.placed().len(), 1);
    assert!(first.resident.held().is_empty());

    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery(1, true));
    successor.round(true).await;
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
        world.round(true).await;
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
    world.round(true).await;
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
                admit: Arc::new(move |_, _, _| {
                    admit.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    None
                }),
                delivered: Arc::new(move || {
                    delivered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    0
                }),
                authority: crate::resident_auto_stop::authorizing(),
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
    first.round(true).await;
    assert_eq!(first.placed().len(), 1);
    assert!(
        first.owned_frames().is_empty(),
        "nobody holds the account live to hear it"
    );
    let record = first.joined_record().await;
    first.held.set(true);
    first.round(false).await;
    assert_eq!(
        first.owned_frames().len(),
        1,
        "an unchanged record is not resent"
    );

    let mut restarted = world();
    restarted.resident.deliver(&delivery_with(&record));
    restarted.round(true).await;
    assert!(
        restarted.placed().is_empty(),
        "{record} {:?}",
        restarted.venue.sent.borrow()
    );
    assert_eq!(restarted.resident.held().len(), 1);

    let mut control = world();
    control.resident.deliver(&delivery(1, true));
    control.round(true).await;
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
    first.round(true).await;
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
    after_release.round(true).await;
    assert_eq!(after_release.placed().len(), 1, "{released}");
    let mut still_held = restart(&while_held);
    still_held.round(true).await;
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
    first.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();
    let stale = first.joined_record().await;
    let mut row = full_stop_at("auto-1", trigger);
    row.status = engine::OrderStatus::Canceled;
    first.venue.store.borrow_mut().orders = vec![row];
    first.round(false).await;
    assert!(holds.lock().unwrap().is_empty());

    let mut successor = world_holding(holds);
    successor.resident.deliver(&delivery_with(&stale));
    successor.round(true).await;
    assert_eq!(successor.placed().len(), 1, "the box released it");
    let mut elsewhere = world();
    elsewhere.resident.deliver(&delivery_with(&stale));
    elsewhere.round(true).await;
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
    first.round(true).await;
    let record = first.joined_record().await;

    let mut restarted = world();
    restarted.resident.deliver(&delivery_with(&record));
    restarted.round(true).await;
    assert!(restarted.placed().is_empty(), "within its answer bound");

    clock.0.set(1_000_000.0 + WRITE_ANSWER.as_millis() as f64);
    restarted
        .venue
        .store
        .borrow_mut()
        .orders
        .push(resting_stop("unknown"));
    restarted.round(true).await;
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
        restarted.round(true).await;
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
    restarted.round(true).await;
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
    restarted.round(true).await;
    assert!(restarted.resident.held().is_empty(), "nothing can rest");
    // the maintainer's own backoff on the refused placements above, then it places
    clock.0.set(1_400_000.0);
    restarted.round(true).await;
    assert_eq!(
        restarted.placed().len(),
        1,
        "control: the side is maintained again"
    );
    set_current(previous);
}

#[tokio::test]
async fn an_aged_restored_hold_waits_for_native_coverage_before_publishing_release() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut first = world();
    *first.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[]))));
    first.resident.deliver(&delivery(1, true));
    first.round(true).await;
    let record = first.joined_record().await;

    let mut restarted = world();
    restarted.held.set(true);
    restarted.resident.deliver(&delivery_with(&record));
    restarted.resident.round(false).await;
    assert_eq!(restarted.owned_frames().len(), 1);
    assert!(!restarted.resident.held().is_empty());
    clock.0.set(1_000_000.0 + WRITE_ANSWER.as_millis() as f64);
    assert!(OrderCoverage::Current.covers(&restarted.venue.store()));
    let native_current = Rc::new(Cell::new(false));
    let check_state = native_current.clone();
    restarted.resident.check_order_view = Some(Box::new(move || {
        let is_current = check_state.get();
        Box::pin(async move { is_current })
    }));

    restarted.resident.round(false).await;
    assert!(
        !restarted.resident.held().is_empty(),
        "an unconfirmed order view cannot release the restored hold"
    );
    assert_eq!(restarted.owned_frames().len(), 1);
    native_current.set(true);
    restarted.resident.round(false).await;
    assert!(restarted.resident.held().is_empty());
    assert_eq!(restarted.owned_frames().len(), 2);
    set_current(previous);
}

#[tokio::test]
async fn a_hold_aging_during_confirmation_waits_for_the_next_order_view() {
    use safe_cex_algos::executor::set_current;
    let now = 1_000_000.0;
    let clock = Rc::new(Clock(Cell::new(now)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    let side = engine::OrderSide::Sell;
    let ready = side_key(SYMBOL, side);
    let younger = side_key("ETHUSDT", side);
    let deadline = now - WRITE_ANSWER.as_millis() as f64;
    world.resident.hold(
        ready.clone(),
        1,
        Unresolved::restored(SYMBOL, side, BTreeSet::new(), deadline),
    );
    world.resident.hold(
        younger.clone(),
        2,
        Unresolved::restored("ETHUSDT", side, BTreeSet::new(), deadline + 1.0),
    );
    let resume_clock = clock.clone();
    world.resident.check_order_view = Some(Box::new(move || {
        let resume_clock = resume_clock.clone();
        Box::pin(async move {
            resume_clock.0.set(now + 1.0);
            true
        })
    }));
    world.resident.round(false).await;
    assert!(!world.resident.held().contains_key(&ready));
    assert!(
        world.resident.held().contains_key(&younger),
        "the native read predates this hold's answer deadline"
    );
    world.resident.check_order_view = Some(Box::new(|| Box::pin(async { true })));
    world.resident.round(false).await;
    assert!(world.resident.held().is_empty());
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
    world.round(true).await;
    let first = world.joined_record().await;
    world.held.set(true);
    world.round(false).await;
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
            world.round(true).await;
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
        world.round(true).await;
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
    world.round(true).await;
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
        world.round(true).await;
        assert!(world.resident.held().is_empty(), "the hold already settled");
        assert!(world.writes().is_empty(), "the client is still the writer");

        world.resident.deliver(&delivery_with(&later));
        world.held.set(false);
        world.round(true).await;
        clock
            .0
            .set(1_000_000.0 + TAKEOVER_SETTLE.as_millis() as f64);
        world.round(true).await;
        assert!(
            world.writes().iter().all(|write| *write == "place"),
            "claim arrived first: {claim_first}, writes: {:?}",
            world.writes()
        );
    }
    set_current(previous);
}

/// Review B of #4479: the page disowns the slot as it sends the trader's stop, the exchange refuses
/// that and the page owns the stop again, all on a clock behind the box's.
#[tokio::test]
async fn a_stop_the_page_took_back_after_a_refused_send_is_moved_again() {
    for refused in [false, true] {
        let clock = ClockGuard::at(1_000_000.0);
        let holds = Holds::default();
        let trigger = confirmed_auto_1(&holds, &clock).await;
        let mut world = world_holding(holds);
        {
            let mut store = world.venue.store.borrow_mut();
            store.orders.push(full_stop_at("auto-1", trigger));
            store.positions[0].entry_price = 59_500.0;
        }
        let account = world.resident.account.clone();
        let mut record = json!({ "disowned": { &account: { "auto-1": 700_000.0 } } });
        world.resident.deliver(&delivery_with(&record));
        world.round(true).await;
        assert!(touched(&world).is_empty(), "the trader's while it is sent");
        if refused {
            record["ids"] = json!({ &account: { "auto-1": 700_500.0 } });
        }
        world.resident.deliver(&delivery_with(&record));
        world.round(true).await;
        assert_eq!(!touched(&world).is_empty(), refused);
    }
}

#[tokio::test]
async fn a_claimed_stop_shown_before_the_order_list_loads_is_never_moved() {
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
    let record = held_and_disowned(&world, 1_000.0, 500.0);
    world.resident.deliver(&delivery_with(&record));
    // this box's own acknowledgement, on its own clock
    let account = world.resident.account.clone();
    world
        .resident
        .policy
        .as_mut()
        .unwrap()
        .state
        .remember_own_auto_stop("slot-1", &account, 1_001.0);
    world.round(true).await;
    assert!(world.writes().is_empty(), "the order list is not read yet");
    world
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .orders = true;
    world.round(true).await;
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
        world.round(true).await;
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
        world.round(false).await;
        assert_eq!(world.resident.held().is_empty(), ends, "{record}");
    }
    set_current(previous);
}

/// A change a test makes to the fixture's store.
type StoreEdit<'a> = Box<dyn Fn(&World) + 'a>;

/// A clock the maintainer reads, set back on drop.
struct ClockGuard {
    clock: Rc<Clock>,
    previous: Option<Rc<dyn executor::Executor>>,
}

impl ClockGuard {
    fn at(ms: f64) -> Self {
        let clock = Rc::new(Clock(Cell::new(ms)));
        let previous = executor::set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
        ClockGuard { clock, previous }
    }

    fn set(&self, ms: f64) {
        self.clock.0.set(ms);
    }
}

impl Drop for ClockGuard {
    fn drop(&mut self) {
        executor::set_current(self.previous.take());
    }
}

/// The fixture after its first round placed `auto-1` (acknowledged, not yet shown) on `venue`.
async fn placed_auto_1(venue: &str) -> (World, f64) {
    let mut world = world();
    world.venue.store.borrow_mut().venue = venue.into();
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    (world, trigger)
}

fn set_loaded(world: &World, set: impl FnOnce(&mut Loaded)) {
    set(world.venue.store.borrow_mut().loaded.as_mut().unwrap());
}

// TEAL-898 1 (Codex r5): a fill ends a hold only on a positions read that proves its side flat,
// the risk crate's `side_open`. An empty read that is not complete, or a row of zero contracts
// whose notional is not zero, proves nothing: restoring the rest of the position must not place a
// second stop. The control is a complete read with no row, which is flat.
#[tokio::test]
async fn a_fill_ends_a_hold_only_on_a_side_proven_flat() {
    let clock = ClockGuard::at(1_000_000.0);
    let fill = Fill {
        id: None,
        order_id: "auto-1".into(),
        symbol: SYMBOL.into(),
        side: engine::OrderSide::Sell,
        price: 57_000.0,
        amount: 0.01,
    };
    let unproven: [(&str, StoreEdit<'_>); 3] = [
        (
            "an out-of-date empty read (TEAL-1099)",
            Box::new(|world: &World| {
                world.venue.store.borrow_mut().positions.clear();
                set_loaded(world, |loaded| loaded.positions_stale = true);
            }),
        ),
        (
            "an incomplete empty read",
            Box::new(|world: &World| {
                world.venue.store.borrow_mut().positions.clear();
                set_loaded(world, |loaded| loaded.positions_complete = false);
            }),
        ),
        (
            "zero contracts, nonzero notional",
            Box::new(|world: &World| {
                world.venue.store.borrow_mut().positions[0].contracts = 0.0;
            }),
        ),
    ];
    for (case, read) in unproven {
        clock.set(1_000_000.0);
        let (mut world, _) = placed_auto_1("bybit").await;
        world.resident.settle_filled(std::slice::from_ref(&fill));
        read(&world);
        world.settle_shown();
        assert!(!world.resident.held().is_empty(), "{case}");
        // the rest of the position comes back: still one stop
        world.venue.store.borrow_mut().positions = long_store().positions;
        world.venue.store.borrow_mut().positions[0].contracts = 0.09;
        set_loaded(&world, |loaded| {
            (loaded.positions_complete, loaded.positions_stale) = (true, false);
        });
        clock.set(1_200_000.0);
        world.round(true).await;
        assert_eq!(world.placed().len(), 1, "{case}");
    }
    let (mut control, _) = placed_auto_1("bybit").await;
    control.resident.settle_filled(std::slice::from_ref(&fill));
    control.venue.store.borrow_mut().positions.clear();
    control.settle_shown();
    assert!(control.resident.held().is_empty(), "control: proven flat");
}

// TEAL-898 2 (Codex r5): once the store showed the resident's stop and its hold ended, that stop
// turning Updating or Canceling, or the orders read becoming unloaded, places no second stop. The
// control is the stop gone from an authoritative read, where the side is placed again.
#[tokio::test]
async fn a_shown_stop_turning_transitional_or_orders_unloading_places_nothing() {
    use engine::OrderStatus::{Canceling, Creating, Updating};
    let clock = ClockGuard::at(1_000_000.0);
    let placements = async |change: StoreEdit<'_>| {
        clock.set(1_000_000.0);
        let (mut world, trigger) = placed_auto_1("bybit").await;
        world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-1", trigger)];
        world.round(true).await;
        assert!(world.resident.held().is_empty(), "shown: its hold ended");
        change(&world);
        clock.set(1_200_000.0);
        world.round(true).await;
        world.placed().len()
    };
    let gone = placements(Box::new(|world| {
        world.venue.store.borrow_mut().orders.clear()
    }))
    .await;
    assert_eq!(gone, 2, "control: a stop gone is placed again");
    for status in [Creating, Updating, Canceling] {
        let turned = placements(Box::new(move |world| {
            world.venue.store.borrow_mut().orders[0].status = status;
        }))
        .await;
        assert_eq!(turned, 1, "{status:?}");
    }
    let unloaded = placements(Box::new(|world| {
        world.venue.store.borrow_mut().orders.clear();
        set_loaded(world, |loaded| loaded.orders = false);
    }))
    .await;
    assert_eq!(unloaded, 1, "orders unloaded");
}

/// The fixture with its own stop `auto-1` shown at its trigger and the plan since moved, so the
/// next round writes to it; `answer` answers every write but a placement.
async fn own_stop_to_move(answer: Answer) -> World {
    own_stop_to_move_on("bybit", answer).await
}

async fn own_stop_to_move_on(venue: &str, answer: Answer) -> World {
    let (mut world, trigger) = placed_auto_1(venue).await;
    world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-1", trigger)];
    world.settle_shown();
    assert!(world.resident.held().is_empty());
    world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    *world.venue.answer.borrow_mut() = Some(answer);
    world
}

/// A move at 1,200,000 whose outcome nobody knows, and that left no stop behind, at a venue whose order reads
/// answer `reads`.
async fn failed_move(reads: ReadAnswer) -> (ClockGuard, World) {
    let clock = ClockGuard::at(1_200_000.0);
    let mut world = own_stop_to_move(Box::new(unknown_but_placements)).await;
    world.venue.orders_read.set(reads);
    world.round(true).await;
    assert_eq!(world.writes(), ["place", "amend"]);
    world.venue.store.borrow_mut().orders = vec![];
    (clock, world)
}

/// The lists as asked for at `orders` and `positions`.
fn lists_asked_at(world: &World, orders: f64, positions: f64) {
    let mut store = world.venue.store.borrow_mut();
    store.account_orders_read_at = Some(orders);
    store.positions_requested_at = Some(positions);
}

// TEAL-1617, live on KuCoin: it took the cancel, the engine could not confirm that, and no new stop went out. Two lists
// in a row, each asked for after the move and 2 s apart, prove that the side has none; then one new stop goes out.
#[tokio::test]
async fn a_failed_move_that_left_no_stop_gets_one_after_two_lists() {
    let (clock, mut world) = failed_move(ReadAnswer::Unsupported).await;
    for (now, orders, positions) in [
        // asked for before the move
        (1_201_000.0, 1_199_000.0, 1_199_000.0),
        // the first that counts, then the same one again, one too soon and one with old positions
        (1_202_000.0, 1_201_500.0, 1_201_500.0),
        (1_203_000.0, 1_201_500.0, 1_201_500.0),
        (1_203_400.0, 1_203_000.0, 1_203_000.0),
        (1_204_000.0, 1_203_600.0, 1_201_500.0),
    ] {
        clock.set(now);
        lists_asked_at(&world, orders, positions);
        world.round(true).await;
        assert_eq!(world.writes(), ["place", "amend"], "at {now}");
    }
    let mut placed_at = None;
    for second in 0..30 {
        let now = 1_204_500.0 + 1_000.0 * f64::from(second);
        clock.set(now);
        lists_asked_at(&world, 1_203_600.0, 1_203_600.0);
        world.round(true).await;
        if world.writes().len() > 2 {
            placed_at = Some(now);
            break;
        }
    }
    assert!(
        placed_at.is_some_and(|at| at <= 1_206_000.0),
        "placed at {placed_at:?}"
    );
    // it rests: no second one, whatever lists follow
    let trigger = world.placed()[1].trigger_price.unwrap();
    world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-2", trigger)];
    for now in [1_240_000.0, 1_250_000.0] {
        clock.set(now);
        lists_asked_at(&world, now, now);
        world.round(true).await;
    }
    assert_eq!(world.writes(), ["place", "amend", "place"]);
    let told = world.risk.borrow();
    let failed = told
        .iter()
        .filter(|body| matches!(body, AccountBody::RiskAutoStopFailed { .. }));
    assert_eq!(failed.count(), 1, "the trader hears of it once: {told:?}");
}

// Where the engine proves a read of one symbol, two such reads 2 s apart do it, without a list of the whole account.
#[tokio::test]
async fn a_failed_move_is_settled_by_two_proven_reads_of_its_symbol() {
    let (clock, mut world) = failed_move(ReadAnswer::Covers).await;
    let mut placed_at = None;
    for tick in 1..=20 {
        let now = 1_200_000.0 + 500.0 * f64::from(tick);
        clock.set(now);
        world.venue.store.borrow_mut().positions_requested_at = Some(now);
        world.round(true).await;
        if world.writes().len() > 2 {
            placed_at = Some(now);
            break;
        }
    }
    assert!(
        placed_at.is_some_and(|at| (1_202_000.0..=1_205_000.0).contains(&at)),
        "placed at {placed_at:?}"
    );
    assert_eq!(world.writes(), ["place", "amend", "place"]);
}

// A list that is out of date, a stop that turns up between the two lists, whoever placed it, and a closed position:
// none of them gets a second stop.
#[tokio::test]
async fn a_failed_move_gets_no_stop_without_two_clean_lists() {
    type Change = Box<dyn Fn(&World, usize)>;
    let cases: [(&str, Change); 3] = [
        (
            "stale",
            Box::new(|world, _| set_loaded(world, |loaded| loaded.orders_stale = true)),
        ),
        (
            "a stop turned up",
            Box::new(|world, n| {
                world.venue.store.borrow_mut().orders = match n % 2 {
                    0 => vec![],
                    _ => vec![full_stop_at("late-1", 58_000.0)],
                };
            }),
        ),
        (
            "closed",
            Box::new(|world, _| world.venue.store.borrow_mut().positions.clear()),
        ),
    ];
    for (name, change) in cases {
        let (clock, mut world) = failed_move(ReadAnswer::Unsupported).await;
        for n in 0..8 {
            let now = 1_202_000.0 + 3_000.0 * n as f64;
            clock.set(now);
            change(&world, n);
            lists_asked_at(&world, now, now);
            world.round(true).await;
        }
        assert!(
            !world.writes()[2..].contains(&"place"),
            "{name}: {:?}",
            world.writes()
        );
    }
}

// A list that stays out of date never counts as one without a stop, but the trader hears within 20 s, and once, that
// the position may have none.
#[tokio::test]
async fn a_failed_move_nobody_can_read_is_told_before_the_asking_slows_down() {
    for orders in [true, false] {
        let (clock, mut world) = failed_move(ReadAnswer::Unsupported).await;
        set_loaded(&world, |loaded| match orders {
            true => loaded.orders_stale = true,
            false => loaded.positions_stale = true,
        });
        let alerts = |world: &World| {
            let told = world.risk.borrow();
            let failed =
                |body: &&AccountBody| matches!(body, AccountBody::RiskAutoStopFailed { .. });
            told.iter().filter(failed).count()
        };
        let mut told_at = None;
        for second in 1..=60 {
            let now = 1_200_000.0 + 1_000.0 * f64::from(second);
            clock.set(now);
            world.round(true).await;
            if told_at.is_none() && alerts(&world) > 0 {
                told_at = Some(now);
            }
        }
        assert!(
            told_at.is_some_and(|at| (1_214_000.0..=1_220_000.0).contains(&at)),
            "told at {told_at:?}"
        );
        assert_eq!(alerts(&world), 1);
        assert_eq!(world.writes(), ["place", "amend"]);
    }
}

// The lists are asked for at most every 2 s, and less often once 30 s have not settled it.
#[tokio::test]
async fn a_failed_move_asks_for_lists_at_a_bounded_rate() {
    let (clock, mut world) = failed_move(ReadAnswer::Unsupported).await;
    let asked = |world: &World| {
        let refresh = |command: &&Command| {
            matches!(
                command,
                Command::Venue {
                    action: VenueAction::RefreshOrders { .. },
                    ..
                }
            )
        };
        let listed = world.venue.sent.borrow().iter().filter(refresh).count();
        listed + world.venue.asked.borrow().len()
    };
    let before = asked(&world);
    for tick in 1..=60 {
        clock.set(1_200_000.0 + 500.0 * f64::from(tick));
        world.round(true).await;
    }
    let fast = asked(&world) - before;
    assert!((14..=16).contains(&fast), "{fast} in the first 30 s");
    for tick in 1..=240 {
        clock.set(1_230_000.0 + 500.0 * f64::from(tick));
        world.round(true).await;
    }
    let slow = asked(&world) - before - fast;
    assert!((3..=7).contains(&slow), "{slow} in the next 120 s");
    assert_eq!(world.writes(), ["place", "amend"]);
}

// TEAL-1643, live on KuCoin: another device replaced the resident's stop by one past the max loss. The resident has no
// record to ask whose it is, and waited 30 s beside it. It places the nearer one at once and leaves the other alone.
#[tokio::test]
async fn an_unknown_stop_past_the_max_loss_gets_a_nearer_one_at_once() {
    for (venue, off, at_once) in [
        ("kucoin", 2_000.0, true),
        ("kucoin", -200.0, false),
        ("okx", 2_000.0, false),
    ] {
        let clock = ClockGuard::at(1_200_000.0);
        let (mut world, trigger) = placed_auto_1(venue).await;
        world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-1", trigger)];
        world.settle_shown();
        clock.set(1_215_000.0);
        world.round(true).await;
        world.venue.store.borrow_mut().orders = vec![full_stop_at("foreign", trigger - off)];
        for at in [1_216_000.0, 1_218_000.0, 1_221_000.0] {
            clock.set(at);
            world.round(true).await;
            if world.writes().len() > 1 {
                break;
            }
        }
        let expected: &[&str] = if at_once {
            &["place", "place"]
        } else {
            &["place"]
        };
        assert_eq!(world.writes(), expected, "{venue} {off}");
    }
}

fn unknown_but_placements(command: &Command) -> Result<String, VenueError> {
    match command {
        Command::PlaceOrders { .. } => Ok(r#"["auto-2"]"#.to_owned()),
        _ => Err(refusal(Some(Outcome::Unknown), &[])),
    }
}

// TEAL-898 3 (Codex r5): an amend whose outcome is unknown holds its side like a placement: with
// the store unchanged it is never sent again, nor is anything else written there. The control is
// the store showing the stop at the amended price, which ends the hold.
#[tokio::test]
async fn an_unknown_amend_is_never_resent() {
    let clock = ClockGuard::at(1_200_000.0);
    let mut world = own_stop_to_move(Box::new(unknown_but_placements)).await;
    for at in [1_200_000.0, 1_400_000.0, 1_600_000.0] {
        clock.set(at);
        world.round(true).await;
    }
    assert_eq!(
        world.writes(),
        ["place", "amend"],
        "{:?}",
        world.venue.sent.borrow()
    );
    assert!(!world.resident.held().is_empty());
    let amended = match &world.venue.sent.borrow()[1] {
        Command::AmendOrder { price, .. } => price.unwrap(),
        other => panic!("{other:?}"),
    };
    world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-1", amended)];
    world.settle_shown();
    assert!(world.resident.held().is_empty(), "control: shown amended");
}

// TEAL-898 3 (Codex r5): a consolidating cancel whose outcome is unknown is never sent again with
// the store unchanged. The control is the cancelled stop gone from an authoritative read.
#[tokio::test]
async fn an_unknown_cancel_is_never_resent() {
    let clock = ClockGuard::at(1_000_000.0);
    let trigger = placed_auto_1("bybit").await.1;
    let mut world = world();
    let mut full = full_stop_at("a", trigger);
    full.client_order_id = Some("tsaslaaaaaaaaaaaaaaaaaaa".into());
    let mut partial = resting_stop("b");
    partial.amount = 0.05;
    partial.remaining = 0.05;
    partial.client_order_id = Some("tsaslbaaaaaaaaaaaaaaaaaa".into());
    world.venue.store.borrow_mut().orders = vec![full, partial];
    *world.venue.answer.borrow_mut() = Some(Box::new(unknown_but_placements));
    world.resident.deliver(&delivery(1, true));
    for at in [
        1_000_000.0,
        1_010_000.0,
        1_030_000.0,
        1_060_000.0,
        1_200_000.0,
    ] {
        clock.set(at);
        world.round(true).await;
    }
    assert_eq!(
        world.writes(),
        ["cancel"],
        "{:?}",
        world.venue.sent.borrow()
    );
    assert!(!world.resident.held().is_empty());
    world.venue.store.borrow_mut().orders.pop();
    world.settle_shown();
    assert!(
        world.resident.held().is_empty(),
        "control: the partial is gone"
    );
}

// TEAL-898 3: an amend left without an answer (timed out) or cut short before one holds its side
// too, as a placement does. The control is an answered amend, which holds nothing.
#[tokio::test(start_paused = true)]
async fn an_unanswered_or_cut_short_amend_holds_its_side() {
    let clock = ClockGuard::at(1_200_000.0);
    let control = {
        let mut world = own_stop_to_move(Box::new(|_| Ok("null".to_owned()))).await;
        clock.set(1_200_000.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place", "amend"]);
        world.resident.held().is_empty()
    };
    assert!(control, "control: an applied amend holds nothing");

    let mut timed_out = own_stop_to_move(Box::new(|_| Ok("null".to_owned()))).await;
    timed_out.venue.silent.set(true);
    timed_out.round(true).await;
    assert_eq!(timed_out.writes(), ["place", "amend"]);
    assert!(!timed_out.resident.held().is_empty(), "timed out");

    let mut cut = own_stop_to_move(Box::new(|_| Ok("null".to_owned()))).await;
    cut.venue.silent.set(true);
    {
        let round = cut.round(true);
        tokio::pin!(round);
        let waiting = tokio::time::timeout(Duration::from_secs(1), &mut round).await;
        assert!(waiting.is_err(), "still waiting for its answer");
    }
    assert_eq!(cut.writes(), ["place", "amend"]);
    assert!(!cut.resident.held().is_empty(), "cut short");
}

// Claude r5 (#4417, on TEAL-898): the held-side check runs again inside admission, under the
// locks, so a resident whose outside check passed never overwrites a hold another resident took
// meanwhile, nor writes there. The control admits with the side still free.
#[tokio::test]
async fn admission_refuses_a_side_held_since_the_outside_check() {
    let placements = async |raced: bool| {
        let holds = Holds::default();
        let taken = holds.clone();
        let mut world = world_gated(Gate {
            may_write: Arc::new(|| true),
            admit: Arc::new(move |_, _, enqueue| {
                if raced {
                    taken.lock().unwrap().hold(
                        side_key(SYMBOL, engine::OrderSide::Sell),
                        Unresolved::new(
                            SYMBOL,
                            engine::OrderSide::Sell,
                            BTreeSet::from(["first-1".to_owned()]),
                        ),
                        0.0,
                    );
                }
                enqueue();
                Some(Box::new(()) as WriteHold)
            }),
            delivered: Arc::new(|| 0),
            authority: crate::resident_auto_stop::authorizing(),
            holds: holds.clone(),
        });
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        let kept = holds
            .lock()
            .unwrap()
            .values()
            .flat_map(|held| held.ids().iter().cloned())
            .collect::<Vec<_>>();
        (world.placed().len(), kept)
    };
    assert_eq!(
        placements(false).await,
        (1, vec!["auto-1".to_owned()]),
        "control"
    );
    assert_eq!(placements(true).await, (0, vec!["first-1".to_owned()]));
}

// TEAL-1087: on Hyperliquid and Bitrue the resident reprices its own stop by placing the new one
// first, and cancels the old one only once a current order list shows the new one resting.
#[tokio::test]
async fn a_reprice_on_a_place_first_venue_cancels_once_the_new_stop_shows() {
    let clock = ClockGuard::at(1_000_000.0);
    for venue in ["hyperliquid", "bitrue"] {
        clock.set(1_000_000.0);
        let (mut world, trigger) = placed_auto_1(venue).await;
        let row = |id: &str, at: f64| {
            let mut row = if venue == "bitrue" {
                resting_stop(id)
            } else {
                full_stop_at(id, at)
            };
            row.price = at;
            row
        };
        world.venue.store.borrow_mut().orders = vec![row("auto-1", trigger)];
        world.settle_shown();
        world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
        *world.venue.answer.borrow_mut() = Some(Box::new(|command| match command {
            Command::PlaceOrders { .. } => Ok(r#"["auto-2"]"#.to_owned()),
            _ => Ok("null".to_owned()),
        }));
        clock.set(1_200_000.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place", "place"], "{venue}");
        for at in [1_400_000.0, 1_600_000.0] {
            clock.set(at);
            world.round(true).await;
            assert_eq!(world.writes(), ["place", "place"], "{venue}: never listed");
        }
        let Some(Command::PlaceOrders { orders, .. }) = world.venue.sent.borrow().last().cloned()
        else {
            panic!("a placement");
        };
        // under the venue's own id, with the client id the resident sent
        let mut shown = row("venue-2", orders[0].trigger_price.unwrap());
        shown.client_order_id = orders[0].client_order_id.clone();
        world.venue.store.borrow_mut().orders.push(shown);
        clock.set(1_800_000.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place", "place", "cancel"], "{venue}");
        let sent = world.venue.sent.borrow();
        let old = match sent.last().unwrap() {
            Command::CancelOrders { ids, .. } => ids.clone(),
            Command::CancelOrdersWithSymbols { orders, .. } => {
                orders.iter().map(|order| order.id.clone()).collect()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(old, ["auto-1"], "{venue}");
    }
}

// TEAL-1087: a replacement the venue took and never listed is told once, and holds its side only
// until a later orders read proves it absent; the third in a row stays held
#[tokio::test]
async fn an_unlisted_replacement_is_told_and_frees_its_side_on_a_later_read() {
    let clock = ClockGuard::at(1_000_000.0);
    for venue in ["hyperliquid", "bitrue"] {
        let mut now = 1_000_000.0;
        clock.set(now);
        let (mut world, trigger) = placed_auto_1(venue).await;
        let mut own = if venue == "bitrue" {
            resting_stop("auto-1")
        } else {
            full_stop_at("auto-1", trigger)
        };
        own.price = trigger;
        world.venue.store.borrow_mut().orders = vec![own];
        world.settle_shown();
        let next = Cell::new(1);
        *world.venue.answer.borrow_mut() = Some(Box::new(move |command| match command {
            Command::PlaceOrders { .. } => {
                next.set(next.get() + 1);
                Ok(format!(r#"["auto-{}"]"#, next.get()))
            }
            _ => Ok("null".to_owned()),
        }));
        let mut placed = Vec::new();
        for step in 0..6 {
            world.venue.store.borrow_mut().positions[0].entry_price =
                59_500.0 - 100.0 * f64::from(step);
            now += 60_000.0;
            clock.set(now);
            world.round(true).await;
            placed.push(world.writes().len());
            // no read asked for after the answer: still held, and each missed stop is told once
            now += 20_000.0;
            clock.set(now);
            world.round(true).await;
            assert_eq!(world.writes().len(), placed[placed.len() - 1], "{venue}");
            assert_eq!(
                auto_stop_failures(&world).len(),
                placed[placed.len() - 1] - 1,
                "{venue}: {step}"
            );
            world.venue.store.borrow_mut().account_orders_read_at = Some(now);
        }
        assert_eq!(
            placed,
            [2, 3, 4, 4, 4, 4],
            "{venue}: three in a row at most"
        );
        assert!(
            !world.writes().contains(&"cancel"),
            "{venue}: the old stop stays"
        );
    }
}

/// A resident on `venue` with its stop resting and a replacement accepted as `auto-2` at 1,060 s, unlisted.
async fn replacement_accepted(clock: &ClockGuard, venue: &str) -> World {
    clock.set(1_000_000.0);
    let (mut world, trigger) = placed_auto_1(venue).await;
    let mut own = if venue == "bitrue" {
        resting_stop("auto-1")
    } else {
        full_stop_at("auto-1", trigger)
    };
    own.price = trigger;
    world.venue.store.borrow_mut().orders = vec![own];
    world.settle_shown();
    *world.venue.answer.borrow_mut() = Some(Box::new(|command| match command {
        Command::PlaceOrders { .. } => Ok(r#"["auto-2"]"#.to_owned()),
        _ => Ok("null".to_owned()),
    }));
    world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    clock.set(1_060_000.0);
    world.round(true).await;
    assert_eq!(world.writes(), ["place", "place"], "{venue}");
    assert!(auto_stop_failures(&world).is_empty(), "{venue}");
    world
}

// TEAL-1087: a stop never seen is told once, whether its hold ends before the 15 s look or after it.
#[tokio::test]
async fn a_missed_stop_is_told_once_whenever_the_read_lands() {
    let clock = ClockGuard::at(1_000_000.0);
    for venue in ["hyperliquid", "bitrue"] {
        for (read_after, shows, told) in [
            (12_000.0, false, 1),
            (20_000.0, false, 1),
            (12_000.0, true, 0),
        ] {
            let case = format!("{venue}: read at {read_after}, shown {shows}");
            let mut world = replacement_accepted(&clock, venue).await;
            let sent = world.placed().last().cloned().unwrap();
            for after in [5_000.0, 12_000.0, 15_100.0, 20_000.0, 40_000.0] {
                clock.set(1_060_000.0 + after);
                if after == read_after {
                    let mut store = world.venue.store.borrow_mut();
                    store.account_orders_read_at = Some(1_060_000.0 + after);
                    if shows {
                        let mut row = store.orders[0].clone();
                        row.id = "auto-2".into();
                        row.client_order_id = sent.client_order_id.clone();
                        row.price = sent.trigger_price.unwrap();
                        store.orders.push(row);
                    }
                }
                world.round(false).await;
                if after < read_after.min(15_000.0) {
                    assert!(auto_stop_failures(&world).is_empty(), "{case}: {after}");
                }
                if after == read_after {
                    assert!(world.resident.held().is_empty(), "{case}: the hold ends");
                    assert_eq!(auto_stop_failures(&world).len(), told, "{case}");
                }
            }
            let failures = auto_stop_failures(&world);
            assert_eq!(failures.len(), told, "{case}: {failures:?}");
            for (_, _, reason, price) in failures {
                assert_eq!(
                    (reason.as_str(), price),
                    ("unconfirmed", sent.trigger_price)
                );
            }
        }
    }
}

// TEAL-1087: the ownership record keeps no price, so a hold a restart restores is told without one
#[tokio::test]
async fn a_hold_restored_in_the_middle_is_told_once_without_a_price() {
    let clock = ClockGuard::at(1_000_000.0);
    // a read that proves it absent early, one after the 15 s look, and none at all
    for read_after in [Some(12_000.0), Some(20_000.0), None] {
        for named in [true, false] {
            let mut first = replacement_accepted(&clock, "hyperliquid").await;
            clock.set(1_065_000.0);
            let mut record = first.joined_record().await;
            if !named {
                let account = first.resident.account.clone();
                for side in record["holds"][account]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                {
                    side["ids"] = json!([]);
                }
            }
            let mut restarted = world();
            *restarted.venue.store.borrow_mut() = first.venue.store.borrow().clone();
            clock.set(1_070_000.0);
            restarted.resident.deliver(&delivery_with(&record));
            for after in [0.0, 12_000.0, 15_100.0, 20_000.0, 40_000.0] {
                clock.set(1_070_000.0 + after);
                if Some(after) == read_after {
                    restarted.venue.store.borrow_mut().account_orders_read_at =
                        Some(1_070_000.0 + after);
                }
                restarted.round(false).await;
                if after == 0.0 {
                    assert_eq!(restarted.resident.held().len(), 1);
                    let mut due = restarted.resident.rechecks.values();
                    assert!(due.any(|at| *at == 1_085_000.0), "it wakes to look");
                }
            }
            let failures = auto_stop_failures(&restarted);
            assert_eq!(failures.len(), 1, "{read_after:?} {named}: {failures:?}");
            assert_eq!(
                (failures[0].2.as_str(), failures[0].3),
                ("unconfirmed", None)
            );
        }
    }
}

// TEAL-1087: with nothing at all resting on its side, a restored hold ends on the resident's first
// round, before the 15 s look, and that is told too
#[tokio::test]
async fn a_restored_hold_ending_on_the_first_round_is_told() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut first = replacement_accepted(&clock, "hyperliquid").await;
    let record = first.joined_record().await;
    let mut restarted = world();
    *restarted.venue.store.borrow_mut() = first.venue.store.borrow().clone();
    restarted.venue.store.borrow_mut().orders.clear();
    clock.set(1_060_000.0 + WRITE_ANSWER.as_millis() as f64 + 1_000.0);
    restarted.resident.deliver(&delivery_with(&record));
    restarted.round(false).await;
    assert_eq!(restarted.placed().len(), 1, "it ended: a new stop goes out");
    let failures = auto_stop_failures(&restarted);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].3, None);
}

/// The resident's Coinbase account, its rows as the venue's engine lists them, on a clock that
/// steps past every wait.
struct CoinbaseWorld {
    world: World,
    clock: ClockGuard,
    at: f64,
}

impl CoinbaseWorld {
    fn new() -> Self {
        let clock = ClockGuard::at(1_000_000.0);
        let next = Cell::new(0);
        let answer: Answer = Box::new(move |command| match command {
            Command::PlaceOrders { .. } => {
                next.set(next.get() + 1);
                Ok(format!(r#"["cb-{}"]"#, next.get()))
            }
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                Ok("null".to_owned())
            }
            _ => panic!("Coinbase refuses every stop amend"),
        });
        let world = world_on("coinbase", answer);
        CoinbaseWorld {
            world,
            clock,
            at: 1_000_000.0,
        }
    }

    /// Applies the writes since `from` to the store, as the venue's next frame would.
    fn shown(&self, from: usize) {
        let sent = self.world.venue.sent.borrow();
        let mut store = self.world.venue.store.borrow_mut();
        for command in &sent[from..] {
            match command {
                Command::PlaceOrders { orders, .. } => {
                    let placed = sent
                        .iter()
                        .position(|other| std::ptr::eq(other, command))
                        .map(|at| {
                            let placements =
                                |c: &&Command| matches!(c, Command::PlaceOrders { .. });
                            sent[..=at].iter().filter(placements).count()
                        })
                        .unwrap();
                    let mut row = resting_stop(&format!("cb-{placed}"));
                    row.price = orders[0].trigger_price.unwrap();
                    row.amount = orders[0].amount;
                    row.remaining = orders[0].amount;
                    row.reduce_only = true;
                    // every row names its client id as its parent (venues/coinbase/CLAUDE.md)
                    row.parent_id = Some(format!("tealstreet-ro-{placed}"));
                    row.extra = Some(engine::OrderExtra {
                        stop_scope: Some(engine::StopScope::Standalone),
                        ..Default::default()
                    });
                    store.orders.push(row);
                }
                Command::CancelOrders { ids, .. } => {
                    store.orders.retain(|row| !ids.contains(&row.id))
                }
                Command::CancelOrdersWithSymbols { orders, .. } => store
                    .orders
                    .retain(|row| !orders.iter().any(|order| order.id == row.id)),
                _ => unreachable!(),
            }
        }
    }

    /// Rounds until nothing more is sent, each write shown before the next round.
    async fn settle(&mut self) -> Vec<&'static str> {
        let before = self.world.writes().len();
        for _ in 0..8 {
            let from = self.world.writes().len();
            self.at += 15_000.0;
            self.clock.set(self.at);
            self.listed();
            self.world.round(true).await;
            let sent = &self.world.writes()[from..];
            assert!(sent.len() <= 1, "one write a frame: {sent:?}");
            self.shown(from);
        }
        self.world.writes().split_off(before)
    }

    /// The rows are what a list asked for now shows.
    fn listed(&self) {
        self.world.venue.store.borrow_mut().account_orders_read_at = Some(self.at);
    }

    /// One round `ms` later, on rows no list has proven since the last one.
    async fn after(&mut self, ms: f64) {
        self.at += ms;
        self.clock.set(self.at);
        self.world.round(true).await;
    }

    fn resting(&self) -> Vec<(String, f64)> {
        let store = self.world.venue.store.borrow();
        let rows = store.orders.iter();
        rows.map(|row| (row.id.clone(), row.amount)).collect()
    }

    fn hold(&self, contracts: f64) {
        self.world.venue.store.borrow_mut().positions[0].contracts = contracts;
    }
}

// TEAL-1103: Coinbase refuses every stop amend, so the resident follows the position with new stops
// and cancels, the new one first, and leaves none behind a closed one
#[tokio::test]
async fn the_resident_follows_a_coinbase_position_without_an_amend() {
    let mut coinbase = CoinbaseWorld::new();
    assert_eq!(coinbase.settle().await, ["place"]);
    assert_eq!(coinbase.resting(), [("cb-1".to_owned(), 0.1)]);

    // the auto price moves: the new stop shows before the old one goes
    {
        let mut store = coinbase.world.venue.store.borrow_mut();
        store.positions[0].entry_price = 59_500.0;
    }
    assert_eq!(coinbase.settle().await, ["place", "cancel"]);
    assert_eq!(coinbase.resting(), [("cb-2".to_owned(), 0.1)]);

    coinbase.hold(0.04);
    let shrunk = coinbase.settle().await;
    assert!(!shrunk.contains(&"amend"), "{shrunk:?}");
    let covered: f64 = coinbase.resting().iter().map(|(_, size)| size).sum();
    assert!((covered - 0.04).abs() < 1e-9, "{:?}", coinbase.resting());

    // a resting entry's own stop stays when the position closes
    {
        let mut store = coinbase.world.venue.store.borrow_mut();
        store.positions.clear();
        let mut entry = resting_stop("entry");
        entry.kind = engine::OrderType::Limit;
        entry.side = engine::OrderSide::Buy;
        entry.price = 59_000.0;
        entry.reduce_only = false;
        let mut child = resting_stop("child");
        child.parent_id = Some("entry".into());
        child.price = 57_000.0;
        store.orders.extend([entry, child]);
    }
    assert_eq!(coinbase.settle().await, ["cancel"]);
    let left: Vec<String> = coinbase.resting().into_iter().map(|(id, _)| id).collect();
    assert_eq!(left, ["entry", "child"]);
}

// two stops for a while beat none: a refused cancel of the old one is sent once more after the
// pause, and with no orders read to prove it the new one is never taken back
#[tokio::test(start_paused = true)]
async fn a_refused_coinbase_cancel_keeps_both_stops() {
    let mut coinbase = CoinbaseWorld::new();
    coinbase.settle().await;
    coinbase.world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    coinbase.at += 15_000.0;
    coinbase.clock.set(coinbase.at);
    let from = coinbase.world.writes().len();
    coinbase.world.round(true).await;
    coinbase.shown(from);
    assert_eq!(coinbase.world.writes()[from..], ["place"]);
    *coinbase.world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    coinbase.at += 5_000.0;
    coinbase.clock.set(coinbase.at);
    coinbase.listed();
    coinbase.world.round(true).await;
    assert_eq!(
        coinbase.world.writes()[from..],
        ["place", "cancel", "cancel"]
    );
    let sent = coinbase.world.venue.sent.borrow();
    for command in &sent[from + 1..] {
        let ids: Vec<&str> = match command {
            Command::CancelOrders { ids, .. } => ids.iter().map(String::as_str).collect(),
            Command::CancelOrdersWithSymbols { orders, .. } => {
                orders.iter().map(|order| order.id.as_str()).collect()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(ids, ["cb-1"], "only ever the old stop");
    }
    let told = auto_stop_failures(&coinbase.world);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].2, "unconfirmed");
}

/// Its writes over the rounds after `answer` was given, with the store's rows left as they are.
async fn after_unknown(
    coinbase: &mut CoinbaseWorld,
    unknown: fn(&Command) -> bool,
) -> Vec<&'static str> {
    coinbase.world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    let next = Cell::new(10);
    *coinbase.world.venue.answer.borrow_mut() = Some(Box::new(move |command| {
        if unknown(command) {
            return Err(refusal(Some(Outcome::Unknown), &[]));
        }
        next.set(next.get() + 1);
        Ok(match command {
            Command::PlaceOrders { .. } => format!(r#"["cb-{}"]"#, next.get()),
            _ => "null".to_owned(),
        })
    }));
    let from = coinbase.world.writes().len();
    for _ in 0..12 {
        coinbase.at += 200_000.0;
        coinbase.clock.set(coinbase.at);
        coinbase.world.round(true).await;
    }
    coinbase.world.writes().split_off(from)
}

// an unknown answer is never followed by the same write, and the old stop is left where it rests
#[tokio::test]
async fn an_unknown_coinbase_place_is_not_sent_again_and_keeps_the_old_stop() {
    let mut coinbase = CoinbaseWorld::new();
    coinbase.settle().await;
    let sent = after_unknown(&mut coinbase, |command| {
        matches!(command, Command::PlaceOrders { .. })
    })
    .await;
    assert_eq!(sent, ["place"]);
    assert_eq!(coinbase.resting().len(), 1);
    assert_eq!(coinbase.resting()[0].0, "cb-1");
}

#[tokio::test]
async fn an_unknown_coinbase_cancel_is_sent_again_once_a_later_list_shows_the_old_stop() {
    let mut coinbase = CoinbaseWorld::new();
    coinbase.settle().await;
    coinbase.world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    let from = coinbase.world.writes().len();
    coinbase.at += 15_000.0;
    coinbase.clock.set(coinbase.at);
    coinbase.world.round(true).await;
    coinbase.shown(from);
    assert_eq!(coinbase.world.writes()[from..], ["place"]);
    coinbase.at += 1.0;
    coinbase.listed();
    let sent = after_unknown(&mut coinbase, |command| {
        !matches!(command, Command::PlaceOrders { .. })
    })
    .await;
    assert_eq!(sent, ["cancel"]);
    let resting: Vec<String> = coinbase.resting().into_iter().map(|(id, _)| id).collect();
    assert_eq!(resting, ["cb-1", "cb-2"], "both still rest");
    assert_eq!(auto_stop_failures(&coinbase.world).len(), 1);
    // no list since then: it may have landed. One that still shows the old stop says it did not
    let from = coinbase.world.writes().len();
    coinbase.listed();
    coinbase.after(100.0).await;
    assert_eq!(coinbase.world.writes()[from..], ["cancel"]);
    assert_eq!(auto_stop_failures(&coinbase.world).len(), 1, "told once");
    // the old one gone from the list frees the side too
    {
        let mut store = coinbase.world.venue.store.borrow_mut();
        store.orders.retain(|row| row.id != "cb-1");
        store.positions[0].entry_price = 59_000.0;
    }
    assert!(!coinbase.settle().await.is_empty());
}

// TEAL-1122: the engine lists an order itself once its placement is accepted
#[tokio::test]
async fn a_coinbase_row_no_list_was_read_for_does_not_let_the_old_stop_go() {
    let mut coinbase = CoinbaseWorld::new();
    coinbase.settle().await;
    coinbase.world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    let (from, asked) = (
        coinbase.world.writes().len(),
        coinbase.world.venue.refreshes.get(),
    );
    coinbase.after(5_000.0).await;
    coinbase.shown(from);
    let Command::PlaceOrders { orders, .. } = coinbase.world.venue.sent.borrow()[from].clone()
    else {
        panic!("a placement")
    };
    assert_eq!(orders[0].replaces_order_id.as_deref(), Some("cb-1"));
    assert_eq!(coinbase.world.venue.refreshes.get(), asked + 1);
    for _ in 0..4 {
        coinbase.after(3_000.0).await;
        assert_eq!(coinbase.world.writes()[from..], ["place"]);
        assert!(auto_stop_failures(&coinbase.world).is_empty());
    }
    // the look at 15 s wakes the resident by itself
    let due = coinbase.at + 3_000.0;
    let mut rechecks = coinbase.world.resident.rechecks.values();
    assert!(rechecks.any(|at| *at == due), "{due}");
    drop(rechecks);
    coinbase.after(3_000.0).await;
    let told = auto_stop_failures(&coinbase.world);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        (told[0].2.as_str(), told[0].3),
        ("unconfirmed", orders[0].trigger_price)
    );
    // that list changes no row, and still wakes a round
    let read = Change {
        orders_read: true,
        ..Change::default()
    };
    assert!(coinbase.world.resident.wakes(&read));
    coinbase.listed();
    coinbase.after(100.0).await;
    assert_eq!(coinbase.world.writes()[from..], ["place", "cancel"]);
    assert!(
        !coinbase.world.resident.wakes(&read),
        "nothing waits for one now"
    );
    coinbase.shown(from + 1);
    coinbase.after(20_000.0).await;
    assert_eq!(auto_stop_failures(&coinbase.world).len(), 1);
}

// TEAL-1122: the cancel is accepted and the old stop still rests
#[tokio::test]
async fn two_coinbase_stops_resting_15_s_after_the_new_one_are_told_once() {
    let mut coinbase = CoinbaseWorld::new();
    coinbase.settle().await;
    coinbase.world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    let from = coinbase.world.writes().len();
    coinbase.after(5_000.0).await;
    coinbase.shown(from);
    for step in 0..12 {
        coinbase.at += 1.0;
        coinbase.listed();
        coinbase.after(2_999.0).await;
        let told = auto_stop_failures(&coinbase.world).len();
        assert_eq!(told, usize::from(step >= 4), "{step}");
    }
}

// TEAL-1087: an accepted stop the list never shows is told once and never followed by another
#[tokio::test]
async fn an_unlisted_coinbase_replacement_holds_its_side_until_it_is_flat() {
    let mut coinbase = CoinbaseWorld::new();
    coinbase.settle().await;
    let from = coinbase.world.writes().len();
    for step in 1..6 {
        coinbase.world.venue.store.borrow_mut().positions[0].entry_price =
            60_000.0 - 500.0 * f64::from(step);
        coinbase.at += 60_000.0;
        coinbase.clock.set(coinbase.at);
        coinbase.world.round(true).await;
        coinbase
            .world
            .venue
            .store
            .borrow_mut()
            .account_orders_read_at = Some(coinbase.at);
    }
    assert_eq!(coinbase.world.writes()[from..], ["place"]);
    assert_eq!(coinbase.resting().len(), 1, "the old stop stays");
    assert_eq!(auto_stop_failures(&coinbase.world).len(), 1);
}

// TEAL-871: only venues whose adapter keeps a caller id on one standalone stop get the tag, in the
// minted form the auto stop namespace recognises; OKX and BloFin only on a sized stop.
#[test]
fn the_tag_goes_only_where_the_venue_keeps_it_on_a_stop() {
    use safe_cex_enforced_risk::host::client_order_id::is_auto_stop_client_order_id;
    for venue in ["bitget", "bitgetusdc", "bitgetinverse", "hyperliquid"] {
        for amount in [0.0, 0.1] {
            let tag = auto_stop_tag(venue, amount, 100.0);
            assert!(
                is_auto_stop_client_order_id(tag.as_deref()),
                "{venue} {tag:?}"
            );
        }
    }
    for venue in ["okx", "okxdemo", "okxeu", "okxeudemo", "blofin"] {
        let sized = auto_stop_tag(venue, 0.1, 100.0);
        assert!(is_auto_stop_client_order_id(sized.as_deref()), "{venue}");
        assert!(sized.unwrap().len() <= 32, "{venue}");
        assert_eq!(
            auto_stop_tag(venue, 0.0, 100.0),
            None,
            "{venue}: a Full stop merges"
        );
    }
    assert_eq!(auto_stop_tag("hyperliquid", 0.1, 100.0).unwrap().len(), 34);
    assert_eq!(
        auto_stop_tag("bitget", 200.0, 100.0),
        None,
        "the venue would split it"
    );
    for venue in [
        "bybit",
        "binance",
        "hyrotrader",
        "kraken",
        "hyperliquidspot",
    ] {
        assert_eq!(auto_stop_tag(venue, 0.1, 100.0), None, "{venue}");
    }
    assert_ne!(
        auto_stop_tag("bitget", 0.1, 100.0),
        auto_stop_tag("bitget", 0.1, 100.0)
    );
}

/// A resident on `venue` whose placements answer `answer`, its policy delivered.
fn world_on(venue: &str, answer: Answer) -> World {
    let mut world = world();
    world.venue.store.borrow_mut().venue = venue.into();
    *world.venue.answer.borrow_mut() = Some(answer);
    world.resident.deliver(&delivery(1, true));
    world
}

/// TEAL-1074: what the resident sends on `venue` at each size its maintainer would act on: a long
/// with no stop, then its own stop beside a grown and a shrunk position, then a closed one. Also the
/// writer a joiner hears, and the venue refusals its rounds log.
async fn over_size_changes(venue: &str) -> ([Vec<&'static str>; 4], Vec<Value>, Vec<String>) {
    let clock = ClockGuard::at(1_000_000.0);
    let capture = crate::state::log_capture::capture();
    let mut world = world();
    world.venue.store.borrow_mut().venue = venue.into();
    let mut at = 1_000_000.0;
    let mut writes: [Vec<&'static str>; 4] = Default::default();
    for (step, size) in [0.1, 0.3, 0.05, 0.0].into_iter().enumerate() {
        // a newer policy each time: it does not log again
        world.resident.deliver(&delivery(step as u64 + 1, true));
        world
            .delivered
            .store(step as u64 + 1, std::sync::atomic::Ordering::SeqCst);
        world.venue.store.borrow_mut().positions[0].contracts = size;
        let before = world.writes().len();
        for _ in 0..3 {
            at += TAKEOVER_SETTLE.as_millis() as f64 + 15_000.0;
            clock.set(at);
            world.round(true).await;
        }
        writes[step] = world.writes().split_off(before);
        if step == 0 {
            // the stop it placed; on a refused venue, one the client placed
            let mut stop = resting_stop("auto-1");
            if let Some(placed) = world.placed().first() {
                stop.price = placed.trigger_price.or(placed.price).unwrap();
            }
            world.venue.store.borrow_mut().orders = vec![stop];
        }
    }
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.take_input(Input::Joined);
    let logged = capture
        .finish()
        .into_iter()
        .filter(|line| line.contains("holds no position to protect"))
        .collect();
    (writes, world.writers(), logged)
}

#[tokio::test]
async fn the_resident_writes_nothing_on_coinbase_spot_and_says_why_once() {
    let (writes, writers, logged) = over_size_changes("coinbasespot").await;
    assert!(writes.iter().all(Vec::is_empty), "{writes:?}");
    // a page that offered to stand down hears that it maintains
    assert_eq!(writers, [json!("client")]);
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].contains("coinbasespot holds no position"));

    // the control: another venue with sized stops places one, then resizes it both ways
    let ([opened, grown, shrunk, _], writers, logged) = over_size_changes("kraken").await;
    assert_eq!(opened.first(), Some(&"place"), "{opened:?}");
    assert!(grown.contains(&"amend"), "{grown:?}");
    assert!(shrunk.contains(&"amend"), "{shrunk:?}");
    assert_eq!(writers.last(), Some(&json!("resident")));
    assert_eq!(logged, Vec::<String>::new());
}

// Seen on KuCoin 2027-01-02: each of the resident's writes is refused unsent there.
#[tokio::test]
async fn the_page_keeps_auto_sl_where_the_engine_cannot_fence_the_residents_writes() {
    for unfenced in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let capture = crate::state::log_capture::capture();
        let mut world = world();
        world.venue.store.borrow_mut().venue = "kucoin".into();
        world.venue.unfenced.set(unfenced);
        world.resident.deliver(&delivery(1, true));
        for at in [1_020_000.0, 1_040_000.0, 1_060_000.0] {
            clock.set(at);
            world.round(true).await;
        }
        assert_eq!(world.writes().is_empty(), unfenced, "{:?}", world.writes());
        // a page that offers to stand down hears who maintains
        world.held.set(true);
        world.stands_down.set(true);
        world.resident.take_input(Input::Joined);
        let writer = if unfenced { "client" } else { "resident" };
        assert_eq!(world.writers().last(), Some(&json!(writer)));
        let logged = capture
            .finish()
            .into_iter()
            .filter(|line| line.contains("kucoin cannot fence its writes"))
            .count();
        assert_eq!(logged, usize::from(unfenced));
    }
}

// TEAL-1617: a page takes over during a move on KuCoin, before its first order left or after, and leaves again. Either
// way one stop rests all the time, and neither side places a second one or cancels it.
#[tokio::test]
async fn a_page_taking_over_during_a_move_finds_one_stop_and_leaves_one() {
    for left in [false, true] {
        let clock = ClockGuard::at(1_200_000.0);
        let mut world = own_stop_to_move(Box::new(|command| match command {
            Command::PlaceOrders { .. } => Ok(r#"["auto-9"]"#.to_owned()),
            _ => Ok(r#"["auto-2"]"#.to_owned()),
        }))
        .await;
        world.venue.store.borrow_mut().venue = "kucoin".into();
        let attached = {
            let (held, holds) = (world.held.clone(), world.maintaining_holds.clone());
            move || {
                held.set(true);
                holds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        };
        if left {
            *world.venue.after_send.borrow_mut() = Some(Box::new(attached));
        } else {
            world.resident.gate.authority = Arc::new(|_, _| Some(Arc::new(|| None)));
        }
        world.round(true).await;
        let moved = world.writes();
        assert_eq!(
            moved,
            if left {
                vec!["place", "amend"]
            } else {
                vec!["place"]
            }
        );
        if left {
            *world.venue.after_send.borrow_mut() = None;
            let price = match &world.venue.sent.borrow()[1] {
                Command::AmendOrder { price, .. } => price.unwrap(),
                other => panic!("{other:?}"),
            };
            world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-2", price)];
        } else {
            world.held.set(true);
            world
                .maintaining_holds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        // the page has it: the server sends nothing
        for at in [1_230_000.0, 1_260_000.0] {
            clock.set(at);
            world.round(true).await;
        }
        assert_eq!(world.writes(), moved, "{left}");
        assert_eq!(world.writers().last(), Some(&json!("client")));
        // the page is gone: the one stop is moved if it still has to be, never replaced by a second
        world.resident.gate.authority = crate::resident_auto_stop::authorizing();
        world.held.set(false);
        for at in [1_300_000.0, 1_330_000.0, 1_360_000.0] {
            clock.set(at);
            world.round(true).await;
        }
        assert_eq!(world.writes(), ["place", "amend"], "{left}");
    }
}

// TEAL-1617: a page that joins between the two orders of a move, while both stops rest, hears that the server still
// writes, and of the new stop before it may write itself. So it never places a second one, and never finds none.
#[tokio::test(start_paused = true)]
async fn a_page_joining_mid_move_hears_of_the_new_stop_before_it_may_write() {
    let _clock = ClockGuard::at(1_200_000.0);
    let world = own_stop_to_move(Box::new(|_| Ok(r#"["auto-2"]"#.to_owned()))).await;
    let settles = Rc::new(tokio::sync::Notify::new());
    *world.venue.settles.borrow_mut() = Some(settles.clone());
    world.venue.store.borrow_mut().venue = "kucoin".into();
    world.frames.borrow_mut().clear();
    let (venue, frames, held) = (
        world.venue.clone(),
        world.frames.clone(),
        world.held.clone(),
    );
    let first = |found: &dyn Fn(&Value) -> bool| frames.borrow().iter().position(found);
    let page_writes = |frame: &Value| frame["d"]["data"]["autoStopWriter"] == "client";
    let names_new = |frame: &Value| {
        frame["d"]["op"] == "auto-stop-owned" && frame.to_string().contains("auto-2")
    };
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::task::LocalSet::new()
        .run_until(async {
            let task = tokio::task::spawn_local(world.resident.run(rx));
            tx.send(Input::Deliver(Box::new(delivery(2, true))))
                .unwrap();
            for _ in 0..1_000 {
                if venue.sent.borrow().len() == 2 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let price = match venue.sent.borrow().last() {
                Some(Command::AmendOrder { price, .. }) => price.unwrap(),
                other => panic!("{other:?}"),
            };
            // the new stop rests and the old one is not cancelled yet
            venue
                .store
                .borrow_mut()
                .orders
                .push(full_stop_at("auto-2", price));
            held.set(true);
            tx.send(Input::Joined).unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(!frames.borrow().is_empty(), "the joiner is answered");
            assert_eq!(first(&page_writes), None, "{:?}", frames.borrow());
            venue.store.borrow_mut().orders.remove(0);
            settles.notify_one();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let (named, writes) = (first(&names_new), first(&page_writes));
            assert!(
                named.is_some() && writes.is_some() && named < writes,
                "{named:?} {writes:?} {:?}",
                frames.borrow()
            );
            assert_eq!(venue.sent.borrow().len(), 2, "{:?}", venue.sent.borrow());
            task.abort();
        })
        .await;
}

#[tokio::test]
async fn a_client_that_maintains_leaves_no_coinbase_refusal_to_log() {
    let capture = crate::state::log_capture::capture();
    let mut world = world();
    world.venue.store.borrow_mut().venue = "coinbasespot".into();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(
        !capture
            .finish()
            .iter()
            .any(|line| line.contains("holds no position to protect"))
    );
}

fn unknown_answer() -> Answer {
    Box::new(|_| Err(refusal(Some(Outcome::Unknown), &[])))
}

/// The resident's first placement resting under `id` with `status`, carrying `tag`.
fn placed_row(
    world: &World,
    id: &str,
    tag: Option<String>,
    status: engine::OrderStatus,
) -> engine::Order {
    let placed = &world.placed()[0];
    let mut row = full_stop_at(id, placed.trigger_price.unwrap());
    row.amount = placed.amount;
    row.remaining = placed.amount;
    row.client_order_id = tag;
    row.status = status;
    row
}

// TEAL-871: an unknown placement is tied to its order by its tag. A same-side stop without the
// tag (the trader's) and an optimistic creating row with it end nothing; the venue's working row
// with it ends the hold, and the resident then moves that stop as its own rather than placing a
// second. The control for the tag being what ties them is Bybit, whose stop carries none.
#[tokio::test]
async fn an_unknown_placement_resolves_to_the_order_carrying_its_tag() {
    use engine::OrderStatus::{Creating, Open};
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut tagged = world_on("bitget", unknown_answer());
    tagged.round(true).await;
    let tag = tagged.placed()[0].client_order_id.clone();
    assert!(tag.is_some(), "the placement carries the tag");

    let trader = placed_row(&tagged, "trader-canary", None, Open);
    let creating = placed_row(&tagged, "creating:x", tag.clone(), Creating);
    tagged.venue.store.borrow_mut().orders = vec![trader.clone(), creating];
    clock.0.set(1_200_000.0);
    tagged.round(true).await;
    assert!(
        !tagged.resident.held().is_empty(),
        "neither row is its order"
    );
    assert_eq!(
        tagged.writes(),
        vec!["place"],
        "and nothing is written on that side"
    );

    tagged.venue.store.borrow_mut().orders = vec![trader, placed_row(&tagged, "v-9", tag, Open)];
    clock.0.set(1_201_000.0);
    tagged.round(true).await;
    assert!(
        tagged.resident.held().is_empty(),
        "its tagged row is working"
    );
    tagged.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    clock.0.set(1_400_000.0);
    tagged.round(true).await;
    let writes = tagged.writes();
    assert!(
        writes.len() > 1 && !writes[1..].contains(&"place"),
        "its own stop moves, none is added ({writes:?})"
    );
    let touched_trader = tagged
        .venue
        .sent
        .borrow()
        .iter()
        .any(|command| match command {
            Command::AmendOrder { id, .. } => id == "trader-canary",
            Command::CancelOrders { ids, .. } => ids.iter().any(|id| id == "trader-canary"),
            Command::CancelOrdersWithSymbols { orders, .. } => {
                orders.iter().any(|order| order.id == "trader-canary")
            }
            _ => false,
        });
    assert!(!touched_trader, "the trader's stop is left alone");

    let mut untagged = world_on("bybit", unknown_answer());
    untagged.round(true).await;
    assert_eq!(untagged.placed()[0].client_order_id, None);
    let row = placed_row(&untagged, "v-9", None, Open);
    untagged.venue.store.borrow_mut().orders = vec![row];
    clock.0.set(1_200_000.0);
    untagged.round(true).await;
    assert!(
        !untagged.resident.held().is_empty(),
        "control: no tag, nothing ties it"
    );
    set_current(previous);
}

// TEAL-871: the uncertainty survives a feed resync. Orders unloaded, then reloaded without its
// row, end nothing and place nothing: absence never proves it was not placed. The control is the
// tagged row coming back after the resync, which ends the hold with still one placement.
#[tokio::test]
async fn a_resync_without_its_row_keeps_an_unknown_placement_held() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world_on("hyperliquid", unknown_answer());
    world.round(true).await;
    let tag = world.placed()[0].client_order_id.clone();
    let set_loaded = |world: &World, orders: bool| {
        world
            .venue
            .store
            .borrow_mut()
            .loaded
            .as_mut()
            .unwrap()
            .orders = orders;
    };
    world.venue.store.borrow_mut().orders.clear();
    set_loaded(&world, false);
    clock.0.set(1_200_000.0);
    world.round(true).await;
    set_loaded(&world, true);
    clock.0.set(1_400_000.0);
    world.round(true).await;
    assert!(
        !world.resident.held().is_empty(),
        "absent after a resync is not unplaced"
    );
    assert_eq!(world.placed().len(), 1, "and it is never placed again");

    let row = placed_row(&world, "v-9", tag, engine::OrderStatus::Open);
    world.venue.store.borrow_mut().orders = vec![row];
    clock.0.set(1_401_000.0);
    world.round(true).await;
    assert!(
        world.resident.held().is_empty(),
        "control: its row came back"
    );
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// TEAL-871: a tagged row that ended (cancelled) ends its hold, so the side is maintained again
// and a new stop goes out. A cancelled row without the tag is not its order and ends nothing.
#[tokio::test]
async fn only_its_tagged_row_ending_frees_the_side() {
    use engine::OrderStatus::Canceled;
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let ended = async |tagged: bool| {
        clock.0.set(1_000_000.0);
        let mut world = world_on("bitget", unknown_answer());
        world.round(true).await;
        let tag = world.placed()[0].client_order_id.clone().filter(|_| tagged);
        *world.venue.answer.borrow_mut() = None;
        let row = placed_row(&world, "v-9", tag, Canceled);
        world.venue.store.borrow_mut().orders = vec![row];
        clock.0.set(1_200_000.0);
        world.round(true).await;
        world.placed().len()
    };
    // the fresh placement takes its own hold, so the count is what shows the side was freed
    assert_eq!(
        ended(true).await,
        2,
        "its order was cancelled: placed afresh"
    );
    assert_eq!(ended(false).await, 1, "another order's cancel ends nothing");
    set_current(previous);
}

// TEAL-871: a tagged placement whose task is cut short is still found by its tag, so it is not
// reported as an unresolved side; the untagged one is (the control).
#[tokio::test(start_paused = true)]
async fn a_tagged_write_cut_short_is_not_reported_unresolved() {
    let reported = async |venue: &str| {
        let mut world = world_on(venue, Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
        world.venue.silent.set(true);
        let log = crate::state::log_capture::capture();
        {
            let round = world.round(true);
            tokio::pin!(round);
            let waiting = tokio::time::timeout(Duration::from_secs(1), &mut round).await;
            assert!(waiting.is_err(), "still waiting for its answer");
        }
        assert!(
            !world.resident.held().is_empty(),
            "{venue}: its side stays held"
        );
        log.finish()
            .iter()
            .filter(|line| line.contains("resident_auto_stop.unresolved"))
            .count()
    };
    assert_eq!(reported("bitget").await, 0);
    assert_eq!(reported("bybit").await, 1, "control: untagged");
}

/// The ids every amend and cancel sent so far targeted, by symbol.
fn touched(world: &World) -> Vec<(String, String)> {
    let symbol_of = |id: &str| {
        world
            .venue
            .store
            .borrow()
            .orders
            .iter()
            .find(|order| order.id == id)
            .map_or_else(String::new, |order| order.symbol.clone())
    };
    world
        .venue
        .sent
        .borrow()
        .iter()
        .flat_map(|command| match command {
            Command::AmendOrder { id, .. } | Command::AmendOrderWithSymbol { id, .. } => {
                vec![(symbol_of(id), id.clone())]
            }
            Command::CancelOrders { ids, .. } => {
                ids.iter().map(|id| (symbol_of(id), id.clone())).collect()
            }
            Command::CancelOrdersWithSymbols { orders, .. } => orders
                .iter()
                .map(|order| (order.symbol.clone(), order.id.clone()))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

// TEAL-871 (Codex r4 1): an account rebuilt on this box keeps its predecessor's confirmed stops as
// the resident's own, so a plan move amends that stop rather than placing a second beside it. The
// control is a resident on a fresh account, which reads the same stop as the trader's.
#[tokio::test]
async fn a_rebuilt_resident_keeps_its_predecessors_confirmed_stop() {
    let clock = ClockGuard::at(1_000_000.0);
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    first.resident.deliver(&delivery(1, true));
    first.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();
    first
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    clock.set(1_001_000.0);
    first.round(true).await;
    assert!(first.resident.held().is_empty(), "confirmed");

    clock.set(1_200_000.0);
    let moved = async |holds: Holds| {
        let mut world = world_holding(holds);
        {
            let mut store = world.venue.store.borrow_mut();
            store.orders.push(full_stop_at("auto-1", trigger));
            store.positions[0].entry_price = 59_500.0;
        }
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        (world.writes(), touched(&world))
    };
    let (writes, touched) = moved(holds).await;
    assert!(!writes.contains(&"place"), "{writes:?}");
    assert_eq!(touched, [(SYMBOL.to_owned(), "auto-1".to_owned())]);
    let (control, untouched) = moved(Holds::default()).await;
    assert!(control.contains(&"place"), "control: {control:?}");
    assert!(untouched.is_empty(), "control: {untouched:?}");
}

/// Adds an ETH long beside the fixture's BTC one, priced and loaded alike.
fn with_eth(world: &World) {
    let mut store = world.venue.store.borrow_mut();
    let mut eth = market();
    eth.id = "ETHUSDT".into();
    eth.symbol = "ETHUSDT".into();
    eth.base = "ETH".into();
    store.markets.insert("ETHUSDT".into(), eth);
    let mut ticker = store.tickers[SYMBOL].clone();
    ticker.symbol = "ETHUSDT".into();
    ticker.last = 3_000.0;
    ticker.bid = 2_999.9;
    ticker.ask = 3_000.1;
    store.tickers.insert("ETHUSDT".into(), ticker);
    let mut position = store.positions[0].clone();
    position.id = "ETHUSDT:long".into();
    position.symbol = "ETHUSDT".into();
    position.entry_price = 3_000.0;
    position.notional = 300.0;
    store.positions.push(position);
}

// TEAL-871 (Codex r4 3): once the resident confirmed its BTC stop `auto-1`, a trader's ETH stop
// sharing that id (venue ids need not be unique across symbols) is not its own: when the trader
// opens ETH, no write moves or cancels it. The control is the resident's own BTC stop, which it
// moves when the plan does.
#[tokio::test]
async fn an_id_the_resident_placed_on_one_symbol_owns_no_other_symbols_stop() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    let mut traders = resting_stop("auto-1");
    traders.symbol = "ETHUSDT".into();
    traders.price = 2_900.0;
    traders.amount = 0.1;
    world.venue.store.borrow_mut().orders.push(traders);
    *world.venue.answer.borrow_mut() = Some(Box::new(|command| match command {
        Command::PlaceOrders { orders, .. } if orders[0].symbol == SYMBOL => {
            Ok(r#"["auto-1"]"#.to_owned())
        }
        Command::PlaceOrders { .. } => Ok(r#"["eth-own"]"#.to_owned()),
        _ => Ok("null".to_owned()),
    }));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    let trigger = world
        .placed()
        .iter()
        .find(|order| order.symbol == SYMBOL)
        .and_then(|order| order.trigger_price)
        .unwrap();
    world
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    clock.set(1_001_000.0);
    world.round(true).await;
    assert!(world.resident.held().is_empty(), "confirmed");
    // the trader opens ETH, guarded by their own stop, and BTC's plan moves
    with_eth(&world);
    world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
    clock.set(1_200_000.0);
    world.round(true).await;
    // `auto-1` names both stops, so each write is told apart by the price it moves to
    let amends: Vec<(String, f64)> = world
        .venue
        .sent
        .borrow()
        .iter()
        .filter_map(|command| match command {
            Command::AmendOrder { id, price, .. } => Some((id.clone(), price.unwrap_or(0.0))),
            _ => None,
        })
        .collect();
    let eth = |price: f64| price < 10_000.0;
    assert!(
        !amends
            .iter()
            .any(|(id, price)| id == "auto-1" && eth(*price)),
        "{amends:?}"
    );
    let cancels = world
        .writes()
        .iter()
        .filter(|write| **write == "cancel")
        .count();
    assert_eq!(cancels, 0, "{:?}", world.venue.sent.borrow());
    assert!(
        amends
            .iter()
            .any(|(id, price)| id == "auto-1" && !eth(*price)),
        "control: {amends:?}"
    );
}

// TEAL-871 (Codex r4 4): the resident adopts no older build's whole stop by its shape: on OKX,
// which the page adopts from, the trader's untagged Full stop is never moved. The control is the
// same stop carrying the auto stop tag, which is the resident's and is moved.
#[tokio::test]
async fn the_resident_adopts_no_untagged_whole_stop() {
    let _clock = ClockGuard::at(1_200_000.0);
    let touched_with = async |tag: Option<&str>| {
        let mut world = world_on("okx", Box::new(|_| Ok(r#"["auto-9"]"#.to_owned())));
        let mut whole = full_stop_at("whole-1", 57_000.0);
        whole.client_order_id = tag.map(str::to_owned);
        world.venue.store.borrow_mut().orders.push(whole);
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        touched(&world)
    };
    let tagged = touched_with(Some("tsaslwhole1aaaaaaaaaaaaaaaa")).await;
    assert!(!tagged.is_empty(), "control: {tagged:?}");
    assert_eq!(touched_with(None).await, Vec::<(String, String)>::new());
}

// TEAL-872..874: every resident write goes out under the authority its gate gives for the round's
// policy revision. One that has ended (the account retired, a client attached, a newer revision,
// the key returned) refuses the write before the venue sees it, `notSent`, so its side is not
// held. The control authorizes, and the stop is placed and held until the store shows it.
#[tokio::test]
async fn a_write_goes_out_only_under_its_gates_authority() {
    let placed = async |authorizes: bool| {
        let revisions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut world = world();
        world.resident.gate.authority = {
            let revisions = revisions.clone();
            Arc::new(move |revision, _| {
                revisions.lock().unwrap().push(revision);
                Some(Arc::new(move || {
                    authorizes.then(|| Box::new(()) as safe_cex_algos::AuthorityGuard)
                }))
            })
        };
        world.resident.deliver(&delivery(3, true));
        world.round(true).await;
        let revisions = revisions.lock().unwrap().clone();
        (world.placed().len(), world.resident.held().len(), revisions)
    };
    assert_eq!(placed(true).await, (1, 1, vec![3]), "control");
    assert_eq!(placed(false).await, (0, 0, vec![3]));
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
    world.round(true).await;
    assert!(world.placed().is_empty(), "a maintaining client writes");
    // it stands down: the resident is the writer and says so, but writes nothing yet
    world.stands_down.set(true);
    clock.0.set(1_000_500.0);
    world.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident")]);
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_600.0);
    world.round(true).await;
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
    world.round(true).await;
    assert!(world.placed().is_empty(), "a maintaining client writes");
    // it leaves at 4 s; the resident's next idle round comes at 5 s
    world.held.set(false);
    clock.0.set(1_005_000.0);
    world.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident")]);
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_007_100.0);
    world.round(true).await;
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
    world.round(true).await;
    assert_eq!(world.writers(), vec![json!("client"), json!("resident")]);
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.round(true).await;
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

// TEAL-871 (#4464 review item 3): Bitrue keeps a caller id on one unsplit stop and returns it on
// the conditional row (`venues/bitrue/README.md` "Auto stop loss replacement"; NX tags its stops
// the same way, TEAL-547), within its 31-character limit, so the resident's stop goes out tagged
// there and an unknown placement resolves to the row carrying it. A stop Bitrue would split goes
// untagged; Bybit, which has no caller id on a stop, is the control.
#[tokio::test]
async fn a_bitrue_stop_carries_the_tag_within_its_limit() {
    use safe_cex_enforced_risk::host::client_order_id::is_auto_stop_client_order_id;
    let tag = auto_stop_tag("bitrue", 0.1, 100.0);
    assert!(is_auto_stop_client_order_id(tag.as_deref()), "{tag:?}");
    assert!(tag.unwrap().chars().count() <= 31);
    assert_eq!(
        auto_stop_tag("bitrue", 200.0, 100.0),
        None,
        "it would split"
    );
    let sent = async |venue: &str| {
        let mut world = world_on(venue, unknown_answer());
        world.round(true).await;
        world.placed()[0].client_order_id.clone()
    };
    assert!(is_auto_stop_client_order_id(
        sent("bitrue").await.as_deref()
    ));
    assert_eq!(sent("bybit").await, None, "control");
}

// #4464 review B1: a venue that amends a stop by cancelling it and placing a replacement (a
// Bitget UTA whole stop; `CLIENT_ORDER_IDS.md`) answers the amend with the replacement's id. The
// resident takes that id as its own and holds the side until it shows, so once the old stop is
// gone it neither places a second stop nor reads the replacement as the trader's. The control is
// an amend made in place, answered with no new id.
#[tokio::test]
async fn a_stop_replaced_by_its_amend_stays_the_residents_own() {
    let placements_after = async |replaced: bool| {
        let clock = ClockGuard::at(1_200_000.0);
        let mut world = own_stop_to_move(Box::new(move |command| match command {
            Command::PlaceOrders { .. } => Ok(r#"["auto-9"]"#.to_owned()),
            _ if replaced => Ok(r#"["auto-2"]"#.to_owned()),
            _ => Ok("null".to_owned()),
        }))
        .await;
        world.round(true).await;
        let amended = match &world.venue.sent.borrow()[1] {
            Command::AmendOrder { price, .. } => price.unwrap(),
            other => panic!("{other:?}"),
        };
        let shown = if replaced { "auto-2" } else { "auto-1" };
        if replaced {
            assert!(!world.resident.held().is_empty(), "held until it shows");
        }
        world.venue.store.borrow_mut().orders = vec![full_stop_at(shown, amended)];
        for at in [1_201_000.0, 1_260_000.0, 1_400_000.0] {
            clock.set(at);
            world.round(true).await;
        }
        assert!(
            world.resident.held().is_empty(),
            "shown: {:?}",
            world.venue.sent.borrow()
        );
        world
            .writes()
            .iter()
            .filter(|write| **write == "place")
            .count()
    };
    assert_eq!(
        placements_after(false).await,
        1,
        "control: amended in place"
    );
    assert_eq!(placements_after(true).await, 1);
}

// TEAL-1543: KuCoin places the new stop before it cancels the old one. Where the new one was accepted
// and only that cancel is unclear, the error names the new stop: it is the resident's own, and once it
// shows the side is free to move again. The control is the same error naming nothing.
#[tokio::test]
async fn a_stop_an_unclear_amend_placed_is_the_residents_own() {
    for named_new in [true, false] {
        let clock = ClockGuard::at(1_200_000.0);
        let mut world = own_stop_to_move(Box::new(move |command| match command {
            Command::PlaceOrders { .. } => Ok(r#"["auto-9"]"#.to_owned()),
            _ if named_new => Err(refusal(Some(Outcome::Unknown), &["auto-2"])),
            _ => Err(refusal(Some(Outcome::Unknown), &[])),
        }))
        .await;
        world.round(true).await;
        let amended = match &world.venue.sent.borrow()[1] {
            Command::AmendOrder { price, .. } => price.unwrap(),
            other => panic!("{other:?}"),
        };
        assert!(!world.resident.held().is_empty(), "held until it shows");
        rest(&world, vec![full_stop_at("auto-2", amended)]);
        for at in [1_201_000.0, 1_260_000.0] {
            clock.set(at);
            world.round(true).await;
        }
        assert_eq!(world.writes(), ["place", "amend"], "{named_new}");
        assert_eq!(world.resident.held().is_empty(), named_new);
        if named_new {
            assert_eq!(named(&world.joined_record().await), ["auto-2"]);
        }
    }
}

// TEAL-1543: KuCoin took the new stop but never answered the old one's cancel, so both rest. The old one is never
// moved, which would place a third; it is cancelled after the wait, and only while the new one covers the side.
#[tokio::test]
async fn a_kucoin_stop_whose_cancel_was_not_confirmed_goes_only_beside_the_new_one() {
    #[derive(Debug, PartialEq)]
    enum Then {
        Stays,
        PlanMovesBack,
        NewOneGone,
    }
    let whole = |id: &str, trigger: f64| engine::Order {
        close: Some(true),
        ..full_stop_at(id, trigger)
    };
    for entry in [59_500.0, 60_500.0] {
        for then in [Then::Stays, Then::PlanMovesBack, Then::NewOneGone] {
            let case = format!("{entry} {then:?}");
            let clock = ClockGuard::at(1_200_000.0);
            let mut world = own_stop_to_move_on(
                "kucoin",
                Box::new(|command| match command {
                    Command::PlaceOrders { .. } => Ok(r#"["auto-9"]"#.to_owned()),
                    Command::AmendOrder { id, .. } if id == "auto-1" => {
                        Err(refusal(Some(Outcome::Unknown), &["auto-2"]))
                    }
                    Command::AmendOrder { .. } => Ok(r#"["auto-3"]"#.to_owned()),
                    _ => Ok("null".to_owned()),
                }),
            )
            .await;
            let first = world.placed()[0].trigger_price.unwrap();
            world.venue.store.borrow_mut().positions[0].entry_price = entry;
            world.round(true).await;
            assert_eq!(world.writes(), ["place", "amend"], "{case}");
            let amended = |world: &World| match world.venue.sent.borrow().last() {
                Some(Command::AmendOrder { id, price, .. }) => (id.clone(), price.unwrap()),
                other => panic!("{case}: {other:?}"),
            };
            let cancelled = |world: &World| -> Vec<String> {
                let sent = world.venue.sent.borrow();
                let ids = sent.iter().flat_map(|command| match command {
                    Command::CancelOrders { ids, .. } => ids.clone(),
                    Command::CancelOrdersWithSymbols { orders, .. } => {
                        orders.iter().map(|order| order.id.clone()).collect()
                    }
                    _ => Vec::new(),
                });
                ids.collect()
            };
            let (id, moved) = amended(&world);
            assert_eq!(id, "auto-1", "{case}");

            rest(&world, vec![whole("auto-1", first), whole("auto-2", moved)]);
            for at in [1_201_000.0, 1_205_000.0] {
                clock.set(at);
                world.round(true).await;
            }
            assert_eq!(world.writes(), ["place", "amend"], "{case}: both rest");

            match then {
                Then::Stays => {}
                Then::PlanMovesBack => {
                    world.venue.store.borrow_mut().positions[0].entry_price = 60_000.0;
                    for at in [1_206_000.0, 1_209_000.0] {
                        clock.set(at);
                        world.round(true).await;
                        if world.writes().last() == Some(&"amend") && world.writes().len() == 3 {
                            let (id, back) = amended(&world);
                            assert_eq!((id.as_str(), back), ("auto-2", first), "{case}");
                            rest(&world, vec![whole("auto-1", first), whole("auto-3", back)]);
                        }
                    }
                }
                Then::NewOneGone => rest(&world, vec![whole("auto-1", first)]),
            }
            for at in [1_240_000.0, 1_241_000.0] {
                clock.set(at);
                world.round(true).await;
                let gone = cancelled(&world);
                let mut store = world.venue.store.borrow_mut();
                store.orders.retain(|order| !gone.contains(&order.id));
            }
            let sent = world.venue.sent.borrow();
            let cancelled = cancelled(&world);
            let expected: &[&str] = match then {
                Then::NewOneGone => &[],
                _ => &["auto-1"],
            };
            assert_eq!(cancelled, expected, "{case}: {sent:?}");
            drop(sent);
            assert_eq!(world.placed().len(), 1, "{case}: no stop beside the two");
        }
    }
}

/// Keeps `id` as a confirmed stop of the fixture's symbol on `holds`, as a resident does.
pub(crate) fn confirm(holds: &Holds, id: &str) {
    let stop = ScopedStop {
        id: id.to_owned(),
        symbol: SYMBOL.to_owned(),
        side: PositionSide::Long,
        at: executor::now_ms(),
    };
    holds
        .lock()
        .unwrap()
        .keep_confirmed([stop], None, executor::now_ms());
}

/// The fixture's resident with its own stop `auto-1` confirmed at 1,001,000 ms on `holds`, as a
/// predecessor on this box leaves it, and the trigger it sent.
async fn confirmed_auto_1(holds: &Holds, clock: &ClockGuard) -> f64 {
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    first.resident.deliver(&delivery(1, true));
    first.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();
    first
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    clock.set(1_001_000.0);
    first.round(true).await;
    assert!(first.resident.held().is_empty(), "confirmed");
    trigger
}

// #4464 review r2 A1: a successor delivered before its predecessor ends their shared hold still
// takes that confirmation on at its next round, so it moves the stop rather than reading it as the
// trader's.
#[tokio::test]
async fn a_successor_delivered_first_takes_on_a_stop_its_predecessor_confirms_later() {
    let clock = ClockGuard::at(1_000_000.0);
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    first.resident.deliver(&delivery(1, true));
    first.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();
    first
        .delegated
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let mut successor = world_holding(holds.clone());
    successor.resident.deliver(&delivery(1, true));

    first
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    clock.set(1_001_000.0);
    first.round(true).await;
    assert!(holds.lock().unwrap().is_empty(), "the predecessor ended it");

    clock.set(1_200_000.0);
    {
        let mut store = successor.venue.store.borrow_mut();
        store.orders.push(full_stop_at("auto-1", trigger));
        store.positions[0].entry_price = 59_500.0;
    }
    successor.round(true).await;
    assert_eq!(
        touched(&successor),
        [(SYMBOL.to_owned(), "auto-1".to_owned())]
    );
}

// #4464 review r2 A2: a trader's disown that arrives while the resident's own placement is still
// held wins over that placement showing later, as a restored hold's does, even one a slow browser
// clock dates before the placement (TEAL-931). The control has no disown.
#[tokio::test]
async fn a_disown_during_a_hold_wins_over_the_placement_showing() {
    let touched_after = async |disowned_at: Option<f64>| {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = world();
        *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        let trigger = world.placed()[0].trigger_price.unwrap();
        clock.set(1_000_500.0);
        world.resident.deliver(&Delivery {
            owned: disowned_at.map_or(
                Value::Null,
                |at| json!({ "disowned": { ACCOUNT: { "auto-1": at } } }),
            ),
            ..delivery(2, true)
        });
        clock.set(1_200_000.0);
        {
            let mut store = world.venue.store.borrow_mut();
            store.orders.push(full_stop_at("auto-1", trigger));
            store.positions[0].entry_price = 59_500.0;
        }
        world.round(true).await;
        touched(&world)
    };
    assert_eq!(
        touched_after(None).await,
        [(SYMBOL.to_owned(), "auto-1".to_owned())],
        "control"
    );
    for at in [900_000.0, 1_000_400.0] {
        assert_eq!(
            touched_after(Some(at)).await,
            Vec::<(String, String)>::new(),
            "disowned at {at}"
        );
    }
}

// #4464 review A1: a trader's disown recorded after the predecessor confirmed its stop wins over
// the confirmed stops a rebuilt account's resident takes on, so it never moves the trader's stop,
// even one a slow browser clock dates before the confirmation (TEAL-931). The control has none.
#[tokio::test]
async fn a_later_disown_wins_over_a_predecessors_confirmed_stop() {
    let touched_after = async |disowned_at: Option<f64>| {
        let clock = ClockGuard::at(1_000_000.0);
        let holds = Holds::default();
        let trigger = confirmed_auto_1(&holds, &clock).await;
        clock.set(1_200_000.0);
        let mut world = world_holding(holds);
        {
            let mut store = world.venue.store.borrow_mut();
            store.orders.push(full_stop_at("auto-1", trigger));
            store.positions[0].entry_price = 59_500.0;
        }
        world.resident.deliver(&delivery_with(&disowned_at.map_or(
            Value::Null,
            |at| json!({ "disowned": { ACCOUNT: { "auto-1": at } } }),
        )));
        world.round(true).await;
        touched(&world)
    };
    assert_eq!(
        touched_after(None).await,
        [(SYMBOL.to_owned(), "auto-1".to_owned())],
        "control"
    );
    for at in [900_000.0, 1_100_000.0] {
        assert_eq!(
            touched_after(Some(at)).await,
            Vec::<(String, String)>::new(),
            "disowned at {at}"
        );
    }
}

// #4464 review A5: a predecessor that is no longer the writer (its successor published, its
// `Dispose` not yet read) can still see a shared hold's stop show and end that hold. Its
// confirmation reaches the successor, which moves the stop rather than placing a second.
#[tokio::test]
async fn a_hold_a_non_writing_predecessor_ends_stays_confirmed_for_its_successor() {
    let clock = ClockGuard::at(1_000_000.0);
    let holds = Holds::default();
    let mut first = world_holding(holds.clone());
    *first.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-1"]"#.to_owned())));
    first.resident.deliver(&delivery(1, true));
    first.round(true).await;
    let trigger = first.placed()[0].trigger_price.unwrap();
    first
        .delegated
        .store(false, std::sync::atomic::Ordering::SeqCst);
    first
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    clock.set(1_001_000.0);
    first.round(true).await;
    assert!(holds.lock().unwrap().is_empty(), "the predecessor ended it");

    clock.set(1_200_000.0);
    let mut successor = world_holding(holds);
    {
        let mut store = successor.venue.store.borrow_mut();
        store.orders.push(full_stop_at("auto-1", trigger));
        store.positions[0].entry_price = 59_500.0;
    }
    successor.resident.deliver(&delivery(1, true));
    successor.round(true).await;
    assert!(
        !successor.writes().contains(&"place"),
        "{:?}",
        successor.writes()
    );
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
    world.round(true).await;
    // a maintaining client joins between rounds and is told `client`; it leaves again
    world.held.set(true);
    world.resident.take_input(Input::Joined);
    assert_eq!(world.writers(), vec![json!("resident"), json!("client")]);
    world.held.set(false);
    clock.0.set(1_000_100.0);
    world.resident.deliver(&delivery(2, true));
    world.round(true).await;
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.round(true).await;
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
    world.round(true).await;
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
    world.round(true).await;
    assert!(world.venue.sent.borrow().is_empty(), "within the settle");
    set_current(previous);
}

#[tokio::test]
async fn places_the_auto_stop_on_mark_where_the_venue_offers_it() {
    for (venue, source) in [
        ("bybit", Some(engine::StopTriggerType::MarkPrice)),
        ("paper", Some(engine::StopTriggerType::MarkPrice)),
        ("blofin", Some(engine::StopTriggerType::MarkPrice)),
        ("apexomni", None),
        ("hyperliquid", None),
        ("kucoin", None),
    ] {
        let mut world = world();
        world.venue.store.borrow_mut().venue = venue.into();
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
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
    world.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident")]);
    // a write waits; a maintaining page joins, is told "resident", and leaves before it settles
    world.resident.writing_out = true;
    world.held.set(true);
    world.resident.take_input(Input::Joined);
    world.held.set(false);
    world.resident.writing_out = false;
    let policy = world.resident.policy.take().unwrap();
    world.resident.after_write(&policy.state);
    world.resident.policy = Some(policy);
    assert_eq!(world.writers(), vec![json!("resident"), json!("resident")]);
    clock.0.set(1_000_100.0);
    world.resident.deliver(&delivery(2, true));
    world.round(true).await;
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.round(true).await;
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
    world.round(true).await;
    world
        .maintaining_holds
        .store(1, std::sync::atomic::Ordering::SeqCst);
    clock.0.set(1_000_100.0);
    world.resident.deliver(&delivery(2, true));
    world.round(true).await;
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

// #4464 review J2 (b6fa480d): a maintaining client that joins, queues its own stop and leaves
// after the settle check read the count, before the write's authority and admission, refuses the
// write, which then settles again: nothing is placed until the settle has passed. The control is
// the same round with no client slipping in, which places at once.
#[tokio::test]
async fn a_maintaining_client_slipping_in_after_the_settle_check_settles_again() {
    let placed = async |slips: bool| {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = world();
        let (authority, holds) = (
            world.resident.gate.authority.clone(),
            world.maintaining_holds.clone(),
        );
        let slipped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        world.resident.gate.authority = Arc::new(move |revision, maintaining| {
            if slips && !slipped.swap(true, std::sync::atomic::Ordering::SeqCst) {
                holds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            authority(revision, maintaining)
        });
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        let first = world.placed().len();
        let recheck = world.resident.rechecks.get(TAKEOVER_RECHECK).copied();
        clock.set(1_001_000.0);
        world.round(true).await;
        let within = world.placed().len();
        clock.set(1_002_200.0);
        world.round(true).await;
        (first, recheck, within, world.placed().len())
    };
    assert_eq!(placed(false).await, (1, None, 1, 1), "control");
    assert_eq!(placed(true).await, (0, Some(1_002_000.0), 0, 1));
}

// TEAL-838: a maintaining client that held and left before the resident's first read still
// costs the settle: the count starts from zero, not from the first read.
#[tokio::test]
async fn a_maintaining_client_gone_before_the_first_read_still_costs_the_settle() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    world
        .maintaining_holds
        .store(1, std::sync::atomic::Ordering::SeqCst);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(world.placed().is_empty(), "within the settle");
    clock.0.set(1_002_200.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    set_current(previous);
}

/// The `risk.autoStop.failed` events sent: symbol, side, reason and stop price.
fn auto_stop_failures(world: &World) -> Vec<(String, EventPositionSide, String, Option<f64>)> {
    world
        .risk
        .borrow()
        .iter()
        .filter_map(|body| match body {
            AccountBody::RiskAutoStopFailed { t0, t1 } => Some((
                t0.symbol.clone(),
                t0.side,
                t0.reason.clone(),
                t1.present().and_then(|t1| t1.stop_price),
            )),
            _ => None,
        })
        .collect()
}

// TEAL-984: a stop the venue refused leaves the side without its maintained stop, which the user
// hears with the app closed; once per side, so a retry loop never pages them on every attempt.
#[tokio::test]
async fn a_refused_stop_sends_one_auto_stop_failed_until_its_side_goes_flat() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    let placed = world.placed()[0].trigger_price;
    assert_eq!(
        auto_stop_failures(&world),
        vec![(
            SYMBOL.to_owned(),
            EventPositionSide::Long,
            "venueRejected".to_owned(),
            placed
        )]
    );
    // past the refusal's backoff it is placed and refused again: still one event
    clock.0.set(1_200_000.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 2, "the control: it did retry");
    assert_eq!(auto_stop_failures(&world).len(), 1, "once per side");
    // the side goes flat, then opens again and its stop is refused: a new event
    let position = world.venue.store.borrow_mut().positions.remove(0);
    world.round(true).await;
    world.venue.store.borrow_mut().positions.push(position);
    clock.0.set(1_400_000.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 3);
    assert_eq!(
        auto_stop_failures(&world).len(),
        2,
        "a flat side is armed again"
    );
    set_current(previous);
}

// TEAL-631: the resident journals every Auto SL record, reports a window still open past the
// report delay to Sentry once, from closed fields, and ends its windows when a client takes over.
#[tokio::test]
async fn journals_auto_sl_records_and_reports_an_overdue_window_once() {
    use safe_cex_algos::executor::set_current;
    use safe_cex_enforced_risk::host::telemetry::UNPROTECTED_REPORT_AFTER_MS;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    // built at run time: no key-shaped literal for the commit scan to flag
    let key: String = "aK0zbL1ycM2x".chars().cycle().take(36).collect();
    let sent = key.clone();
    let mut world = world();
    *world.venue.answer.borrow_mut() = Some(Box::new(move |_| {
        let mut error = refusal(Some(Outcome::Rejected), &[]);
        error.message = format!("TriggerPrice too far from mark price apiKey: {sent}");
        error.kind = Some(safe_cex_engine::error::ErrorKind::Rejected);
        error.venue_code = Some("110092".into());
        Err(error)
    }));
    world.resident.deliver(&delivery(1, true));
    let log = crate::state::log_capture::capture();
    world.round(true).await;
    for tick in 1..=4 {
        clock
            .0
            .set(1_000_000.0 + f64::from(tick) * UNPROTECTED_REPORT_AFTER_MS);
        world.resident.check_unprotected(false);
    }
    let reports = log.reports();
    world.held.set(true);
    world.resident.take_input(Input::Joined);
    world.round(false).await;
    let lines = log.finish();
    let auto_sl: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("resident auto-sl "))
        .collect();
    let has = |needle: &str| auto_sl.iter().any(|line| line.contains(needle));
    assert!(has("auto-sl decision account=main"), "{auto_sl:#?}");
    assert!(has("phase=rejected"), "{auto_sl:#?}");
    assert!(has("error.venueCode=110092"), "{auto_sl:#?}");
    assert!(has("phase=retryScheduled"), "{auto_sl:#?}");
    assert!(has("auto-sl unprotected") && has("reason=placementRejected"));
    assert!(has("endReason=handedOver"), "{auto_sl:#?}");
    for line in &lines {
        assert!(!line.contains(&key), "{line}");
    }
    let overdue: Vec<&&String> = auto_sl
        .iter()
        .filter(|line| line.contains("phase=overdue"))
        .collect();
    assert_eq!(overdue.len(), 1, "{auto_sl:#?}");
    assert!(overdue[0].contains(r#""level":"error""#), "{overdue:?}");
    assert!(overdue[0].contains(r#""kind":"resident_auto_stop.unprotected""#));
    assert_eq!(reports.len(), 1, "{reports:#?}");
    let report = &reports[0];
    assert!(
        report.contains("kind=resident_auto_stop.unprotected"),
        "{report}"
    );
    assert!(
        report.contains(r#"target=Some("placementRejected")"#) && report.contains("cause=None"),
        "{report}"
    );
    assert!(report.contains(r#"venue_code=Some("110092")"#), "{report}");
    assert!(
        report.contains(r#"error_kind=Some("rejected")"#),
        "{report}"
    );
    assert!(report.contains(r#"user_id=Some("user-1")"#), "{report}");
    assert!(
        !report.contains(ACCOUNT) && !report.contains("BTC"),
        "{report}"
    );
    set_current(previous);
}

// TEAL-984: the reason is closed: a refusal the engine proved unsent, and a placement whose
// answer leaves it unknown (its side held, the stop perhaps resting), each say so.
#[tokio::test]
async fn an_auto_stop_failure_names_how_the_placement_failed() {
    for (outcome, reason) in [
        (Some(Outcome::NotSent), "notSent"),
        (Some(Outcome::Unknown), "unconfirmed"),
        (None, "unconfirmed"),
    ] {
        let mut world = world();
        *world.venue.answer.borrow_mut() = Some(Box::new(move |_| Err(refusal(outcome, &[]))));
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        let failures = auto_stop_failures(&world);
        assert_eq!(failures.len(), 1, "{outcome:?}");
        assert_eq!(failures[0].2, reason, "{outcome:?}");
    }
}

// TEAL-984: a stop that rests sends nothing.
#[tokio::test]
async fn a_placed_stop_sends_no_risk_event() {
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    assert!(world.risk.borrow().is_empty());
}

// TEAL-631 review: a venue's code reaches telemetry only when it is short and plain. The filter
// is the crate's `WriteError::of` (#4311 review B #2); the maintainer still reads the raw code.
#[test]
fn a_failure_keeps_only_a_plain_venue_code() {
    use safe_cex_enforced_risk::host::telemetry::WriteError;
    let mut error = refusal(Some(Outcome::Rejected), &[]);
    error.kind = Some(safe_cex_engine::error::ErrorKind::Rejected);
    error.venue_code = Some("110092".into());
    let fields = failure_fields(&error);
    assert_eq!(fields.outcome.as_deref(), Some("rejected"));
    assert_eq!(fields.kind.as_deref(), Some("rejected"));
    assert_eq!(fields.venue_code.as_deref(), Some("110092"));
    let recorded = WriteError::of(&fields, "refused").fields;
    assert_eq!(recorded.venue_code.as_deref(), Some("110092"));
    for odd in ["", "code=secret value", &"x".repeat(33)] {
        error.venue_code = Some(odd.to_owned());
        let fields = failure_fields(&error);
        assert_eq!(fields.venue_code.as_deref(), Some(odd), "{odd}");
        let recorded = WriteError::of(&fields, "refused").fields;
        assert_eq!(recorded.venue_code, None, "{odd}");
    }
}

// #4464 second review: a maintaining page that joins and leaves after admission, before the
// engine claims the write, fences it `notSent` at the claim. Like the same page slipping in
// before admission (J2), the resident settles again and places once the settle has passed, never
// taking the fence for a venue refusal and backing the first stop off for 10 s (doubling to 180 s).
#[tokio::test]
async fn a_write_fenced_at_the_claim_settles_again_rather_than_backing_off() {
    use std::sync::atomic::Ordering::SeqCst;
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    let holds = world.maintaining_holds.clone();
    let fenced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    world.resident.gate.authority = Arc::new(move |_, maintaining| {
        let (holds, fenced) = (holds.clone(), fenced.clone());
        Some(Arc::new(move || {
            // a maintaining page joins and leaves after admission, before the engine claims
            if !fenced.swap(true, SeqCst) {
                holds.fetch_add(1, SeqCst);
            }
            (holds.load(SeqCst) <= maintaining)
                .then(|| Box::new(()) as safe_cex_algos::AuthorityGuard)
        }))
    });
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(world.placed().is_empty(), "fenced at the claim");
    assert!(
        world.risk.borrow().is_empty(),
        "a fenced write is no Auto SL failure"
    );
    assert_eq!(
        world.resident.rechecks.get(TAKEOVER_RECHECK).copied(),
        Some(1_002_000.0),
        "it settles again from the fence"
    );
    clock.set(1_002_200.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1, "placed once the settle passed");
}

// #4464 second review (TEAL-873): a newer revision delivered after admission, before the engine
// claims the write, fences it too; the resident maintains on the newer one at once rather than
// backing the first stop off. The control is a venue refusal under an authority still in force,
// which keeps the maintainer's refusal backoff.
#[tokio::test]
async fn a_write_fenced_by_a_newer_revision_replans_rather_than_backing_off() {
    use std::sync::atomic::Ordering::SeqCst;
    let placed = async |fenced_by_revision: bool| {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = world();
        let delivered = world.delivered.clone();
        let refused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        world.resident.gate.authority = Arc::new(move |revision, _| {
            let (delivered, refused) = (delivered.clone(), refused.clone());
            Some(Arc::new(move || {
                if !refused.swap(true, SeqCst) {
                    if fenced_by_revision {
                        // revision 2 lands between admission and the claim
                        delivered.store(2, SeqCst);
                    } else {
                        // the control: refused once while the authority stays in force
                        return None;
                    }
                }
                (delivered.load(SeqCst) <= revision)
                    .then(|| Box::new(()) as safe_cex_algos::AuthorityGuard)
            }))
        });
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        let first = world.placed().len();
        world.resident.deliver(&delivery(2, true));
        clock.set(1_000_100.0);
        world.round(true).await;
        (first, world.placed().len())
    };
    assert_eq!(
        placed(true).await,
        (0, 1),
        "maintained on revision 2 at once"
    );
    assert_eq!(placed(false).await, (0, 0), "control: a refusal backs off");
}

/// TEAL-935 review B: on a venue that tells no one of its unreadable orders (`Loaded`, Bybit), a
/// list that stays stale still lets the resident place its stop and move it, as before TEAL-935.
/// The control is a venue that tells (`Current`, OKX), whose resident waits instead.
#[tokio::test]
async fn a_list_stale_for_good_still_places_and_moves_the_stop_where_nothing_is_told() {
    for coverage in [OrderCoverage::Loaded, OrderCoverage::Current] {
        let clock = ClockGuard::at(1_200_000.0);
        let mut world = world();
        world.resident.coverage = coverage;
        if coverage == OrderCoverage::Loaded {
            world.resident.check_order_view = None;
        }
        world.venue.store.borrow_mut().venue = "bybit".into();
        set_loaded(&world, |loaded| loaded.orders_stale = true);
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        if coverage == OrderCoverage::Current {
            assert!(world.writes().is_empty(), "control: the told venue waits");
            assert!(world.resident.waiting_for_orders.is_some());
            continue;
        }
        assert!(world.resident.waiting_for_orders.is_none());
        let trigger = world.placed()[0].trigger_price.unwrap();
        world.venue.store.borrow_mut().orders = vec![full_stop_at("auto-1", trigger)];
        world.settle_shown();
        assert!(world.resident.held().is_empty(), "the stale list shows it");
        world.venue.store.borrow_mut().positions[0].entry_price = 59_500.0;
        clock.set(1_400_000.0);
        world.round(true).await;
        assert_eq!(
            world.writes(),
            ["place", "amend"],
            "{:?}",
            world.venue.sent.borrow()
        );
    }
}

// TEAL-984 review B 2 / A 3: a placement that timed out sends `unconfirmed`; once its stop shows
// resting the side holds its stop again, so when that stop later goes (the trader cancels it) and
// the re-place is refused, the user hears again.
#[tokio::test(start_paused = true)]
async fn an_unconfirmed_stop_found_resting_arms_its_side_again() {
    use engine::OrderStatus::Open;
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world_on("bitget", unknown_answer());
    world.venue.silent.set(true);
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    let reasons = |world: &World| {
        auto_stop_failures(world)
            .into_iter()
            .map(|failure| failure.2)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        reasons(&world),
        ["unconfirmed"],
        "no answer in WRITE_ANSWER"
    );
    let tag = world.placed()[0].client_order_id.clone();
    assert!(
        tag.is_some(),
        "bitget carries the tag that ties a row to it"
    );

    world.venue.silent.set(false);
    world.venue.store.borrow_mut().orders = vec![placed_row(&world, "v-1", tag, Open)];
    clock.0.set(1_200_000.0);
    world.round(true).await;
    assert!(world.resident.held().is_empty(), "the stop rested");

    world.venue.store.borrow_mut().orders.clear();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    clock.0.set(1_400_000.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 2, "the control: it placed again");
    assert_eq!(reasons(&world), ["unconfirmed", "venueRejected"]);
    set_current(previous);
}

// TEAL-984 review A 1: only an authoritative read shows a side flat. A positions read still
// loading, or an incomplete one without the row, arms nothing, so a retried refusal sends one
// event. A complete read without it does arm the side
// (`a_refused_stop_sends_one_auto_stop_failed_until_its_side_goes_flat`).
#[tokio::test]
async fn an_unproven_flat_read_does_not_arm_a_failed_side_again() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(auto_stop_failures(&world).len(), 1);
    let loaded = |world: &World, positions: bool, complete: bool, stale: bool| {
        let mut store = world.venue.store.borrow_mut();
        let mut flags = store.loaded.unwrap();
        flags.positions = positions;
        flags.positions_complete = complete;
        flags.positions_stale = stale;
        store.loaded = Some(flags);
    };
    let mut at = 1_000_000.0;
    for (positions, complete, stale) in [
        (false, false, false),
        (true, false, false),
        (true, true, true),
    ] {
        let position = world.venue.store.borrow_mut().positions.remove(0);
        loaded(&world, positions, complete, stale);
        world.round(true).await;
        world.venue.store.borrow_mut().positions.push(position);
        loaded(&world, true, true, false);
        at += 200_000.0;
        clock.0.set(at);
        world.round(true).await;
        assert_eq!(
            auto_stop_failures(&world).len(),
            1,
            "loaded={positions} complete={complete} stale={stale} proves nothing"
        );
    }
    assert!(
        world.placed().len() >= 3,
        "the control: each retry was refused"
    );
    set_current(previous);
}

// TEAL-1099: the positions list comes up to date with no row changed while a client writes. The side is armed again
// then, before its next position shows
#[tokio::test]
async fn a_list_back_up_to_date_arms_a_failed_side_again_while_a_client_writes() {
    let _clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(!world.resident.failed.is_empty());
    world.held.set(true);
    world.resident.take_input(Input::Joined);
    world.venue.store.borrow_mut().positions.clear();
    set_loaded(&world, |loaded| loaded.positions_stale = true);
    world.round(true).await;
    assert!(!world.resident.failed.is_empty(), "out of date");
    assert!(!world.resident.wakes(&Change::default()));
    set_loaded(&world, |loaded| loaded.positions_stale = false);
    assert!(world.resident.wakes(&Change::default()));
    world.round(true).await;
    assert!(world.resident.failed.is_empty());
    assert_eq!(world.placed().len(), 1, "the control: the client writes");
}

// TEAL-1099 with TEAL-935: the round asks the native account before it settles a hold, and the lists can go out of
// date meanwhile. The round that waits for them still comes.
#[tokio::test]
async fn a_list_out_of_date_while_the_native_account_is_asked_wakes_the_resident_when_current() {
    let _clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    let side = engine::OrderSide::Sell;
    world.resident.hold(
        side_key(SYMBOL, side),
        1,
        Unresolved::restored(SYMBOL, side, BTreeSet::new(), 1_000_000.0),
    );
    let venue = world.venue.clone();
    world.resident.check_order_view = Some(Box::new(move || {
        let venue = venue.clone();
        Box::pin(async move {
            venue
                .store
                .borrow_mut()
                .loaded
                .as_mut()
                .unwrap()
                .positions_stale = true;
            true
        })
    }));
    world.resident.round(false).await;
    assert!(
        !world.resident.wakes(&Change::default()),
        "still out of date"
    );
    set_loaded(&world, |loaded| loaded.positions_stale = false);
    assert!(world.resident.wakes(&Change::default()));
}

/// A client holds the account (it maintains Auto SL), the resident yields, and the client goes.
async fn client_comes_and_goes(world: &mut World, while_held: impl FnOnce(&World)) {
    world.held.set(true);
    world.resident.take_input(Input::Joined);
    world.round(false).await;
    while_held(world);
    world.round(true).await;
    world.held.set(false);
    world.resident.take_input(Input::Left);
    world.round(true).await;
}

// TEAL-984 re-review A: the alert brings the trader back; their page takes the account over and
// places the Auto SL stop, so the side holds its maintained stop again, whoever placed it. When
// that stop later goes and the resident's re-place is refused, the trader hears again.
#[tokio::test]
async fn a_stop_a_page_placed_after_the_alert_arms_the_side_again() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(auto_stop_failures(&world).len(), 1);
    client_comes_and_goes(&mut world, |world| {
        let mut stop = full_stop_at("page-1", 59_000.0);
        stop.client_order_id = Some("tsaslaaaaaaaaaaaaaaaaaaa".into());
        world.venue.store.borrow_mut().orders = vec![stop];
    })
    .await;
    world.venue.store.borrow_mut().orders.clear();
    clock.0.set(1_400_000.0);
    world.round(true).await;
    assert!(world.placed().len() >= 2, "the control: it placed again");
    assert_eq!(
        auto_stop_failures(&world).len(),
        2,
        "the side held its stop again in between"
    );
    set_current(previous);
}

// TEAL-984 re-review A: a handover that fixed nothing (the page placed no stop, or the only stop
// is the trader's own, which Auto SL does not own) leaves the side alerted: no repeat alert.
#[tokio::test]
async fn a_handover_that_placed_no_owned_stop_sends_no_repeat_alert() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let mut world = world();
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(auto_stop_failures(&world).len(), 1);
    client_comes_and_goes(&mut world, |_| {}).await;
    clock.0.set(1_400_000.0);
    world.round(true).await;
    assert!(world.placed().len() >= 2, "the control: it placed again");
    assert_eq!(auto_stop_failures(&world).len(), 1, "nothing was fixed");
    set_current(previous);
}

/// Takes every input a take profit's watch told the resident.
fn hear(world: &mut World, heard: &mut mpsc::UnboundedReceiver<Input>) {
    while let Ok(input) = heard.try_recv() {
        world.resident.take_input(input);
    }
}

fn whole_take_profit() -> PlaceOrderOpts {
    serde_json::from_value(json!({
        "symbol": SYMBOL, "type": "take_profit_market", "side": "sell", "amount": 0.0,
        "price": 70_000.0, "reduceOnly": true,
    }))
    .unwrap()
}

/// TEAL-1060: on WOO and BloFin the engine places the resident's whole stop again, under a new
/// id, with a take profit a client sends. The answer names it, so the resident still moves it;
/// without the answer, or at another price, it reads as the trader's. OKX leaves the stop alone.
#[tokio::test]
async fn keeps_its_stop_once_a_clients_take_profit_joins_it() {
    for (venue, answer, again, off, writer, kept) in [
        (
            "woo",
            Some(json!(["88", "89", "87"])),
            "89",
            0.0,
            false,
            true,
        ),
        (
            "blofin",
            Some(json!(["92"])),
            "92__stop_loss",
            0.0,
            false,
            true,
        ),
        (
            "blofin",
            Some(json!(["92"])),
            "92__stop_loss",
            0.0,
            true,
            true,
        ),
        ("woo", None, "89", 0.0, false, false),
        ("blofin", None, "92__stop_loss", 0.0, false, false),
        (
            "blofin",
            Some(json!(["92"])),
            "92__stop_loss",
            50.0,
            false,
            false,
        ),
        ("okx", None, "auto-1", 0.0, false, true),
    ] {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = world();
        world.venue.store.borrow_mut().venue = venue.into();
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        let trigger = world.placed()[0].trigger_price.unwrap();
        let row = stop_row_id(venue, "auto-1");
        world.venue.store.borrow_mut().orders = vec![full_stop_at(&row, trigger)];
        clock.set(1_011_000.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place"], "{venue}: its own stop is kept");

        // a page that maintains sends it while it is the writer, or one that stands down
        world.held.set(writer);
        let (tell, mut heard) = mpsc::unbounded_channel();
        let watch = watch_whole_orders(venue, &[whole_take_profit()], move |input| {
            tell.send(input).ok().unwrap();
        });
        assert_eq!(watch.is_some(), venue != "okx");
        hear(&mut world, &mut heard);
        let mut take_profit = full_stop_at("88", 70_000.0);
        take_profit.kind = engine::OrderType::TakeProfit;
        world.venue.store.borrow_mut().orders =
            vec![take_profit, full_stop_at(again, trigger + off)];
        world.round(true).await;
        match (watch, answer) {
            (Some(watch), Some(ids)) => watch.answered(&ids),
            (watch, _) => drop(watch),
        }
        hear(&mut world, &mut heard);
        world.round(true).await;
        assert!(world.resident.whole_orders.is_empty());
        world.held.set(false);
        world.round(false).await;

        // the position doubles: the stop that keeps it within the max loss is nearer
        {
            let mut store = world.venue.store.borrow_mut();
            store.positions[0].contracts = 0.2;
            store.positions[0].notional = 12_000.0;
        }
        clock.set(1_060_000.0);
        world.round(true).await;
        let expected: &[&str] = if kept {
            &["place", "amend"]
        } else {
            &["place"]
        };
        assert_eq!(world.writes(), expected, "{venue} {again} off {off}");
    }
}

/// TEAL-1060: a stop refused with the private connection down is placed again as soon as it is
/// back and the orders were read since, not once its backoff ends.
#[tokio::test]
async fn a_stop_refused_offline_is_placed_again_on_the_reconnect() {
    for offline in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = world();
        *world.venue.answer.borrow_mut() =
            Some(Box::new(|_| Err(refusal(Some(Outcome::NotSent), &[]))));
        world.connected.set(!offline);
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        assert_eq!(world.placed().len(), 1);
        *world.venue.answer.borrow_mut() = None;

        clock.set(1_001_000.0);
        let stale = |world: &World, stale| {
            let mut store = world.venue.store.borrow_mut();
            store.loaded.as_mut().unwrap().orders_stale = stale;
        };
        stale(&world, true);
        world.connected.set(true);
        assert!(!world.resident.note_connection(), "not read since");
        stale(&world, false);
        let woken = world.resident.note_connection();
        assert_eq!(woken, offline);
        world.round(woken).await;
        assert_eq!(world.placed().len(), 1 + usize::from(offline));
    }
}

fn whole_stop(price: f64) -> PlaceOrderOpts {
    let mut stop = whole_take_profit();
    stop.kind = engine::OrderType::StopLoss;
    stop.price = Some(price);
    stop
}

fn resting_take_profit(id: &str) -> engine::Order {
    let mut take_profit = full_stop_at(id, 70_000.0);
    take_profit.kind = engine::OrderType::TakeProfit;
    take_profit
}

/// A resident on `venue` whose own whole stop, returned with its trigger, rests beside a long.
async fn with_own_stop(venue: &str, holds: Holds) -> (World, f64) {
    let mut world = world_holding(holds);
    world.venue.store.borrow_mut().venue = venue.into();
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    rest(
        &world,
        vec![full_stop_at(&stop_row_id(venue, "auto-1"), trigger)],
    );
    world.round(true).await;
    (world, trigger)
}

fn rest(world: &World, orders: Vec<engine::Order>) {
    world.venue.store.borrow_mut().orders = orders;
}

/// Tells the resident of `orders` as a client sends them; the returned call tells it the answer.
fn send_whole(
    world: &mut World,
    orders: &[PlaceOrderOpts],
) -> (WholeOrdersWatch, mpsc::UnboundedReceiver<Input>) {
    let venue = world.venue.store.borrow().venue.clone();
    let (tell, mut heard) = mpsc::unbounded_channel();
    let watch = watch_whole_orders(&venue, orders, move |input| {
        tell.send(input).ok().unwrap();
    });
    hear(world, &mut heard);
    (watch.unwrap(), heard)
}

/// Doubles the position, so a stop of the resident's has to move nearer; true when it did.
async fn moves_its_stop_on_an_add(world: &mut World, clock: &ClockGuard) -> bool {
    let before = world.writes().len();
    {
        let mut store = world.venue.store.borrow_mut();
        store.positions[0].contracts = 0.2;
        store.positions[0].notional = 12_000.0;
    }
    clock.set(1_100_000.0);
    world.round(true).await;
    let writes = world.writes();
    assert!(
        writes[before..].iter().all(|write| *write == "amend"),
        "{writes:?}"
    );
    writes.len() > before
}

/// Review of #4534: with no policy yet, a take profit's answer left the run loop spinning, so it
/// never read a delivery or `Stop` and starved the account's algo host. Until a policy arrives the
/// resident does nothing with it, and reads on. On its own thread: a spin never yields to a timer.
#[test]
fn whole_orders_before_any_policy_leave_the_resident_reading_its_inputs() {
    for (venue, order, policy) in [
        ("woo", whole_take_profit(), false),
        ("blofin", whole_take_profit(), false),
        ("bybit", whole_stop(59_000.0), false),
        ("woo", whole_take_profit(), true),
        ("blofin", whole_take_profit(), true),
    ] {
        let (ended, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async move {
                let mut world = world();
                world.venue.store.borrow_mut().venue = venue.into();
                if !policy {
                    world.resident.connection = Box::new(|| panic!("work before a policy"));
                }
                let sent = world.venue.clone();
                let (tx, rx) = mpsc::unbounded_channel();
                let tell = tx.clone();
                let watch = watch_whole_orders(venue, &[order], move |input| {
                    tell.send(input).ok().unwrap();
                });
                let task = tokio::task::spawn_local(world.resident.run(rx));
                watch.unwrap().answered(&json!(["88", "89"]));
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                if policy {
                    tx.send(Input::Deliver(Box::new(delivery(1, true))))
                        .ok()
                        .unwrap();
                    while sent.sent.borrow().is_empty() {
                        tokio::task::yield_now().await;
                    }
                }
                tx.send(Input::Stop).ok().unwrap();
                task.await.unwrap();
                ended.send(sent.sent.borrow().len()).unwrap();
            });
        });
        let writes = wait.recv_timeout(Duration::from_secs(10));
        assert_eq!(writes, Ok(usize::from(policy)), "{venue} policy {policy}");
    }
}

/// Review of #4534: the trader's own whole stop takes the slot, as the web's sendTraderFullStops
/// has it, so one sent with a take profit at our price is never adopted from the answer.
#[tokio::test]
async fn the_traders_whole_stop_sent_with_a_take_profit_stays_the_traders() {
    for (venue, answer, row) in [
        ("woo", json!(["88", "89"]), "89"),
        ("blofin", json!(["92"]), "92__stop_loss"),
    ] {
        for apart in [false, true] {
            let clock = ClockGuard::at(1_000_000.0);
            let (mut world, trigger) = with_own_stop(venue, Holds::default()).await;
            let batch = if apart {
                vec![whole_take_profit()]
            } else {
                vec![whole_take_profit(), whole_stop(trigger)]
            };
            let (watch, mut heard) = send_whole(&mut world, &batch);
            // or as a second order, before the take profit's answer
            let second = apart.then(|| send_whole(&mut world, &[whole_stop(trigger)]));
            watch.answered(&answer);
            hear(&mut world, &mut heard);
            rest(
                &world,
                vec![resting_take_profit("88"), full_stop_at(row, trigger)],
            );
            world.round(true).await;
            assert!(
                !moves_its_stop_on_an_add(&mut world, &clock).await,
                "{venue} apart {apart}"
            );
            drop(second);
        }
    }
}

/// The trader's whole stop may keep the id of ours it replaced (Bybit): it is theirs, for a rebuilt
/// account's resident too, unless the send is proven to have done nothing.
#[tokio::test]
async fn the_traders_whole_stop_takes_the_slot_unless_it_is_refused() {
    for venue in ["bybit", "paper", "woo", "blofin", "okx"] {
        for (refused, rebuilt) in [(false, false), (true, false), (false, true), (true, true)] {
            let clock = ClockGuard::at(1_000_000.0);
            let holds = Holds::default();
            let (mut world, trigger) = with_own_stop(venue, holds.clone()).await;
            if matches!(venue, "bybit" | "paper") {
                world.venue.store.borrow_mut().orders[0]
                    .extra
                    .get_or_insert_default()
                    .stop_scope = Some(engine::StopScope::Position);
                world.round(true).await;
            }
            let (watch, mut heard) = send_whole(&mut world, &[whole_stop(trigger)]);
            world.round(false).await;
            if refused {
                watch.had_no_effect();
            } else {
                watch.answered(&json!(["auto-1"]));
            }
            hear(&mut world, &mut heard);
            world.round(true).await;
            if rebuilt {
                let store = world.venue.store.borrow().clone();
                world = world_holding(holds);
                *world.venue.store.borrow_mut() = store;
                world.resident.deliver(&delivery(1, true));
                world.round(true).await;
            }
            assert_eq!(
                moves_its_stop_on_an_add(&mut world, &clock).await,
                refused,
                "{venue} refused {refused} rebuilt {rebuilt}"
            );
        }
    }
}

/// A take profit that fills in part, before its answer or after, leaves the paired stop ours.
#[tokio::test]
async fn keeps_its_stop_while_the_take_profit_fills_in_part() {
    for (venue, answer, row) in [
        ("woo", json!(["88", "89"]), "89"),
        ("blofin", json!(["92"]), "92__stop_loss"),
    ] {
        for before_answer in [true, false] {
            let clock = ClockGuard::at(1_000_000.0);
            let (mut world, trigger) = with_own_stop(venue, Holds::default()).await;
            let (watch, mut heard) = send_whole(&mut world, &[whole_take_profit()]);
            let filled_in_part = |world: &World| {
                let mut take_profit = resting_take_profit("88");
                take_profit.filled = 0.04;
                rest(world, vec![take_profit, full_stop_at(row, trigger)]);
                let mut store = world.venue.store.borrow_mut();
                store.positions[0].contracts = 0.06;
                store.positions[0].notional = 3_600.0;
            };
            if before_answer {
                filled_in_part(&world);
                world.round(true).await;
            }
            watch.answered(&answer);
            hear(&mut world, &mut heard);
            rest(
                &world,
                vec![resting_take_profit("88"), full_stop_at(row, trigger)],
            );
            filled_in_part(&world);
            world.round(true).await;
            assert!(
                moves_its_stop_on_an_add(&mut world, &clock).await,
                "{venue} before the answer {before_answer}"
            );
        }
    }
}

/// Cancelling the take profit makes BloFin's engine put the stop back under an id no answer names:
/// as on the web it reads as the trader's, so it holds the side and nothing is placed beside it. A
/// stop that keeps its row stays ours.
#[tokio::test]
async fn a_stop_put_back_after_the_take_profit_is_cancelled_reads_as_the_traders() {
    for (left, ours) in [("95__stop_loss", false), ("92__stop_loss", true)] {
        let clock = ClockGuard::at(1_000_000.0);
        let (mut world, trigger) = with_own_stop("blofin", Holds::default()).await;
        let (watch, mut heard) = send_whole(&mut world, &[whole_take_profit()]);
        watch.answered(&json!(["92"]));
        hear(&mut world, &mut heard);
        rest(
            &world,
            vec![
                resting_take_profit("92"),
                full_stop_at("92__stop_loss", trigger),
            ],
        );
        world.round(true).await;
        rest(&world, vec![]);
        clock.set(1_020_000.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place"], "waits for the put-back");
        rest(&world, vec![full_stop_at(left, trigger)]);
        clock.set(1_021_000.0);
        world.round(true).await;
        assert_eq!(
            moves_its_stop_on_an_add(&mut world, &clock).await,
            ours,
            "{left}"
        );
    }
}

/// Reviews A and B (#4482): a wait begun within a minute of a logged one is still logged once
/// that minute is over, keeping when it began, even by an idle look, so a long wait is never
/// silent in the journal.
#[tokio::test]
async fn a_wait_begun_soon_after_a_logged_one_is_logged_once_the_minute_is_over() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    let stale =
        |world: &World, stale: bool| set_loaded(world, |loaded| loaded.orders_stale = stale);
    stale(&world, true);
    world.resident.round(true).await;
    assert!(
        world
            .resident
            .waiting_for_orders
            .as_ref()
            .is_some_and(|wait| wait.logged)
    );

    stale(&world, false);
    clock.set(1_005_000.0);
    world.resident.round(true).await;
    assert!(world.resident.waiting_for_orders.is_none());

    stale(&world, true);
    clock.set(1_010_000.0);
    world.resident.round(true).await;
    let wait = world.resident.waiting_for_orders.as_ref().unwrap();
    assert!(!wait.logged, "throttled within the minute");
    assert_eq!(wait.since, 1_010_000.0);

    clock.set(1_061_000.0);
    world.resident.round(false).await;
    let wait = world.resident.waiting_for_orders.as_ref().unwrap();
    assert!(wait.logged, "an idle look logs it once the minute is over");
    assert_eq!(wait.since, 1_010_000.0, "it keeps when it began");
}

/// A reconnect between the answer and the re-placed row, orders unread meanwhile, forgets nothing.
#[tokio::test]
async fn a_reconnect_before_the_placed_again_row_shows_keeps_it_ours() {
    for (venue, answer, row) in [
        ("woo", json!(["88", "89"]), "89"),
        ("blofin", json!(["92"]), "92__stop_loss"),
    ] {
        let clock = ClockGuard::at(1_000_000.0);
        let (mut world, trigger) = with_own_stop(venue, Holds::default()).await;
        let (watch, mut heard) = send_whole(&mut world, &[whole_take_profit()]);
        world.connected.set(false);
        let loaded = |world: &World, orders: bool| {
            let mut store = world.venue.store.borrow_mut();
            let loaded = store.loaded.as_mut().unwrap();
            (loaded.orders, loaded.orders_stale) = (orders, !orders);
        };
        loaded(&world, false);
        rest(&world, vec![]);
        watch.answered(&answer);
        hear(&mut world, &mut heard);
        world.round(true).await;
        clock.set(1_010_000.0);
        world.connected.set(true);
        world.resident.note_connection();
        world.round(true).await;
        loaded(&world, true);
        rest(
            &world,
            vec![resting_take_profit("88"), full_stop_at(row, trigger)],
        );
        world.round(true).await;
        assert_eq!(
            world.writes(),
            ["place"],
            "{venue}: nothing placed meanwhile"
        );
        assert!(
            moves_its_stop_on_an_add(&mut world, &clock).await,
            "{venue}"
        );
    }
}

/// Auto SL at 1% of the balance, with `excluded` as the settings carry it.
fn percent_delivery(revision: u64, excluded: Value) -> Delivery {
    let mut delivery = delivery(revision, true);
    delivery.mode["maxLoss"] = json!({"kind": "percentOfAdjustedBalance", "value": 1});
    delivery.excluded = excluded;
    delivery
}

impl World {
    /// A round, and the next one: a held side is written once, however many rounds see it.
    async fn rounds(&mut self) {
        self.resident.round(true).await;
        self.resident.round(true).await;
    }

    /// The balance's first frame, as the projection applies it: no row changes.
    async fn load_balance(&mut self) {
        {
            let mut store = self.venue.store.borrow_mut();
            store.balance = Some(engine::Balance {
                used: 0.0,
                free: 10_000.0,
                total: 10_000.0,
                upnl: 0.0,
            });
            store.loaded.as_mut().unwrap().balance = true;
        }
        let woken = self.resident.wakes(&balance_frame());
        assert!(woken, "the balance's first read wakes the maintainer");
        self.rounds().await;
    }
}

// TEAL-1039: a percentage of an unread balance is a max loss of 0, a stop at breakeven
#[tokio::test]
async fn an_unread_balance_places_nothing_until_it_loads() {
    // never read, and one kept from before a reset
    for stale in [None, Some(5_000.0)] {
        let mut world = world();
        {
            let mut store = world.venue.store.borrow_mut();
            store.balance = stale.map(|total| engine::Balance {
                used: 0.0,
                free: total,
                total,
                upnl: 0.0,
            });
            store.loaded.as_mut().unwrap().balance = false;
        }
        world.resident.deliver(&percent_delivery(1, json!({})));
        world.rounds().await;
        assert!(world.placed().is_empty(), "{:?}", world.placed());
        assert!(!world.resident.wakes(&balance_frame()), "still unread");
        world.load_balance().await;
        let placed = world.placed();
        assert_eq!(placed.len(), 1, "{:?}", world.venue.sent.borrow());
        let trigger = placed[0].trigger_price.unwrap();
        assert!(
            trigger < 59_500.0 && trigger > 58_000.0,
            "1% of 10,000: {trigger}"
        );
        assert!(!world.resident.wakes(&balance_frame()), "woken once");
    }
}

#[tokio::test]
async fn an_unread_balance_moves_nothing_and_a_fixed_max_loss_needs_none() {
    let mut world = world();
    world
        .venue
        .store
        .borrow_mut()
        .loaded
        .as_mut()
        .unwrap()
        .balance = false;
    world.venue.store.borrow_mut().balance = None;
    world.resident.deliver(&delivery(1, true));
    world.rounds().await;
    assert_eq!(world.placed().len(), 1, "a fixed amount needs no balance");
    let trigger = world.placed()[0].trigger_price.unwrap();
    world
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    // in profit, where a max loss of 0 has a price to move the stop to
    world
        .venue
        .store
        .borrow_mut()
        .tickers
        .get_mut(SYMBOL)
        .unwrap()
        .last = 62_000.0;
    world.resident.deliver(&percent_delivery(2, json!({})));
    let clock = ClockGuard::at(executor::now_ms() + 60_000.0);
    world.rounds().await;
    assert_eq!(world.writes(), vec!["place"], "the stop stays where it is");
    drop(clock);
}

// TEAL-1043: with no page open the resident judges the side itself, once its balance loads. `last`
// is the price then: 1% of 10,000 on 0.1 BTC puts the max loss near 59,000.
#[tokio::test]
async fn a_pending_side_is_judged_when_the_balance_loads_on_the_server_first() {
    for (last, stops) in [(60_000.0, 1), (58_000.0, 0)] {
        let mut world = unread_world();
        world.resident.deliver(&percent_delivery(1, pending_long()));
        world.rounds().await;
        assert!(world.placed().is_empty(), "nothing is known yet");
        set_last(&world, last);
        world.load_balance().await;
        assert_eq!(world.placed().len(), stops, "{last}");
        // the settings still say pending, and the price recovers: the verdict stands
        set_last(&world, 60_000.0);
        for revision in 2..4 {
            world
                .resident
                .deliver(&percent_delivery(revision, pending_long()));
            world.rounds().await;
        }
        assert_eq!(world.placed().len(), stops, "{last}: {:?}", world.writes());
        assert_eq!(world.writes().len(), stops);
        // a page judged it within: its word wins over the resident's
        world.resident.deliver(&percent_delivery(4, json!({})));
        world.rounds().await;
        assert_eq!(world.placed().len(), 1, "{last}");
    }
}

// TEAL-1043: "not known" is never "within its max loss"
#[tokio::test]
async fn a_pending_side_is_not_judged_before_its_price_arrives() {
    let mut world = unread_world();
    let ticker = world
        .venue
        .store
        .borrow_mut()
        .tickers
        .remove(SYMBOL)
        .unwrap();
    world.resident.deliver(&percent_delivery(1, pending_long()));
    world.rounds().await;
    world.load_balance().await;
    assert!(world.placed().is_empty());
    assert!(world.long_is_pending(), "no price, so no verdict");
    world
        .venue
        .store
        .borrow_mut()
        .tickers
        .insert(SYMBOL.into(), ticker);
    let priced = Change {
        tickers: true,
        ..Change::default()
    };
    assert!(world.resident.wakes(&priced), "the price wakes it");
    world.rounds().await;
    assert_eq!(world.placed().len(), 1);
}

// TEAL-1043: a page may judge the side past its max loss after the resident took it over, as the price
// moved between. The stop then stays as it is and is the trader's: cancelling it would leave none.
#[tokio::test]
async fn a_pages_exclusion_after_the_stop_leaves_it_resting() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.resident.deliver(&percent_delivery(1, pending_long()));
    world.rounds().await;
    assert_eq!(world.writes(), vec!["place"]);
    let trigger = world.placed()[0].trigger_price.unwrap();
    world
        .venue
        .store
        .borrow_mut()
        .orders
        .push(full_stop_at("auto-1", trigger));
    clock.set(1_060_000.0);
    world.rounds().await;
    // the max loss doubles as well, which would move a stop that was still auto stop loss's
    let mut excluded = percent_delivery(2, json!({ACCOUNT: {SYMBOL: {"long": true}}}));
    excluded.mode["maxLoss"]["value"] = json!(2);
    world.resident.deliver(&excluded);
    for minute in 2..5 {
        clock.set(1_000_000.0 + 60_000.0 * f64::from(minute));
        world.rounds().await;
    }
    assert_eq!(world.writes(), vec!["place"], "neither moved nor cancelled");
}

fn unread_world() -> World {
    let world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        store.loaded.as_mut().unwrap().balance = false;
        store.balance = None;
    }
    world
}

fn set_last(world: &World, last: f64) {
    let mut store = world.venue.store.borrow_mut();
    store.tickers.get_mut(SYMBOL).unwrap().last = last;
}

/// The long was open when auto SL was turned on, with its balance unread.
fn pending_long() -> Value {
    json!({ACCOUNT: {SYMBOL: {"long": "pending"}}})
}

impl World {
    fn long_is_pending(&self) -> bool {
        self.resident
            .policy
            .as_ref()
            .unwrap()
            .state
            .is_auto_stop_exclusion_pending(ACCOUNT, SYMBOL, PositionSide::Long)
    }

    /// The long closes, and the resident sees the side flat; it returns the row to open again.
    async fn close_long(&mut self) -> engine::Position {
        let long = self.venue.store.borrow_mut().positions.remove(0);
        self.rounds().await;
        long
    }
}

// TEAL-1039 (#4521 review A 1): the settings carry a mark until a page saves its end. The balance
// stays unread, so only the side seen flat can have ended the mark.
#[tokio::test]
async fn a_new_trade_after_a_pending_side_closed_is_not_pending_despite_a_redelivery() {
    let mut world = unread_world();
    world.resident.deliver(&percent_delivery(1, pending_long()));
    world.rounds().await;
    assert!(world.long_is_pending());
    let long = world.close_long().await;
    // another setting changed, twice, with no page to save that the side was flat
    world.resident.deliver(&percent_delivery(2, pending_long()));
    world.rounds().await;
    world.resident.deliver(&percent_delivery(3, pending_long()));
    world.venue.store.borrow_mut().positions.push(long);
    world.rounds().await;
    assert!(!world.long_is_pending());
    world.load_balance().await;
    assert_eq!(world.placed().len(), 1, "{:?}", world.venue.sent.borrow());
}

// A box roll or an account rebuild keeps no verdict: the new resident judges the open side anew, at
// the price it finds, and leaves a stop already resting where it is.
#[tokio::test]
async fn a_rebuilt_resident_judges_a_pending_side_anew() {
    for (last, stops) in [(60_000.0, 1), (58_000.0, 0)] {
        let mut rebuilt = world();
        set_last(&rebuilt, last);
        rebuilt
            .resident
            .deliver(&percent_delivery(1, pending_long()));
        rebuilt.rounds().await;
        assert_eq!(rebuilt.writes().len(), stops, "{last}");
        assert!(!rebuilt.long_is_pending());
    }
}

// A loaded balance of 0 or below is a reading, as in NX #12235: a max loss of 0. At entry the trade is past it, and in profit the stop goes about breakeven.
#[tokio::test]
async fn a_loaded_balance_of_zero_or_less_is_a_max_loss_of_zero() {
    for total in [0.0, -50.0] {
        for (last, stops) in [(60_000.0, 0), (62_000.0, 1)] {
            let mut world = world();
            {
                let mut store = world.venue.store.borrow_mut();
                store.balance.as_mut().unwrap().total = total;
                store.tickers.get_mut(SYMBOL).unwrap().last = last;
            }
            world.resident.deliver(&percent_delivery(1, json!({})));
            world.rounds().await;
            let placed = world.placed();
            assert_eq!(placed.len(), stops, "{total} at {last}: {placed:?}");
            for stop in placed {
                let trigger = stop.trigger_price.unwrap();
                assert!(
                    (60_000.0..60_200.0).contains(&trigger),
                    "{total}: {trigger}"
                );
            }
        }
    }
}

// TEAL-1058: NaN or infinity is no reading: at a max loss of 0 the trade in profit got a stop at
// about breakeven. It waits, is reported once with its venue, and a real number resumes it.
#[tokio::test]
async fn a_balance_that_is_no_finite_number_waits_and_is_reported_once() {
    let set = |world: &World, total: f64, upnl: f64| {
        let mut store = world.venue.store.borrow_mut();
        let balance = store.balance.as_mut().unwrap();
        (balance.total, balance.upnl) = (total, upnl);
    };
    for (total, upnl) in [
        (f64::NAN, 0.0),
        (f64::INFINITY, 0.0),
        (f64::NEG_INFINITY, 0.0),
        (10_000.0, f64::NAN),
    ] {
        let mut world = world();
        {
            let mut store = world.venue.store.borrow_mut();
            store.loaded.as_mut().unwrap().balance = false;
            store.tickers.get_mut(SYMBOL).unwrap().last = 62_000.0;
        }
        world.resident.deliver(&percent_delivery(1, json!({})));
        world.rounds().await;
        let log = crate::state::log_capture::capture();
        set(&world, total, upnl);
        world
            .venue
            .store
            .borrow_mut()
            .loaded
            .as_mut()
            .unwrap()
            .balance = true;
        assert!(world.resident.wakes(&balance_frame()), "so it is reported");
        world.rounds().await;
        world.rounds().await;
        assert!(!world.resident.wakes(&balance_frame()), "still no reading");
        assert!(world.placed().is_empty(), "{total}: {:?}", world.placed());
        let reports = log.reports();
        assert_eq!(reports.len(), 1, "{reports:#?}");
        assert!(
            reports[0].contains("kind=resident_auto_stop.balance_not_finite")
                && reports[0].contains(r#"venue=Some("bybit")"#)
                && !reports[0].contains(ACCOUNT)
                && !reports[0].contains("user-1"),
            "{reports:#?}"
        );
        drop(log);
        set(&world, 10_000.0, 0.0);
        assert!(world.resident.wakes(&balance_frame()));
        world.rounds().await;
        let placed = world.placed();
        assert_eq!(placed.len(), 1);
        let trigger = placed[0].trigger_price.unwrap();
        assert!(trigger < 59_500.0, "1% of 10,000: {trigger}");
    }
}

// TEAL-1058: a stop already there stays where it is
#[tokio::test]
async fn a_balance_that_is_no_finite_number_moves_no_stop() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.resident.deliver(&percent_delivery(1, json!({})));
    world.rounds().await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    {
        let mut store = world.venue.store.borrow_mut();
        store.orders.push(full_stop_at("auto-1", trigger));
        store.balance.as_mut().unwrap().total = f64::NAN;
        store.tickers.get_mut(SYMBOL).unwrap().last = 62_000.0;
    }
    // a newer setting, so nothing frozen at the first one prices the side
    let mut newer = percent_delivery(2, json!({}));
    newer.mode["maxLoss"]["value"] = json!(2);
    world.resident.deliver(&newer);
    clock.set(1_060_000.0);
    world.rounds().await;
    assert_eq!(world.writes(), vec!["place"]);
}

/// The account's total, and what the venue lists per currency.
fn set_balances(world: &World, total: f64, currencies: &[(&str, f64)]) {
    let balance = |total: f64| engine::Balance {
        used: 0.0,
        free: total,
        total,
        upnl: 0.0,
    };
    let mut store = world.venue.store.borrow_mut();
    store.balance = Some(balance(total));
    store.currency_balances = Some(
        currencies
            .iter()
            .map(|(currency, total)| engine::CurrencyBalance {
                currency: (*currency).into(),
                balance: balance(*total),
            })
            .collect(),
    );
}

/// The BTC long is margined in USDT, an ETH one beside it in USDC.
fn world_in_two_currencies() -> World {
    let world = world();
    with_eth(&world);
    let mut store = world.venue.store.borrow_mut();
    store.markets.get_mut("ETHUSDT").unwrap().quote = "USDC".into();
    drop(store);
    world
}

impl World {
    fn placed_on(&self) -> Vec<String> {
        self.placed().into_iter().map(|opts| opts.symbol).collect()
    }
}

// TEAL-1091: one bad currency holds back its own markets only, is reported once with the venue, and
// wakes the resident when it reads again
#[tokio::test]
async fn one_bad_margin_currency_holds_back_only_its_own_markets() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut world = world_in_two_currencies();
        set_balances(&world, 10_000.0, &[("USDT", 10_000.0), ("USDC", bad)]);
        world.resident.deliver(&percent_delivery(1, json!({})));
        let log = crate::state::log_capture::capture();
        world.rounds().await;
        world.rounds().await;
        assert_eq!(world.placed_on(), [SYMBOL], "{bad}");
        assert!(!world.resident.wakes(&balance_frame()), "still bad");
        let reports = log.reports();
        assert_eq!(reports.len(), 1, "{reports:#?}");
        assert!(
            reports[0].contains("kind=resident_auto_stop.balance_not_finite")
                && reports[0].contains(r#"venue=Some("bybit")"#)
                && !reports[0].contains("USDC")
                && !reports[0].contains(ACCOUNT)
                && !reports[0].contains("user-1"),
            "{reports:#?}"
        );
        drop(log);
        set_balances(&world, 10_000.0, &[("USDT", 10_000.0), ("USDC", 10_000.0)]);
        assert!(world.resident.wakes(&balance_frame()), "USDC reads again");
        world.rounds().await;
        assert_eq!(world.placed_on(), [SYMBOL, "ETHUSDT"]);
        assert!(!world.resident.wakes(&balance_frame()), "woken once");
    }
}

// TEAL-1091: each currency has its own spell, so a second one going bad is reported and the first
// recovering is not held back by it
#[tokio::test]
async fn each_margin_currency_is_reported_and_resumes_on_its_own() {
    let mut world = world_in_two_currencies();
    set_balances(&world, 10_000.0, &[("USDT", 10_000.0), ("USDC", f64::NAN)]);
    let log = crate::state::log_capture::capture();
    world.resident.deliver(&percent_delivery(1, json!({})));
    let policy = world.resident.policy.take().unwrap();
    world.resident.note_balance(&policy);
    world.resident.policy = Some(policy);
    assert_eq!(log.reports().len(), 1);
    set_balances(&world, 10_000.0, &[("USDT", f64::NAN), ("USDC", f64::NAN)]);
    assert!(world.resident.wakes(&balance_frame()));
    world.rounds().await;
    assert_eq!(log.reports().len(), 2, "USDT is a new one");
    assert!(world.placed().is_empty());
    set_balances(&world, 10_000.0, &[("USDT", 10_000.0), ("USDC", f64::NAN)]);
    assert!(world.resident.wakes(&balance_frame()));
    world.rounds().await;
    assert_eq!(world.placed_on(), [SYMBOL]);
    assert_eq!(log.reports().len(), 2);
}

// TEAL-1091: as the page prices it, from the market's own currency where the venue lists one
#[tokio::test]
async fn a_market_is_priced_from_its_own_margin_currency() {
    // the long is 0.1 BTC at 60,000, so 1% of 5,000 is a stop about 500 away
    let near = 59_400.0..59_700.0;
    for (currencies, own) in [
        (&[("USDT", 5_000.0)][..], true),
        (&[("USDC", 5_000.0)][..], false),
        (&[][..], false),
    ] {
        let mut world = world();
        set_balances(&world, 20_000.0, currencies);
        world.resident.deliver(&percent_delivery(1, json!({})));
        world.rounds().await;
        let trigger = world.placed()[0].trigger_price.unwrap();
        assert_eq!(near.contains(&trigger), own, "{currencies:?}: {trigger}");
    }
}

const INVERSE: &str = "BTCUSD";

/// The fixture's long as the inverse BTCUSD (6,000 contracts of $1), margined in BTC, on `venue`.
fn inverse_world(venue: &str) -> World {
    let world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        store.venue = venue.into();
        let mut inverse = store.markets.remove(SYMBOL).unwrap();
        inverse.id = INVERSE.into();
        inverse.symbol = INVERSE.into();
        inverse.quote = "USD".into();
        inverse.is_inverse = Some(true);
        inverse.precision.amount = 1.0;
        inverse.limits.amount.min = 1.0;
        inverse.limits.amount.max = 1_000_000.0;
        store.markets.insert(INVERSE.into(), inverse);
        let mut ticker = store.tickers.remove(SYMBOL).unwrap();
        ticker.symbol = INVERSE.into();
        store.tickers.insert(INVERSE.into(), ticker);
        store.positions[0].id = format!("{INVERSE}:long");
        store.positions[0].symbol = INVERSE.into();
    }
    world
}

// TEAL-1091: 1% of 0.5 BTC is 0.005 BTC, which 6,000 / 60,000 - 6,000 / x loses at 57,143. With no
// currencies listed it is 1% of the $10,000 total, lost at 59,000.
#[tokio::test]
async fn an_inverse_market_is_priced_from_its_coin() {
    for (currencies, at) in [
        (Some(&[("BTC", 0.5), ("USDT", 10_000.0)][..]), 57_143.0),
        (Some(&[][..]), 59_000.0),
        (None, 59_000.0),
    ] {
        let mut world = inverse_world("okx");
        set_balances(&world, 10_000.0, currencies.unwrap_or_default());
        if currencies.is_none() {
            world.venue.store.borrow_mut().currency_balances = None;
        }
        world.resident.deliver(&percent_delivery(1, json!({})));
        world.rounds().await;
        assert_eq!(world.placed_on(), [INVERSE], "{currencies:?}");
        // the stop allows for the fee and the buffer, so it sits a little nearer
        let trigger = world.placed()[0].trigger_price.unwrap();
        assert!(
            (at..at + 150.0).contains(&trigger),
            "{currencies:?}: {trigger}"
        );
    }
}

// TEAL-1091: a linear market quoted in a coin is margined in it too: 1% of 20 ETH on 0.1 BTC
// bought at 20 ETH is lost at 18, and the $60,000 total is never read as ETH
#[tokio::test]
async fn a_linear_market_margined_in_a_coin_is_priced_from_that_coin() {
    let mut world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        let market = store.markets.get_mut(SYMBOL).unwrap();
        market.quote = "ETH".into();
        market.precision.price = 0.001;
        let ticker = store.tickers.get_mut(SYMBOL).unwrap();
        (ticker.last, ticker.bid, ticker.ask) = (20.0, 19.999, 20.001);
        store.positions[0].entry_price = 20.0;
        store.positions[0].notional = 2.0;
    }
    set_balances(&world, 60_000.0, &[("USDT", 5_000.0)]);
    world.resident.deliver(&percent_delivery(1, json!({})));
    world.rounds().await;
    assert!(world.placed().is_empty(), "{:?}", world.placed());
    set_balances(&world, 60_000.0, &[("USDT", 5_000.0), ("ETH", 20.0)]);
    assert!(world.resident.wakes(&balance_frame()));
    world.rounds().await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    assert!((18.0..18.05).contains(&trigger), "{trigger}");
}

// TEAL-1091: with no row for the coin, or one that is no number, the inverse market waits and the
// USDT one beside it goes on; it resumes once the coin reads
#[tokio::test]
async fn an_inverse_market_waits_while_its_coins_balance_is_missing() {
    for (bad, reported) in [(None, 0), (Some(f64::NAN), 1)] {
        let mut world = inverse_world("okx");
        with_usdt_long(&world);
        let mut currencies = vec![("USDT", 10_000.0)];
        currencies.extend(bad.map(|bad| ("BTC", bad)));
        set_balances(&world, 10_000.0, &currencies);
        let log = crate::state::log_capture::capture();
        world.resident.deliver(&percent_delivery(1, json!({})));
        world.rounds().await;
        world.rounds().await;
        assert_eq!(world.placed_on(), [SYMBOL], "{bad:?}");
        assert!(!world.resident.wakes(&balance_frame()), "still waiting");
        assert_eq!(log.reports().len(), reported, "{bad:?}");
        set_balances(&world, 10_000.0, &[("USDT", 10_000.0), ("BTC", 0.5)]);
        assert!(world.resident.wakes(&balance_frame()), "BTC reads");
        world.rounds().await;
        assert_eq!(world.placed_on(), [SYMBOL, INVERSE]);
        let trigger = world.placed()[1].trigger_price.unwrap();
        assert!((57_143.0..57_293.0).contains(&trigger), "{trigger}");
    }
}

/// The fixture's USDT long beside the inverse one.
fn with_usdt_long(world: &World) {
    let linear = long_store();
    let mut store = world.venue.store.borrow_mut();
    store.markets.extend(linear.markets);
    store.tickers.extend(linear.tickers);
    store.positions.extend(linear.positions);
}

// TEAL-1091: a currency nothing is priced from is neither waited for nor reported: a fixed max
// loss, Auto SL off, a venue or a market it does not run on
#[tokio::test]
async fn a_bad_currency_no_max_loss_needs_is_not_reported() {
    let percent = percent_delivery(1, json!({}));
    let mut off = percent.clone();
    off.mode["autoStopLoss"] = json!(false);
    for (delivery, venue, option, reported) in [
        (&percent, "bybit", false, 1),
        (&delivery(1, true), "bybit", false, 0),
        (&off, "bybit", false, 0),
        (&percent, "binance", false, 0),
        (&percent, "bybit", true, 0),
    ] {
        let mut world = world();
        set_balances(&world, 10_000.0, &[("USDT", f64::NAN)]);
        {
            let mut store = world.venue.store.borrow_mut();
            store.venue = venue.into();
            store
                .option_symbols
                .extend(option.then(|| SYMBOL.to_owned()));
        }
        let log = crate::state::log_capture::capture();
        world.resident.deliver(delivery);
        world.rounds().await;
        assert_eq!(log.reports().len(), reported, "{venue} option {option}");
        assert_eq!(world.resident.balances.all_read(), reported == 0);
    }
}

// TEAL-1091: the resident's verdict on a pending side is the page's: past 1% of its own currency,
// though within 1% of the account's total
#[tokio::test]
async fn a_pending_side_is_judged_by_its_own_margin_currency() {
    for (usdt, stops) in [(5_000.0, 0), (50_000.0, 1)] {
        let mut world = world();
        set_balances(&world, 50_000.0, &[("USDT", usdt)]);
        set_last(&world, 59_000.0);
        world.resident.deliver(&percent_delivery(1, pending_long()));
        world.rounds().await;
        assert!(!world.long_is_pending());
        assert_eq!(world.placed().len(), stops, "{usdt}");
    }
}

// TEAL-1091: as on the page, an account total that is no finite number holds back only the markets
// priced from it: one whose own currency reads goes on, and the other does once it has a row
#[tokio::test]
async fn a_bad_account_total_holds_back_only_the_markets_priced_from_it() {
    for bad in [f64::NAN, f64::INFINITY] {
        let mut world = world_in_two_currencies();
        set_balances(&world, bad, &[("USDT", 5_000.0)]);
        let log = crate::state::log_capture::capture();
        world.resident.deliver(&percent_delivery(1, json!({})));
        world.rounds().await;
        world.rounds().await;
        assert_eq!(world.placed_on(), [SYMBOL], "{bad}");
        let trigger = world.placed()[0].trigger_price.unwrap();
        assert!((59_400.0..59_700.0).contains(&trigger), "{trigger}");
        assert!(!world.resident.wakes(&balance_frame()), "still bad");
        assert_eq!(log.reports().len(), 1, "the total, once");
        set_balances(&world, bad, &[("USDT", 5_000.0), ("USDC", 5_000.0)]);
        assert!(world.resident.wakes(&balance_frame()), "USDC has a row");
        world.rounds().await;
        assert_eq!(world.placed_on(), [SYMBOL, "ETHUSDT"]);
    }
}

// TEAL-1091: a total that reads again resumes the market priced from it, and a bad row beside a bad
// total holds its market back and is reported on its own
#[tokio::test]
async fn a_market_priced_from_a_bad_total_resumes_with_it() {
    let mut world = world_in_two_currencies();
    set_balances(&world, f64::NAN, &[("USDT", f64::NAN)]);
    let log = crate::state::log_capture::capture();
    world.resident.deliver(&percent_delivery(1, json!({})));
    world.rounds().await;
    assert!(world.placed().is_empty());
    assert_eq!(log.reports().len(), 2, "the total and USDT");
    set_balances(&world, 10_000.0, &[("USDT", f64::NAN)]);
    assert!(world.resident.wakes(&balance_frame()));
    world.rounds().await;
    assert_eq!(world.placed_on(), ["ETHUSDT"]);
}

/// Runs rounds and returns the journal lines that said a currency reads the account's total.
async fn priced_from_total(world: &mut World) -> Vec<String> {
    let log = crate::state::log_capture::capture();
    world.rounds().await;
    world.rounds().await;
    assert!(log.reports().is_empty(), "the journal alone");
    let mut lines = log.finish();
    lines.retain(|line| line.contains("are priced from the account total"));
    lines
}

// TEAL-1091: a dollar currency the venue lists no row for reads the account's total, as on the web,
// and the journal says so once, naming it: again only after a row of it was seen
#[tokio::test]
async fn a_dollar_currency_with_no_row_is_priced_from_the_total_and_said_once() {
    let mut world = world_in_two_currencies();
    set_balances(&world, 10_000.0, &[("USDT", 10_000.0)]);
    world.resident.deliver(&percent_delivery(1, json!({})));
    let said = priced_from_total(&mut world).await;
    assert_eq!(world.placed_on(), [SYMBOL, "ETHUSDT"], "never listed");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("no USDC balance"), "{said:?}");
    // its market closed and open again is the same spell
    let eth = world.venue.store.borrow_mut().positions.pop().unwrap();
    assert!(priced_from_total(&mut world).await.is_empty());
    world.venue.store.borrow_mut().positions.push(eth);
    assert!(priced_from_total(&mut world).await.is_empty());
    set_balances(&world, 10_000.0, &[("USDT", 10_000.0), ("USDC", 5_000.0)]);
    assert!(priced_from_total(&mut world).await.is_empty(), "listed");
    set_balances(&world, 10_000.0, &[("USDT", 10_000.0)]);
    let said = priced_from_total(&mut world).await;
    assert_eq!(said.len(), 1, "dropped again: {said:?}");
}

// TEAL-1091: the last row dropped leaves an empty list, which reads the total too. A venue that
// never listed any has nothing to say.
#[tokio::test]
async fn a_dropped_dollar_row_is_said_and_moves_no_resting_stop() {
    let clock = ClockGuard::at(1_000_000.0);
    for left in [&[][..], &[("BTC", 1.0)][..]] {
        let mut world = world();
        set_balances(&world, 20_000.0, &[("USDT", 5_000.0)]);
        world.resident.deliver(&percent_delivery(1, json!({})));
        assert!(priced_from_total(&mut world).await.is_empty(), "listed");
        let trigger = world.placed()[0].trigger_price.unwrap();
        let stop = full_stop_at("auto-1", trigger);
        world.venue.store.borrow_mut().orders.push(stop);
        set_balances(&world, 20_000.0, left);
        clock.set(executor::now_ms() + 60_000.0);
        let said = priced_from_total(&mut world).await;
        assert_eq!(said.len(), 1, "{left:?}: {said:?}");
        assert!(said[0].contains("no USDT balance"), "{said:?}");
        assert_eq!(world.writes(), ["place"], "{left:?}");
    }
    let mut world = world();
    set_balances(&world, 20_000.0, &[]);
    world.resident.deliver(&percent_delivery(1, json!({})));
    assert!(priced_from_total(&mut world).await.is_empty());
    assert_eq!(world.placed().len(), 1);
}

// TEAL-1091: a bad or missing currency is read again only on a change that can end it. The balance
// is good from the start here, so a frame that read it would wake.
#[tokio::test]
async fn tickers_alone_never_read_the_balances_again() {
    for waiting in [("USDC", f64::NAN), ("BTC", 1.0)] {
        let mut world = world_in_two_currencies();
        if waiting.0 == "BTC" {
            // no row for the coin it is margined in
            let mut store = world.venue.store.borrow_mut();
            store.markets.get_mut("ETHUSDT").unwrap().quote = "ETH".into();
        }
        set_balances(&world, 10_000.0, &[("USDT", 10_000.0), waiting]);
        world.resident.deliver(&percent_delivery(1, json!({})));
        world.rounds().await;
        assert!(!world.resident.balances.all_read());
        let rows = [("USDT", 10_000.0), ("USDC", 10_000.0), ("ETH", 5.0)];
        set_balances(&world, 10_000.0, &rows);
        assert!(!world.resident.wakes(&tickers_only()), "{waiting:?}");
        assert!(!world.resident.wakes(&Change::default()), "{waiting:?}");
        assert!(world.resident.wakes(&balance_frame()), "{waiting:?}");
        let rows_changed = [
            Change {
                orders: true,
                ..tickers_only()
            },
            Change {
                positions: true,
                ..tickers_only()
            },
        ];
        for change in rows_changed {
            assert!(world.resident.wakes(&change), "{waiting:?}");
        }
    }
}

/// Where the fixture's own auto stop goes.
async fn auto_stop_price() -> f64 {
    let mut probe = world();
    probe.resident.deliver(&delivery(1, true));
    probe.round(true).await;
    probe.placed()[0].trigger_price.unwrap()
}

/// A tagged sized stop of the long at `price`.
fn own_part(id: &str, price: f64, amount: f64) -> engine::Order {
    let mut part = full_stop_at(id, price);
    (part.amount, part.remaining) = (amount, amount);
    part.client_order_id = Some(format!("tsasl{id}aaaaaaaaaaaaaaaaaa"));
    part
}

/// WOO with two own parts of 0.04 at the auto price under a 0.04 lot cap and a whole take
/// profit: the 0.1 long needs a third part, which no part has room to grow into (TEAL-961).
fn woo_short_of_a_part(at: f64) -> World {
    let world = world();
    {
        let mut store = world.venue.store.borrow_mut();
        store.venue = "woo".into();
        store.markets.get_mut(SYMBOL).unwrap().limits.amount.max = 0.04;
        let mut take_profit = full_stop_at("tp", 70_000.0);
        take_profit.kind = engine::OrderType::TakeProfit;
        store.orders.push(take_profit);
        store.orders.push(own_part("p1", at, 0.04));
        store.orders.push(own_part("p2", at, 0.04));
    }
    world
}

/// Rounds as the resident's own timers wake it (a refused move's retry, a part's backoff),
/// else 200 s apart.
async fn timed_rounds(world: &mut World, clock: &Clock, count: usize) {
    for _ in 0..count {
        world.round(true).await;
        let now = clock.0.get();
        let due = world
            .resident
            .rechecks
            .values()
            .copied()
            .filter(|due| *due > now)
            .fold(f64::INFINITY, f64::min);
        clock.0.set(if due.is_finite() {
            due
        } else {
            now + 200_000.0
        });
    }
}

fn order_ids(world: &World) -> Vec<String> {
    let store = world.venue.store.borrow();
    store.orders.iter().map(|order| order.id.clone()).collect()
}

// TEAL-984 re-reviews A and B: a placement refused beside an own stop already resting (a move
// placed before its old stop's cancel, a WOO growth part beside kept parts) leaves that stop
// resting, and it never arms the side again: however often it is retried, the side alerts once.
#[tokio::test]
async fn a_refused_placement_beside_a_resting_owned_stop_alerts_once() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let at = auto_stop_price().await;
    for name in ["move", "woo part"] {
        clock.0.set(1_000_000.0);
        let mut world = if name == "move" {
            let world = world();
            with_two_own_stops(&world);
            world
        } else {
            woo_short_of_a_part(at)
        };
        let before = order_ids(&world);
        *world.venue.answer.borrow_mut() = Some(Box::new(|command| match command {
            Command::PlaceOrders { .. } => Err(refusal(Some(Outcome::Rejected), &[])),
            _ => Ok("null".to_owned()),
        }));
        world.resident.deliver(&delivery(1, true));
        timed_rounds(&mut world, &clock, 12).await;
        let placed = world.placed();
        assert!(
            placed.len() >= 3,
            "{name}: the control, it was retried ({:?})",
            world.writes()
        );
        if name == "woo part" {
            assert!(
                placed
                    .iter()
                    .all(|order| (order.amount - 0.02).abs() < 1e-9),
                "{name}: the control, a growth part ({:?})",
                placed.iter().map(|order| order.amount).collect::<Vec<_>>()
            );
        } else {
            assert!(
                placed.iter().all(|order| order.trigger_price == Some(at)),
                "{name}: the control, a move to the auto price"
            );
        }
        assert_eq!(
            order_ids(&world),
            before,
            "{name}: the own stops kept resting"
        );
        assert_eq!(auto_stop_failures(&world).len(), 1, "{name}: once per side");
    }
    set_current(previous);
}

// TEAL-984 re-review A's control: once a placement lands the side is armed again, so a later
// refusal on it is a second event.
#[tokio::test]
async fn a_side_whose_placement_lands_alerts_again_on_a_later_refusal() {
    use safe_cex_algos::executor::set_current;
    let clock = Rc::new(Clock(Cell::new(1_000_000.0)));
    let previous = set_current(Some(clock.clone() as Rc<dyn executor::Executor>));
    let at = auto_stop_price().await;
    for name in ["move", "woo part"] {
        clock.0.set(1_000_000.0);
        let mut world = if name == "move" {
            let world = world();
            with_two_own_stops(&world);
            world
        } else {
            woo_short_of_a_part(at)
        };
        let refusing = Rc::new(Cell::new(true));
        let refuses = refusing.clone();
        *world.venue.answer.borrow_mut() = Some(Box::new(move |command| match command {
            Command::PlaceOrders { .. } if refuses.get() => {
                Err(refusal(Some(Outcome::Rejected), &[]))
            }
            Command::PlaceOrders { .. } => Ok(r#"["landed"]"#.to_owned()),
            _ => Ok("null".to_owned()),
        }));
        world.resident.deliver(&delivery(1, true));
        timed_rounds(&mut world, &clock, 2).await;
        assert_eq!(auto_stop_failures(&world).len(), 1, "{name}");
        // the venue takes the retry
        refusing.set(false);
        let sent = world.placed().len();
        // shown right after it lands: one still unlisted after 15 s is told since TEAL-1087
        // (`an_unlisted_replacement_is_told_and_frees_its_side_on_a_later_read`)
        for _ in 0..8 {
            if world.placed().len() == sent {
                timed_rounds(&mut world, &clock, 1).await;
            }
        }
        let landed = world.placed();
        assert!(landed.len() > sent, "{name}: the control, it was retried");
        let landed = landed.last().unwrap().clone();
        assert_eq!(
            auto_stop_failures(&world).len(),
            1,
            "{name}: a landing sends nothing"
        );
        // it shows, and later goes (cancelled on the venue), and its retry is refused
        {
            let mut store = world.venue.store.borrow_mut();
            store.orders.retain(|order| !order.id.starts_with("tsasl"));
            let mut own = own_part("landed", landed.trigger_price.unwrap(), landed.amount);
            own.client_order_id = None;
            store.orders.push(own);
        }
        timed_rounds(&mut world, &clock, 2).await;
        refusing.set(true);
        world
            .venue
            .store
            .borrow_mut()
            .orders
            .retain(|order| order.id != "landed");
        timed_rounds(&mut world, &clock, 4).await;
        assert_eq!(
            auto_stop_failures(&world).len(),
            2,
            "{name}: armed again by its landing ({:?})",
            world.writes()
        );
    }
    set_current(previous);
}

/// TEAL-956 review B: Orderly answers a positional TP/SL with its root algo id, and its legs show
/// under their own ids with that root as parent. The resident must still know its stop leg.
#[tokio::test]
async fn orderly_knows_its_stop_leg_under_the_root_id_its_answer_named() {
    for answer in [r#"["201"]"#, r#"["200"]"#] {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = world();
        *world.venue.answer.borrow_mut() = Some(Box::new(move |command| {
            Ok(match command {
                Command::PlaceOrders { .. } => answer.to_owned(),
                _ => "null".to_owned(),
            })
        }));
        orderly_first_stop(&mut world, &clock, 1_000_000.0).await;
        assert_eq!(world.writes(), ["place"]);
        let trigger = world.placed()[0].trigger_price.unwrap();
        let mut leg = full_stop_at("201", trigger);
        leg.parent_id = Some("200".into());
        // as the adapter marks its own positional legs once its answer names their root
        leg.extra.get_or_insert_default().stop_scope = Some(engine::StopScope::Standalone);
        rest(&world, vec![leg]);
        clock.set(1_011_000.0);
        world.round(true).await;
        assert_eq!(
            world.writes(),
            ["place"],
            "{answer}: its own stop leg is kept"
        );
        {
            let mut store = world.venue.store.borrow_mut();
            store.positions[0].contracts = 0.2;
            store.positions[0].notional = 12_000.0;
        }
        clock.set(1_060_000.0);
        world.round(true).await;
        assert_eq!(
            world.writes(),
            ["place", "amend"],
            "{answer}: and moved as its own"
        );
    }
}

/// The control: a leg under another root is not the resident's, whatever its price.
#[tokio::test]
async fn orderly_takes_no_leg_under_another_root_as_its_own() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    *world.venue.answer.borrow_mut() = Some(Box::new(|command| {
        Ok(match command {
            Command::PlaceOrders { .. } => r#"["200"]"#.to_owned(),
            _ => "null".to_owned(),
        })
    }));
    orderly_first_stop(&mut world, &clock, 1_000_000.0).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    let mut leg = full_stop_at("301", trigger);
    leg.parent_id = Some("300".into());
    leg.extra.get_or_insert_default().stop_scope = Some(engine::StopScope::Standalone);
    rest(&world, vec![leg]);
    clock.set(1_011_000.0);
    world.round(true).await;
    {
        let mut store = world.venue.store.borrow_mut();
        store.positions[0].contracts = 0.2;
        store.positions[0].notional = 12_000.0;
    }
    clock.set(1_060_000.0);
    world.round(true).await;
    assert!(!world.writes().contains(&"amend"), "{:?}", world.writes());
}

/// The fixture on Hyperliquid, whose whole-position stop is answered with no order id: the store
/// shows it only after its next order read, while a cancel shows at once.
fn hyperliquid_world() -> World {
    let world = world();
    world.venue.store.borrow_mut().venue = "hyperliquid".into();
    world
}

/// A whole stop auto stop loss placed from another device, under its tag.
fn device_stop(id: &str, price: f64) -> engine::Order {
    engine::Order {
        client_order_id: auto_stop_tag("hyperliquid", 0.0, 0.0),
        ..full_stop_at(id, price)
    }
}

// TEAL-1002: another device's pre-entry tighten places its closer stop, then cancels the old one.
// The store shows the cancel at once and the new stop only after a read, so the side reads as empty:
// the resident placed a second whole stop at its own, looser price and the entry was refused.
#[tokio::test]
async fn a_device_replacing_the_stop_never_gets_a_second_one_from_the_resident() {
    let clock = ClockGuard::at(1_000_000.0);
    // where the resident keeps the side's stop, so it leaves the old one alone
    let mut control = hyperliquid_world();
    control.resident.deliver(&delivery(1, true));
    control.round(true).await;
    let kept_at = control.placed()[0].trigger_price.unwrap();

    let mut world = hyperliquid_world();
    world.venue.orders_read.set(ReadAnswer::Hangs);
    world
        .venue
        .store
        .borrow_mut()
        .orders
        .push(device_stop("old", kept_at));
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());

    // the device's two sends: the new stop rests at the venue, and only the cancel shows
    world.venue.store.borrow_mut().orders.clear();
    world
        .venue
        .unseen
        .borrow_mut()
        .push(device_stop("new", kept_at + 300.0));
    for step in 1..=4 {
        clock.set(1_000_000.0 + 600.0 * f64::from(step));
        world.round(true).await;
        assert!(
            world.venue.sent.borrow().is_empty(),
            "nothing is placed beside a stop it cannot see"
        );
    }

    world.venue.cover_last();
    clock.set(1_002_500.0);
    world.round(true).await;
    assert!(
        world.venue.sent.borrow().is_empty(),
        "the read shows the device's stop, closer than the resident's: it stays"
    );
    assert!(!world.resident.maintainer.awaits_orders_read());
}

#[tokio::test]
async fn a_first_stop_is_placed_once_and_only_when_its_read_shows_none() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = hyperliquid_world();
    world.venue.orders_read.set(ReadAnswer::Hangs);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(world.venue.asked.borrow().len(), 1);
    assert_eq!(world.placed().len(), 0);
    assert!(
        world
            .resident
            .rechecks
            .values()
            .any(|at| *at <= 1_000_600.0),
        "looked at again on its own"
    );
    assert!(world.resident.wakes(&Change {
        orders_read: true,
        ..Change::default()
    }));

    world.venue.cover_last();
    clock.set(1_000_300.0);
    world.round(true).await;
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    assert!(!world.resident.maintainer.awaits_orders_read());
}

/// Looks at the side as its own rechecks do: how long the first stop took.
async fn first_stop_after(world: &mut World, clock: &ClockGuard, from: f64) -> f64 {
    for step in 0..100 {
        let waited = 600.0 * f64::from(step);
        clock.set(from + waited);
        world.round(true).await;
        if !world.placed().is_empty() {
            return waited;
        }
    }
    panic!("a side left without a stop for a minute");
}

// TEAL-1006: no position is left without a stop because its orders cannot be read. A read that is
// refused, hangs, or loses its cover to an account that keeps changing costs the 3 s wait and two
// asks under one token; a venue that cannot prove one costs a single look, and then nothing.
#[tokio::test]
async fn a_first_stop_is_placed_though_no_read_covers_it() {
    let clock = ClockGuard::at(1_000_000.0);
    for (answer, longest, asks) in [
        (ReadAnswer::Refused, 3_600.0, 2),
        (ReadAnswer::Hangs, 3_600.0, 2),
        (ReadAnswer::Withdrawn, 3_600.0, 2),
        (ReadAnswer::Unsupported, 600.0, 1),
    ] {
        let mut world = hyperliquid_world();
        world.venue.orders_read.set(answer);
        world.resident.deliver(&delivery(1, true));
        let waited = first_stop_after(&mut world, &clock, 1_000_000.0).await;
        assert!((600.0..=longest).contains(&waited), "{waited}");
        let asked = world.venue.asked.borrow().clone();
        assert_eq!(asked.len(), asks);
        assert!(
            asked.iter().all(|token| *token == asked[0]),
            "one engine slot"
        );
        assert_eq!(world.placed().len(), 1);
        for step in 0..10 {
            clock.set(1_010_000.0 + 600.0 * f64::from(step));
            world.round(true).await;
        }
        assert_eq!(world.placed().len(), 1, "its own hold still stands");
    }
}

// Once an engine has refused a symbol's read as unsupported, its next first stop goes at once; so
// does every first stop of a resident with no randomness to name a read.
#[tokio::test]
async fn a_first_stop_never_waits_on_a_read_known_to_be_impossible() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = hyperliquid_world();
    world.venue.orders_read.set(ReadAnswer::Unsupported);
    *world.venue.answer.borrow_mut() =
        Some(Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[]))));
    world.resident.deliver(&delivery(1, true));
    first_stop_after(&mut world, &clock, 1_000_000.0).await;
    clock.set(1_020_000.0);
    world.round(true).await;
    assert_eq!(world.placed().len(), 2, "past its backoff, in one pass");
    assert_eq!(world.venue.asked.borrow().len(), 1);

    let mut unnamed = hyperliquid_world();
    unnamed.resident.read_namespace = None;
    unnamed.resident.deliver(&delivery(1, true));
    unnamed.round(true).await;
    assert_eq!(unnamed.placed().len(), 1);
    assert!(unnamed.venue.asked.borrow().is_empty());
}

// The bound does not outrank a hold: a stop that may rest unseen is never joined by another.
#[tokio::test]
async fn an_unproven_first_stop_still_waits_for_the_sides_hold() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = hyperliquid_world();
    world.venue.orders_read.set(ReadAnswer::Hangs);
    *world.venue.answer.borrow_mut() = Some(unknown_answer());
    world.resident.deliver(&delivery(1, true));
    first_stop_after(&mut world, &clock, 1_000_000.0).await;
    for step in 1..200 {
        clock.set(1_003_000.0 + 600.0 * f64::from(step));
        world.round(true).await;
    }
    assert_eq!(world.placed().len(), 1);
}

// A cover for another symbol, or for a read of another resident, proves nothing here.
#[tokio::test]
async fn only_the_sides_own_read_covers_it() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = hyperliquid_world();
    world.venue.orders_read.set(ReadAnswer::Hangs);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    let token = world.venue.asked.borrow()[0].clone();
    world.venue.cover(Some(vec!["ETHUSDT".into()]), token);
    let other = read_token(&read_namespace().unwrap(), 1);
    world.venue.cover(None, other);
    clock.set(1_000_600.0);
    world.round(true).await;
    assert!(world.placed().is_empty());
    world.venue.cover_last();
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
}

// A client that maintained in between may have placed a stop the store has not shown, so the side
// is read anew. Its watch had already broken once: were it kept, the break the client left would
// be its second and place at once, with no read. One client is seen live; the other came and went
// between rounds, so only the count of maintaining holds tells of it.
#[tokio::test]
async fn a_client_that_wrote_starts_the_wait_on_a_read_over() {
    for seen_live in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = hyperliquid_world();
        world.venue.orders_read.set(ReadAnswer::Hangs);
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        clock.set(1_002_500.0);
        world.round(true).await;
        assert_eq!(world.venue.asked.borrow().len(), 2, "the watch broke once");
        clock.set(1_002_600.0);
        if seen_live {
            world.held.set(true);
            world.round(true).await;
            world.held.set(false);
        } else {
            world
                .maintaining_holds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        world.round(true).await;
        world.venue.cover_last();
        clock.set(1_004_700.0);
        world.round(true).await;
        assert!(
            world.placed().is_empty(),
            "seen_live={seen_live}: neither the old cover nor the old wait counts"
        );
        let asked = world.venue.asked.borrow().clone();
        assert_eq!(asked.len(), 3);
        assert_ne!(asked[2], asked[1]);
        world.venue.cover_last();
        world.round(true).await;
        assert_eq!(world.placed().len(), 1);
    }
}

// The resident's own first stop answered Unknown is never sent again: its hold stands though every
// read is covered.
#[tokio::test]
async fn covered_reads_never_resend_an_unknown_first_stop() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = hyperliquid_world();
    *world.venue.answer.borrow_mut() = Some(unknown_answer());
    world.resident.deliver(&delivery(1, true));
    for step in 0..30 {
        clock.set(1_000_000.0 + 10_000.0 * f64::from(step));
        world.round(true).await;
    }
    assert_eq!(world.placed().len(), 1);
    assert!(
        world.venue.asked.borrow().len() > 1,
        "control: it kept reading"
    );
}

fn refused_answer() -> Answer {
    Box::new(|_| Err(refusal(Some(Outcome::Rejected), &[])))
}

const NO_STOP: &str = "BTCUSDT long: no stop loss shows for this position, and auto stop loss could not set one (refused). Check your stops.";

// Clients stand their own maintainer down, so the resident says when an open side shows no stop, and
// why: once, and again only after the side has had one.
#[tokio::test]
async fn clients_hear_once_that_a_side_has_no_stop() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = hyperliquid_world();
    *world.venue.answer.borrow_mut() = Some(refused_answer());
    world.resident.deliver(&delivery(1, true));
    for step in 0..5 {
        clock.set(1_000_000.0 + 200_000.0 * f64::from(step));
        world.round(true).await;
    }
    assert!(world.placed().len() > 1, "control: refused again and again");
    assert_eq!(*world.venue.warned.borrow(), [NO_STOP]);
    let price = world.placed()[0].trigger_price.unwrap();
    world.venue.store.borrow_mut().orders = vec![device_stop("a", price)];
    clock.set(2_000_000.0);
    world.round(true).await;
    world.venue.store.borrow_mut().orders.clear();
    clock.set(2_200_000.0);
    world.round(true).await;
    assert_eq!(*world.venue.warned.borrow(), [NO_STOP, NO_STOP]);

    // refused while the old stop still rests: the side is protected, so nothing is said
    let mut kept = hyperliquid_world();
    *kept.venue.answer.borrow_mut() = Some(refused_answer());
    kept.venue.store.borrow_mut().orders = vec![device_stop("a", price - 2_000.0)];
    kept.resident.deliver(&delivery(1, true));
    kept.round(true).await;
    assert_eq!(kept.writes(), ["place"]);
    assert!(kept.venue.warned.borrow().is_empty());
}

// Only an order on the losing side protects a position: a reduce-only take profit, a trigger with
// a limit included, never hides that a refused auto stop left it with no stop.
#[tokio::test]
async fn a_take_profit_never_counts_as_a_stop() {
    let clock = ClockGuard::at(1_000_000.0);
    for long in [true, false] {
        let (side, closes, profit) = if long {
            (engine::PositionSide::Long, engine::OrderSide::Sell, 1.0)
        } else {
            (engine::PositionSide::Short, engine::OrderSide::Buy, -1.0)
        };
        // a trigger with a limit, as OKX, Phemex and Weex list a reduce-only one
        let trigger = |id: &str, kind, off: f64| {
            let price = 60_000.0 + profit * off;
            engine::Order {
                kind,
                side: closes,
                amount: 0.1,
                remaining: 0.1,
                reduce_only: true,
                extra: Some(engine::OrderExtra {
                    conditional_order_price: Some(price),
                    ..Default::default()
                }),
                ..full_stop_at(id, price)
            }
        };
        let take = trigger("tp", engine::OrderType::Conditional, 1_000.0);
        let typed_take = trigger("tp2", engine::OrderType::TakeProfit, 1_000.0);
        let stop = trigger("sl", engine::OrderType::Conditional, -500.0);
        for (orders, told) in [
            (vec![], true),
            (vec![take.clone(), typed_take], true),
            (vec![stop.clone()], false),
            (vec![take, stop], false),
        ] {
            clock.set(1_000_000.0);
            let mut world = hyperliquid_world();
            *world.venue.answer.borrow_mut() = Some(refused_answer());
            {
                let mut store = world.venue.store.borrow_mut();
                store.positions[0].side = side;
                store.orders = orders.clone();
            }
            world.resident.deliver(&delivery(1, true));
            world.round(true).await;
            assert_eq!(world.placed().len(), 1, "control: refused on {side:?}");
            let ids: Vec<_> = orders.iter().map(|order| order.id.as_str()).collect();
            let warned = world.venue.warned.borrow().len();
            assert_eq!(warned, usize::from(told), "{side:?} {ids:?}");

            // the stop that kept it quiet goes, though the maintainer has nothing new to say
            world.venue.store.borrow_mut().orders.clear();
            world.round(true).await;
            assert_eq!(world.venue.warned.borrow().len(), 1, "{side:?} {ids:?}");
        }
    }
}

// A stop placed because its wait ran out may have joined one the store never showed, so clients
// hear that; one placed on a covered read, or on a venue that can never prove one, says nothing,
// and one that was refused only says there is no stop.
#[tokio::test]
async fn clients_hear_that_an_unproven_stop_may_have_joined_another() {
    let clock = ClockGuard::at(1_000_000.0);
    const SECOND: &str = "BTCUSDT long: auto stop loss placed its stop before it could confirm your open orders, so a second stop may still be open. Check your stops.";
    for (read, refused, heard) in [
        (ReadAnswer::Hangs, false, vec![SECOND]),
        (ReadAnswer::Refused, false, vec![SECOND]),
        (ReadAnswer::Withdrawn, false, vec![SECOND]),
        (ReadAnswer::Covers, false, vec![]),
        (ReadAnswer::Unsupported, false, vec![]),
        (ReadAnswer::Hangs, true, vec![NO_STOP]),
    ] {
        let mut world = hyperliquid_world();
        world.venue.orders_read.set(read);
        if refused {
            *world.venue.answer.borrow_mut() = Some(refused_answer());
        }
        world.resident.deliver(&delivery(1, true));
        first_stop_after(&mut world, &clock, 1_000_000.0).await;
        assert_eq!(*world.venue.warned.borrow(), heard);
    }
}

/// TEAL-935 review B: a wait for a current order list lasting a minute tells the trader, once per
/// maintained side, that Auto SL is paused and why; the list current again sends the all-clear.
/// A shorter wait (a reconnect's gap) tells nothing.
#[tokio::test]
async fn a_minute_long_order_list_wait_tells_the_pause_and_its_end() {
    use tealstreet_events::v1::{
        AUTO_STOP_ORDERS_UNCONFIRMED, PositionSide as Side, RiskAutoStopPausedT0,
        RiskAutoStopResumedT0,
    };
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.resident.deliver(&delivery(1, true));
    let (symbol, side) = {
        let store = world.venue.store.borrow();
        let position = &store.positions[0];
        let side = match position.side {
            engine::PositionSide::Long => Side::Long,
            engine::PositionSide::Short => Side::Short,
        };
        (position.symbol.clone(), side)
    };
    set_loaded(&world, |loaded| loaded.orders_stale = true);
    world.resident.round(true).await;
    assert!(world.resident.waiting_for_orders.is_some());
    clock.set(1_059_000.0);
    world.resident.round(false).await;
    assert!(world.risk.borrow().is_empty(), "a short wait tells nothing");

    for at in [1_060_000.0, 1_065_000.0, 1_120_000.0] {
        clock.set(at);
        world.resident.round(false).await;
    }
    let paused = AccountBody::RiskAutoStopPaused {
        t0: RiskAutoStopPausedT0 {
            symbol: symbol.clone(),
            side,
            reason: AUTO_STOP_ORDERS_UNCONFIRMED.into(),
        },
    };
    assert!(
        *world.risk.borrow() == [paused.clone()],
        "told once, naming the side and why"
    );

    set_loaded(&world, |loaded| loaded.orders_stale = false);
    clock.set(1_125_000.0);
    world.resident.round(true).await;
    let resumed = AccountBody::RiskAutoStopResumed {
        t0: RiskAutoStopResumedT0 { symbol, side },
    };
    assert!(
        *world.risk.borrow() == [paused, resumed],
        "the all-clear follows"
    );
    assert!(world.resident.held().paused().is_empty());
}

const OTHER: &str = "ETHUSDT";

/// A second long, on `OTHER`, as unprotected as the first.
fn with_other_long(world: &World) {
    let mut store = world.venue.store.borrow_mut();
    let mut market = market();
    market.id = OTHER.into();
    market.symbol = OTHER.into();
    store.markets.insert(OTHER.into(), market);
    let ticker = Ticker {
        symbol: OTHER.into(),
        ..store.tickers[SYMBOL].clone()
    };
    store.tickers.insert(OTHER.into(), ticker);
    let mut long = store.positions[0].clone();
    long.id = format!("{OTHER}:long");
    long.symbol = OTHER.into();
    store.positions.push(long);
}

/// The venue lists an order on `SYMBOL` the SDK can't read: the flag older readers know, and the
/// symbol it is about.
fn unread_on_symbol(world: &World) {
    set_loaded(world, |loaded| loaded.orders_stale = true);
    world.venue.store.borrow_mut().orders_stale_symbols = vec![SYMBOL.into()];
}

fn all_read(world: &World) {
    current(world);
    world.venue.store.borrow_mut().orders_stale_symbols.clear();
}

fn placed_symbols(world: &World) -> Vec<String> {
    let placed = world.placed();
    placed.into_iter().map(|order| order.symbol).collect()
}

/// TEAL-992: an order the SDK can't read pauses its own symbol only. The other position gets its
/// stop, and the held one gets its own once the order can be read or has ended.
#[tokio::test]
async fn an_unreadable_order_pauses_only_its_symbol() {
    let mut world = world();
    with_other_long(&world);
    unread_on_symbol(&world);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert_eq!(placed_symbols(&world), [OTHER]);
    assert!(world.resident.waiting_for_orders.is_none());
    assert!(world.resident.waiting_symbols.contains_key(SYMBOL));

    all_read(&world);
    assert!(world.resident.symbol_current_again(), "wakes a round");
    world.round(true).await;
    assert!(placed_symbols(&world).contains(&SYMBOL.to_owned()));
    assert!(world.resident.waiting_symbols.is_empty());
}

/// TEAL-992, TEAL-1248: it cannot place on the held symbol, so it stops saying it covers the
/// account; with no page to place the stops it still keeps every other symbol's.
#[tokio::test]
async fn an_unreadable_order_drops_the_cover_and_other_symbols_keep_their_stops() {
    let clock = ClockGuard::at(1_000_000.0);
    let outbox = crate::event_link::Outbox::new("box-1");
    let mut world = telling(world(), &outbox);
    with_other_long(&world);
    unread_on_symbol(&world);
    world
        .resident
        .deliver(&delivery_known_as("asl:one", 1, true));
    world.round(true).await;
    assert_eq!(outbox.said_covers().len(), 1);
    clock.set(1_000_000.0 + COVER_KEPT_MS);
    world.round(false).await;
    assert!(outbox.said_covers().is_empty());
    assert_eq!(outbox.asked_pages(), ["asl:one"]);
    hear_page(&outbox, &[], 8_000);
    clock.set(1_020_000.0);
    world.round(true).await;
    let placed = placed_symbols(&world);
    assert!(placed.contains(&OTHER.to_owned()), "{placed:?}");
    assert!(!placed.contains(&SYMBOL.to_owned()), "{placed:?}");
}

/// TEAL-992: a stop cancelled while disconnected is missing from the next list. Its symbol, first
/// held by an order the SDK can't read, gets a new stop once released, while the other stays held.
#[tokio::test]
async fn a_released_symbol_gets_a_new_stop_for_one_cancelled_while_disconnected() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    with_other_long(&world);
    // Auto SL's own: it keeps its stop beside a trader's, so only its own leaves nothing to place
    let own_stop_on = |id: &str, symbol: &str| engine::Order {
        symbol: symbol.into(),
        client_order_id: Some(format!("tsasl{id}aaaaaaaaaaaaaaa")),
        ..full_stop_at(id, 59_059.1)
    };
    let (kept, cancelled) = (own_stop_on("btc", SYMBOL), own_stop_on("eth", OTHER));
    rest(&world, vec![kept.clone(), cancelled]);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(world.writes().is_empty(), "both are protected");

    set_loaded(&world, |loaded| loaded.orders_stale = true);
    clock.set(1_020_000.0);
    world.round(true).await;
    // the reconnect's list: the stop is gone, and each symbol has an order it can't read
    unread_on_symbol(&world);
    world
        .venue
        .store
        .borrow_mut()
        .orders_stale_symbols
        .push(OTHER.into());
    rest(&world, vec![kept]);
    clock.set(1_040_000.0);
    world.round(true).await;
    assert!(world.writes().is_empty(), "both are held");

    unread_on_symbol(&world);
    assert!(world.resident.symbol_current_again(), "wakes a round");
    clock.set(1_060_000.0);
    world.round(true).await;
    assert_eq!(world.writes(), ["place"]);
    assert_eq!(placed_symbols(&world), [OTHER]);
    assert!(world.resident.waiting_symbols.contains_key(SYMBOL));
}

/// TEAL-992: the known stop of a held symbol is neither moved nor cancelled, and a gap that
/// follows pauses every symbol again.
#[tokio::test]
async fn a_held_symbols_stop_is_left_alone_and_a_later_gap_pauses_the_account() {
    let clock = ClockGuard::at(1_000_000.0);
    let (mut world, trigger) = placed_auto_1("phemex").await;
    rest(&world, vec![full_stop_at("auto-1", trigger)]);
    unread_on_symbol(&world);
    {
        let mut store = world.venue.store.borrow_mut();
        store.positions[0].contracts = 0.2;
        store.positions[0].notional = 12_000.0;
    }
    clock.set(1_100_000.0);
    world.round(true).await;
    assert_eq!(world.writes(), ["place"], "held: left as it is");

    with_other_long(&world);
    world.venue.store.borrow_mut().orders_stale_symbols.clear();
    clock.set(1_110_000.0);
    world.round(true).await;
    assert_eq!(world.writes(), ["place"], "a gap is everyone's");
    assert!(world.resident.waiting_for_orders.is_some());

    all_read(&world);
    clock.set(1_200_000.0);
    world.round(true).await;
    assert!(world.writes().contains(&"amend"), "{:?}", world.writes());
    assert!(placed_symbols(&world).contains(&OTHER.to_owned()));
}

/// TEAL-992: with no symbol named, the whole account waits, as before.
#[tokio::test]
async fn an_unreadable_order_of_an_unknown_symbol_pauses_the_account() {
    let mut world = world();
    with_other_long(&world);
    set_loaded(&world, |loaded| loaded.orders_stale = true);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    assert!(world.writes().is_empty());
    assert!(world.resident.waiting_for_orders.is_some());
}

/// TEAL-992: only the held symbol's side is told paused, and the all-clear is its own.
#[tokio::test]
async fn a_symbol_held_alone_tells_its_own_pause_and_all_clear() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    with_other_long(&world);
    unread_on_symbol(&world);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    clock.set(1_061_000.0);
    world.resident.round(true).await;
    assert_eq!(pause_events(&world), [("paused", SYMBOL.to_owned())]);

    all_read(&world);
    clock.set(1_065_000.0);
    world.resident.round(true).await;
    assert_eq!(
        pause_events(&world),
        [
            ("paused", SYMBOL.to_owned()),
            ("resumed", SYMBOL.to_owned())
        ]
    );
}

/// TEAL-992: an account pause that narrows to one symbol clears the other side alone.
#[tokio::test]
async fn an_account_pause_narrowed_to_a_symbol_clears_the_others() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    with_other_long(&world);
    set_loaded(&world, |loaded| loaded.orders_stale = true);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    clock.set(1_061_000.0);
    world.resident.round(false).await;
    assert_eq!(pause_events(&world).len(), 2, "both sides are told");

    unread_on_symbol(&world);
    clock.set(1_065_000.0);
    world.resident.round(true).await;
    let events = pause_events(&world);
    assert_eq!(events[2..], [("resumed", OTHER.to_owned())]);
    assert!(world.resident.waiting_symbols.contains_key(SYMBOL));
}

/// The `risk.autoStop.paused` and `risk.autoStop.resumed` events sent, as ("paused" | "resumed",
/// symbol).
fn pause_events(world: &World) -> Vec<(&'static str, String)> {
    world
        .risk
        .borrow()
        .iter()
        .filter_map(|body| match body {
            AccountBody::RiskAutoStopPaused { t0 } => Some(("paused", t0.symbol.clone())),
            AccountBody::RiskAutoStopResumed { t0 } => Some(("resumed", t0.symbol.clone())),
            _ => None,
        })
        .collect()
}

/// A resident told its position's pause: a minute on a stale list from `start`.
async fn paused_world(holds: Holds, clock: &ClockGuard, start: f64) -> World {
    let mut world = world_holding(holds);
    world.resident.deliver(&delivery(1, true));
    set_loaded(&world, |loaded| loaded.orders_stale = true);
    clock.set(start);
    world.resident.round(true).await;
    clock.set(start + 61_000.0);
    world.resident.round(false).await;
    assert_eq!(pause_events(&world).len(), 1, "told the pause");
    world
}

fn current(world: &World) {
    set_loaded(world, |loaded| loaded.orders_stale = false);
}

/// TEAL-935 review B: the told pause rides the held record, so a resident rebuilt on this box sends
/// the all-clear once its own list is current, although its predecessor never did.
#[tokio::test]
async fn a_rebuilt_resident_tells_the_all_clear_its_predecessor_owed() {
    let clock = ClockGuard::at(1_000_000.0);
    let first = paused_world(Holds::default(), &clock, 1_000_000.0).await;
    let holds = first.resident.unresolved.clone();
    let told = pause_events(&first);
    drop(first);
    assert_eq!(told[0].0, "paused", "the abort claims nothing");
    assert_eq!(told.len(), 1);

    let mut rebuilt = world_holding(holds);
    rebuilt.resident.deliver(&delivery(1, true));
    clock.set(1_070_000.0);
    rebuilt.resident.round(true).await;
    assert_eq!(pause_events(&rebuilt), [("resumed", told[0].1.clone())]);
    rebuilt.resident.round(true).await;
    assert_eq!(pause_events(&rebuilt).len(), 1, "once");
}

/// A resident on another box restores the pause from the client's saved record: still stale, it
/// tells no second pause; current, it sends exactly one all-clear.
#[tokio::test]
async fn a_handed_over_pause_ends_with_exactly_one_all_clear() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut first = paused_world(Holds::default(), &clock, 1_000_000.0).await;
    let record = first.joined_record().await;
    drop(first);

    let mut next = world();
    next.resident.deliver(&delivery_with(&record));
    set_loaded(&next, |loaded| loaded.orders_stale = true);
    for at in [1_070_000.0, 1_140_000.0, 1_200_000.0] {
        clock.set(at);
        next.resident.round(true).await;
    }
    assert!(
        pause_events(&next).is_empty(),
        "the pause was told already: {record}"
    );
    current(&next);
    clock.set(1_205_000.0);
    next.resident.round(true).await;
    next.resident.round(false).await;
    let events = pause_events(&next);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, "resumed");
}

/// Auto SL turned off ends the pause with no all-clear: no stop is being updated.
#[tokio::test]
async fn auto_sl_turned_off_ends_a_pause_without_an_all_clear() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = paused_world(Holds::default(), &clock, 1_000_000.0).await;
    world.resident.deliver(&delivery(2, false));
    current(&world);
    clock.set(1_070_000.0);
    world.resident.round(true).await;
    assert_eq!(pause_events(&world).len(), 1, "only the pause");
    assert!(world.resident.held().paused().is_empty());
    world.resident.deliver(&delivery(3, true));
    world.resident.round(true).await;
    assert_eq!(
        pause_events(&world).len(),
        1,
        "turning it on again owes nothing"
    );
}

/// An all-clear already sent is not sent again by a rebuilt resident.
#[tokio::test]
async fn a_rebuilt_resident_sends_no_second_all_clear() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut first = paused_world(Holds::default(), &clock, 1_000_000.0).await;
    current(&first);
    clock.set(1_070_000.0);
    first.resident.round(true).await;
    assert_eq!(pause_events(&first).len(), 2, "paused, then resumed");
    let holds = first.resident.unresolved.clone();
    drop(first);

    let mut rebuilt = world_holding(holds);
    rebuilt.resident.deliver(&delivery(1, true));
    rebuilt.resident.round(true).await;
    assert!(pause_events(&rebuilt).is_empty());
}

/// Phemex's own test signer setup: its engine takes private rows only with an identity.
#[path = "../../../venues/phemex/tests/support/mod.rs"]
mod phemex_support;

/// `rows` as Phemex pushes them, read by its real decoder.
fn phemex_orders(rows: &[String]) -> Vec<engine::Order> {
    use safe_cex_engine::{Action, Event, Response, SocketChannel};
    const NOW: f64 = 1_700_000_000_000.0;
    const PRODUCTS: &str = r#"{"code":0,"data":{"perpProductsV2":[{"symbol":"BTCUSDT","type":"PerpetualV2","settleCurrency":"USDT","baseCurrency":"BTC","quoteCurrency":"USDT","qtyStepSize":"0.001","tickSize":"0.1","maxOrderQtyRq":"1000","maxLeverage":"100"}]}}"#;
    let mut phemex = phemex_support::prepared_engine(phemex_support::Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Default::default()
    });
    phemex.start(NOW);
    let products = phemex
        .drain_actions()
        .find_map(|action| match action {
            Action::Http(request) if request.url.contains("products") => Some(request.id),
            _ => None,
        })
        .expect("the products read");
    phemex.handle(
        NOW,
        Event::HttpResponse {
            request: products,
            response: Response {
                status: 200,
                headers: "",
                body: PRODUCTS,
            },
        },
    );
    let socket = phemex
        .drain_actions()
        .find_map(|action| match action {
            Action::WsConnect {
                socket,
                channel: Some(SocketChannel::Private),
                ..
            } => Some(socket),
            _ => None,
        })
        .expect("the private socket");
    phemex.handle(NOW, Event::WsOpened { socket });
    let pushed = format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{}]}}"#,
        rows.join(",")
    );
    for text in [
        r#"{"id":999,"error":null,"result":{"status":"success"}}"#,
        &pushed,
    ] {
        phemex.handle(NOW + 100.0, Event::WsMessage { socket, text });
    }
    let orders = phemex.store().orders().to_vec();
    assert_eq!(orders.len(), rows.len(), "every row was read");
    orders
}

/// An untriggered Phemex stop as it lists one: leaves 0 until it fires, and size 0 for a whole one.
fn phemex_stop_row(id: &str, size: &str, price: f64) -> String {
    format!(
        r#"{{"orderID":"{id}","symbol":"BTCUSDT","side":"Sell","posSide":"Merged","orderType":"Stop","ordStatus":"Untriggered","orderQtyRq":"{size}","cumQtyRq":"0","leavesQtyRq":"0","stopPxRp":"{price}","reduceOnly":true,"closeOnTrigger":true,"transactTimeNs":1700000000000000001}}"#
    )
}

/// TEAL-1175: its own stop reads as whole and the trader's at its full size, so it keeps one stop.
#[tokio::test]
async fn keeps_its_whole_stop_as_phemex_lists_it_beside_the_traders_sized_one() {
    let clock = ClockGuard::at(1_000_000.0);
    let (mut world, mut trigger) = placed_auto_1("phemex").await;
    let show = |world: &World, trigger: f64| {
        rest(
            world,
            phemex_orders(&[
                phemex_stop_row("auto-1", "0", trigger),
                phemex_stop_row("trader", "0.05", 59_500.0),
            ]),
        );
    };
    show(&world, trigger);
    clock.set(1_100_000.0);
    let capture = crate::state::log_capture::capture();
    world.round(true).await;
    let lines = capture.finish();
    assert_eq!(world.writes(), ["place"], "both stops are left alone");

    let decision = lines
        .iter()
        .find(|line| line.contains("resident auto-sl decision") && line.contains("side=long"))
        .unwrap_or_else(|| panic!("no decision in {lines:?}"));
    // `sizedLadder` if its whole stop were read with a size
    assert!(decision.contains("decision.stopState=fully"), "{decision}");
    // the trader's stop closes half at a nearer price; with nothing left to close it would not count
    let committed: f64 = decision
        .split("decision.committedLoss=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or_else(|| panic!("no committed loss in {decision}"));
    let all_at_own = 0.1 * (60_000.0 - trigger);
    assert!(
        committed < all_at_own,
        "{committed} is not under {all_at_own}"
    );

    // a new position size only moves the one stop's price
    for (step, size) in [0.2, 0.05].into_iter().enumerate() {
        {
            let mut store = world.venue.store.borrow_mut();
            store.positions[0].contracts = size;
            store.positions[0].notional = size * 60_000.0;
        }
        clock.set(1_200_000.0 + step as f64 * 100_000.0);
        world.round(true).await;
        assert_eq!(world.writes().len(), step + 2, "{:?}", world.writes());
        trigger = match world.venue.sent.borrow().last() {
            Some(Command::AmendOrder {
                id,
                price: Some(price),
                amount: None,
                ..
            }) if id == "auto-1" => *price,
            other => panic!("not a price move of its own stop: {other:?}"),
        };
        show(&world, trigger);
        clock.set(1_250_000.0 + step as f64 * 100_000.0);
        world.round(true).await;
        assert_eq!(world.writes().len(), step + 2, "settled at its new price");
    }
}

fn excluded_long(revision: u64) -> Delivery {
    let mut delivery = delivery(revision, true);
    delivery.excluded = json!({ ACCOUNT: { SYMBOL: { "long": true } } });
    delivery
}

fn mode_only(revision: u64) -> Delivery {
    Delivery {
        mode_only: true,
        ..delivery(revision, true)
    }
}

// TEAL-656: a client that reports the mode without the records (the web build before it sends them)
// starts nothing, since the resident would not know the trader's exclusions. The whole report does.
#[tokio::test]
async fn a_report_without_the_records_starts_no_resident() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.deliver(&mode_only(1));
    world.resident.take_input(Input::Joined);
    world.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
    assert_eq!(world.writers(), vec![json!("client")], "the page writes");

    world.held.set(false);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    clock.set(1_010_000.0); // past the settle after a page that was told `client`
    world.round(true).await;
    assert_eq!(world.placed().len(), 1, "control: the same revision, whole");
}

// TEAL-656: an old build that saves a newer policy hands the account back to the clients, rather than
// leaving them stood down for a resident that waits; an older or equal one changes nothing.
#[tokio::test]
async fn a_newer_report_without_the_records_hands_writing_to_the_clients() {
    let mut world = world();
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.deliver(&delivery(2, true));
    world.resident.deliver(&mode_only(2));
    world.round(true).await;
    assert_eq!(world.placed().len(), 1);
    world.resident.deliver(&mode_only(3));
    world.round(true).await;
    world.resident.deliver(&delivery(2, true));
    world.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident"), json!("client")]);
    world.resident.deliver(&delivery(3, true));
    world.round(true).await;
    assert_eq!(world.writers().last(), Some(&json!("resident")));
}

fn unsendable(revision: u64) -> Delivery {
    Delivery {
        unsendable: true,
        ..mode_only(revision)
    }
}

// TEAL-656: a page that cannot send its records says so at the revision the resident already has, and
// takes Auto SL back until a whole report at that revision. The resting stop stays as it is. Without
// the marker (older clients), or at a lower revision, nothing changes.
#[tokio::test]
async fn an_unsendable_report_at_the_same_revision_hands_writing_to_the_clients() {
    for (report, hands_back) in [
        (unsendable(2), true),
        (mode_only(2), false),
        (unsendable(1), false),
    ] {
        let clock = ClockGuard::at(1_000_000.0);
        let mut world = world();
        world.held.set(true);
        world.stands_down.set(true);
        world.resident.deliver(&delivery(2, true));
        world.round(true).await;
        let trigger = world.placed()[0].trigger_price.unwrap();
        rest(&world, vec![full_stop_at("auto-1", trigger)]);
        clock.set(1_010_000.0);
        world.round(true).await;
        assert_eq!(world.writers(), vec![json!("resident")]);

        world.resident.deliver(&report);
        world.round(true).await;
        let after = if hands_back { "client" } else { "resident" };
        assert_eq!(world.writers().last(), Some(&json!(after)), "{report:?}");
        {
            let mut store = world.venue.store.borrow_mut();
            store.positions[0].contracts = 0.2;
            store.positions[0].notional = 12_000.0;
        }
        clock.set(1_020_000.0);
        world.round(true).await;
        if !hands_back {
            assert_eq!(world.writes(), ["place", "amend"], "control: {report:?}");
            continue;
        }
        assert_eq!(world.writes(), ["place"], "its stop is not touched");
        // neither ends it: an unmarked report, nor a whole one the resident has a newer of
        world.resident.deliver(&mode_only(2));
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        assert_eq!(world.writers().last(), Some(&json!("client")));

        world.resident.deliver(&delivery(2, true));
        world.round(true).await;
        assert_eq!(world.writers().last(), Some(&json!("resident")));
        clock.set(1_030_000.0); // past the settle after a page that was told `client`
        world.round(true).await;
        assert_eq!(world.writes(), ["place", "amend"], "it maintains again");
    }
}

// TEAL-656: a stop change already sent finishes (here at the 60 s answer deadline) before the page is
// told it writes, and nothing follows it.
#[tokio::test(start_paused = true)]
async fn an_unsendable_report_during_a_write_waits_for_it() {
    let world = world();
    world.venue.silent.set(true);
    world.held.set(true);
    world.stands_down.set(true);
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
            tx.send(Input::Deliver(Box::new(delivery(2, true))))
                .unwrap();
            while venue.sent.borrow().is_empty() {
                tokio::task::yield_now().await;
            }
            tx.send(Input::Deliver(Box::new(unsendable(2)))).unwrap();
            tokio::time::sleep(WRITE_ANSWER - Duration::from_secs(1)).await;
            assert_eq!(writers(), vec![json!("resident")], "it is still out");
            tokio::time::sleep(Duration::from_secs(20)).await;
            assert_eq!(writers(), vec![json!("resident"), json!("client")]);
            assert_eq!(venue.sent.borrow().len(), 1);
            task.abort();
        })
        .await;
}

// TEAL-656: saving an exclusion never raises the policy's revision, so one at the same revision counts.
#[tokio::test]
async fn an_exclusion_at_the_same_revision_is_the_traders() {
    for excludes in [false, true] {
        let mut world = world();
        world.resident.deliver(&delivery(1, true));
        world.resident.deliver(&if excludes {
            excluded_long(1)
        } else {
            delivery(1, true)
        });
        world.round(true).await;
        assert_eq!(world.placed().len(), usize::from(!excludes));
    }
}

// TEAL-656: the resident cannot save the max loss it froze, so a page's newer settings never carry it.
// The stop stays priced from the trade's own balance, not from the one at the delivery.
#[tokio::test]
async fn a_newer_delivery_keeps_the_max_loss_the_resident_froze() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.resident.deliver(&percent_delivery(1, json!({})));
    world.round(true).await;
    assert_eq!(frozen_value(&world.resident), Some(100.0));
    let price = world.placed()[0].trigger_price.unwrap();
    let mut row = full_stop_at("auto-1", price);
    row.extra = None;
    rest(&world, vec![row]);
    world
        .venue
        .store
        .borrow_mut()
        .balance
        .as_mut()
        .unwrap()
        .total = 20_000.0;
    world.resident.deliver(&percent_delivery(2, json!({})));
    assert_eq!(frozen_value(&world.resident), Some(100.0));
    for at in [1_100_000.0, 1_200_000.0] {
        clock.set(at);
        world.round(true).await;
    }
    assert_eq!(world.writes(), vec!["place"], "its stop is not moved away");

    // a page's own record of the trade still wins, and Auto SL off ends it
    world.resident.deliver(&frozen_long(3));
    assert_eq!(frozen_value(&world.resident), Some(25.0));
    let mut off = world_frozen().await;
    off.resident.deliver(&delivery(2, false));
    off.resident.deliver(&percent_delivery(3, json!({})));
    assert_eq!(frozen_value(&off.resident), None);
}

async fn world_frozen() -> World {
    let mut world = world();
    world.resident.deliver(&percent_delivery(1, json!({})));
    world.round(true).await;
    assert_eq!(frozen_value(&world.resident), Some(100.0));
    world
}

// TEAL-871: on a venue that keeps no tag (Bybit), a stop whose answer was lost frees its side once an
// orders list asked for after the answer's 60 s shows no stop there. An earlier or stale list, or any
// stop resting on the side, keeps it held.
#[tokio::test]
async fn an_untagged_lost_placement_is_tried_again_once_a_later_list_shows_no_stop() {
    let sent_at = 1_000_000.0;
    for (asked, stale, resting, placed) in [
        (Some(sent_at + 60_000.0), false, false, 2),
        (Some(sent_at + 59_999.0), false, false, 1),
        (None, false, false, 1),
        (Some(sent_at + 60_000.0), true, false, 1),
        (Some(sent_at + 60_000.0), false, true, 1),
    ] {
        let clock = ClockGuard::at(sent_at);
        let mut world = world();
        *world.venue.answer.borrow_mut() = Some(unknown_answer());
        world.resident.deliver(&delivery(1, true));
        world.round(true).await;
        assert_eq!(world.placed().len(), 1);
        let asks = |world: &World| {
            let sent = world.venue.sent.borrow();
            let asked = |command: &&Command| {
                matches!(command, Command::Venue { action: VenueAction::RefreshOrders { symbols }, .. }
                    if symbols.as_deref().is_some_and(|symbols| symbols == [SYMBOL]))
            };
            sent.iter().filter(asked).count()
        };
        for (at, asked) in [(59_999.0, 0), (60_000.0, 1), (89_999.0, 1), (90_000.0, 2)] {
            clock.set(sent_at + at);
            world.round(true).await;
            assert_eq!(asks(&world), asked, "{at} ms after the send");
        }
        assert_eq!(world.placed().len(), 1, "asking alone frees nothing");
        clock.set(sent_at + 120_000.0);
        {
            let mut store = world.venue.store.borrow_mut();
            store.account_orders_read_at = asked;
            store.loaded.as_mut().unwrap().orders_stale = stale;
            if resting {
                store.orders.push(resting_stop("someone's"));
            }
        }
        world.round(true).await;
        assert_eq!(
            world.placed().len(),
            placed,
            "asked {asked:?} stale {stale} resting {resting}"
        );
    }
}

/// The ids a record sent to a client names as the resident's stops.
fn named(record: &Value) -> Vec<String> {
    record["ids"][ACCOUNT]
        .as_object()
        .map(|ids| ids.keys().cloned().collect())
        .unwrap_or_default()
}

// TEAL-656: a page reads an untagged stop as the trader's, so the frame that releases a hold names
// the stop it was for, and says nothing again while nothing changes.
#[tokio::test]
async fn a_release_names_the_stop_it_was_for() {
    let clock = ClockGuard::at(1_000_000.0);
    let mut world = world();
    world.venue.store.borrow_mut().venue = "bybit".into();
    world.held.set(true);
    world.stands_down.set(true);
    world.resident.deliver(&delivery(1, true));
    world.resident.take_input(Input::Joined);
    world.round(true).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    let side = json!([SYMBOL, "sell"]).to_string();
    let last = |world: &World| world.owned_frames().pop().unwrap();
    assert_eq!(last(&world)["holds"][ACCOUNT][&side]["held"], true);
    assert!(named(&last(&world)).is_empty(), "not shown yet");
    rest(&world, vec![full_stop_at("auto-1", trigger)]);
    clock.set(1_001_000.0);
    world.round(true).await;
    let released = last(&world);
    assert_eq!(released["holds"][ACCOUNT][&side]["held"], false);
    assert_eq!(
        released["ids"][ACCOUNT],
        json!({ "auto-1": 1_000_000.0 }),
        "at the time it was sent, so a trader's later disown wins"
    );
    let sent = world.owned_frames().len();
    clock.set(1_002_000.0);
    world.round(true).await;
    assert_eq!(world.owned_frames().len(), sent, "nothing changed");
}

// TEAL-656: a page closed for the whole write hears the stop's id when it joins, also from the
// resident of an account rebuilt on this box.
#[tokio::test]
async fn a_page_joining_later_hears_the_stops_id() {
    let clock = ClockGuard::at(1_000_000.0);
    let holds = Holds::default();
    let trigger = confirmed_auto_1(&holds, &clock).await;
    let mut rebuilt = world_holding(holds);
    rest(&rebuilt, vec![full_stop_at("auto-1", trigger)]);
    rebuilt.resident.deliver(&delivery(1, true));
    clock.set(1_010_000.0);
    rebuilt.round(true).await;
    for _ in 0..2 {
        assert_eq!(named(&rebuilt.joined_record().await), ["auto-1"]);
    }
}

// TEAL-656: the venue's new id for a moved stop is named in place of the old one, to a page
// connected at the time and to one that joins after.
#[tokio::test]
async fn a_replaced_stop_is_named_by_its_new_id() {
    let clock = ClockGuard::at(1_200_000.0);
    let mut world = own_stop_to_move(Box::new(|command| match command {
        Command::PlaceOrders { .. } => Ok(r#"["auto-9"]"#.to_owned()),
        _ => Ok(r#"["auto-2"]"#.to_owned()),
    }))
    .await;
    world.stands_down.set(true);
    world.round(true).await;
    let amended = match &world.venue.sent.borrow()[1] {
        Command::AmendOrder { price, .. } => price.unwrap(),
        other => panic!("{other:?}"),
    };
    world.held.set(true);
    world.resident.take_input(Input::Joined);
    assert_eq!(
        named(&world.owned_frames().pop().unwrap()),
        ["auto-1"],
        "control: the old one while it is all the venue lists"
    );
    rest(&world, vec![full_stop_at("auto-2", amended)]);
    clock.set(1_201_000.0);
    world.round(true).await;
    assert!(world.resident.held().is_empty(), "shown");
    assert_eq!(named(&world.owned_frames().pop().unwrap()), ["auto-2"]);
    assert_eq!(named(&world.joined_record().await), ["auto-2"]);
}

// TEAL-656: a stop the trader took is not named, or a page would move it, even where their clock put
// the claim before the resident's stop (TEAL-931). The control is no claim.
#[tokio::test]
async fn a_stop_the_trader_took_is_not_named() {
    let clock = ClockGuard::at(1_000_000.0);
    for (disowned, expected) in [
        (Some(1_005_000.0), vec![]),
        (Some(900_000.0), vec![]),
        (None, vec!["auto-1"]),
    ] {
        clock.set(1_000_000.0);
        let (mut world, trigger) = placed_auto_1("bybit").await;
        rest(&world, vec![full_stop_at("auto-1", trigger)]);
        clock.set(1_001_000.0);
        world.round(true).await;
        assert_eq!(named(&world.joined_record().await), ["auto-1"], "control");
        clock.set(1_010_000.0);
        let claims = disowned.map_or(json!({}), |at| json!({ ACCOUNT: { "auto-1": at } }));
        world.resident.deliver(&Delivery {
            owned: json!({ "disowned": claims }),
            ..delivery(2, true)
        });
        world.held.set(true);
        world.stands_down.set(true);
        world.round(true).await;
        world.resident.take_input(Input::Joined);
        let record = world.owned_frames().pop().unwrap();
        assert_eq!(named(&record), expected, "disowned at {disowned:?}");
    }
}

// TEAL-656: a page saves the ids it heard, so after a box restart the resident knows its untagged
// stop again and moves it. The control is a record without them: the stop reads as the trader's.
#[tokio::test]
async fn a_restarted_resident_knows_its_stop_from_the_saved_ids() {
    for saved in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let (mut first, trigger) = placed_auto_1("bybit").await;
        // as Bybit lists it: the trader's own would hold the side
        let mut whole = full_stop_at("auto-1", trigger);
        whole.extra.get_or_insert_default().stop_scope = Some(engine::StopScope::Position);
        rest(&first, vec![whole]);
        clock.set(1_001_000.0);
        first.round(true).await;
        let mut record = first.joined_record().await;
        if !saved {
            record.as_object_mut().unwrap().remove("ids").unwrap();
        }
        let mut restarted = world();
        *restarted.venue.store.borrow_mut() = first.venue.store.borrow().clone();
        *restarted.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["auto-9"]"#.to_owned())));
        clock.set(1_050_000.0);
        restarted.resident.deliver(&delivery_with(&record));
        restarted.round(true).await;
        assert!(restarted.writes().is_empty(), "never doubled: {record}");
        assert_eq!(
            moves_its_stop_on_an_add(&mut restarted, &clock).await,
            saved,
            "{record}"
        );
    }
}

/// The `lifecycle` records in `lines`, as `event=... orderId=...` pairs.
fn stop_records(lines: &[String]) -> Vec<(&'static str, bool)> {
    lines
        .iter()
        .filter(|line| line.contains("auto-sl lifecycle"))
        .filter_map(|line| {
            let event = ["stopGone", "adopted"]
                .into_iter()
                .find(|event| line.contains(&format!("event={event} ")))?;
            Some((event, line.contains("positionOpen=false")))
        })
        .collect()
}

// TEAL-1036: the resident tells the records of a stop its amend replaced, and of one that closed the
// whole position between two rounds. The control is a stop that left an open position.
#[tokio::test]
async fn a_replaced_stop_leaves_no_false_record_and_a_closing_one_leaves_its_own() {
    let clock = ClockGuard::at(1_200_000.0);
    let mut world = own_stop_to_move(Box::new(|command| match command {
        Command::PlaceOrders { .. } => Ok(r#"["auto-9"]"#.to_owned()),
        _ => Ok(r#"["auto-2"]"#.to_owned()),
    }))
    .await;
    let log = crate::state::log_capture::capture();
    world.round(true).await;
    let amended = match &world.venue.sent.borrow()[1] {
        Command::AmendOrder { price, .. } => price.unwrap(),
        other => panic!("{other:?}"),
    };
    rest(&world, vec![full_stop_at("auto-2", amended)]);
    clock.set(1_201_000.0);
    world.round(true).await;
    assert_eq!(stop_records(&log.finish()), []);

    for closes in [true, false] {
        let log = crate::state::log_capture::capture();
        rest(&world, vec![full_stop_at("auto-2", amended)]);
        world.round(true).await;
        let position = world.venue.store.borrow().positions[0].clone();
        rest(&world, Vec::new());
        if closes {
            world.venue.store.borrow_mut().positions.clear();
        }
        world.round(true).await;
        assert_eq!(stop_records(&log.finish()), [("stopGone", closes)]);
        world.venue.store.borrow_mut().positions = vec![position];
    }
}

/// A percentage delivery whose open trade's max loss was saved as `value`, in `currency` or in none.
fn saved_delivery(revision: u64, value: f64, currency: Option<&str>) -> Delivery {
    let mut delivery = percent_delivery(revision, json!({}));
    let mut record = json!({ "value": value, "from": delivery.mode["maxLoss"].clone() });
    if let Some(currency) = currency {
        record["currency"] = json!(currency);
    }
    delivery.frozen = json!({ ACCOUNT: { INVERSE: { "long": record } } });
    delivery
}

// TEAL-1162: $100 saved while the coin had no balance row was read as 100 BTC once it arrived, a stop near 15,000.
// 1% of 0.5 BTC is lost at 57,143, and 0.002 BTC at 58,824.
#[tokio::test]
async fn a_saved_max_loss_is_never_read_in_another_currency() {
    for (value, currency, at) in [
        (100.0, Some("USD"), 57_143.0),
        (100.0, None, 57_143.0),
        (0.002, Some("BTC"), 58_824.0),
        (0.002, None, 58_824.0),
    ] {
        let mut world = inverse_world("okx");
        if currency != Some("USD") {
            set_balances(&world, 10_000.0, &[("USDT", 10_000.0)]);
            world.resident.deliver(&saved_delivery(1, value, currency));
            world.rounds().await;
            assert!(world.placed().is_empty(), "{value} {currency:?}: no row");
        }
        set_balances(&world, 10_000.0, &[("USDT", 10_000.0), ("BTC", 0.5)]);
        if currency == Some("USD") {
            world.resident.deliver(&saved_delivery(1, value, currency));
        } else {
            assert!(world.resident.wakes(&balance_frame()), "BTC reads");
        }
        world.rounds().await;
        let trigger = world.placed()[0].trigger_price.unwrap();
        assert!(
            (at - 1.0..at + 150.0).contains(&trigger),
            "{value} {currency:?}: {trigger}"
        );
    }
}

// TEAL-1162: a fixed max loss waits for no balance, but one saved with no currency is read once the coin's is
#[tokio::test]
async fn a_fixed_max_loss_saved_without_its_currency_wakes_for_the_coins_row() {
    for (currency, waits) in [(None, true), (Some("BTC"), false)] {
        let mut world = inverse_world("okx");
        set_balances(&world, 10_000.0, &[("USDT", 10_000.0)]);
        let mut fixed = saved_delivery(1, 0.002, currency);
        fixed.mode["maxLoss"] = json!({"kind": "amount", "value": 100});
        fixed.frozen[ACCOUNT][INVERSE]["long"]["from"] = fixed.mode["maxLoss"].clone();
        world.resident.deliver(&fixed);
        world.rounds().await;
        assert_eq!(world.resident.balances.all_read(), !waits, "{currency:?}");
        set_balances(&world, 10_000.0, &[("USDT", 10_000.0), ("BTC", 0.5)]);
        assert_eq!(world.resident.wakes(&balance_frame()), waits);
    }
}

/// TEAL-935 review of c8f98082: telling or clearing a pause never moves the hold's recorded time.
/// The resident held `slot-1` at 1000 and the trader took it at 2000; a pause told (or told and
/// cleared) a minute into a stale list, then a hand-off: the successor must still read the stop as
/// the trader's and leave it alone. So must a claim that looks older than the hold: it wins whenever it
/// was made (TEAL-931). Control: with no claim the stop is the resident's, and it moves it.
#[tokio::test]
async fn a_pause_never_dates_a_hold_after_the_trader_took_its_stop() {
    for (cleared, disowned, moved) in [
        (false, Some(2_000.0), false),
        (true, Some(2_000.0), false),
        (false, Some(500.0), false),
        (false, None, true),
    ] {
        let clock = ClockGuard::at(1_000_000.0);
        let mut first = world();
        first.venue.store.borrow_mut().orders = vec![full_stop_at("slot-1", 57_000.0)];
        let mut held = held_and_disowned(&first, 1_000.0, disowned.unwrap_or_default());
        if disowned.is_none() {
            held["disowned"] = json!({});
        }
        first.resident.deliver(&delivery_with(&held));
        set_loaded(&first, |loaded| loaded.orders_stale = true);
        first.resident.round(true).await;
        clock.set(1_061_000.0);
        first.resident.round(false).await;
        assert_eq!(pause_events(&first).len(), 1, "told the pause");
        if cleared {
            first.resident.deliver(&delivery(2, false));
            first.resident.deliver(&delivery(3, true));
            assert!(first.resident.held().paused().is_empty());
        }
        let mut record = first.joined_record().await;
        assert_eq!(
            record["holds"][ACCOUNT][json!([SYMBOL, "sell"]).to_string()]["at"],
            1_000.0,
            "{record}"
        );
        record["disowned"] = held["disowned"].clone();
        drop(first);

        let mut next = world();
        next.venue.store.borrow_mut().orders = vec![full_stop_at("slot-1", 57_000.0)];
        next.resident.deliver(&delivery_with(&record));
        for at in [1_070_000.0, 1_071_000.0, 1_072_000.0] {
            clock.set(at);
            next.resident.round(true).await;
        }
        let sent = next.venue.sent.borrow();
        let amended = sent
            .iter()
            .any(|command| matches!(command, Command::AmendOrder { id, .. } if id == "slot-1"));
        assert_eq!(
            amended, moved,
            "cleared {cleared}, disowned at {disowned:?}: {sent:?}"
        );
    }
}

/// TEAL-1292: a venue whose engine names one filled part due, until its cover is sent, and answers
/// that cover with `outcome`.
fn part_due(world: &World, again: bool, outcome: Option<Outcome>) {
    let asked = Cell::new(false);
    world.venue.late_stops.set(true);
    *world.venue.answer.borrow_mut() = Some(Box::new(move |command| match command {
        Command::Venue {
            action: VenueAction::FilledPartsDue,
            ..
        } if asked.get() => Ok(r#"{"due":[],"next":null}"#.into()),
        Command::Venue {
            action: VenueAction::FilledPartsDue,
            ..
        } => Ok(format!(
            r#"{{"due":[{{"id":"e1","again":{again}}}],"next":null}}"#
        )),
        Command::CoverFilledPart { .. } => {
            asked.set(outcome != Some(Outcome::NotSent));
            match outcome {
                Some(outcome) => Err(refusal(Some(outcome), &[])),
                None => Ok("[]".into()),
            }
        }
        _ => Ok("null".into()),
    }));
}
fn covers(world: &World) -> usize {
    let sent = world.venue.sent.borrow();
    let cover =
        |command: &&Command| matches!(command, Command::CoverFilledPart { id, .. } if id == "e1");
    sent.iter().filter(cover).count()
}

#[tokio::test]
async fn the_resident_covers_a_filled_part_with_auto_stop_off() {
    let mut world = world();
    part_due(&world, false, None);
    world.round(true).await;
    assert!(
        world.venue.sent.borrow().is_empty(),
        "nothing before a policy arrives"
    );
    world.resident.deliver(&delivery(1, false));
    world.round(true).await;
    assert_eq!(covers(&world), 1);
    assert!(world.placed().is_empty() && world.venue.warned.borrow().is_empty());
    assert_eq!(
        world.marked.borrow().len(),
        1,
        "settled as the resident's own"
    );
    world.round(true).await;
    assert_eq!(covers(&world), 1);
}

#[tokio::test]
async fn only_the_writer_covers_a_filled_part() {
    let mut held = world();
    part_due(&held, false, None);
    held.held.set(true);
    held.resident.deliver(&delivery(1, false));
    held.round(true).await;
    assert!(held.venue.sent.borrow().is_empty(), "a client writes");

    // It attaches while the resident asks which parts are due.
    let mut joined = world();
    part_due(&joined, false, None);
    let holder = joined.held.clone();
    *joined.venue.after_send.borrow_mut() = Some(Box::new(move || holder.set(true)));
    joined.resident.deliver(&delivery(1, false));
    joined.round(true).await;
    assert_eq!(joined.venue.sent.borrow().len(), 1);
    assert_eq!(covers(&joined), 0);

    let mut elsewhere = world();
    part_due(&elsewhere, false, None);
    elsewhere.venue.late_stops.set(false);
    elsewhere.resident.deliver(&delivery(1, false));
    elsewhere.round(true).await;
    assert!(elsewhere.venue.sent.borrow().is_empty());
}

#[tokio::test]
async fn a_failed_cover_is_told_once_and_one_not_sent_waits() {
    for (outcome, again, told, recheck) in [
        (Outcome::Unknown, false, 1, false),
        (Outcome::Unknown, true, 1, false),
        (Outcome::Rejected, false, 1, false),
        (Outcome::Rejected, true, 0, false),
        (Outcome::NotSent, false, 0, true),
    ] {
        let mut world = world();
        part_due(&world, again, Some(outcome));
        world.resident.deliver(&delivery(1, false));
        world.round(true).await;
        assert_eq!(covers(&world), 1, "{outcome:?}");
        assert_eq!(
            world.venue.warned.borrow().len(),
            told,
            "{outcome:?} {again}"
        );
        assert_eq!(
            world.resident.rechecks.contains_key(COVER_RECHECK),
            recheck,
            "{outcome:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_cover_is_told_and_not_sent_again() {
    let mut world = world();
    part_due(&world, false, None);
    let venue = world.venue.clone();
    *world.venue.after_send.borrow_mut() = Some(Box::new(move || {
        let sent = venue.sent.borrow();
        let last = matches!(sent.last(), Some(Command::CoverFilledPart { .. }));
        venue.silent.set(last);
    }));
    world.resident.deliver(&delivery(1, false));
    world.round(true).await;
    assert_eq!(covers(&world), 1);
    assert_eq!(*world.venue.warned.borrow(), [COVER_UNCONFIRMED]);
}

// `orders_loaded` asks for the venue's coverage; `orders_list_read` says only that the list was read.
#[test]
fn an_order_list_not_known_to_be_read_is_not_shown_as_read() {
    let policy = Policy::of(&delivery(1, true), "acct");
    let read = |orders, orders_stale| {
        Some(Loaded {
            orders,
            orders_stale,
            ..Loaded::default()
        })
    };
    for coverage in [OrderCoverage::Current, OrderCoverage::Loaded] {
        for (loaded, expected) in [
            (None, false),
            (read(false, false), false),
            (read(true, false), true),
            (read(true, true), true),
        ] {
            let mut store = long_store();
            store.loaded = loaded;
            let landed = LandedFills::default();
            let seen = Snapshot::read(&store, "acct", &policy, None, &landed, 0.0, coverage);
            assert_eq!(seen.orders_list_read, expected, "{coverage:?} {loaded:?}");
            assert_eq!(seen.orders_stale, loaded.is_some_and(|l| l.orders_stale));
        }
    }
}

/// A leg of an Orderly position's pair, under its pair's root.
fn orderly_pair_leg(mut leg: engine::Order, root: &str) -> engine::Order {
    leg.parent_id = Some(root.into());
    leg.extra.get_or_insert_default().stop_scope = Some(engine::StopScope::Standalone);
    leg
}

/// An Orderly resident whose own whole stop `201` rests, and its trigger.
async fn orderly_with_own_stop(clock: &ClockGuard) -> (World, f64) {
    let mut world = world();
    *world.venue.answer.borrow_mut() = Some(Box::new(|command| {
        Ok(match command {
            Command::PlaceOrders { .. } => r#"["200"]"#.to_owned(),
            _ => "null".to_owned(),
        })
    }));
    orderly_first_stop(&mut world, clock, 1_000_000.0).await;
    let trigger = world.placed()[0].trigger_price.unwrap();
    rest(
        &world,
        vec![orderly_pair_leg(full_stop_at("201", trigger), "200")],
    );
    clock.set(1_002_000.0);
    world.round(true).await;
    assert_eq!(world.writes(), ["place"]);
    (world, trigger)
}

/// The pair as it shows under a new root, its stop at `trigger`.
fn orderly_new_pair(trigger: f64) -> Vec<engine::Order> {
    vec![
        orderly_pair_leg(full_stop_at("301", trigger), "300"),
        orderly_pair_leg(resting_take_profit("302"), "300"),
    ]
}

// TEAL-1005: the resident's stop fills and takes the position along, so the symbol holds nothing and no
// pass looks at it. A new trade within 30 s whose stop is the trader's, at the same price, keeps it. The
// control is the same pair in the same trade: Orderly's own rebuild, which the resident moves.
#[tokio::test]
async fn an_orderly_trade_that_ended_unseen_leaves_the_next_ones_stop_alone() {
    for ended in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let (mut world, trigger) = orderly_with_own_stop(&clock).await;
        if ended {
            let position = world.venue.store.borrow_mut().positions.remove(0);
            rest(&world, Vec::new());
            clock.set(1_003_000.0);
            world.round(true).await;
            world.venue.store.borrow_mut().positions.push(position);
        }
        rest(&world, orderly_new_pair(trigger));
        clock.set(1_005_000.0);
        world.round(true).await;
        assert_eq!(world.writes(), ["place"], "ended {ended}");
        let moved = moves_its_stop_on_an_add(&mut world, &clock).await;
        assert_eq!(moved, !ended, "ended {ended}");
    }
}

// TEAL-1005: a frame with neither stop is the middle of a rebuild: the resident sends nothing, then moves
// the rebuilt one. Where none shows, a fresh stop goes in once the 5 s wait is over. The placement's own
// 10 s wait to show, from 1,000,600, has ended before the stop leaves, so only the 5 s wait holds it here.
#[tokio::test]
async fn an_orderly_side_waits_out_a_rebuild_but_never_stays_without_a_stop() {
    for rebuilt in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let (mut world, trigger) = orderly_with_own_stop(&clock).await;
        clock.set(1_011_000.0);
        world.round(true).await;
        rest(&world, Vec::new());
        for at in [1_012_000.0, 1_014_000.0, 1_016_900.0] {
            clock.set(at);
            world.round(true).await;
            assert_eq!(world.writes(), ["place"], "{at}: may be rebuilt");
        }
        if rebuilt {
            rest(&world, orderly_new_pair(trigger));
            clock.set(1_016_950.0);
            world.round(true).await;
            assert_eq!(world.writes(), ["place"]);
            assert!(moves_its_stop_on_an_add(&mut world, &clock).await);
            continue;
        }
        for at in [1_017_100.0, 1_017_700.0] {
            clock.set(at);
            world.round(true).await;
        }
        assert_eq!(world.writes(), ["place", "place"]);
    }
}

// TEAL-1005: a stop that leaves just after it was placed also waits out that placement's own 10 s, which is
// longer than the 5 s for a rebuild. The side still gets its stop then.
#[tokio::test]
async fn an_orderly_stop_gone_right_after_its_placement_is_placed_again_after_10_s() {
    let clock = ClockGuard::at(1_000_000.0);
    let (mut world, _) = orderly_with_own_stop(&clock).await;
    rest(&world, Vec::new());
    for at in [1_003_000.0, 1_008_100.0, 1_010_500.0] {
        clock.set(at);
        world.round(true).await;
        assert_eq!(world.writes(), ["place"], "{at}: still waited on");
    }
    for at in [1_010_700.0, 1_011_300.0] {
        clock.set(at);
        world.round(true).await;
    }
    assert_eq!(world.writes(), ["place", "place"]);
}

#[path = "resident_coinbase_tests.rs"]
mod coinbase_engine;
/// A stop BloFin lists for an entry: attached while the entry rests, its own order once that filled.
fn blofin_entry_stop(id: &str, entry: &str, price: f64, filled: bool) -> engine::Order {
    let mut stop = resting_stop(id);
    stop.parent_id = Some(entry.into());
    stop.price = price;
    if filled {
        stop.extra.get_or_insert_default().stop_scope = Some(engine::StopScope::Standalone);
    }
    stop
}

// TEAL-1292: BloFin moves a part-filled entry's stop by placing the entry again, and answers with the
// new entry's id. That id is no stop's, so it holds no side, and an entry of Auto SL's stays its own:
// once it fills, its stop goes in favour of the side's whole one. The trader's entry stays theirs.
#[tokio::test]
async fn an_entry_blofin_places_again_stays_auto_sls_and_holds_no_side() {
    for own in [true, false] {
        let clock = ClockGuard::at(1_000_000.0);
        let (mut world, trigger) = with_own_stop("blofin", Holds::default()).await;
        let old_whole = full_stop_at("auto-1__stop_loss", trigger);
        let owned = if own {
            json!({ "entries": { ACCOUNT: { "e1": 999_000.0 } } })
        } else {
            json!({ "ids": { ACCOUNT: { "e1__stop_loss": 999_000.0 } } })
        };
        world.resident.deliver(&Delivery {
            owned,
            ..delivery(1, true)
        });
        let entry = |id: &str, filled: f64| {
            let mut entry = resting_stop(id);
            entry.kind = engine::OrderType::Limit;
            entry.side = engine::OrderSide::Buy;
            entry.price = 60_000.0;
            entry.reduce_only = false;
            entry.filled = filled;
            entry.remaining = entry.amount - filled;
            entry
        };
        let too_far = blofin_entry_stop("e1__stop_loss", "e1", 50_000.0, false);
        rest(&world, vec![old_whole, entry("e1", 0.04), too_far]);
        *world.venue.answer.borrow_mut() = Some(Box::new(|command| match command {
            Command::AmendOrder { id, .. } if id == "e1__stop_loss" => Ok(r#"["e2"]"#.to_owned()),
            _ => Ok("[]".to_owned()),
        }));
        clock.set(1_100_000.0);
        world.round(true).await;
        let moved = |world: &World| {
            let sent = world.venue.sent.borrow();
            let to = sent.iter().find_map(|command| match command {
                Command::AmendOrder { id, price, .. } if id == "e1__stop_loss" => *price,
                _ => None,
            });
            to.expect("the entry's stop is moved")
        };
        let price = moved(&world);
        assert!(world.resident.held().is_empty(), "own {own}: e2 is no stop");
        {
            let record = world.resident.policy.as_ref().unwrap().state.owned();
            let has = |map: &Option<BTreeMap<String, BTreeMap<String, f64>>>| {
                let ids = map.as_ref().and_then(|map| map.get(ACCOUNT));
                ids.is_some_and(|ids| ids.keys().any(|id| id.starts_with("e2")))
            };
            assert!(!has(&record.ids), "own {own}: never recorded as a stop");
            assert_eq!(has(&record.entries), own, "recorded as the entry's id");
        }

        // the rest fills: BloFin's stop for it names the new entry
        let whole = full_stop_at("auto-1__stop_loss", price);
        let left = blofin_entry_stop("t1__stop_loss", "e2", price, true);
        rest(&world, vec![whole, left]);
        for step in 1..5 {
            clock.set(1_100_000.0 + f64::from(step) * 10_000.0);
            world.round(true).await;
        }
        let cancelled: Vec<String> = world
            .venue
            .sent
            .borrow()
            .iter()
            .flat_map(|command| match command {
                Command::CancelOrders { ids, .. } => ids.clone(),
                Command::CancelOrdersWithSymbols { orders, .. } => {
                    orders.iter().map(|order| order.id.clone()).collect()
                }
                _ => Vec::new(),
            })
            .collect();
        let expected: &[&str] = if own { &["t1__stop_loss"] } else { &[] };
        assert_eq!(cancelled, expected, "own {own}");
    }
}

// TEAL-1292: a stop BloFin replaces on a move is held under the id its row will have, as a placed one is.
#[tokio::test]
async fn a_stop_blofin_replaces_on_a_move_is_known_by_its_row() {
    let clock = ClockGuard::at(1_000_000.0);
    let (mut world, trigger) = with_own_stop("blofin", Holds::default()).await;
    rest(&world, vec![full_stop_at("auto-1__stop_loss", trigger)]);
    *world.venue.answer.borrow_mut() = Some(Box::new(|_| Ok(r#"["92"]"#.to_owned())));
    assert!(moves_its_stop_on_an_add(&mut world, &clock).await);
    let moved = match world.venue.sent.borrow().last() {
        Some(Command::AmendOrder {
            price: Some(price), ..
        }) => *price,
        other => panic!("{other:?}"),
    };
    assert!(!world.resident.held().is_empty(), "control: not listed yet");
    rest(&world, vec![full_stop_at("92__stop_loss", moved)]);
    clock.set(1_101_000.0);
    world.round(true).await;
    assert!(world.resident.held().is_empty(), "its row settles it");
}

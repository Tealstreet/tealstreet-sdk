use super::*;
use safe_cex_algos::{Change, CommandFuture};
use safe_cex_engine::engine::CommandId;
use safe_cex_engine::model::{Loaded, Ticker};
use std::cell::{Cell, Ref, RefCell};

const ACCOUNT: &str = "main";
const SYMBOL: &str = "BTCUSDT";

/// An account that records every command and answers each placement with one id.
struct Venue {
    store: RefCell<AlgoStore>,
    sent: RefCell<Vec<Command>>,
    next: Cell<CommandId>,
}

impl AccountPort for Venue {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        mpsc::unbounded_channel().1
    }
    fn next_command_id(&self) -> CommandId {
        self.next.set(self.next.get() + 1);
        self.next.get()
    }
    fn command(&self, command: Command) -> CommandFuture {
        let reply = match &command {
            Command::PlaceOrders { .. } => r#"["auto-1"]"#,
            _ => "null",
        };
        self.sent.borrow_mut().push(command);
        Box::pin(async move { Ok(reply.to_owned()) })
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
    });
    Rc::new(Venue {
        store: RefCell::new(store),
        sent: RefCell::default(),
        next: Cell::new(0),
    })
}

fn delivery(revision: u64, auto_stop_loss: bool) -> Delivery {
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
    held: Rc<Cell<bool>>,
    frames: Rc<RefCell<Vec<Value>>>,
}

fn world() -> World {
    let venue = venue();
    let delegated = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let held = Rc::new(Cell::new(false));
    let frames = Rc::new(RefCell::new(Vec::new()));
    let resident = Resident::new(
        venue.clone(),
        ACCOUNT,
        "user-1",
        Gate {
            delegated: {
                let delegated = delegated.clone();
                Arc::new(move || delegated.load(std::sync::atomic::Ordering::SeqCst))
            },
        },
        {
            let held = held.clone();
            Box::new(move || held.get())
        },
        {
            let frames = frames.clone();
            Box::new(move |frame: String| {
                frames
                    .borrow_mut()
                    .push(serde_json::from_str(&frame).unwrap())
            })
        },
    );
    World {
        venue,
        resident,
        delegated,
        held,
        frames,
    }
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
    let mut world = world();
    world.held.set(true);
    world.resident.deliver(&delivery(1, true));
    world.resident.round(true).await;
    assert!(world.venue.sent.borrow().is_empty());
    assert!(
        world.writers().is_empty(),
        "never the writer, so nothing changed"
    );

    // the last client left: the idle wake that sees it maintains at once
    world.held.set(false);
    world.resident.round(false).await;
    assert_eq!(world.placed().len(), 1);
    world.held.set(true);
    world.resident.round(true).await;
    assert_eq!(world.writers(), vec![json!("resident"), json!("client")]);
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

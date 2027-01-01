//! TEAL-426 (Sam, 2026-12-09): nuke and close-all cancel every option order, then
//! close each option position with one reduce-only IOC limit at the edge of the
//! venue's price band, never at market and never retried, and name what stays open.
#![cfg(all(not(target_arch = "wasm32"), feature = "options"))]
use safe_cex_algos::{AccountPort, AlgoCx, AlgoFactory, AlgoStore, Change, CommandFuture, Scope};
use safe_cex_engine::engine::{Command, CommandId, VenueAction};
use safe_cex_engine::error::VenueError;
use safe_cex_engine::model::{
    Limits, Loaded, Market, Min, MinMax, OrderSide, OrderType, Position, PositionSide, Precision,
    TimeInForce,
};
use safe_cex_engine::{OptionCapabilities, OptionGreeksSource, OptionRfq};
use safe_cex_exec::native::ExecFactory;
use serde_json::Value;
use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

const CALL: &str = "BTC-27DEC26-100000-C";
/// An option the account holds no position on.
const PUT: &str = "BTC-27DEC26-90000-P";
const PERP: &str = "BTCUSDT";

type Responder = Box<dyn Fn(&Command, &Port) -> Result<String, VenueError>>;

struct Port {
    store: RefCell<AlgoStore>,
    next: Cell<u32>,
    commands: RefCell<Vec<Command>>,
    responder: RefCell<Responder>,
    options: Cell<Option<OptionCapabilities>>,
    fresh_positions: Cell<bool>,
    account_cancel: Cell<bool>,
    events: RefCell<Vec<(String, Value)>>,
}

impl AccountPort for Port {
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
        let answer = (self.responder.borrow())(&command, self);
        self.commands.borrow_mut().push(command);
        Box::pin(async move { answer })
    }
    fn emit(&self, op: &str, data: String) {
        let data = serde_json::from_str(&data).unwrap_or(Value::String(data));
        self.events.borrow_mut().push((op.into(), data));
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            options: self.options.get(),
            fresh_positions: self.fresh_positions.get(),
            nuke_account_cancel: self.account_cancel.get(),
            ..safe_cex_engine::Capabilities::BASE
        }
    }
}

const IOC_OPTIONS: OptionCapabilities = OptionCapabilities {
    chain: true,
    account_greeks: OptionGreeksSource::None,
    iv_orders: false,
    market_orders: true,
    trigger_orders: false,
    resting_reduce_only: false,
    native_amend: false,
    time_in_force: &OptionCapabilities::EVERY_TIME_IN_FORCE,
    rfq: OptionRfq::None,
};

fn market(symbol: &str, tick: f64, band: Option<f64>) -> Market {
    Market {
        id: symbol.into(),
        symbol: symbol.into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 0.01,
            price: tick,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.01,
                max: 1000.,
            },
            leverage: MinMax { min: 1., max: 100. },
            price: band.map(|min| Min { min }),
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: None,
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn position(symbol: &str, side: PositionSide, contracts: f64) -> Position {
    Position {
        id: format!("{symbol}-{side:?}"),
        symbol: symbol.into(),
        side,
        contracts,
        entry_price: 100.,
        notional: contracts * 100.,
        leverage: 1.,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.,
        realized_pnl: None,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
    }
}

/// An account holding `positions`; CALL is an option listed with `band`, PERP is not.
/// Every placement is accepted and flattens its position unless the test says otherwise.
fn port(positions: Vec<Position>, band: Option<f64>) -> Rc<Port> {
    let mut store = AlgoStore {
        venue: "bybit".into(),
        loaded: Some(Loaded {
            balance: true,
            orders: true,
            markets: true,
            tickers: true,
            positions: true,
            positions_complete: true,
            orders_stale: false,
            positions_stale: false,
        }),
        positions,
        instrument_classifications: Some(Default::default()),
        ..AlgoStore::default()
    };
    store.markets.insert(CALL.into(), market(CALL, 5., band));
    store.markets.insert(PUT.into(), market(PUT, 5., band));
    store.markets.insert(PERP.into(), market(PERP, 0.1, None));
    store.option_symbols.insert(CALL.into());
    store.option_symbols.insert(PUT.into());
    Rc::new(Port {
        store: RefCell::new(store),
        next: Cell::new(0),
        commands: RefCell::default(),
        responder: RefCell::new(Box::new(|command, port| {
            if let Command::PlaceOrders { orders, .. } = command {
                let symbol = orders[0].symbol.clone();
                port.store
                    .borrow_mut()
                    .positions
                    .retain(|p| p.symbol != symbol);
                return Ok(r#"["placed"]"#.into());
            }
            Ok("null".into())
        })),
        options: Cell::new(Some(IOC_OPTIONS)),
        fresh_positions: Cell::new(false),
        account_cancel: Cell::new(false),
        events: RefCell::default(),
    })
}

async fn nuke(port: &Rc<Port>, mode: &str) -> Result<Value, Value> {
    let cx = AlgoCx::new(port.clone(), Scope::new());
    let result = ExecFactory::default().nuke(mode, &cx).unwrap().await;
    cx.scope.dispose();
    result
}

fn placements(port: &Port) -> Vec<safe_cex_engine::model::PlaceOrderOpts> {
    port.commands
        .borrow()
        .iter()
        .filter_map(|command| match command {
            Command::PlaceOrders { orders, .. } => Some(orders[0].clone()),
            _ => None,
        })
        .collect()
}

fn resting(symbol: &str) -> safe_cex_engine::model::Order {
    use safe_cex_engine::model::{Order, OrderStatus};
    Order {
        id: format!("{symbol}-order"),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: symbol.into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 10.,
        amount: 0.1,
        filled: 0.,
        remaining: 0.1,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn message(error: &Value) -> &str {
    error["message"].as_str().unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_long_option_closes_with_one_ioc_limit_at_the_lower_band_after_its_cancel() {
    LocalSet::new()
        .run_until(async {
            let port = port(vec![position(CALL, PositionSide::Long, 0.5)], Some(5.));
            let result = nuke(&port, "all").await;
            assert!(result.is_ok(), "{result:?}");
            let commands = port.commands.borrow();
            let cancel = commands
                .iter()
                .position(
                    |c| matches!(c, Command::CancelSymbolOrders { symbol, .. } | Command::Venue { action: VenueAction::CancelKnownOrders { symbol }, .. } if symbol == CALL),
                )
                .expect("the option's orders are cancelled");
            let close = commands
                .iter()
                .position(|c| matches!(c, Command::PlaceOrders { .. }))
                .unwrap();
            assert!(cancel < close);
            drop(commands);
            let placed = placements(&port);
            assert_eq!(placed.len(), 1);
            let order = &placed[0];
            assert_eq!(order.symbol, CALL);
            assert_eq!(order.kind, OrderType::Limit);
            assert_eq!(order.side, OrderSide::Sell);
            assert_eq!(order.price, Some(5.));
            assert_eq!(order.amount, 0.5);
            assert_eq!(order.reduce_only, Some(true));
            assert_eq!(order.time_in_force, Some(TimeInForce::ImmediateOrCancel));
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn without_a_published_band_the_long_option_closes_at_one_price_tick() {
    LocalSet::new()
        .run_until(async {
            let port = port(vec![position(CALL, PositionSide::Long, 0.5)], None);
            nuke(&port, "all").await.unwrap();
            let placed = placements(&port);
            assert_eq!(placed.len(), 1);
            assert_eq!(placed[0].price, Some(5.), "one tick of 5");
            assert_eq!(placed[0].kind, OrderType::Limit);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_short_option_is_left_open_and_named_with_nothing_sent() {
    LocalSet::new()
        .run_until(async {
            let port = port(vec![position(CALL, PositionSide::Short, 0.3)], Some(5.));
            let error = nuke(&port, "all").await.unwrap_err();
            assert!(placements(&port).is_empty());
            let text = message(&error);
            assert!(
                text.contains(&format!(
                    "{CALL} short option position of 0.3 was left open"
                )) && text.contains("no upper price band")
                    && text.contains("never closes an option at market"),
                "{text}"
            );
            assert_eq!(error["failedLegs"][0]["option"], true);
            assert_eq!(error["failedLegs"][0]["outcome"], "notSent");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_venue_without_ioc_on_options_leaves_the_option_open_and_says_why() {
    LocalSet::new()
        .run_until(async {
            for options in [
                None,
                Some(OptionCapabilities {
                    time_in_force: &[TimeInForce::GoodTillCancel, TimeInForce::PostOnly],
                    ..IOC_OPTIONS
                }),
            ] {
                let port = port(vec![position(CALL, PositionSide::Long, 0.5)], Some(5.));
                port.options.set(options);
                let error = nuke(&port, "all").await.unwrap_err();
                assert!(placements(&port).is_empty(), "{options:?}");
                assert!(
                    message(&error).contains("accepts no immediate-or-cancel order on options"),
                    "{error}"
                );
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_option_close_is_never_retried_and_is_named() {
    LocalSet::new()
        .run_until(async {
            let port = port(vec![position(CALL, PositionSide::Long, 0.5)], Some(5.));
            *port.responder.borrow_mut() = Box::new(|command, _| match command {
                Command::PlaceOrders { .. } => Err(VenueError::new("busy")),
                _ => Ok("null".into()),
            });
            let error = nuke(&port, "all").await.unwrap_err();
            let placed = placements(&port);
            assert_eq!(placed.len(), 1, "never resent: {placed:?}");
            assert_eq!(placed[0].kind, OrderType::Limit);
            let text = message(&error);
            assert!(
                text.contains(&format!("{CALL} long option position of 0.5 was left open"))
                    && text.contains("never retries an option close: busy"),
                "{text}"
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn an_unfilled_ioc_is_reported_once_and_not_retried_through_the_fresh_read() {
    LocalSet::new()
        .run_until(async {
            let port = port(vec![position(CALL, PositionSide::Long, 0.5)], Some(5.));
            port.fresh_positions.set(true);
            // Accepted, but the IOC expired unfilled: the position stays.
            *port.responder.borrow_mut() = Box::new(|command, _| match command {
                Command::PlaceOrders { .. } => Ok(r#"["placed"]"#.into()),
                Command::Venue { .. } => Ok(format!(
                    r#"{{"skipped":[],"open":[{{"symbol":"{CALL}","side":"long","contracts":0.5}}]}}"#
                )),
                _ => Ok("null".into()),
            });
            let error = nuke(&port, "all").await.unwrap_err();
            assert_eq!(placements(&port).len(), 1);
            let text = message(&error);
            assert!(text.contains("didn’t fill in full"), "{text}");
            assert!(!text.contains("did not leave the account flat"), "{text}");
            assert_eq!(error["failedOperationCount"], 1, "{error}");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_perp_beside_an_option_still_closes_at_market() {
    LocalSet::new()
        .run_until(async {
            let port = port(
                vec![
                    position(PERP, PositionSide::Long, 0.02),
                    position(CALL, PositionSide::Long, 0.5),
                ],
                Some(5.),
            );
            nuke(&port, "all").await.unwrap();
            let placed = placements(&port);
            assert_eq!(placed.len(), 2);
            let perp = placed.iter().find(|o| o.symbol == PERP).unwrap();
            assert_eq!(perp.kind, OrderType::Market);
            assert_eq!(perp.time_in_force, None);
            let call = placed.iter().find(|o| o.symbol == CALL).unwrap();
            assert_eq!(call.kind, OrderType::Limit);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn close_all_cancels_every_option_order_first_and_only_those() {
    LocalSet::new()
        .run_until(async {
            let port = port(
                vec![
                    position(PERP, PositionSide::Long, 0.02),
                    position(CALL, PositionSide::Long, 0.5),
                ],
                Some(5.),
            );
            // PUT rests an order with no position; the perp's order stays.
            port.store.borrow_mut().orders = vec![resting(PUT), resting(PERP)];
            nuke(&port, "pos").await.unwrap();
            let commands = port.commands.borrow();
            let cancels: Vec<&str> = commands
                .iter()
                .filter_map(|c| match c {
                    Command::CancelSymbolOrders { symbol, .. }
                    | Command::Venue {
                        action: VenueAction::CancelKnownOrders { symbol },
                        ..
                    } => Some(symbol.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                cancels,
                [CALL, PUT],
                "every option symbol, positionless too; a perp close-all still cancels nothing"
            );
            assert!(matches!(
                commands[0],
                Command::CancelSymbolOrders { .. }
                    | Command::Venue {
                        action: VenueAction::CancelKnownOrders { .. },
                        ..
                    }
            ));
            assert!(matches!(
                commands[1],
                Command::CancelSymbolOrders { .. }
                    | Command::Venue {
                        action: VenueAction::CancelKnownOrders { .. },
                        ..
                    }
            ));
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn close_all_sizes_the_option_close_from_the_position_after_its_cancels() {
    LocalSet::new()
        .run_until(async {
            let port = port(vec![position(CALL, PositionSide::Long, 0.5)], Some(5.));
            port.store.borrow_mut().orders = vec![resting(CALL)];
            // The resting buy fills while its cancel is in flight: 0.5 grows to 1.0.
            *port.responder.borrow_mut() = Box::new(|command, port| match command {
                Command::CancelSymbolOrders { .. }
                | Command::Venue {
                    action: VenueAction::CancelKnownOrders { .. },
                    ..
                } => {
                    let mut store = port.store.borrow_mut();
                    store.orders.clear();
                    store.positions = vec![position(CALL, PositionSide::Long, 1.)];
                    Ok("null".into())
                }
                Command::PlaceOrders { orders, .. } => {
                    let symbol = orders[0].symbol.clone();
                    port.store
                        .borrow_mut()
                        .positions
                        .retain(|p| p.symbol != symbol);
                    Ok(r#"["placed"]"#.into())
                }
                _ => Ok("null".into()),
            });
            nuke(&port, "pos").await.unwrap();
            let placed = placements(&port);
            assert_eq!(placed.len(), 1, "{placed:?}");
            assert_eq!(placed[0].amount, 1., "sized after the cancel, not before");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn close_all_never_closes_an_option_that_appeared_on_a_symbol_it_did_not_cancel() {
    LocalSet::new()
        .run_until(async {
            const LATE: &str = "BTC-27DEC26-110000-C";
            let port = port(vec![position(CALL, PositionSide::Long, 0.5)], Some(5.));
            {
                let mut store = port.store.borrow_mut();
                store
                    .markets
                    .insert(LATE.into(), market(LATE, 5., Some(5.)));
                store.option_symbols.insert(LATE.into());
            }
            *port.responder.borrow_mut() = Box::new(|command, port| match command {
                Command::CancelSymbolOrders { .. }
                | Command::Venue {
                    action: VenueAction::CancelKnownOrders { .. },
                    ..
                } => {
                    port.store
                        .borrow_mut()
                        .positions
                        .push(position(LATE, PositionSide::Long, 0.2));
                    Ok("null".into())
                }
                Command::PlaceOrders { orders, .. } => {
                    let symbol = orders[0].symbol.clone();
                    port.store
                        .borrow_mut()
                        .positions
                        .retain(|p| p.symbol != symbol);
                    Ok(r#"["placed"]"#.into())
                }
                _ => Ok("null".into()),
            });
            let error = nuke(&port, "pos").await.unwrap_err();
            let placed = placements(&port);
            assert_eq!(placed.len(), 1, "{placed:?}");
            assert_eq!(placed[0].symbol, CALL);
            let text = message(&error);
            assert!(
                text.contains(&format!("{LATE} long option position of 0.2 was left open"))
                    && text.contains("weren’t confirmed cancelled"),
                "{text}"
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn an_option_whose_cancel_failed_is_not_closed() {
    LocalSet::new()
        .run_until(async {
            let port = port(vec![position(CALL, PositionSide::Long, 0.5)], Some(5.));
            *port.responder.borrow_mut() = Box::new(|command, _| match command {
                Command::CancelSymbolOrders { .. }
                | Command::Venue {
                    action: VenueAction::CancelKnownOrders { .. },
                    ..
                } => Err(VenueError::new("cancel down")),
                _ => Ok(r#"["placed"]"#.into()),
            });
            let error = nuke(&port, "all").await.unwrap_err();
            assert!(placements(&port).is_empty());
            let text = message(&error);
            assert!(
                text.contains("cancel: cancel down")
                    && text.contains("weren’t confirmed cancelled"),
                "{text}"
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_account_wide_cancel_blocks_every_option_close() {
    LocalSet::new()
        .run_until(async {
            let port = port(
                vec![
                    position(PERP, PositionSide::Long, 0.02),
                    position(CALL, PositionSide::Long, 0.5),
                ],
                Some(5.),
            );
            port.account_cancel.set(true);
            *port.responder.borrow_mut() = Box::new(|command, port| match command {
                Command::Venue { .. } => Err(VenueError::new("account cancel down")),
                Command::PlaceOrders { orders, .. } => {
                    let symbol = orders[0].symbol.clone();
                    port.store
                        .borrow_mut()
                        .positions
                        .retain(|p| p.symbol != symbol);
                    Ok(r#"["placed"]"#.into())
                }
                _ => Ok("null".into()),
            });
            let error = nuke(&port, "all").await.unwrap_err();
            let placed = placements(&port);
            assert_eq!(placed.len(), 1, "only the perp closes: {placed:?}");
            assert_eq!(placed[0].symbol, PERP);
            let text = message(&error);
            assert!(
                text.contains("account cancel down")
                    && text.contains(&format!("{CALL} long option position of 0.5 was left open"))
                    && text.contains("weren’t confirmed cancelled"),
                "{text}"
            );
            let left = error["failedLegs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|leg| leg["option"] == true)
                .unwrap();
            assert_eq!(left["outcome"], "notSent");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn hosted_scale_on_an_option_symbol_is_refused_and_a_perp_scale_is_not() {
    LocalSet::new()
        .run_until(async {
            let port = port(Vec::new(), Some(5.));
            for symbol in [CALL, PERP] {
                port.store.borrow_mut().tickers.insert(
                    symbol.into(),
                    safe_cex_engine::model::Ticker {
                        symbol: symbol.into(),
                        last: 100.,
                        ..Default::default()
                    },
                );
            }
            port.store.borrow_mut().balance = Some(Default::default());
            let cx = AlgoCx::new(port.clone(), Scope::new());
            let factory = ExecFactory::default();
            let request = |symbol: &str| {
                serde_json::json!({"symbol":symbol,"command":"scale buy $190 into 2 from 90 to 95 taker","reqId":symbol}).to_string()
            };
            factory.handle("exec", &request(CALL), &cx).unwrap();
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(placements(&port).is_empty());
            let refused = port
                .events
                .borrow()
                .iter()
                .find(|(op, e)| op == "exec-result" && e["reqId"] == CALL)
                .map(|(_, e)| e.to_string())
                .expect("the scale reported");
            assert!(refused.contains("Scale isn’t available for options"), "{refused}");
            factory.handle("exec", &request(PERP), &cx).unwrap();
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert_eq!(placements(&port).len(), 1, "one batch for the perp");
            cx.scope.dispose();
        })
        .await;
}

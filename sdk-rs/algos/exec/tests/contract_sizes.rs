//! A size typed on a server-run account sends the contracts the web's CLI sends (TEAL-1210).
//! `contractSizes.parity.test.ts` in cli-core runs the TypeScript over the same table.
#![cfg(not(target_arch = "wasm32"))]
use safe_cex_algos::{AccountPort, AlgoCx, AlgoFactory, AlgoStore, Change, CommandFuture, Scope};
use safe_cex_engine::engine::{Command, CommandId};
use safe_cex_engine::model::{Balance, Market, Position, PositionMode, PositionSide, Ticker};
use safe_cex_engine::order_minimum::{OrderMinimum, OrderMinimums};
use safe_cex_exec::native::ExecFactory;
use serde_json::{Value, json};
use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

#[derive(Default)]
struct Port {
    store: RefCell<AlgoStore>,
    next: Cell<u32>,
    sent: RefCell<Vec<f64>>,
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
        let Command::PlaceOrders { orders, .. } = command else {
            panic!("only orders are expected")
        };
        self.sent
            .borrow_mut()
            .extend(orders.iter().map(|order| order.amount));
        Box::pin(std::future::ready(Ok("[]".into())))
    }
    fn emit(&self, _: &str, _: String) {}
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities::BASE
    }
}

fn store(listed: &Value) -> AlgoStore {
    let n = |key: &str| listed[key].as_f64().unwrap();
    let venue = listed["venue"].as_str().unwrap();
    let inverse = listed["isInverse"] == true;
    let (last, contract, held) = (n("last"), n("contractSize"), n("held"));
    let symbol = "COINUSDT".to_string();
    let market: Market = serde_json::from_value(json!({
        "id": "COIN", "symbol": symbol, "base": "COIN", "quote": if inverse { "USD" } else { "USDT" },
        "active": true, "contractSize": contract, "isInverse": inverse, "reduceOnlyMarket": true,
        "precision": {"amount": n("step"), "price": 0.00001},
        "limits": {"amount": {"min": 0., "max": 1e12}, "leverage": {"min": 1., "max": 100.}},
    }))
    .unwrap();
    // As each venue's `Venue::order_minimum` states it.
    let minimum = match venue {
        "mexc" => OrderMinimum::scaled_to_contracts(&market),
        "okx" | "blofin" => OrderMinimum::in_contracts(&market),
        "kucoin" | "coinbase" | "bitrue" => OrderMinimum::of_contract_market(&market),
        _ => OrderMinimum::of_market(&market),
    };
    let notional = held * contract * if inverse { 1. } else { last };
    let mut store = AlgoStore {
        venue: venue.into(),
        balance: Some(Balance {
            free: n("free"),
            total: n("free"),
            ..Default::default()
        }),
        positions: vec![Position {
            id: symbol.clone(),
            symbol: symbol.clone(),
            side: PositionSide::Long,
            contracts: if inverse {
                notional / last
            } else {
                held * contract
            },
            entry_price: last,
            notional,
            leverage: 1.,
            margin_type: None,
            position_mode: Some(PositionMode::Oneway),
            unrealized_pnl: 0.,
            realized_pnl: None,
            liquidation_price: 0.,
            margin_size: None,
            last_update: None,
        }],
        ..Default::default()
    };
    store.order_minimums.insert(
        symbol.clone(),
        OrderMinimums {
            symbol: symbol.clone(),
            limit: minimum,
            market: minimum,
        },
    );
    store.tickers.insert(
        symbol.clone(),
        Ticker {
            symbol: symbol.clone(),
            last,
            mark: last,
            bid: last,
            ask: last,
            ..Default::default()
        },
    );
    store.markets.insert(symbol, market);
    store
}

async fn sent_from(store: AlgoStore, command: &str) -> Vec<f64> {
    let port = Rc::new(Port::default());
    *port.store.borrow_mut() = store;
    let cx = AlgoCx::new(port.clone(), Scope::new());
    let data = json!({"symbol": "COINUSDT", "command": command, "reqId": "r"});
    ExecFactory::default()
        .handle("exec", &data.to_string(), &cx)
        .unwrap();
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    port.sent.take()
}

#[tokio::test]
async fn typed_sizes_send_the_contracts_the_web_sends() {
    LocalSet::new()
        .run_until(async {
            let table: Vec<Value> =
                serde_json::from_str(include_str!("data/contract-sizes.json")).unwrap();
            let mut wrong = Vec::new();
            for listed in &table {
                let cases = listed["cases"].as_array().unwrap().iter();
                for case in cases.chain(listed["closingCases"].as_array().into_iter().flatten()) {
                    let command = case[0].as_str().unwrap();
                    let sent = sent_from(store(listed), command).await;
                    let expected: Vec<f64> = serde_json::from_value(case[1].clone()).unwrap();
                    if sent != expected {
                        wrong.push(format!(
                            "{}: `{command}` sent {sent:?}, expected {expected:?}",
                            listed["name"]
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        })
        .await;
}

#[tokio::test]
async fn resting_closes_are_taken_off_a_reduce_in_contracts() {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
    LocalSet::new()
        .run_until(async {
            // 100 coins a contract, 261 held, and 200 already in a resting close.
            let table: Vec<Value> =
                serde_json::from_str(include_str!("data/contract-sizes.json")).unwrap();
            let mut store = store(&table[0]);
            store.orders.push(Order {
                id: "resting".into(),
                parent_id: None,
                status: OrderStatus::Open,
                symbol: "COINUSDT".into(),
                kind: OrderType::Limit,
                side: OrderSide::Sell,
                price: 0.1,
                amount: 20_000.,
                filled: 0.,
                remaining: 20_000.,
                reduce_only: true,
                close: None,
                client_order_id: None,
                time_in_force: None,
                last_update: 0.,
                trigger_type: None,
                take_profit: None,
                stop_loss: None,
                extra: None,
            });
            assert_eq!(sent_from(store, "close").await, [61.]);
        })
        .await;
}

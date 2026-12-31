//! Writes the account record the server sends for every compiled exchange, for
//! `sdk-rs/harness/released-reader.check.mjs`. Offline: no credentials, no network.
//! Usage: `account-records <directory>`; writes `<exchange>.scxf` and `<exchange>.json`.
use safe_cex_engine::model::{
    Balance, CoinBalance, CurrencyBalance, Limits, MarginType, Market, Min, MinMax, Order,
    OrderExtra, OrderSide, OrderStatus, OrderType, Position, PositionMode, PositionSide, Precision,
    StopScope, StopTriggerType, Ticker, TimeInForce,
};
use safe_cex_engine::store::MarketSetting;
use safe_cex_engine::{Engine, Venue};
use safe_cex_store_frames::{Emitter, Inputs, with_account_label};
use safe_cex_venues::{EngineOptions, Visit, build, supported};
use std::path::{Path, PathBuf};

const NOW: f64 = 1_760_000_000_000.0;

fn market(base: &str, quote: &str) -> Market {
    Market {
        id: format!("{base}{quote}"),
        symbol: format!("{base}{quote}"),
        pretty_symbol: None,
        base: base.into(),
        quote: quote.into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 1_000.0,
            },
            leverage: MinMax {
                min: 1.0,
                max: 50.0,
            },
            price: Some(Min { min: 0.1 }),
        },
        contract_size: Some(1.0),
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: true,
        taker_fee: Some(0.0005),
        maker_fee: Some(0.0002),
    }
}

fn markets() -> Vec<Market> {
    vec![
        market("BTC", "USDT"),
        Market {
            contract_size: Some(100.0),
            is_inverse: Some(true),
            ..market("BTC", "USD")
        },
        Market {
            is_perpetual: None,
            is_spot: Some(true),
            reduce_only_market: false,
            ..market("ETH", "USDC")
        },
    ]
}

fn ticker(market: &Market) -> Ticker {
    Ticker {
        id: market.id.clone(),
        symbol: market.symbol.clone(),
        bid: 99.9,
        ask: 100.1,
        last: 100.0,
        mark: 100.0,
        index: 100.0,
        mid_price: Some(100.0),
        percentage: 1.5,
        open_interest: 10.0,
        funding_rate: 0.0001,
        funding_time: NOW + 3_600_000.0,
        volume: 5.0,
        quote_volume: 500.0,
    }
}

fn order(id: &str, symbol: &str, kind: OrderType) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: symbol.into(),
        kind,
        side: OrderSide::Buy,
        price: 95.0,
        amount: 2.0,
        filled: 0.5,
        remaining: 1.5,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: NOW,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn orders() -> Vec<Order> {
    vec![
        Order {
            client_order_id: Some("client-1".into()),
            time_in_force: Some(TimeInForce::PostOnly),
            take_profit: Some(120.0),
            stop_loss: Some(80.0),
            extra: Some(OrderExtra {
                tp_trigger_type: Some(StopTriggerType::MarkPrice),
                sl_trigger_type: Some(StopTriggerType::LastPrice),
                ..OrderExtra::default()
            }),
            ..order("limit", "BTCUSDT", OrderType::Limit)
        },
        Order {
            side: OrderSide::Sell,
            reduce_only: true,
            trigger_type: Some(StopTriggerType::MarkPrice),
            extra: Some(OrderExtra {
                stop_scope: Some(StopScope::Position),
                ..OrderExtra::default()
            }),
            ..order("stop", "BTCUSDT", OrderType::StopLoss)
        },
        Order {
            side: OrderSide::Sell,
            reduce_only: true,
            close: Some(true),
            trigger_type: Some(StopTriggerType::IndexPrice),
            ..order("profit", "BTCUSD", OrderType::TakeProfit)
        },
        Order {
            side: OrderSide::Sell,
            ..order("trailing", "BTCUSD", OrderType::TrailingStopLoss)
        },
        Order {
            trigger_type: Some(StopTriggerType::LastPrice),
            ..order("conditional", "ETHUSDC", OrderType::Conditional)
        },
    ]
}

fn position(symbol: &str, side: PositionSide) -> Position {
    Position {
        id: format!(
            "{symbol}_{}",
            if side == PositionSide::Long {
                "long"
            } else {
                "short"
            }
        ),
        symbol: symbol.into(),
        side,
        entry_price: 90.0,
        notional: 200.0,
        leverage: 10.0,
        margin_type: Some(MarginType::Cross),
        position_mode: Some(PositionMode::Oneway),
        unrealized_pnl: 20.0,
        realized_pnl: Some(1.0),
        contracts: 2.0,
        liquidation_price: 50.0,
        margin_size: Some(20.0),
        last_update: Some(NOW),
    }
}

fn positions() -> Vec<Position> {
    vec![
        position("BTCUSDT", PositionSide::Long),
        Position {
            margin_type: Some(MarginType::Isolated),
            position_mode: Some(PositionMode::Hedged),
            ..position("BTCUSD", PositionSide::Short)
        },
        // Some exchanges report neither.
        Position {
            margin_type: None,
            position_mode: None,
            ..position("BTCUSDT", PositionSide::Short)
        },
    ]
}

struct Record<'a> {
    name: &'a str,
    directory: &'a Path,
}

impl Visit for Record<'_> {
    type Output = ();
    fn visit<V: Venue + 'static>(self, mut engine: Engine<V>) {
        let store = engine.store_mut();
        let markets = markets();
        store.set_tickers(markets.iter().map(ticker).collect());
        store.set_markets(markets.clone());
        store.set_tickers(markets.iter().map(ticker).collect());
        store.set_settings([(
            0,
            MarketSetting {
                leverage: 10.0,
                margin_type: Some(MarginType::Cross),
                ..MarketSetting::default()
            },
        )]);
        let balance = Balance {
            used: 40.0,
            free: 960.0,
            total: 1_000.0,
            upnl: 40.0,
        };
        store.set_balance(balance.clone());
        store.set_coin_balances(vec![CoinBalance {
            base: "USDT".into(),
            amount: 1_000.0,
            notional: 1_000.0,
        }]);
        store.set_currency_balances(vec![CurrencyBalance {
            currency: "USDT".into(),
            balance,
        }]);
        store.set_orders(orders());
        store.set_positions(positions());
        store.set_latency(12.0);

        // The server's own snapshot path: its frame for apps, the display sections, then the label.
        let frame = safe_cex_native::app_snapshot_frame(&mut engine, NOW);
        let store = engine.store();
        let inputs = Inputs::new("server", self.name, false);
        let frame = Emitter::default().frame(frame, store, &inputs, true);
        let frame = with_account_label(&frame, "Main");
        let rows = serde_json::json!({
            "markets": store.markets(),
            "tickers": store.tickers(),
            "balance": store.balance(),
            "orders": store.orders(),
            "positions": store.public_positions(),
        });
        let file = |extension: &str| self.directory.join(format!("{}.{extension}", self.name));
        std::fs::write(file("scxf"), frame).expect("write the account record");
        std::fs::write(file("json"), rows.to_string()).expect("write the expected rows");
    }
}

/// The published exchange names, from the module that ships them.
fn exchanges() -> impl Iterator<Item = &'static str> {
    include_str!("../../wasm/js/venues.mjs")
        .lines()
        .filter_map(|line| line.trim().strip_suffix(',')?.split_once(": "))
        .filter(|(_, family)| family.starts_with('\'') && family.ends_with('\''))
        .map(|(name, _)| name.trim_matches('\''))
        .filter(|name| name.chars().all(|c| c.is_ascii_lowercase() || c == '-'))
        .filter(|name| supported(name))
}

fn main() {
    let directory = PathBuf::from(std::env::args().nth(1).expect("an output directory"));
    std::fs::create_dir_all(&directory).expect("create the output directory");
    let mut count = 0;
    for name in exchanges() {
        // TxFlow has no production address yet.
        let mut options =
            serde_json::json!({ "publicDataOnly": true, "testnet": name == "txflow" });
        if name == "hyrotrader" {
            options["endpoints"] = serde_json::json!({
                "rest": "https://hyro.test", "publicWs": "wss://hyro.test/public", "privateWs": "wss://hyro.test/private",
            });
        }
        let options: EngineOptions = serde_json::from_value(options).expect("options");
        let record = Record {
            name,
            directory: &directory,
        };
        build(
            name,
            options,
            Some(safe_cex_engine::test_support::seeded_entropy(17)),
            record,
        )
        .unwrap_or_else(|error| panic!("{name}: {}", error.message));
        count += 1;
    }
    println!("{count} account records");
}

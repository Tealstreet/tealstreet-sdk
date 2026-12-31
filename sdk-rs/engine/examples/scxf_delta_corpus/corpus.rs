//! A burst of native UI sections at the mobile torture load (TEAL-329/TEAL-388),
//! one frame per 60 ms flush, sped up `speed` times: every price moves each
//! frame, `speed` orders are replaced, chasers reprice, positions re-sort by PnL,
//! and rows open, close and change shape. `full` is what a client without
//! revision-2 support receives; `delta` is the same stream through
//! `SectionDeltas`, as a negotiated client receives it (TEAL-406).
use safe_cex_engine::store_frame_wire::delta::SectionDeltas;
use safe_cex_engine::store_frame_wire::{Section, append, empty, encode};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy)]
pub struct Load {
    pub orders: usize,
    pub positions: usize,
    pub algos: usize,
}

pub const TORTURE: Load = Load {
    orders: 200,
    positions: 25,
    algos: 20,
};

/// The committed cross-decoder fixture's load: small enough to keep in the repo.
pub const SMALL: Load = Load {
    orders: 10,
    positions: 4,
    algos: 3,
};

pub struct Corpus {
    pub full: Vec<Vec<u8>>,
    pub delta: Vec<Vec<u8>>,
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

const SYMBOLS: usize = 8;
const ACCOUNT: &str = "Render Cost";

/// `frames` frames at `speed` times the 1x market.
pub fn corpus(load: Load, speed: usize, frames: usize) -> Corpus {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ speed as u64);
    let mut prices: Vec<f64> = (0..SYMBOLS).map(|i| 0.0105 * (i + 1) as f64).collect();
    let mut next_order = load.orders;
    let mut orders: Vec<(usize, usize, f64)> = (0..load.orders)
        .map(|i| (i, i % SYMBOLS, 1.0 + (i % 7) as f64 / 100.0))
        .collect();
    let mut positions: Vec<usize> = (0..load.positions).collect();
    let mut next_position = load.positions;
    let mut chasers: Vec<(usize, u32)> = (0..load.algos).map(|i| (i, 0)).collect();
    let mut next_chaser = load.algos;
    let mut deltas = SectionDeltas::new();
    let mut out = Corpus {
        full: Vec::with_capacity(frames),
        delta: Vec::with_capacity(frames),
    };
    for n in 0..frames {
        let time = 1_765_180_800_000.0 + n as f64 * 60.0;
        // Every price moves every frame; a faster market moves further.
        for price in &mut prices {
            *price *= 1.0 + (rng.unit() - 0.5) * 0.002 * speed as f64;
        }
        for _ in 0..speed {
            let at = rng.below(orders.len());
            orders.remove(at);
            orders.push((next_order, rng.below(SYMBOLS), 0.9 + rng.unit() * 0.2));
            next_order += 1;
        }
        if n % (40 / speed.min(40)).max(1) == 0 && !positions.is_empty() {
            positions.remove(rng.below(positions.len()));
            positions.push(next_position);
            next_position += 1;
        }
        for _ in 0..speed {
            let at = rng.below(chasers.len());
            chasers[at].1 += 1;
        }
        if n % 25 == 24 {
            chasers.remove(0);
            chasers.push((next_chaser, 0));
            next_chaser += 1;
        }
        let mut frame = empty(time);
        let mut section = |kind: Section, value: &Value| append(&mut frame, kind, &encode(value));
        if n.is_multiple_of(50) {
            section(
                Section::SocketHealth,
                &json!({"publicHealthy": true, "privateHealthy": n.is_multiple_of(100), "publicInitialized": true, "privateInitialized": true}),
            );
        }
        section(
            Section::ActiveChasers,
            &Value::Array(
                chasers
                    .iter()
                    .map(|&(id, attempts)| chaser(id, attempts, &prices))
                    .collect(),
            ),
        );
        section(Section::ActiveTwaps, &twaps(load, n, time));
        // A BTreeMap by order id, as the host writes it: new ids land mid-table.
        let mut risk: Vec<(String, Value)> = orders
            .iter()
            .map(|&(id, symbol, ratio)| {
                (
                    format!("perf-order-{id}"),
                    risk_row(ratio, prices[symbol], n),
                )
            })
            .collect();
        risk.sort_by(|a, b| a.0.cmp(&b.0));
        section(
            Section::OrdersRisk,
            &Value::Object(risk.into_iter().collect::<Map<_, _>>()),
        );
        let mut rows: Vec<Value> = positions
            .iter()
            .map(|&id| position(id, &prices, time, n))
            .collect();
        rows.sort_by(|a, b| {
            b["unrealizedPnl"]
                .as_f64()
                .partial_cmp(&a["unrealizedPnl"].as_f64())
                .unwrap()
        });
        section(Section::DisplayedPositions, &Value::Array(rows));
        let exposure = prices.iter().sum::<f64>();
        section(
            Section::DisplayedMargin,
            &json!({"longExposure": exposure, "shortExposure": exposure / 2.0, "totalNotional": exposure * 1.5}),
        );
        section(
            Section::BalanceInfo,
            &if n % 90 == 89 {
                Value::Null
            } else {
                json!({"equity": 1000.0 + exposure, "currency": "USDT"})
            },
        );
        let mut owners: Vec<(String, Value)> = Vec::new();
        for (index, &(id, attempts)) in chasers.iter().enumerate() {
            let order = orders[index % orders.len()].0;
            owners.push((
                format!("perf-order-{order}"),
                json!({"isFromChaser": true, "chaserId": format!("perf-chase-{id}"), "chaserAttempts": attempts, "chaserMaxAttempts": 100000}),
            ));
        }
        owners.sort_by(|a, b| a.0.cmp(&b.0));
        owners.dedup_by(|a, b| a.0 == b.0);
        section(
            Section::ManagedOrders,
            &Value::Object(owners.into_iter().collect::<Map<_, _>>()),
        );
        section(
            Section::ActiveGrids,
            &json!([{"id": "perf-grid", "status": "running", "realizedPnl": prices[0], "levels": [{"open": 1.0, "filled": prices[0]}]}]),
        );
        let delta = deltas.rewrite(&frame).expect("native sections");
        out.full.push(frame);
        out.delta.push(delta);
    }
    out
}

fn chaser(id: usize, attempts: u32, prices: &[f64]) -> Value {
    let symbol = id % SYMBOLS;
    let mut row = json!({
        "id": format!("perf-chase-{id}"),
        "symbol": format!("MARKET{symbol}USDT"),
        "size": 0.01,
        "side": if id % 2 == 1 { "sell" } else { "buy" },
        "attempts": attempts,
        "maxAttempts": 100000,
        "limitPrice": prices[symbol],
        "currentOrderIds": [format!("perf-order-{id}")],
        "isStopped": false,
    });
    // A field that comes and goes changes the row's key order.
    if attempts % 3 == 1 {
        row.as_object_mut().unwrap().remove("limitPrice");
        row["limitPrice"] = json!(prices[symbol]);
    }
    row
}

fn twaps(load: Load, n: usize, time: f64) -> Value {
    Value::Array(
        (0..load.algos)
            .map(|i| {
                json!({
                    "id": format!("perf-twap-{i}"),
                    "accountName": ACCOUNT,
                    "symbol": "1000PEPEUSDT",
                    "size": 0.1,
                    "side": if i % 2 == 1 { "sell" } else { "buy" },
                    "status": "running",
                    "ordersExecuted": (n + i) / 10 % 100,
                    "ordersCount": 100,
                    "ordersSizes": [0.001, 0.001],
                    "duration": 10,
                    "nextOrderAt": time - time % 600.0 + 600.0,
                    "state": {"currentOrderIds": [format!("perf-order-{i}")]},
                })
            })
            .collect(),
    )
}

/// An order's risk legs: an array without ids, so it patches by index.
fn risk_row(ratio: f64, price: f64, n: usize) -> Value {
    let level = price * ratio;
    let mut legs = vec![
        json!({"orderPnl": (level - price) * 0.001, "positionSize": 0.01, "fee": level * 0.000001, "isLookingLikeAFullStop": false}),
    ];
    if n % 20 < 10 && ratio > 1.05 {
        legs.push(json!({"orderPnl": (level - price) * 0.002, "positionSize": 0.02, "fee": level * 0.000002, "isLookingLikeAFullStop": true}));
    }
    Value::Array(legs)
}

fn position(id: usize, prices: &[f64], time: f64, n: usize) -> Value {
    let symbol = id % SYMBOLS;
    let entry = 0.0105 * (symbol + 1) as f64;
    let sign = if id % 2 == 1 { -1.0 } else { 1.0 };
    json!({
        "id": format!("perf-position-{id}"),
        "symbol": format!("MARKET{symbol}USDT"),
        "side": if id % 2 == 1 { "short" } else { "long" },
        "contracts": 0.01 * (id % 5 + 1) as f64,
        "entryPrice": entry,
        "notional": prices[symbol] * 0.01,
        "unrealizedPnl": (prices[symbol] - entry) * 0.01 * sign,
        "realizedPnl": 0,
        "leverage": 10,
        "marginType": "cross",
        "marginSize": prices[symbol] * 0.001,
        "liquidationPrice": if n.is_multiple_of(30) { Value::Null } else { json!(entry * 0.5) },
        "lastUpdate": time,
        "account": ACCOUNT,
        "exchangeName": "bybit",
        "hasFullStop": true,
        "hasFullTP": id.is_multiple_of(3),
        "hasActiveChaser": true,
        "hasActiveTWAP": true,
    })
}

/// u32 count, then per frame u32 + full frame, u32 + delta frame.
pub fn write(corpus: &Corpus) -> Vec<u8> {
    let mut out = (corpus.full.len() as u32).to_le_bytes().to_vec();
    for (full, delta) in corpus.full.iter().zip(&corpus.delta) {
        out.extend_from_slice(&(full.len() as u32).to_le_bytes());
        out.extend_from_slice(full);
        out.extend_from_slice(&(delta.len() as u32).to_le_bytes());
        out.extend_from_slice(delta);
    }
    out
}

//! Complete, bounded observations of an owner's existing DELEGATED algo hosts.
use crate::{accounts::Registry, algos::AlgoInput, live_algo::Activities};
use safe_cex_algos::AlgoStore;
use safe_cex_engine::order_minimum::OrderMinimum;
use serde::Serialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;

#[path = "live_algos_precision.rs"]
mod precision;
use precision::{CoinSize, decimals};

#[derive(Serialize)]
pub struct Rows {
    algos: Vec<Value>,
    total: usize,
}

fn printable(value: &Value, max: usize) -> bool {
    value.as_str().is_some_and(|text| {
        !text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control)
    })
}

/// How `market`'s order sizes read in its coin. An inverse size takes one price for the target
/// and the fill alike: the mark, as positions do, else the last price, else the job's average.
fn coin_size(
    store: &AlgoStore,
    market: &safe_cex_engine::model::Market,
    average: Option<f64>,
) -> Option<CoinSize> {
    let minimum = store
        .order_minimums
        .get(&market.symbol)
        .map_or_else(|| OrderMinimum::of_market(market), |known| known.limit);
    let ticker = store.tickers.get(&market.symbol);
    let price = [ticker.map(|t| t.mark), ticker.map(|t| t.last), average]
        .into_iter()
        .flatten()
        .find(|price| price.is_finite() && *price > 0.0);
    CoinSize::of(market, minimum, price)
}

/// Sizes leave here in the market's coin: jobs keep them in order units, which are contracts
/// on some venues, while the card's other sizes are coins (TEAL-1388).
pub(crate) fn rows(activities: &Activities, store: &AlgoStore) -> Option<Rows> {
    let mut algos = Vec::new();
    for row in activities.active_rows()? {
        // Idle TWAPs have never started; they are not running jobs.
        if row["status"] == "idle" {
            continue;
        }
        let exec = row["algoType"] == "exec";
        let finite = |value: &Value| value.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0);
        if !printable(&row["jobId"], 128)
            || !printable(&row["symbol"], 64)
            || !matches!(row["algoType"].as_str(), Some("chaser" | "twap" | "exec"))
            || !matches!(row["status"].as_str(), Some("running" | "paused"))
            || !(matches!(row["side"].as_str(), Some("buy" | "sell"))
                || exec && row["side"] == "none")
            || !finite(&row["target"])
            || !exec && row["target"].as_f64()? == 0.0
        {
            return None;
        }
        let (price_decimals, size) = if exec {
            (0, None)
        } else {
            if !store.loaded.is_some_and(|loaded| loaded.markets) {
                return None;
            }
            let market = store.markets.get(row["symbol"].as_str()?)?;
            (
                decimals(market.precision.price)?,
                Some(coin_size(store, market, row["averagePrice"].as_f64())?),
            )
        };
        let coins = |value: &Value| match (&size, value.as_f64()) {
            (Some(size), Some(units)) => json!(size.coins(units)),
            _ => value.clone(),
        };
        let mut value = json!({
            "jobId":row["jobId"], "algoType":row["algoType"], "symbol":row["symbol"],
            "side":row["side"], "status":row["status"], "target":coins(&row["target"]),
            "filled": if finite(&row["filled"]) { coins(&row["filled"]) } else { Value::Null },
            "averagePrice": if finite(&row["averagePrice"]) { row["averagePrice"].clone() } else { Value::Null },
            "priceDecimals":price_decimals, "sizeDecimals":size.map_or(0, |size| size.decimals),
        });
        if exec {
            let completed = row["completedSteps"].as_u64()?;
            let total = row["totalSteps"].as_u64()?;
            let symbol = row["currentStepSymbol"].as_str()?;
            if completed > total
                || total > 9_007_199_254_740_991
                || symbol.chars().count() > 64
                || symbol.chars().any(char::is_control)
                || !matches!(
                    row["currentStepSide"].as_str(),
                    Some("buy" | "sell" | "none")
                )
            {
                return None;
            }
            for field in [
                "completedSteps",
                "totalSteps",
                "currentStepSymbol",
                "currentStepSide",
            ] {
                value[field] = row[field].clone();
            }
        }
        algos.push(value);
    }
    algos.sort_by(|a, b| {
        a["jobId"]
            .as_str()
            .unwrap()
            .cmp(b["jobId"].as_str().unwrap())
    });
    let total = algos.len();
    algos.truncate(2);
    Some(Rows { algos, total })
}

pub(crate) async fn read(registry: Arc<Registry>, user: String) -> Value {
    tokio::time::timeout(Duration::from_secs(1), read_complete(registry, user))
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({"status":"unavailable"}))
}

async fn read_complete(registry: Arc<Registry>, user: String) -> Option<Value> {
    let observed_at = crate::accounts::now_ms();
    let lease = lease_revision(&registry, &user)?;
    let snapshot = registry.live_algo_accounts(&user)?;
    // Queue all reads before awaiting any host; a slow account cannot hide another's failure.
    let mut pending = Vec::new();
    for account in &snapshot.accounts {
        let (reply, receiver) = oneshot::channel();
        account
            .algos
            .as_ref()?
            .send(AlgoInput::ActivitySnapshot { reply })
            .ok()?;
        pending.push((account, receiver));
    }
    let mut accounts = Vec::new();
    for (account, receiver) in pending {
        let rows = receiver.await.ok()??;
        accounts.push(json!({
            "accountId":account.registry_name(), "exchange":account.venue,
            "accountName":account.name, "algos":rows.algos, "total":rows.total,
        }));
    }
    if !snapshot.unchanged(&registry) || lease_revision(&registry, &user)? != lease {
        return None;
    }
    let answer = json!({"status":"algos", "accounts":accounts, "observedAt":observed_at, "ownerEpoch":lease.0});
    (serde_json::to_vec(&answer).ok()?.len() <= 64 * 1024).then_some(answer)
}

fn lease_revision(registry: &Registry, user: &str) -> Option<(Option<u64>, u64)> {
    let Some(lease) = registry.router_leases.lookup(user) else {
        return Some((None, 0));
    };
    let status = lease.status();
    (!status.fenced).then_some((status.owner_epoch, status.generation))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec(id: &str) -> Value {
        json!({"jobId":id,"algoType":"exec","symbol":"EXEC","side":"none",
            "status":"running","target":0,"filled":null,"averagePrice":null,
            "completedSteps":0,"totalSteps":2,"currentStepSymbol":"","currentStepSide":"none"})
    }

    #[test]
    fn complete_membership_is_sorted_bounded_and_terminal_rows_leave() {
        let mut activities = Activities::default();
        for id in ["c", "b", "a"] {
            activities.observe("algo:activity", &exec(id).to_string());
        }
        let answer = rows(&activities, &AlgoStore::default()).unwrap();
        assert_eq!(answer.total, 3);
        assert_eq!(answer.algos.len(), 2);
        assert_eq!(answer.algos[0]["jobId"], "a");
        assert!(answer.algos[0]["filled"].is_null());
        let mut ended = exec("a");
        ended["status"] = json!("completed");
        activities.observe("algo:activity", &ended.to_string());
        let answer = rows(&activities, &AlgoStore::default()).unwrap();
        assert_eq!(answer.total, 2);
        assert_eq!(answer.algos[0]["jobId"], "b");
        activities.observe("algo:activity", &exec("a").to_string());
        assert_eq!(rows(&activities, &AlgoStore::default()).unwrap().total, 2);
        activities.invalidate();
        assert!(rows(&activities, &AlgoStore::default()).is_none());
    }

    #[test]
    fn job_order_uses_native_unicode_scalar_order() {
        let mut activities = Activities::default();
        for id in ["😀", "\u{e000}"] {
            activities.observe("algo:activity", &exec(id).to_string());
        }
        let answer = rows(&activities, &AlgoStore::default()).unwrap();
        assert_eq!(answer.algos[0]["jobId"], "\u{e000}");
        assert_eq!(answer.algos[1]["jobId"], "😀");
    }

    #[test]
    fn one_invalid_active_row_invalidates_the_complete_answer() {
        let mut activities = Activities::default();
        let mut invalid = exec("a");
        invalid["totalSteps"] = json!(-1);
        activities.observe("algo:activity", &invalid.to_string());
        assert!(rows(&activities, &AlgoStore::default()).is_none());
        assert_eq!(
            rows(&Activities::default(), &AlgoStore::default())
                .unwrap()
                .total,
            0
        );
    }

    #[test]
    fn evicted_live_jobs_never_prove_a_smaller_complete_total() {
        let mut activities = Activities::default();
        for n in 0..513 {
            activities.observe("algo:activity", &exec(&format!("job-{n:03}")).to_string());
        }
        activities.update(json!([]), json!([]), &[]);
        assert!(rows(&activities, &AlgoStore::default()).is_none());
    }

    #[test]
    fn a_quiet_exec_is_observed_without_aging_it_out() {
        let mut activities = Activities::default();
        let mut quiet = exec("quiet");
        quiet["updatedAt"] = json!(0);
        activities.observe("algo:activity", &quiet.to_string());
        activities.update(json!([]), json!([]), &[]);
        assert_eq!(rows(&activities, &AlgoStore::default()).unwrap().total, 1);
    }

    #[test]
    fn chase_rows_use_market_steps_and_leave_when_missing_or_stopped() {
        let mut store = AlgoStore {
            loaded: Some(safe_cex_engine::model::Loaded {
                markets: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let market = serde_json::from_value(json!({"id":"BTCUSDT","symbol":"BTCUSDT",
            "base":"BTC","quote":"USDT","active":true,"contractSize":100,
            "precision":{"amount":0.001,"price":0.25},
            "limits":{"amount":{"min":0,"max":1000},"leverage":{"min":1,"max":100}}}))
        .unwrap();
        store.markets.insert("BTCUSDT".into(), market);
        let mut activities = Activities::default();
        let chase = json!({"id":"c","symbol":"BTCUSDT","side":"buy","size":0.04,"filled":0.02});
        activities.update(json!([chase.clone()]), json!([]), &[]);
        let answer = rows(&activities, &store).unwrap();
        assert_eq!(answer.total, 1);
        assert_eq!(answer.algos[0]["sizeDecimals"], 3);
        assert_eq!(answer.algos[0]["priceDecimals"], 2);
        assert_eq!(answer.algos[0]["target"], 0.04);
        activities.update(json!([]), json!([]), &[]);
        assert_eq!(rows(&activities, &store).unwrap().total, 0);
        let mut stopped = chase;
        stopped["isStopped"] = json!(true);
        activities.update(json!([stopped]), json!([]), &[]);
        assert_eq!(rows(&activities, &store).unwrap().total, 0);
    }

    use safe_cex_engine::model::{Market, Ticker};
    use safe_cex_engine::order_minimum::OrderMinimums;

    fn market(contract: Value, step: f64, inverse: bool) -> Market {
        serde_json::from_value(json!({"id":"M","symbol":"M","base":"COIN","quote":"USD",
            "active":true,"contractSize":contract,"isInverse":inverse,
            "precision":{"amount":step,"price":0.1},
            "limits":{"amount":{"min":0,"max":1000000},"leverage":{"min":1,"max":100}}}))
        .unwrap()
    }

    /// `[target, filled, sizeDecimals]` of a chase and a TWAP of `size` order units.
    fn shown(
        market: Market,
        minimum: fn(&Market) -> OrderMinimum,
        prices: Option<(f64, f64)>,
        size: f64,
        filled: f64,
    ) -> Option<[f64; 3]> {
        let mut store = AlgoStore {
            loaded: Some(safe_cex_engine::model::Loaded {
                markets: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let minimum = minimum(&market);
        store.order_minimums.insert(
            "M".into(),
            OrderMinimums {
                symbol: "M".into(),
                limit: minimum,
                market: minimum,
            },
        );
        store.markets.insert("M".into(), market);
        if let Some((mark, last)) = prices {
            let ticker = Ticker {
                id: "M".into(),
                symbol: "M".into(),
                bid: last,
                ask: last,
                last,
                mark,
                index: last,
                mid_price: None,
                percentage: 0.0,
                open_interest: 0.0,
                funding_rate: 0.0,
                funding_time: 0.0,
                volume: 0.0,
                quote_volume: 0.0,
            };
            store.tickers.insert("M".into(), ticker);
        }
        let mut activities = Activities::default();
        let job = |id: &str| json!({"id":id,"symbol":"M","side":"buy","size":size,"filled":filled,"status":"running"});
        activities.update(json!([job("a")]), json!([job("b")]), &[]);
        let answer = rows(&activities, &store)?;
        assert_eq!(answer.total, 2);
        let read = |row: &Value| {
            ["target", "filled", "sizeDecimals"].map(|key| row[key].as_f64().unwrap())
        };
        assert_eq!(answer.algos[0]["algoType"], "chaser");
        assert_eq!(answer.algos[1]["algoType"], "twap");
        assert_eq!(read(&answer.algos[0]), read(&answer.algos[1]));
        Some(read(&answer.algos[0]))
    }

    #[test]
    fn contract_sizes_read_in_the_coin_with_the_coins_decimals() {
        // KuCoin and BloFin style: 0.001 of the coin a contract.
        let small = market(json!(0.001), 1.0, false);
        assert_eq!(
            shown(small, OrderMinimum::of_contract_market, None, 7.0, 3.0),
            Some([0.007, 0.003, 3.0])
        );
        // OKX DOGE style: 1000 coins a contract, sold in hundredths of one.
        let large = market(json!(1000), 0.01, false);
        assert_eq!(
            shown(large, OrderMinimum::in_contracts, None, 2.53, 0.01),
            Some([2530.0, 10.0, 0.0])
        );
        // MEXC style: the published step is already in the coin, the order is not.
        let scaled = market(json!(0.0001), 0.0001, false);
        assert_eq!(
            shown(scaled, OrderMinimum::scaled_to_contracts, None, 60.0, 10.0),
            Some([0.006, 0.001, 4.0])
        );
    }

    #[test]
    fn coin_sizes_do_not_change_whatever_the_contract_size() {
        // Bitrue publishes a contract size, but its orders are in the coin.
        for contract in [Value::Null, json!(1), json!(0.0001)] {
            assert_eq!(
                shown(
                    market(contract, 0.001, false),
                    OrderMinimum::of_market,
                    None,
                    0.04,
                    0.02
                ),
                Some([0.04, 0.02, 3.0])
            );
        }
    }

    #[test]
    fn inverse_sizes_read_in_the_coin_at_one_price() {
        let bybit = || market(Value::Null, 1.0, true);
        let of = OrderMinimum::of_market;
        // 1000 USD at a mark of 50000; one USD is 0.00002, so five decimals show it.
        assert_eq!(
            shown(bybit(), of, Some((50_000.0, 40_000.0)), 1000.0, 250.0),
            Some([0.02, 0.005, 5.0])
        );
        assert_eq!(
            shown(bybit(), of, Some((0.0, 40_000.0)), 1000.0, 0.0),
            Some([0.025, 0.0, 5.0])
        );
        // OKX style: 100 USD a contract.
        assert_eq!(
            shown(
                market(json!(100), 1.0, true),
                OrderMinimum::in_contracts,
                Some((50_000.0, 50_000.0)),
                10.0,
                1.0
            ),
            Some([0.02, 0.002, 3.0])
        );
        // Without a price the coin amount is unknown, and contracts must not pass for it.
        assert_eq!(shown(bybit(), of, None, 1000.0, 0.0), None);
    }
}

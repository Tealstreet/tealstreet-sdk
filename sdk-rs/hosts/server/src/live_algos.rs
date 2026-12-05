//! Complete, bounded observations of an owner's existing DELEGATED algo hosts.
use crate::{accounts::Registry, algos::AlgoInput, live_algo::Activities};
use safe_cex_algos::AlgoStore;
use serde::Serialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;

#[derive(Serialize)]
pub struct Rows {
    algos: Vec<Value>,
    total: usize,
}

/// Display precision comes from the placement-unit market step, never its contract multiplier.
fn decimals(step: f64) -> Option<u32> {
    if !step.is_finite() || step <= 0.0 {
        return None;
    }
    for digits in 0..=12 {
        let scaled = step * 10_f64.powi(digits);
        if scaled.round() >= 1.0 && (scaled - scaled.round()).abs() <= 1e-8 * scaled.abs() {
            return Some(digits as u32);
        }
    }
    None
}

fn printable(value: &Value, max: usize) -> bool {
    value.as_str().is_some_and(|text| {
        !text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control)
    })
}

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
        let (price_decimals, size_decimals) = if exec {
            (0, 0)
        } else {
            if !store.loaded.is_some_and(|loaded| loaded.markets) {
                return None;
            }
            let market = store.markets.get(row["symbol"].as_str()?)?;
            (
                decimals(market.precision.price)?,
                decimals(market.precision.amount)?,
            )
        };
        let mut value = json!({
            "jobId":row["jobId"], "algoType":row["algoType"], "symbol":row["symbol"],
            "side":row["side"], "status":row["status"], "target":row["target"],
            "filled": if finite(&row["filled"]) { row["filled"].clone() } else { Value::Null },
            "averagePrice": if finite(&row["averagePrice"]) { row["averagePrice"].clone() } else { Value::Null },
            "priceDecimals":price_decimals, "sizeDecimals":size_decimals,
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
            .encode_utf16()
            .cmp(b["jobId"].as_str().unwrap().encode_utf16())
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

    #[test]
    fn placement_precision_preserves_fractional_steps() {
        assert_eq!(decimals(0.25), Some(2));
        assert_eq!(decimals(0.00001), Some(5));
        assert_eq!(decimals(0.000000001), Some(9));
        assert_eq!(decimals(100.0), Some(0));
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(decimals(invalid), None);
        }
    }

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
}

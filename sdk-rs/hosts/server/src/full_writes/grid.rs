//! The closed payloads of the typed `grid:*` ops. This checks shapes alone: the planner decides
//! which numbers make a grid, because only its refusals tell the trader what to change.
use super::{nonnegative, only, text};
use serde_json::Value;

const RANGE: [&str; 7] = [
    "side", "lower", "upper", "levels", "spacing", "size", "maxLoss",
];
/// As many grids as `twap:state` takes TWAPs.
const RESTORED_MAX: usize = 32;

pub(super) fn valid(op: &str, data: &Value) -> bool {
    match op {
        "grid:plan" => {
            only(data, &with_range(&["requestId", "symbol"]))
                && named(data, "requestId")
                && named(data, "symbol")
                && range(data)
        }
        "grid:start" => {
            only(
                data,
                &with_range(&[
                    "id",
                    "symbol",
                    "reanchor",
                    "onDuration",
                    "durationMs",
                    "plan",
                ]),
            ) && named(data, "id")
                && named(data, "symbol")
                && range(data)
                && settings(data, false)
                && plan(&data["plan"])
        }
        "grid:update" => {
            let has = |field: &str| data.get(field).is_some();
            only(
                data,
                &[
                    "id",
                    "reanchor",
                    "onDuration",
                    "durationMs",
                    "range",
                    "plan",
                ],
            ) && named(data, "id")
                && ["reanchor", "onDuration", "durationMs", "range"]
                    .into_iter()
                    .any(has)
                && settings(data, true)
                // A new range is confirmed as a start is, on the plan the trader saw.
                && has("range") == has("plan")
                && (!has("range")
                    || only(&data["range"], &RANGE) && range(&data["range"]) && plan(&data["plan"]))
        }
        "grid:pause" | "grid:resume" => only(data, &["id"]) && named(data, "id"),
        // Never assumed: one of the two closes the trader's position.
        "grid:stop" => {
            only(data, &["id", "close"]) && named(data, "id") && data["close"].is_boolean()
        }
        "grid:state" => data.as_array().is_some_and(|rows| {
            !rows.is_empty() && rows.len() <= RESTORED_MAX && rows.iter().all(restored)
        }),
        _ => false,
    }
}

fn with_range(fields: &[&'static str]) -> Vec<&'static str> {
    [fields, &RANGE].concat()
}

fn named(data: &Value, field: &str) -> bool {
    data[field].as_str().is_some_and(text)
}

fn range(data: &Value) -> bool {
    matches!(data["side"].as_str(), Some("long" | "short"))
        && matches!(data["spacing"].as_str(), Some("arithmetic" | "geometric"))
        && data["levels"]
            .as_u64()
            .is_some_and(|count| count <= u32::MAX.into())
        && ["lower", "upper", "size", "maxLoss"]
            .into_iter()
            .all(|field| nonnegative(&data[field]))
}

/// `removable`: an update may take the duration away with a null.
fn settings(data: &Value, removable: bool) -> bool {
    data.get("reanchor").is_none_or(Value::is_boolean)
        && data
            .get("onDuration")
            .is_none_or(|v| matches!(v.as_str(), Some("keep" | "close")))
        && data
            .get("durationMs")
            .is_none_or(|v| nonnegative(v) || removable && v.is_null())
}

fn plan(plan: &Value) -> bool {
    only(
        plan,
        &[
            "levels",
            "levelSize",
            "notional",
            "stopPrice",
            "liquidationPrice",
        ],
    ) && plan["levels"].as_array().is_some_and(|levels| {
        !levels.is_empty()
            && levels.len() <= safe_cex_algo_grid::MAX_GRID_LEVELS as usize
            && levels.iter().all(|level| {
                only(level, &["open", "close"])
                    && nonnegative(&level["open"])
                    && nonnegative(&level["close"])
            })
    }) && ["levelSize", "notional", "stopPrice"]
        .into_iter()
        .all(|field| nonnegative(&plan[field]))
        // Null when no price liquidates the grid.
        && plan
            .get("liquidationPrice")
            .is_some_and(|v| v.is_null() || nonnegative(v))
}

/// What a client keeps of an `activeGrids` row. Only the server that takes it up reads `packed`.
fn restored(row: &Value) -> bool {
    only(row, &["id", "symbol", "status", "saved"])
        && named(row, "id")
        && named(row, "symbol")
        && matches!(
            row["status"].as_str(),
            Some("running" | "paused" | "stopping" | "stopped")
        )
        && only(&row["saved"], &["revision", "packed"])
        && row["saved"]["revision"]
            .as_u64()
            .is_some_and(|revision| revision <= u32::MAX.into())
        && row["saved"]["packed"]
            .as_str()
            .is_some_and(|packed| !packed.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cases() -> Vec<(String, Value)> {
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../tests/data/delegated-full-writes-v1.json"
        ))
        .unwrap();
        cases
            .into_iter()
            .map(|case| case["action"].clone())
            .filter_map(|action| Some((action["op"].as_str()?.to_owned(), action["data"].clone())))
            .filter(|(op, _)| op.starts_with("grid:"))
            .collect()
    }

    #[test]
    fn every_grid_op_has_a_shared_case_and_no_field_can_be_added_or_dropped() {
        let cases = cases();
        for op in safe_cex_algo_grid::factory::GRID_OPS {
            assert!(cases.iter().any(|(case, _)| case == op), "{op}");
        }
        for (op, data) in cases {
            assert!(valid(&op, &data), "{op}: {data}");
            let rows = data.is_array();
            let row = if rows { &data[0] } else { &data };
            let check = |changed: Value| valid(&op, &if rows { json!([changed]) } else { changed });
            let mut added = row.clone();
            added["future"] = json!(true);
            assert!(!check(added), "{op} took a field it does not know");
            for field in row.as_object().unwrap().keys() {
                let mut wrong = row.clone();
                wrong[field] = json!({"future": true});
                assert!(!check(wrong), "{op}.{field} took any value");
                if ["reanchor", "onDuration", "durationMs"].contains(&field.as_str()) {
                    continue;
                }
                let mut dropped = row.clone();
                dropped.as_object_mut().unwrap().remove(field);
                assert!(!check(dropped), "{op} went without {field}");
            }
        }
    }

    #[test]
    fn a_grid_payload_is_held_to_its_values() {
        let case = |op: &str| cases().into_iter().find(|(it, _)| it == op).unwrap().1;
        for (op, path, value) in [
            ("grid:plan", "/levels", json!(2.5)),
            ("grid:plan", "/side", json!("neutral")),
            ("grid:plan", "/spacing", json!("other")),
            ("grid:plan", "/size", json!(-1)),
            ("grid:plan", "/maxLoss", json!("200")),
            ("grid:plan", "/requestId", json!("")),
            ("grid:start", "/plan/levels", json!([])),
            ("grid:start", "/plan/levels/0/future", json!(1)),
            ("grid:start", "/plan/stopPrice", Value::Null),
            ("grid:start", "/durationMs", Value::Null),
            ("grid:start", "/onDuration", json!("sell")),
            ("grid:update", "/range/symbol", json!("ETH")),
            ("grid:stop", "/close", Value::Null),
            ("grid:state", "/0/status", json!("resuming")),
            ("grid:state", "/0/saved/levels", json!([])),
            ("grid:state", "/0/saved/revision", json!(-1)),
        ] {
            let mut data = case(op);
            let (parent, field) = path.rsplit_once('/').unwrap();
            data.pointer_mut(parent).unwrap()[field] = value;
            assert!(!valid(op, &data), "{op} {path}");
        }
        let mut data = case("grid:update");
        data["durationMs"] = Value::Null;
        assert!(valid("grid:update", &data), "a null removes the duration");
        assert!(
            !valid("grid:update", &json!({"id": "g"})),
            "changes nothing"
        );
        assert!(!valid("grid:state", &json!([])));
        let row = case("grid:state")[0].clone();
        assert!(!valid("grid:state", &json!(vec![row; RESTORED_MAX + 1])));
    }
}

//! TS: autoStopOwnedRecord.ts. Auto stop loss's synced ownership record (TEAL-645): account -> venue
//! id -> epoch ms per map, so two sessions' records merge as a set and the later word on an id wins.

use std::collections::BTreeMap;

use safe_cex_num::{js_number_string, math_max, math_min};
use serde_json::Value;

use crate::core::js_comparator_order;

/// account -> id -> epoch ms. `BTreeMap` where TS keeps insertion order; no reader observes it.
pub type OwnedTimes = BTreeMap<String, BTreeMap<String, f64>>;

/// TS: EnforcedRiskAutoStopOwned.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutoStopOwned {
    /// Stops auto stop loss placed, or took over from the build before this record.
    pub ids: Option<OwnedTimes>,
    /// Stops the trader put in a slot auto stop loss held.
    pub disowned: Option<OwnedTimes>,
    /// Entries sent carrying auto stop loss's stop.
    pub entries: Option<OwnedTimes>,
    /// `symbol|side|trigger` of an own entry's stop where it becomes the Full slot (HyroTrader).
    pub legs: Option<OwnedTimes>,
    pub adopted: Option<BTreeMap<String, bool>>,
    pub adopt_from: Option<f64>,
    pub fresh: bool,
}

/// TS: the four `MAPS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnedMap {
    Ids,
    Disowned,
    Entries,
    Legs,
}

const MAPS: [OwnedMap; 4] = [
    OwnedMap::Ids,
    OwnedMap::Disowned,
    OwnedMap::Entries,
    OwnedMap::Legs,
];

/// TS: MAX_RECORDED_PER_ACCOUNT.
pub const MAX_RECORDED_PER_ACCOUNT: usize = 200;

impl OwnedMap {
    fn key(self) -> &'static str {
        match self {
            OwnedMap::Ids => "ids",
            OwnedMap::Disowned => "disowned",
            OwnedMap::Entries => "entries",
            OwnedMap::Legs => "legs",
        }
    }
}

impl AutoStopOwned {
    pub fn map(&self, map: OwnedMap) -> Option<&OwnedTimes> {
        match map {
            OwnedMap::Ids => self.ids.as_ref(),
            OwnedMap::Disowned => self.disowned.as_ref(),
            OwnedMap::Entries => self.entries.as_ref(),
            OwnedMap::Legs => self.legs.as_ref(),
        }
    }

    fn map_mut(&mut self, map: OwnedMap) -> &mut Option<OwnedTimes> {
        match map {
            OwnedMap::Ids => &mut self.ids,
            OwnedMap::Disowned => &mut self.disowned,
            OwnedMap::Entries => &mut self.entries,
            OwnedMap::Legs => &mut self.legs,
        }
    }

    /// The record as JSON, as TS stores it (absent members omitted).
    pub fn to_json(&self) -> Value {
        let mut out = serde_json::Map::new();
        for map in MAPS {
            if let Some(times) = self.map(map) {
                out.insert(
                    map.key().into(),
                    serde_json::to_value(times).unwrap_or_default(),
                );
            }
        }
        if let Some(adopted) = &self.adopted {
            out.insert(
                "adopted".into(),
                serde_json::to_value(adopted).unwrap_or_default(),
            );
        }
        if let Some(at) = self.adopt_from {
            out.insert("adoptFrom".into(), serde_json::json!(at));
        }
        if self.fresh {
            out.insert("fresh".into(), Value::Bool(true));
        }
        Value::Object(out)
    }
}

/// TS: accountTimes. One account's ids from stored JSON; a list (the first shape) reads as time 0.
fn account_times(value: Option<&Value>) -> BTreeMap<String, f64> {
    match value {
        Some(Value::Array(list)) => list.iter().map(|id| (js_string(id), 0.0)).collect(),
        Some(Value::Object(times)) => times
            .iter()
            .filter_map(|(id, at)| {
                at.as_f64()
                    .filter(|at| at.is_finite())
                    .map(|at| (id.clone(), at))
            })
            .collect(),
        _ => BTreeMap::new(),
    }
}

/// `String(value)` of a JSON array element.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.as_f64().map_or_else(String::new, js_number_string),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".into(),
        Value::Array(items) => items.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// TS: newest. The newest `MAX_RECORDED_PER_ACCOUNT`, ties by id.
fn newest(times: BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    if times.len() <= MAX_RECORDED_PER_ACCOUNT {
        return times;
    }
    let mut entries: Vec<(String, f64)> = times.into_iter().collect();
    entries.sort_by(|(a, x), (b, y)| {
        let by_time = y - x;
        if by_time != 0.0 && !by_time.is_nan() {
            js_comparator_order(by_time)
        } else {
            a.cmp(b)
        }
    });
    entries.truncate(MAX_RECORDED_PER_ACCOUNT);
    entries.into_iter().collect()
}

/// TS: mergeMaps, over two already-normalised maps.
fn merge_maps(a: Option<&OwnedTimes>, b: Option<&OwnedTimes>) -> Option<OwnedTimes> {
    let empty = OwnedTimes::new();
    let (a, b) = (a.unwrap_or(&empty), b.unwrap_or(&empty));
    let mut out = OwnedTimes::new();
    for account in a.keys().chain(b.keys()) {
        if out.contains_key(account) {
            continue;
        }
        let mut merged = a.get(account).cloned().unwrap_or_default();
        for (id, at) in b.get(account).into_iter().flatten() {
            let held = merged.get(id).copied().unwrap_or(f64::NEG_INFINITY);
            merged.insert(id.clone(), math_max(held, *at));
        }
        if !merged.is_empty() {
            out.insert(account.clone(), newest(merged));
        }
    }
    (!out.is_empty()).then_some(out)
}

/// TS: readAutoStopOwned. The record as stored, normalised; anything unreadable is empty.
pub fn read_auto_stop_owned(value: &Value) -> AutoStopOwned {
    read_auto_stop_owned_for(value, None)
}

pub(super) fn read_auto_stop_owned_for(value: &Value, account: Option<&str>) -> AutoStopOwned {
    let Some(record) = value.as_object() else {
        return AutoStopOwned::default();
    };
    let mut out = AutoStopOwned::default();
    for map in MAPS {
        let Some(accounts) = record.get(map.key()).and_then(Value::as_object) else {
            continue;
        };
        let mut times = OwnedTimes::new();
        for (name, value) in accounts
            .iter()
            .filter(|(name, _)| account.is_none_or(|only| name.as_str() == only))
        {
            let ids = newest(account_times(Some(value)));
            if !ids.is_empty() {
                times.insert(name.clone(), ids);
            }
        }
        if !times.is_empty() {
            *out.map_mut(map) = Some(times);
        }
    }
    if let Some(adopted) = record.get("adopted").and_then(Value::as_object) {
        let accounts: BTreeMap<String, bool> = adopted
            .iter()
            .filter(|(name, flag)| {
                **flag == Value::Bool(true) && account.is_none_or(|only| name.as_str() == only)
            })
            .map(|(account, _)| (account.clone(), true))
            .collect();
        if !accounts.is_empty() {
            out.adopted = Some(accounts);
        }
    }
    out.adopt_from = record
        .get("adoptFrom")
        .and_then(Value::as_f64)
        .filter(|at| at.is_finite());
    out.fresh = record.get("fresh") == Some(&Value::Bool(true));
    out
}

/// TS: mergeAutoStopOwned. Every id at its latest time, `adopted` and `fresh` as either holds them,
/// the earliest `adoptFrom`; `None` when both are empty.
pub fn merge_auto_stop_owned(a: &AutoStopOwned, b: &AutoStopOwned) -> Option<AutoStopOwned> {
    let mut out = AutoStopOwned::default();
    for map in MAPS {
        *out.map_mut(map) = merge_maps(a.map(map), b.map(map));
    }
    let adopted: BTreeMap<String, bool> = a
        .adopted
        .iter()
        .chain(b.adopted.iter())
        .flat_map(|accounts| accounts.iter().filter(|(_, flag)| **flag))
        .map(|(account, _)| (account.clone(), true))
        .collect();
    if !adopted.is_empty() {
        out.adopted = Some(adopted);
    }
    out.adopt_from = match (a.adopt_from, b.adopt_from) {
        (Some(x), Some(y)) => Some(math_min(x, y)),
        (x, y) => x.or(y),
    };
    out.fresh = a.fresh || b.fresh;
    (out != AutoStopOwned::default()).then_some(out)
}

/// TS: recordedAt. When `map` last recorded `id` on `account`: ids are unique only within an account.
pub fn recorded_at(record: &AutoStopOwned, map: OwnedMap, account: &str, id: &str) -> Option<f64> {
    record.map(map)?.get(account)?.get(id).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // TS: autoStopOwnedRecord merge rules (CHANGES of 2b52101e, defect 1): later word wins, set union.
    #[test]
    fn merges_as_a_set_with_the_later_word_winning() {
        let a = read_auto_stop_owned(&json!({
            "ids": { "acc": { "1": 5, "2": 9 } },
            "disowned": { "acc": ["1"] },
            "adopted": { "acc": true, "x": false },
            "adoptFrom": 10,
        }));
        let b = read_auto_stop_owned(&json!({
            "ids": { "acc": { "1": 7 }, "other": { "3": 1 } },
            "adoptFrom": 4,
            "fresh": true,
        }));
        let merged = merge_auto_stop_owned(&a, &b).unwrap();
        assert_eq!(recorded_at(&merged, OwnedMap::Ids, "acc", "1"), Some(7.0));
        assert_eq!(recorded_at(&merged, OwnedMap::Ids, "acc", "2"), Some(9.0));
        assert_eq!(recorded_at(&merged, OwnedMap::Ids, "other", "3"), Some(1.0));
        assert_eq!(
            recorded_at(&merged, OwnedMap::Disowned, "acc", "1"),
            Some(0.0)
        );
        assert_eq!(merged.adopt_from, Some(4.0));
        assert!(merged.fresh);
        assert_eq!(merged.adopted.unwrap().len(), 1);
        assert_eq!(
            merge_auto_stop_owned(&AutoStopOwned::default(), &AutoStopOwned::default()),
            None
        );
    }

    // TS: newest — only the newest 200 per account and map are kept.
    #[test]
    fn keeps_the_newest_two_hundred() {
        let ids: serde_json::Map<String, Value> =
            (0..250).map(|i| (format!("id{i}"), json!(i))).collect();
        let record = read_auto_stop_owned(&json!({ "ids": { "acc": ids } }));
        let times = &record.ids.unwrap()["acc"];
        assert_eq!(times.len(), MAX_RECORDED_PER_ACCOUNT);
        assert!(times.contains_key("id249") && !times.contains_key("id49"));
    }
}

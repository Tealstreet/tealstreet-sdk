//! BloFin's VENUE_STATE section (`Venue::export_venue_state`): the private state
//! a frame-fed engine's writes read that the store frames do not carry. Writes
//! refuse until the account margin mode is loaded; cancels and amends of
//! conditional and attached legs need each order's `Source`; and cancel and
//! amend verify fills against the native fill progress.
//!
//! Version 2, little-endian: a version byte; a flags byte (mode loaded, margin
//! known, margin isolated); the sources, sorted by order id; the fill progress
//! in its eviction order. Strings are a u32 length and UTF-8 bytes; an absent
//! value is NaN. Version 1, still read, lacks each source's reduce-only byte:
//! without it, no one-way stop counts as one that only closes.
//!
//! The second positions ride as the last fill: its id is `SECOND_POSITIONS` and their JSON, its
//! progress is empty. Version 2 readers refuse added bytes, but never look up a fill no order has.
//! No such fill means the source can't tell, as with an older one.
use super::{Account, ExecutionPrefix, Source};
use safe_cex_engine::execution::Cursor;
use safe_cex_engine::model::{MarginType, SecondPosition};
use std::collections::{HashMap, VecDeque};

const VERSION: u8 = 2;
const MODE_LOADED: u8 = 1;
const MARGIN_KNOWN: u8 = 1 << 1;
const MARGIN_ISOLATED: u8 = 1 << 2;
const SECOND_POSITIONS: &str = "second-positions:";

fn put_str(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

fn put_f64(out: &mut Vec<u8>, value: f64) {
    out.extend_from_slice(&value.to_le_bytes());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let length = self.u32()? as usize;
        Some(std::str::from_utf8(self.take(length)?).ok()?.to_owned())
    }
}

fn optional(value: f64) -> Option<f64> {
    (!value.is_nan()).then_some(value)
}

impl Account {
    /// `whole`: the position list is whole and current, so no second position means none is open.
    pub(crate) fn export_venue_state(&self, whole: bool) -> Vec<u8> {
        let mut out = vec![VERSION];
        let mut flags = 0;
        if self.mode_loaded {
            flags |= MODE_LOADED;
        }
        if let Some(margin) = self.margin {
            flags |= MARGIN_KNOWN;
            if margin == MarginType::Isolated {
                flags |= MARGIN_ISOLATED;
            }
        }
        out.push(flags);
        // Sorted, so unchanged state encodes to unchanged bytes and is not resent.
        let mut ids: Vec<&String> = self.sources.keys().collect();
        ids.sort();
        out.extend_from_slice(&(ids.len() as u32).to_le_bytes());
        for id in ids {
            let source = &self.sources[id];
            put_str(&mut out, id);
            for text in [
                &source.inst_id,
                &source.margin_mode,
                &source.position_side,
                &source.order_id,
                &source.tpsl_id,
                &source.algo_id,
                &source.trigger_price_type,
                &source.tp_type,
                &source.sl_type,
            ] {
                put_str(&mut out, text);
            }
            for value in [
                source.order_price,
                source.tp,
                source.sl,
                source.tp_order_price,
                source.sl_order_price,
                source.execution_baseline.0,
                source.execution_baseline.1.unwrap_or(f64::NAN),
            ] {
                put_f64(&mut out, value);
            }
            out.push(source.reduce_only.into());
        }
        // Only ids with recorded progress: an evicted id has nothing to verify.
        let fills: Vec<_> = self
            .fill_order
            .iter()
            .filter_map(|id| Some((id, self.fills.get(id)?.baseline?)))
            .collect();
        let second = self.second_rows();
        let second = (whole || !second.is_empty())
            .then(|| serde_json::to_string(&second).ok())
            .flatten();
        let count = fills.len() + usize::from(second.is_some());
        out.extend_from_slice(&(count as u32).to_le_bytes());
        for (id, progress) in fills {
            put_str(&mut out, id);
            put_f64(&mut out, progress.quantity());
            put_f64(&mut out, progress.value().unwrap_or(f64::NAN));
        }
        if let Some(second) = second {
            put_str(&mut out, &format!("{SECOND_POSITIONS}{second}"));
            put_f64(&mut out, 0.0);
            put_f64(&mut out, f64::NAN);
        }
        out
    }

    /// Replace the exported state with a data source's and return its second positions, `Some(None)`
    /// where it can't tell. `None` leaves the state as it was: not a version this build reads.
    pub(crate) fn apply_venue_state(
        &mut self,
        bytes: &[u8],
    ) -> Option<Option<Vec<SecondPosition>>> {
        let (mode_loaded, margin, sources, mut fills) = decode(bytes)?;
        let second = match fills
            .last()
            .and_then(|(id, _)| id.strip_prefix(SECOND_POSITIONS))
        {
            Some(rows) => {
                // Unreadable rows must not cost the page its orders' sources.
                let rows = serde_json::from_str(rows).ok();
                fills.pop();
                rows
            }
            None => None,
        };
        self.mode_loaded = mode_loaded;
        self.margin = margin;
        self.sources = sources;
        self.fills = HashMap::new();
        self.fill_order = VecDeque::new();
        for (id, (qty, value)) in fills {
            // The bytes do not say whether a missing value was refused, so a repeat of it is not trusted.
            let Ok(progress) = (match value {
                Some(_) => Cursor::seed(qty, value),
                None => Ok(Cursor::default().unpriced_at(qty, true)),
            }) else {
                continue;
            };
            // Frame-fed writers need quantities, not authority to report live
            // executions. A source replacement cannot inherit local provenance.
            if self
                .fills
                .insert(
                    id.clone(),
                    ExecutionPrefix {
                        baseline: Some(progress),
                        live: false,
                    },
                )
                .is_none()
            {
                self.fill_order.push_back(id);
            }
        }
        Some(second)
    }
}

type Decoded = (
    bool,
    Option<MarginType>,
    HashMap<String, Source>,
    Vec<(String, (f64, Option<f64>))>,
);

fn decode(bytes: &[u8]) -> Option<Decoded> {
    let mut reader = Reader(bytes);
    let version = reader.u8()?;
    if !matches!(version, 1 | VERSION) {
        return None;
    }
    let flags = reader.u8()?;
    let margin = (flags & MARGIN_KNOWN != 0).then_some(if flags & MARGIN_ISOLATED != 0 {
        MarginType::Isolated
    } else {
        MarginType::Cross
    });
    let mut sources = HashMap::new();
    for _ in 0..reader.u32()? {
        let id = reader.string()?;
        let mut text = || reader.string();
        let mut source = Source {
            inst_id: text()?,
            margin_mode: text()?,
            position_side: text()?,
            order_id: text()?,
            tpsl_id: text()?,
            algo_id: text()?,
            trigger_price_type: text()?,
            tp_type: text()?,
            sl_type: text()?,
            ..Source::default()
        };
        source.order_price = reader.f64()?;
        source.tp = reader.f64()?;
        source.sl = reader.f64()?;
        source.tp_order_price = reader.f64()?;
        source.sl_order_price = reader.f64()?;
        source.execution_baseline = (reader.f64()?, optional(reader.f64()?));
        source.reduce_only = version == VERSION && reader.u8()? == 1;
        sources.insert(id, source);
    }
    let mut fills = Vec::new();
    for _ in 0..reader.u32()? {
        let id = reader.string()?;
        let qty = reader.f64()?;
        fills.push((id, (qty, optional(reader.f64()?))));
    }
    reader
        .0
        .is_empty()
        .then_some((flags & MODE_LOADED != 0, margin, sources, fills))
}

#[cfg(test)]
mod tests {
    use super::*;
    use safe_cex_engine::model::{Position, PositionSide};

    #[test]
    fn venue_state_round_trips_and_refuses_other_versions_and_trailing_bytes() {
        let mut account = Account::new();
        account.mode_loaded = true;
        account.margin = Some(MarginType::Isolated);
        account.sources.insert(
            "algo-1".into(),
            Source {
                inst_id: "BTC-USDT".into(),
                margin_mode: "isolated".into(),
                position_side: "long".into(),
                algo_id: "algo-1".into(),
                trigger_price_type: "mark".into(),
                order_price: -1.,
                reduce_only: true,
                tp: 70_000.,
                sl: f64::NAN,
                execution_baseline: (0.5, Some(30_000.)),
                ..Source::default()
            },
        );
        account.store_execution_prefix("order-1", Cursor::seed(2., None).unwrap());
        account.fills.get_mut("order-1").unwrap().live = true;
        account.observe_live_order("unknown-prefix");
        let bytes = account.export_venue_state(false);

        let mut copy = Account::new();
        copy.store_execution_prefix("order-1", Cursor::seed(1., Some(60_000.)).unwrap());
        copy.fills.get_mut("order-1").unwrap().live = true;
        assert_eq!(copy.apply_venue_state(&bytes), Some(None));
        assert!(copy.mode_loaded);
        assert_eq!(copy.margin, Some(MarginType::Isolated));
        let source = &copy.sources["algo-1"];
        assert_eq!(
            (source.inst_id.as_str(), source.algo_id.as_str()),
            ("BTC-USDT", "algo-1")
        );
        assert_eq!(
            (source.tp, source.execution_baseline),
            (70_000., (0.5, Some(30_000.)))
        );
        assert!(source.sl.is_nan());
        assert!(source.reduce_only);
        assert_eq!(
            copy.fills["order-1"].baseline,
            Some(Cursor::default().unpriced_at(2., true)),
            "a value the state does not carry comes back as refused"
        );
        assert!(!copy.execution_is_live("order-1"));
        assert!(!copy.fills.contains_key("unknown-prefix"));
        assert_eq!(
            copy.export_venue_state(false),
            bytes,
            "re-export is byte-identical"
        );

        let mut other = bytes.clone();
        other[0] = 3;
        assert!(copy.apply_venue_state(&other).is_none());
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(copy.apply_venue_state(&trailing).is_none());
        assert!(copy.apply_venue_state(&bytes[..bytes.len() - 1]).is_none());
        assert!(copy.mode_loaded, "a refused state leaves the applied one");
    }

    #[test]
    fn a_version_1_state_is_read_and_calls_no_order_reduce_only() {
        let mut account = Account::new();
        account.mode_loaded = true;
        account.sources.insert(
            "stop".into(),
            Source {
                tpsl_id: "stop".into(),
                reduce_only: true,
                ..Source::default()
            },
        );
        let mut bytes = account.export_venue_state(false);
        bytes[0] = 1;
        // The one source's reduce-only byte sits before the empty fill list.
        bytes.remove(bytes.len() - 5);

        let mut copy = Account::new();
        assert_eq!(copy.apply_venue_state(&bytes), Some(None));
        assert_eq!(copy.sources["stop"].tpsl_id, "stop");
        assert!(!copy.sources["stop"].reduce_only);
    }

    #[test]
    fn second_positions_travel_as_the_last_fill_and_no_list_differs_from_an_empty_one() {
        let mut account = Account::new();
        account.store_execution_prefix("order-1", Cursor::seed(2., None).unwrap());
        let mut copy = Account::new();
        let untold = account.export_venue_state(false);
        assert!(!String::from_utf8_lossy(&untold).contains(SECOND_POSITIONS));
        assert_eq!(copy.apply_venue_state(&untold), Some(None));

        let none = account.export_venue_state(true);
        // Where the page looks: the id of the last fill, before its two numbers.
        assert!(none[..none.len() - 16].ends_with(b"second-positions:[]"));
        assert_eq!(copy.apply_venue_state(&none), Some(Some(vec![])));

        let position = Position {
            id: "BTCUSDT:long".into(),
            symbol: "BTCUSDT".into(),
            side: PositionSide::Long,
            margin_type: Some(MarginType::Isolated),
            position_mode: None,
            contracts: 0.5,
            entry_price: 1.,
            notional: 1.,
            leverage: 1.,
            unrealized_pnl: 0.,
            realized_pnl: None,
            liquidation_price: 0.,
            margin_size: None,
            last_update: None,
        };
        account.second.insert(position.id.clone(), position);
        for whole in [false, true] {
            let bytes = account.export_venue_state(whole);
            assert_eq!(
                copy.apply_venue_state(&bytes),
                Some(Some(vec![SecondPosition {
                    id: "BTCUSDT:long".into(),
                    symbol: "BTCUSDT".into(),
                    side: PositionSide::Long,
                    margin_type: MarginType::Isolated,
                    contracts: 0.5,
                }]))
            );
            // An older reader decodes the same bytes; it only holds one more fill.
            assert_eq!(decode(&bytes).unwrap().3.len(), 2);
            assert_eq!(copy.fills.len(), 1, "it is no fill here");
        }

        let mut odd = Account::new();
        odd.mode_loaded = true;
        odd.store_execution_prefix(
            &format!("{SECOND_POSITIONS}[{{}}]"),
            Cursor::seed(0., None).unwrap(),
        );
        let mut copy = Account::new();
        let odd = odd.export_venue_state(false);
        assert_eq!(copy.apply_venue_state(&odd), Some(None));
        assert!(copy.mode_loaded, "the rest still applies");
    }
}

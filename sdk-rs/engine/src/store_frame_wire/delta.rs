//! Revision two of the native UI sections (TEAL-406): each section is sent as a
//! patch against the last value this connection received, so a busy account
//! costs the rows that changed, not the whole table every flush.
//!
//! Payload: u32 byte length (of what follows, before padding), u32 `base`,
//! u32 `version`, one tagged value, zero padding to eight bytes. `base == 0` means
//! the value is the whole section, as revision one carries it. Otherwise the
//! value applies to the section the client holds at `version == base`, and a
//! client holding anything else must ask for a snapshot.
//!
//! The value grammar adds tag 8, a patch of the container it replaces. Counts
//! and references in a patch are LEB128 varints (at most five bytes, no
//! overlong form). `8, shape, set count, entries, delete count, deletes, order`:
//! - shape: 0 a record by key, 1 an array of records keyed by a distinct string
//!   `id`, 2 an array of the same length by index.
//! - An old child is named by its position: array index, or for a record its
//!   place in JavaScript property order (canonical array-index keys ascending,
//!   then the rest as written), which is how decoders hold it.
//! - Entry: a reference, then a value (a patch only of an old child). An even
//!   reference is `position << 1`. An odd one adds a child: a record's
//!   `key length << 1 | 1` and the key's bytes; a keyed row's `1`, its key being
//!   the row's `id`. Index arrays add nothing.
//! - Deletes are old positions. Order is `0` when the new order is the old keys
//!   less deletions, then added ones in entry order; otherwise `count + 1` and per
//!   new child `position << 1`, or `entry << 1 | 1` for an added one.
//!
//! Applying every patch reproduces the revision-one bytes exactly;
//! `hosts/scxf-native` and `hosts/wasm/js/wire.mjs` read it.
use std::collections::{BTreeMap, HashMap, HashSet};

pub const REVISION: u16 = 2;
pub const PATCH: u8 = 8;
pub const SHAPE_RECORD: u8 = 0;
pub const SHAPE_KEYED: u8 = 1;
pub const SHAPE_INDEXED: u8 = 2;
/// A whole section at least this often, so a client never depends on a long chain.
pub const FULL_EVERY_MS: f64 = 10_000.0;
const MAX_DEPTH: u32 = 128;
/// Linear key lookups beat hashing for records this small.
const LINEAR_KEYS: usize = 16;

/// One connection's last sent native sections, rewriting each later frame.
#[derive(Default)]
pub struct SectionDeltas {
    sent: BTreeMap<u16, Baseline>,
}

struct Baseline {
    /// The revision-one payload this connection now holds.
    payload: Vec<u8>,
    version: u32,
    full_at: f64,
}

impl SectionDeltas {
    pub fn new() -> Self {
        Self::default()
    }

    /// `frame` with each revision-one native section as revision two, or `None`
    /// when it carries none (forward it unchanged).
    pub fn rewrite(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let sections = crate::wire::sections(frame).collect::<Vec<_>>();
        let native = |kind: u16, at: usize| {
            (super::Section::SocketHealth as u16..=super::Section::ManagedOrders as u16)
                .contains(&kind)
                && revision_at(frame, at) == Some(1)
        };
        let mut offset = 16;
        let mut any = false;
        let mut spans = Vec::with_capacity(sections.len());
        for (kind, payload) in &sections {
            let is_native = native(*kind, offset);
            any |= is_native;
            spans.push((offset, is_native));
            offset += 8 + payload.len();
        }
        if offset != frame.len() {
            // Forwarded as it is, so the client now holds whatever it carries:
            // every later section goes whole until a new baseline.
            self.sent.clear();
            return None;
        }
        if !any {
            return None;
        }
        let now = f64::from_le_bytes(frame[8..16].try_into().ok()?);
        let mut out = Vec::with_capacity(frame.len());
        out.extend_from_slice(&frame[..16]);
        for ((kind, payload), (header, is_native)) in sections.iter().zip(spans) {
            if !is_native {
                out.extend_from_slice(&frame[header..header + 8 + payload.len()]);
                continue;
            }
            let body = self.section(*kind, payload, now);
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&REVISION.to_le_bytes());
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&body);
        }
        Some(out)
    }

    /// One section's revision-two payload; `payload` is its revision-one payload.
    pub fn section(&mut self, kind: u16, payload: &[u8], now: f64) -> Vec<u8> {
        let previous = self.sent.get(&kind);
        let version = previous.map_or(1, |sent| sent.version.wrapping_add(1).max(1));
        // A NaN or backward clock is due too.
        let due = previous.is_none_or(|sent| !(0.0..FULL_EVERY_MS).contains(&(now - sent.full_at)));
        let mut out = vec![0; 12];
        let mut base = 0;
        if !due
            && let Some(sent) = previous
            && let (Some(old), Some(new)) = (value_of(&sent.payload), value_of(payload))
            && let (Some(old), Some(new)) = (parse(old, 0), parse(new, 0))
        {
            if write_patch(&old, &new, &mut out) && out.len() - 12 < new.bytes.len() {
                base = sent.version;
            } else {
                out.truncate(12);
            }
        }
        if base == 0 {
            out.extend_from_slice(value_of(payload).unwrap_or(&[1]));
        }
        let full_at = if base == 0 {
            now
        } else {
            previous.map_or(now, |sent| sent.full_at)
        };
        let length = (out.len() - 4) as u32;
        out[..4].copy_from_slice(&length.to_le_bytes());
        out[4..8].copy_from_slice(&base.to_le_bytes());
        out[8..12].copy_from_slice(&version.to_le_bytes());
        while !out.len().is_multiple_of(8) {
            out.push(0);
        }
        self.sent.insert(
            kind,
            Baseline {
                payload: payload.to_vec(),
                version,
                full_at,
            },
        );
        out
    }
}

fn revision_at(frame: &[u8], header: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        frame.get(header + 2..header + 4)?.try_into().ok()?,
    ))
}

/// The tagged value of a revision-one payload.
fn value_of(payload: &[u8]) -> Option<&[u8]> {
    let length = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?) as usize;
    payload.get(4..4 + length)
}

/// A parsed value: its exact bytes, and its children for containers.
struct Value<'a> {
    bytes: &'a [u8],
    node: Node<'a>,
}

enum Node<'a> {
    Leaf,
    Record(Vec<(&'a [u8], Value<'a>)>),
    Array(Vec<Value<'a>>),
}

/// Parses exactly one value spanning `bytes`.
fn parse(bytes: &[u8], depth: u32) -> Option<Value<'_>> {
    let mut at = 0;
    let value = read(bytes, &mut at, depth)?;
    (at == bytes.len()).then_some(value)
}

fn read<'a>(bytes: &'a [u8], at: &mut usize, depth: u32) -> Option<Value<'a>> {
    if depth > MAX_DEPTH {
        return None;
    }
    let start = *at;
    let tag = *bytes.get(*at)?;
    *at += 1;
    let node = match tag {
        0..=3 => Node::Leaf,
        4 => {
            take(bytes, at, 8)?;
            Node::Leaf
        }
        5 => {
            text(bytes, at)?;
            Node::Leaf
        }
        6 => {
            let n = count(bytes, at)?;
            let mut items = Vec::with_capacity(n.min(bytes.len()));
            for _ in 0..n {
                items.push(read(bytes, at, depth + 1)?);
            }
            Node::Array(items)
        }
        7 => {
            let n = count(bytes, at)?;
            let mut fields = Vec::with_capacity(n.min(bytes.len()));
            for _ in 0..n {
                let key = text(bytes, at)?;
                fields.push((key, read(bytes, at, depth + 1)?));
            }
            Node::Record(fields)
        }
        _ => return None,
    };
    Some(Value {
        bytes: &bytes[start..*at],
        node,
    })
}

fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Option<&'a [u8]> {
    let out = bytes.get(*at..at.checked_add(n)?)?;
    *at += n;
    Some(out)
}

fn count(bytes: &[u8], at: &mut usize) -> Option<usize> {
    Some(u32::from_le_bytes(take(bytes, at, 4)?.try_into().ok()?) as usize)
}

fn text<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    let n = count(bytes, at)?;
    take(bytes, at, n)
}

/// Writes `new` as a patch of `old` when one is smaller, else `new` itself.
fn write_update(old: &Value, new: &Value, out: &mut Vec<u8>) {
    let start = out.len();
    if write_patch(old, new, out) && out.len() - start < new.bytes.len() {
        return;
    }
    out.truncate(start);
    out.extend_from_slice(new.bytes);
}

/// A patch of `old` into `new`; false when their shapes cannot be patched.
fn write_patch(old: &Value, new: &Value, out: &mut Vec<u8>) -> bool {
    match (&old.node, &new.node) {
        (Node::Record(old), Node::Record(new)) => {
            let old: Vec<_> = old.iter().map(|(key, value)| (*key, value)).collect();
            let new: Vec<_> = new.iter().map(|(key, value)| (*key, value)).collect();
            keyed(SHAPE_RECORD, &old, &new, out);
            true
        }
        (Node::Array(old_items), Node::Array(new_items)) => {
            if let (Some(old), Some(new)) = (ids(old_items), ids(new_items)) {
                keyed(SHAPE_KEYED, &old, &new, out);
                true
            } else if old_items.len() == new_items.len() {
                indexed(old_items, new_items, out);
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Rows keyed by their string `id`, when every row has a distinct one.
fn ids<'v, 'a>(items: &'v [Value<'a>]) -> Option<Vec<(&'a [u8], &'v Value<'a>)>> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Node::Record(fields) = &item.node else {
            return None;
        };
        let (_, id) = fields.iter().find(|(key, _)| *key == b"id")?;
        if id.bytes.first() != Some(&5) {
            return None;
        }
        let key = &id.bytes[5..];
        if !seen.insert(key) {
            return None;
        }
        out.push((key, item));
    }
    Some(out)
}

/// LEB128, at most five bytes.
fn varint(out: &mut Vec<u8>, mut n: usize) {
    while n >= 0x80 {
        out.push((n as u8) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Where each key stands in JavaScript property order: canonical array-index
/// keys ascending first, then the rest as written. Decoders hold records as JS
/// objects, so a patch names an old child by this position.
pub fn js_positions(keys: &[&[u8]]) -> Vec<usize> {
    let index = |key: &[u8]| -> Option<u64> {
        let canonical = !key.is_empty()
            && key.len() <= 10
            && key.iter().all(u8::is_ascii_digit)
            && (key[0] != b'0' || key.len() == 1);
        let value = std::str::from_utf8(key).ok()?.parse::<u64>().ok()?;
        (canonical && value < u64::from(u32::MAX)).then_some(value)
    };
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by_key(|&at| match index(keys[at]) {
        Some(value) => (0, value, 0),
        None => (1, 0, at),
    });
    let mut positions = vec![0; keys.len()];
    for (position, at) in order.into_iter().enumerate() {
        positions[at] = position;
    }
    positions
}

fn keyed(shape: u8, old: &[(&[u8], &Value)], new: &[(&[u8], &Value)], out: &mut Vec<u8>) {
    let index: Option<HashMap<&[u8], usize>> = (old.len() > LINEAR_KEYS).then(|| {
        old.iter()
            .enumerate()
            .map(|(at, (key, _))| (*key, at))
            .collect()
    });
    let find = |key: &[u8]| match &index {
        Some(index) => index.get(key).copied(),
        None => old.iter().position(|(old, _)| *old == key),
    };
    let position: Vec<usize> = if shape == SHAPE_RECORD {
        js_positions(&old.iter().map(|(key, _)| *key).collect::<Vec<_>>())
    } else {
        (0..old.len()).collect()
    };
    let mut set = Vec::new();
    let mut kept = vec![false; old.len()];
    // Per new key: its old index, or its entry in the set.
    let mut source = Vec::with_capacity(new.len());
    let mut added = Vec::new();
    let mut entries = 0usize;
    for (key, value) in new {
        match find(key) {
            Some(at) => {
                kept[at] = true;
                source.push(Ok(at));
                if old[at].1.bytes != value.bytes {
                    varint(&mut set, position[at] << 1);
                    write_update(old[at].1, value, &mut set);
                    entries += 1;
                }
            }
            None => {
                if shape == SHAPE_RECORD {
                    varint(&mut set, (key.len() << 1) | 1);
                    set.extend_from_slice(key);
                } else {
                    varint(&mut set, 1);
                }
                set.extend_from_slice(value.bytes);
                source.push(Err(entries));
                added.push(*key);
                entries += 1;
            }
        }
    }
    out.push(PATCH);
    out.push(shape);
    varint(out, entries);
    out.extend_from_slice(&set);
    let deleted: Vec<usize> = (0..old.len()).filter(|&at| !kept[at]).collect();
    varint(out, deleted.len());
    for &at in &deleted {
        varint(out, position[at]);
    }
    let implied = old
        .iter()
        .zip(&kept)
        .filter(|(_, kept)| **kept)
        .map(|((key, _), _)| *key)
        .chain(added.iter().copied());
    if implied.eq(new.iter().map(|(key, _)| *key)) {
        varint(out, 0);
    } else {
        varint(out, new.len() + 1);
        for source in source {
            match source {
                Ok(at) => varint(out, position[at] << 1),
                Err(entry) => varint(out, (entry << 1) | 1),
            }
        }
    }
}

fn indexed(old: &[Value], new: &[Value], out: &mut Vec<u8>) {
    let mut set = Vec::new();
    let mut entries = 0usize;
    for (at, (old, new)) in old.iter().zip(new).enumerate() {
        if old.bytes != new.bytes {
            varint(&mut set, at << 1);
            write_update(old, new, &mut set);
            entries += 1;
        }
    }
    out.push(PATCH);
    out.push(SHAPE_INDEXED);
    varint(out, entries);
    out.extend_from_slice(&set);
    out.extend_from_slice(&[0, 0]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_frame_wire::{Section, append, empty, encode};
    use serde_json::json;

    fn header(payload: &[u8]) -> (u32, u32, u32) {
        let word = |at: usize| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
        (word(0), word(4), word(8))
    }

    #[test]
    fn the_first_section_is_whole_and_later_ones_patch_only_changed_rows() {
        let mut deltas = SectionDeltas::new();
        let rows = |pnl: f64| json!([{"id":"a","pnl":pnl,"symbol":"BTCUSDT"},{"id":"b","pnl":1.0,"symbol":"ETHUSDT"}]);
        let first = deltas.section(30, &encode(&rows(0.5)), 0.0);
        let full = encode(&rows(0.5));
        assert_eq!(header(&first).1, 0);
        assert_eq!(header(&first).2, 1);
        let value = &full[4..4 + header(&full).0 as usize];
        assert_eq!(&first[12..12 + value.len()], value);
        let second = deltas.section(30, &encode(&rows(0.75)), 60.0);
        let (length, base, version) = header(&second);
        assert_eq!((base, version), (1, 2));
        let body = &second[12..4 + length as usize];
        assert_eq!(&body[..2], &[PATCH, SHAPE_KEYED]);
        // One keyed row, patched to its one changed field, by position:
        // 8 shape 1 [row 0: 8 shape 0 1 [field 1: number] 0 0] 0 0.
        let mut expected = vec![PATCH, SHAPE_KEYED, 1, 0, PATCH, SHAPE_RECORD, 1, 2, 4];
        expected.extend_from_slice(&0.75f64.to_le_bytes());
        expected.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(body, expected);
    }

    #[test]
    fn records_name_children_in_javascript_property_order() {
        let keys: Vec<&[u8]> = vec![b"b", b"10", b"a", b"2", b"-1", b"01", b"4294967295", b"0"];
        assert_eq!(js_positions(&keys), vec![3, 2, 4, 1, 5, 6, 7, 0]);
    }

    #[test]
    fn a_full_section_follows_the_period_and_a_clock_step_back() {
        let mut deltas = SectionDeltas::new();
        let value = |n: f64| encode(&json!({"a": n, "b": "unchanged text"}));
        deltas.section(29, &value(1.0), 1_000.0);
        assert_ne!(header(&deltas.section(29, &value(2.0), 2_000.0)).1, 0);
        assert_eq!(header(&deltas.section(29, &value(3.0), 11_000.0)).1, 0);
        assert_eq!(header(&deltas.section(29, &value(4.0), 10_000.0)).1, 0);
    }

    #[test]
    fn rewrite_touches_only_revision_one_native_sections() {
        let mut deltas = SectionDeltas::new();
        let mut frame = empty(5.0);
        append(&mut frame, Section::ActiveChasers, &encode(&json!([])));
        let rewritten = deltas.rewrite(&frame).unwrap();
        let sections: Vec<_> = crate::wire::sections(&rewritten).collect();
        assert_eq!(sections.len(), 1);
        assert_eq!(u16::from_le_bytes([rewritten[18], rewritten[19]]), REVISION);
        assert!(deltas.rewrite(&empty(6.0)).is_none());
        // A frame it cannot walk goes as it is and drops the baseline: the next
        // section is whole (base 0, version 1) though a patch would be smaller.
        let mut deltas = SectionDeltas::new();
        let mut frame = empty(5.0);
        let rows = json!([{"id": "a", "symbol": "a long unchanged symbol name", "n": 1}]);
        append(&mut frame, Section::ActiveChasers, &encode(&rows));
        deltas.rewrite(&frame).unwrap();
        let mut torn = frame.clone();
        torn.push(0);
        assert!(deltas.rewrite(&torn).is_none());
        let word =
            |frame: &[u8], at: usize| u32::from_le_bytes(frame[at..at + 4].try_into().unwrap());
        let next = deltas.rewrite(&frame).unwrap();
        assert_eq!(
            (word(&next, 28), word(&next, 32)),
            (0, 1),
            "whole, a new baseline"
        );
        // Without the torn frame the same section is a patch of version 1.
        let patched = deltas.rewrite(&frame).unwrap();
        assert_eq!((word(&patched, 28), word(&patched, 32)), (1, 2));
    }
}

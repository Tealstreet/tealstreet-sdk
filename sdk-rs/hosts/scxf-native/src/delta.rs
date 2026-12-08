//! Rebuilds a section's revision-1 bytes from a revision-2 section
//! (`safe_cex_engine::store_frame_wire::delta` writes it; the grammar is there).
//! Every count, key and shape is checked, as `NativeSectionState` in wire.mjs
//! checks it; anything else refuses and the kind needs a whole section again.
use super::{Refused, Span, u32_at};
use std::collections::HashMap;

pub const REVISION: u16 = 2;
const PATCH: u8 = 8;
const MAX_DEPTH: u32 = 128;

#[derive(Default)]
pub struct Held {
    pub payload: Vec<u8>,
    pub version: u32,
}

/// Writes the revision-1 payload `section` describes into `out`; its version.
pub fn rebuild(
    frame: &[u8],
    section: Span,
    held: Option<&Held>,
    out: &mut Vec<u8>,
) -> Result<u32, Refused> {
    let limit = section.offset + section.length;
    if section.length < 12 {
        return Err(Refused);
    }
    let Some(end) = (section.offset + 4).checked_add(u32_at(frame, section.offset) as usize) else {
        return Err(Refused);
    };
    if end > limit
        || end < section.offset + 12
        || end.div_ceil(8) * 8 != limit
        || frame[end..limit].iter().any(|&byte| byte != 0)
    {
        return Err(Refused);
    }
    let base = u32_at(frame, section.offset + 4);
    let version = u32_at(frame, section.offset + 8);
    if version == 0 {
        return Err(Refused);
    }
    let body = &frame[section.offset + 12..end];
    out.clear();
    out.extend_from_slice(&[0; 4]);
    if base == 0 {
        let mut at = 0;
        skip(body, &mut at, 0)?;
        if at != body.len() {
            return Err(Refused);
        }
        out.extend_from_slice(body);
    } else if let Some(held) = held.filter(|held| held.version == version) {
        // The same patch decoded again (one frame, two readers) is what it gave before.
        out.clear();
        out.extend_from_slice(&held.payload);
        return Ok(version);
    } else {
        let held = held.filter(|held| held.version == base).ok_or(Refused)?;
        let old = value_of(&held.payload).ok_or(Refused)?;
        let mut at = 0;
        update(old, body, &mut at, out, 0)?;
        if at != body.len() {
            return Err(Refused);
        }
    }
    let length = u32::try_from(out.len() - 4).map_err(|_| Refused)?;
    out[..4].copy_from_slice(&length.to_le_bytes());
    while !out.len().is_multiple_of(8) {
        out.push(0);
    }
    Ok(version)
}

fn value_of(payload: &[u8]) -> Option<&[u8]> {
    let length = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?) as usize;
    payload.get(4..4 + length)
}

fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8], Refused> {
    let out = bytes
        .get(*at..at.checked_add(n).ok_or(Refused)?)
        .ok_or(Refused)?;
    *at += n;
    Ok(out)
}

fn count(bytes: &[u8], at: &mut usize) -> Result<u32, Refused> {
    Ok(u32::from_le_bytes(
        take(bytes, at, 4)?.try_into().map_err(|_| Refused)?,
    ))
}

fn text<'a>(bytes: &'a [u8], at: &mut usize) -> Result<&'a [u8], Refused> {
    let n = count(bytes, at)? as usize;
    take(bytes, at, n)
}

/// Steps over one plain value (tags 0..=7); the JSON pass validates its text.
fn skip(bytes: &[u8], at: &mut usize, depth: u32) -> Result<(), Refused> {
    if depth > MAX_DEPTH {
        return Err(Refused);
    }
    match take(bytes, at, 1)?[0] {
        0..=3 => {}
        4 => {
            take(bytes, at, 8)?;
        }
        5 => {
            text(bytes, at)?;
        }
        6 => {
            for _ in 0..count(bytes, at)? {
                skip(bytes, at, depth + 1)?;
            }
        }
        7 => {
            for _ in 0..count(bytes, at)? {
                text(bytes, at)?;
                skip(bytes, at, depth + 1)?;
            }
        }
        _ => return Err(Refused),
    }
    Ok(())
}

/// Writes the value at `patch[*at]`, a plain value or a patch of `old`.
fn update(
    old: &[u8],
    patch: &[u8],
    at: &mut usize,
    out: &mut Vec<u8>,
    depth: u32,
) -> Result<(), Refused> {
    if patch.get(*at) == Some(&PATCH) {
        return apply(old, patch, at, out, depth);
    }
    let start = *at;
    skip(patch, at, depth)?;
    out.extend_from_slice(&patch[start..*at]);
    Ok(())
}

/// LEB128, at most five bytes, no overlong form.
fn varint(bytes: &[u8], at: &mut usize) -> Result<usize, Refused> {
    let mut n = 0u64;
    for i in 0..5 {
        let byte = take(bytes, at, 1)?[0];
        n |= u64::from(byte & 0x7f) << (7 * i);
        if byte < 0x80 {
            if (i > 0 && byte == 0) || n > u64::from(u32::MAX) {
                return Err(Refused);
            }
            return Ok(n as usize);
        }
    }
    Err(Refused)
}

/// Each key's place in JavaScript property order: canonical array-index keys
/// ascending, then the rest as written (`store_frame_wire::delta::js_positions`).
fn js_positions(keys: &[&[u8]]) -> Vec<usize> {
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

/// A child's key and its bytes as written.
type Child<'a> = (&'a [u8], &'a [u8]);

/// A container's children as written: a record's `(key, value bytes)`, an
/// array's `(empty, value bytes)`.
fn children(old: &[u8], shape: u8) -> Result<Vec<Child<'_>>, Refused> {
    let mut at = 0;
    let tag = take(old, &mut at, 1)?[0];
    if tag != if shape == 0 { 7 } else { 6 } {
        return Err(Refused);
    }
    let n = count(old, &mut at)?;
    let mut out = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let key = if tag == 7 {
            text(old, &mut at)?
        } else {
            &[][..]
        };
        let start = at;
        skip(old, &mut at, 1)?;
        out.push((key, &old[start..at]));
    }
    Ok(out)
}

/// A keyed row's `id` text.
fn row_id(row: &[u8]) -> Option<&[u8]> {
    let mut at = 0;
    if take(row, &mut at, 1).ok()?[0] != 7 {
        return None;
    }
    for _ in 0..count(row, &mut at).ok()? {
        let key = text(row, &mut at).ok()?;
        if key == b"id" {
            if take(row, &mut at, 1).ok()?[0] != 5 {
                return None;
            }
            return text(row, &mut at).ok();
        }
        skip(row, &mut at, 1).ok()?;
    }
    None
}

/// An output child: its key, and an entry index or its unchanged old bytes.
type Output<'a> = (&'a [u8], Result<usize, &'a [u8]>);

enum Entry {
    /// A range of the patch.
    Plain(usize, usize),
    Rebuilt(Vec<u8>),
}

fn apply(
    old: &[u8],
    patch: &[u8],
    at: &mut usize,
    out: &mut Vec<u8>,
    depth: u32,
) -> Result<(), Refused> {
    if depth > MAX_DEPTH {
        return Err(Refused);
    }
    take(patch, at, 1)?;
    let shape = take(patch, at, 1)?[0];
    if shape > 2 {
        return Err(Refused);
    }
    let old = children(old, shape)?;
    // An old child by its position: JS property order for a record, which moves
    // only canonical array-index keys.
    let by_position: Option<Vec<usize>> = (shape == 0
        && old
            .iter()
            .any(|(key, _)| key.first().is_some_and(u8::is_ascii_digit)))
    .then(|| {
        let keys: Vec<&[u8]> = old.iter().map(|(key, _)| *key).collect();
        let mut by_position = vec![0; old.len()];
        for (at, position) in js_positions(&keys).into_iter().enumerate() {
            by_position[position] = at;
        }
        by_position
    });
    let old_at = |position: usize| match &by_position {
        Some(by_position) => by_position.get(position).copied().ok_or(Refused),
        None => (position < old.len()).then_some(position).ok_or(Refused),
    };
    // What each old child becomes, and the added children in entry order.
    let mut replaced: Vec<Option<usize>> = vec![None; old.len()];
    let mut entries: Vec<Entry> = Vec::new();
    let mut added: Vec<(usize, &[u8])> = Vec::new();
    // Keys taken, built on the first addition: old keys (or row ids) and added ones.
    let mut taken: Option<HashMap<&[u8], ()>> = None;
    for _ in 0..varint(patch, at)? {
        let reference = varint(patch, at)?;
        if reference & 1 == 0 {
            let child = old_at(reference >> 1)?;
            if replaced[child].is_some() {
                return Err(Refused);
            }
            let entry = if patch.get(*at) == Some(&PATCH) {
                let mut rebuilt = Vec::new();
                apply(old[child].1, patch, at, &mut rebuilt, depth + 1)?;
                Entry::Rebuilt(rebuilt)
            } else {
                let start = *at;
                skip(patch, at, depth + 1)?;
                Entry::Plain(start, *at)
            };
            // A keyed row stays under its own id.
            if shape == 1 {
                let new = match &entry {
                    Entry::Plain(from, to) => &patch[*from..*to],
                    Entry::Rebuilt(bytes) => bytes.as_slice(),
                };
                if row_id(new).is_none() || row_id(new) != row_id(old[child].1) {
                    return Err(Refused);
                }
            }
            replaced[child] = Some(entries.len());
            entries.push(entry);
        } else {
            let key = match shape {
                0 => take(patch, at, reference >> 1)?,
                1 if reference == 1 => &[][..],
                _ => return Err(Refused),
            };
            if patch.get(*at) == Some(&PATCH) {
                return Err(Refused);
            }
            let start = *at;
            skip(patch, at, depth + 1)?;
            let key = if shape == 1 {
                row_id(&patch[start..*at]).ok_or(Refused)?
            } else {
                key
            };
            let taken = match &mut taken {
                Some(taken) => taken,
                None => {
                    let mut keys = HashMap::with_capacity(old.len() + 1);
                    for (key, value) in &old {
                        let key = if shape == 1 {
                            row_id(value).ok_or(Refused)?
                        } else {
                            key
                        };
                        if keys.insert(key, ()).is_some() {
                            return Err(Refused);
                        }
                    }
                    taken.insert(keys)
                }
            };
            if taken.insert(key, ()).is_some() {
                return Err(Refused);
            }
            added.push((entries.len(), key));
            entries.push(Entry::Plain(start, *at));
        }
    }
    let mut deleted = vec![false; old.len()];
    for _ in 0..varint(patch, at)? {
        let child = old_at(varint(patch, at)?)?;
        if shape == 2 || deleted[child] || replaced[child].is_some() {
            return Err(Refused);
        }
        deleted[child] = true;
    }
    let kept = old.len() - deleted.iter().filter(|deleted| **deleted).count();
    let old_item = |child: usize| -> Output { (old[child].0, replaced[child].ok_or(old[child].1)) };
    // Each output child: its key and an entry index, or its unchanged old bytes.
    let mut order: Vec<Output> = Vec::with_capacity(kept + added.len());
    match varint(patch, at)? {
        0 => {
            order.extend(
                (0..old.len())
                    .filter(|&child| !deleted[child])
                    .map(old_item),
            );
            order.extend(added.iter().map(|&(entry, key)| (key, Ok(entry))));
        }
        declared => {
            if shape == 2 || declared - 1 != kept + added.len() {
                return Err(Refused);
            }
            let mut seen_old = vec![false; old.len()];
            let mut seen_added = vec![false; entries.len()];
            for _ in 1..declared {
                let reference = varint(patch, at)?;
                if reference & 1 == 0 {
                    let child = old_at(reference >> 1)?;
                    if deleted[child] || std::mem::replace(&mut seen_old[child], true) {
                        return Err(Refused);
                    }
                    order.push(old_item(child));
                } else {
                    let entry = reference >> 1;
                    let Some(&(_, key)) = added.iter().find(|&&(added, _)| added == entry) else {
                        return Err(Refused);
                    };
                    if std::mem::replace(&mut seen_added[entry], true) {
                        return Err(Refused);
                    }
                    order.push((key, Ok(entry)));
                }
            }
        }
    }
    out.push(if shape == 0 { 7 } else { 6 });
    out.extend_from_slice(
        &u32::try_from(order.len())
            .map_err(|_| Refused)?
            .to_le_bytes(),
    );
    for (key, source) in order {
        if shape == 0 {
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key);
        }
        match source {
            Err(bytes) => out.extend_from_slice(bytes),
            Ok(entry) => match &entries[entry] {
                Entry::Plain(from, to) => out.extend_from_slice(&patch[*from..*to]),
                Entry::Rebuilt(bytes) => out.extend_from_slice(bytes),
            },
        }
    }
    Ok(())
}

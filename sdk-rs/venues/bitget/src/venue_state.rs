//! VENUE_STATE v4: the write-path facts a frame-fed Bitget engine needs and the
//! store does not hold. `[version, flags]`, then plan types, trailing and execution
//! states by order id, and the ids of UTA stops that only close, sorted so equal
//! state always encodes to equal bytes.
//! The ids of entries whose attached stop loss and take profit are not known
//! follow in version 4, sent only while there is one: an older page reads the rest.
//! Once a host narrowed the tickers, the streamed symbols follow.
//! Flags: bit 0 the account type is detected, bit 1 it is UTA.
use std::collections::{BTreeSet, HashMap, HashSet};

const VERSION: u8 = 4;
const WITHOUT_PRESETS: u8 = 3;
const DETECTED: u8 = 1;
const UTA: u8 = 2;

pub(crate) struct VenueState {
    pub detected: bool,
    pub uta: bool,
    pub plans: HashMap<String, String>,
    pub trailing: HashMap<String, (String, f64)>,
    pub execution_prices: HashMap<String, f64>,
    pub closing: HashSet<String>,
    pub presets_unread: HashSet<String>,
    pub streams: Option<BTreeSet<String>>,
}

pub(crate) fn encode(
    detected: bool,
    uta: bool,
    plans: &HashMap<String, String>,
    trailing: &HashMap<String, (String, f64)>,
    execution_prices: &HashMap<String, f64>,
    closing: &HashSet<String>,
    presets_unread: &HashSet<String>,
) -> Vec<u8> {
    let flags = if detected { DETECTED } else { 0 } | if uta { UTA } else { 0 };
    let version = if presets_unread.is_empty() {
        WITHOUT_PRESETS
    } else {
        VERSION
    };
    let mut out = vec![version, flags];
    let mut plans: Vec<_> = plans.iter().collect();
    plans.sort_unstable_by_key(|(id, _)| *id);
    out.extend_from_slice(&(plans.len() as u32).to_le_bytes());
    for (id, plan) in plans {
        text(&mut out, id);
        text(&mut out, plan);
    }
    let mut trailing: Vec<_> = trailing.iter().collect();
    trailing.sort_unstable_by_key(|(id, _)| *id);
    out.extend_from_slice(&(trailing.len() as u32).to_le_bytes());
    for (id, (kind, variance)) in trailing {
        text(&mut out, id);
        text(&mut out, kind);
        out.extend_from_slice(&variance.to_le_bytes());
    }
    let mut execution_prices: Vec<_> = execution_prices.iter().collect();
    execution_prices.sort_unstable_by_key(|(id, _)| *id);
    out.extend_from_slice(&(execution_prices.len() as u32).to_le_bytes());
    for (id, price) in execution_prices {
        text(&mut out, id);
        out.extend_from_slice(&price.to_le_bytes());
    }
    let sorted = |ids: &HashSet<String>, out: &mut Vec<u8>| {
        let ids: BTreeSet<&String> = ids.iter().collect();
        out.extend_from_slice(&(ids.len() as u32).to_le_bytes());
        for id in ids {
            text(out, id);
        }
    };
    sorted(closing, &mut out);
    if version == VERSION {
        sorted(presets_unread, &mut out);
    }
    out
}

/// Appended to `encode`'s bytes.
pub(crate) fn encode_streams(out: &mut Vec<u8>, streams: &BTreeSet<&str>) {
    out.extend_from_slice(&(streams.len() as u32).to_le_bytes());
    for symbol in streams {
        text(out, symbol);
    }
}

/// `None` for another version or malformed bytes: the engine keeps its state.
pub(crate) fn decode(bytes: &[u8]) -> Option<VenueState> {
    let mut reader = Reader(bytes);
    let version = reader.take(1)?[0];
    if !matches!(version, 1..=VERSION) {
        return None;
    }
    let flags = reader.take(1)?[0];
    let mut plans = HashMap::new();
    for _ in 0..reader.count()? {
        let id = reader.text()?;
        plans.insert(id, reader.text()?);
    }
    let mut trailing = HashMap::new();
    for _ in 0..reader.count()? {
        let id = reader.text()?;
        let kind = reader.text()?;
        let variance = f64::from_le_bytes(reader.take(8)?.try_into().ok()?);
        trailing.insert(id, (kind, variance));
    }
    let mut execution_prices = HashMap::new();
    for _ in 0..if version >= 2 { reader.count()? } else { 0 } {
        let id = reader.text()?;
        let price = f64::from_le_bytes(reader.take(8)?.try_into().ok()?);
        if !price.is_finite() || price < 0.0 {
            return None;
        }
        execution_prices.insert(id, price);
    }
    let mut closing = HashSet::new();
    for _ in 0..if version >= 3 { reader.count()? } else { 0 } {
        closing.insert(reader.text()?);
    }
    let mut presets_unread = HashSet::new();
    for _ in 0..if version >= 4 { reader.count()? } else { 0 } {
        presets_unread.insert(reader.text()?);
    }
    let mut streams = None;
    if !reader.0.is_empty() {
        let named = streams.insert(BTreeSet::new());
        for _ in 0..reader.count()? {
            named.insert(reader.text()?);
        }
    }
    reader.0.is_empty().then_some(VenueState {
        detected: flags & DETECTED != 0,
        uta: flags & UTA != 0,
        plans,
        trailing,
        execution_prices,
        closing,
        presets_unread,
        streams,
    })
}

fn text(out: &mut Vec<u8>, value: &str) {
    let bytes = &value.as_bytes()[..value.len().min(u16::MAX as usize)];
    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(bytes);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        if self.0.len() < length {
            return None;
        }
        let (head, rest) = self.0.split_at(length);
        self.0 = rest;
        Some(head)
    }
    fn count(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn text(&mut self) -> Option<String> {
        let length = u16::from_le_bytes(self.take(2)?.try_into().ok()?) as usize;
        String::from_utf8(self.take(length)?.to_vec()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_encodes_equal_state_identically() {
        let plans = HashMap::from([
            ("b".into(), "pos_loss".into()),
            ("a".into(), "normal_plan".into()),
        ]);
        let trailing = HashMap::from([("t".into(), ("percentage".into(), 0.5))]);
        let execution_prices = HashMap::from([("b".into(), 79.0)]);
        let closing = HashSet::from(["b".into(), "a".into()]);
        let none = HashSet::new();
        let bytes = encode(
            true,
            true,
            &plans,
            &trailing,
            &execution_prices,
            &closing,
            &none,
        );
        assert_eq!(
            bytes,
            encode(
                true,
                true,
                &plans.clone(),
                &trailing.clone(),
                &execution_prices,
                &closing.clone(),
                &none,
            )
        );
        let state = decode(&bytes).unwrap();
        assert!(state.detected && state.uta);
        assert_eq!(state.plans, plans);
        assert_eq!(state.trailing, trailing);
        assert_eq!(state.execution_prices, execution_prices);
        assert_eq!(state.closing, closing);
        assert_eq!(state.streams, None);
        assert!(state.presets_unread.is_empty());
        assert_eq!(bytes[0], 3, "an older page still reads this");
        let unread = HashSet::from(["e".into(), "d".into()]);
        let mut told = encode(
            true,
            true,
            &plans,
            &trailing,
            &execution_prices,
            &closing,
            &unread,
        );
        assert_eq!(told[0], 4);
        assert_eq!(decode(&told).unwrap().presets_unread, unread);
        encode_streams(&mut told, &BTreeSet::from(["BTCUSDT"]));
        let read = decode(&told).unwrap();
        assert_eq!(
            (read.presets_unread, read.streams.unwrap().len()),
            (unread, 1)
        );
        for streams in [BTreeSet::new(), BTreeSet::from(["BTCUSDT", "ETHUSDT"])] {
            let mut narrowed = bytes.clone();
            encode_streams(&mut narrowed, &streams);
            let read = decode(&narrowed).unwrap().streams.unwrap();
            assert!(read.iter().map(String::as_str).eq(streams));
            assert!(decode(&narrowed[..narrowed.len() - 1]).is_none());
        }
    }

    #[test]
    fn refuses_another_version_and_truncated_bytes() {
        let bytes = encode(
            true,
            false,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
        );
        assert!(decode(&[4, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
        assert!(decode(&bytes[..bytes.len() - 1]).is_none());
        let state = decode(&bytes).unwrap();
        assert!(state.detected && !state.uta);
        // Version 2 ends before the closing list, and says of no stop that it only closes.
        let mut older = bytes[..bytes.len() - 4].to_vec();
        older[0] = 2;
        assert!(decode(&older).unwrap().closing.is_empty());
    }
}

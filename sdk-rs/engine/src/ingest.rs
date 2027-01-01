//! Frame ingest for frame-fed engines (`crate::frame_fed`): a data source's
//! SCXF frames (`crate::wire`) applied to this engine's Store, so its writes
//! read the same orders, positions and settings the source holds.
//!
//! A snapshot frame resets the account sections first; deltas apply in order.
//! The host owns sequencing: on a gap it asks the source for a re-snapshot and
//! applies nothing until it arrives. Market indexes in a frame refer to the
//! SOURCE's market table, kept here from its MARKETS sections; rows map to
//! symbols through it, never to this engine's own indexes.
//!
//! Each section has its own decoder below; one not yet implemented is skipped.
#[cfg(any(test, feature = "source-leverage"))]
use crate::model::MinMax;
use crate::model::{Balance, CoinBalance, CurrencyBalance, MarginType, Ticker};
use crate::store::{MarketSetting, Store};
use crate::wire::{FORMAT, MAGIC, NONE, TICKER_COLUMNS, section};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestError(pub &'static str);

/// One `(kind, revision, payload)` section of a frame.
#[derive(Clone, Copy, Debug)]
pub struct Section<'a> {
    pub kind: u16,
    pub revision: u16,
    pub payload: &'a [u8],
}

/// The frame's string table (`section::STRINGS`).
#[derive(Clone, Copy, Default)]
pub struct Strings<'a> {
    payload: &'a [u8],
    count: usize,
}

impl<'a> Strings<'a> {
    fn new(payload: &'a [u8]) -> Result<Self, IngestError> {
        let count = Cursor::new(payload).u32()? as usize;
        if 4 + 4 * (count + 1) > payload.len() {
            return Err(IngestError("string table is truncated"));
        }
        Ok(Self { payload, count })
    }

    /// A string reference: `None` for `wire::NONE`.
    pub fn get(&self, index: u32) -> Result<Option<&'a str>, IngestError> {
        if index == NONE {
            return Ok(None);
        }
        let index = index as usize;
        if index >= self.count {
            return Err(IngestError("string reference out of range"));
        }
        let mut offsets = Cursor::new(self.payload);
        offsets.at = 4 + 4 * index;
        let (start, end) = (offsets.u32()? as usize, offsets.u32()? as usize);
        let bytes = 4 + 4 * (self.count + 1);
        let text = self
            .payload
            .get(bytes + start..bytes + end)
            .ok_or(IngestError("string bytes out of range"))?;
        std::str::from_utf8(text)
            .map(Some)
            .map_err(|_| IngestError("string is not UTF-8"))
    }

    /// A string reference that must be present.
    pub fn required(&self, index: u32) -> Result<&'a str, IngestError> {
        self.get(index)?
            .ok_or(IngestError("a required string is absent"))
    }
}

/// A bounds-checked little-endian reader over one section's payload.
pub struct Cursor<'a> {
    payload: &'a [u8],
    pub at: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(payload: &'a [u8]) -> Self {
        Self { payload, at: 0 }
    }

    pub fn u32(&mut self) -> Result<u32, IngestError> {
        let bytes = self
            .payload
            .get(self.at..self.at + 4)
            .ok_or(IngestError("section is truncated"))?;
        self.at += 4;
        Ok(u32::from_le_bytes(bytes.try_into().expect("four bytes")))
    }

    pub fn f64(&mut self) -> Result<f64, IngestError> {
        let bytes = self
            .payload
            .get(self.at..self.at + 8)
            .ok_or(IngestError("section is truncated"))?;
        self.at += 8;
        Ok(f64::from_le_bytes(bytes.try_into().expect("eight bytes")))
    }

    /// Skip to the next 8-byte boundary, as `FrameWriter::pad` wrote it
    /// (payloads start 8-aligned in the frame).
    pub fn align8(&mut self) {
        self.at = self.at.div_ceil(8) * 8;
    }

    pub fn bytes(&mut self, length: usize) -> Result<&'a [u8], IngestError> {
        let bytes = self
            .payload
            .get(self.at..self.at + length)
            .ok_or(IngestError("section is truncated"))?;
        self.at += length;
        Ok(bytes)
    }
}

/// A parsed frame: its sections in order and its string table.
pub struct Frame<'a> {
    pub sections: Vec<Section<'a>>,
    pub strings: Strings<'a>,
}

pub fn parse(frame: &[u8]) -> Result<Frame<'_>, IngestError> {
    if frame.len() < 16 || frame[..4] != MAGIC || u16::from_le_bytes([frame[4], frame[5]]) != FORMAT
    {
        return Err(IngestError("not an SCXF frame of this format"));
    }
    let count = u16::from_le_bytes([frame[6], frame[7]]);
    let mut sections = Vec::with_capacity(count as usize);
    let mut strings = Strings::default();
    let mut at = 16;
    for _ in 0..count {
        let header = frame
            .get(at..at + 8)
            .ok_or(IngestError("section header is truncated"))?;
        let kind = u16::from_le_bytes([header[0], header[1]]);
        let revision = u16::from_le_bytes([header[2], header[3]]);
        let length = u32::from_le_bytes(header[4..8].try_into().expect("four bytes")) as usize;
        let payload = frame
            .get(at + 8..at + 8 + length)
            .ok_or(IngestError("section payload is truncated"))?;
        if kind == section::STRINGS {
            strings = Strings::new(payload)?;
        } else {
            sections.push(Section {
                kind,
                revision,
                payload,
            });
        }
        at += 8 + length;
    }
    Ok(Frame { sections, strings })
}

/// What persists between ingested frames: the source's market table.
#[derive(Default)]
pub struct IngestState {
    /// STATUS can certify only a position table decoded since the last refusal.
    pub(crate) positions_decoded: bool,
    /// When the frame being applied was written, on this host's clock; `None` until the
    /// source's clock offset is known.
    pub(crate) frame_written_at: Option<f64>,
    /// The source's market symbols, by its market index.
    pub source_markets: Vec<String>,
    /// The source's native market ids, by its market index.
    pub source_market_ids: Vec<String>,
    /// The source's ticker symbols, by its ticker row (`TICKER_DELTAS` indexes these).
    pub source_tickers: Vec<String>,
    /// The source's leverage limits, by its market index: private metadata
    /// (Binance leverage brackets) this engine's public instrument read lacks.
    #[cfg(any(test, feature = "source-leverage"))]
    pub source_leverage: Vec<MinMax>,
    /// Source leverage not yet applied to this engine's own markets.
    #[cfg(any(test, feature = "source-leverage"))]
    leverage_pending: bool,
}

impl IngestState {
    pub fn symbol(&self, market: u32) -> Result<&str, IngestError> {
        self.source_markets
            .get(market as usize)
            .map(String::as_str)
            .ok_or(IngestError("market index outside the source's table"))
    }
}

/// What an applied frame changed, for the engine's follow-up work.
#[derive(Default, Debug, PartialEq)]
pub struct Applied {
    /// An ORDERS section was applied: the source's orders stand as reconciled.
    pub orders: bool,
    pub positions: bool,
    /// A STATUS section (loaded bits and the hedge flag) was applied.
    pub status: bool,
    /// A SETTINGS section, the source's whole settings table, was applied.
    pub settings: bool,
    /// The source's VENUE_STATE payload, for `Venue::apply_venue_state`.
    pub venue_state: Option<Vec<u8>>,
    /// The source's `order_read_covers` bit, from a frame carrying CAPABILITIES.
    pub read_covers: Option<bool>,
    /// A valid `ORDERS_READ` revision 1; malformed or another revision reads as absent.
    pub orders_read: Option<ReadCovers>,
}

/// The source's read covers (`Store::write_orders_read`), on its clock: the
/// account cover, and each symbol's newer one. A full table each frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReadCovers {
    /// Send times of real order reads, not a frame's own stamp.
    pub from_reads: bool,
    pub account: Option<f64>,
    pub symbols: Vec<(String, f64)>,
}

impl ReadCovers {
    /// What speaks for `symbol` (`""`: every symbol, so the account alone).
    pub fn cover(&self, symbol: &str) -> Option<f64> {
        if symbol.is_empty() {
            return self.account;
        }
        let own = self
            .symbols
            .iter()
            .find(|(covered, _)| covered == symbol)
            .map(|(_, sent)| *sent);
        match (self.account, own) {
            (Some(account), Some(own)) => Some(account.max(own)),
            (account, own) => account.or(own),
        }
    }
}

/// A snapshot that could not be applied says nothing about any row, but the rows it would
/// have replaced are no longer current: unload them, keeping rows and kept lost-order copies
/// (a reset would push those copies out of their bounded cache).
pub fn unload_account(store: &mut Store) {
    store.set_loaded(|bits| {
        bits.orders = false;
        bits.orders_stale = false;
        bits.positions = false;
        bits.positions_complete = false;
        bits.positions_stale = false;
        bits.balance = false;
    });
}

/// Apply one parsed frame. `snapshot` resets the account sections, once MARKETS is read.
pub fn apply(
    store: &mut Store,
    state: &mut IngestState,
    frame: &Frame<'_>,
    snapshot: bool,
) -> Result<Applied, IngestError> {
    if snapshot {
        state.positions_decoded = false;
    }
    // MARKETS first: every other section indexes the source's table.
    for section in frame.sections.iter().filter(|s| s.kind == section::MARKETS) {
        if let Err(error) = markets(state, frame, section) {
            state.positions_decoded = false;
            store.invalidate_positions();
            if snapshot {
                unload_account(store);
            }
            return Err(error);
        }
    }
    if snapshot {
        store.reset_account();
    }
    let mut applied = Applied::default();
    #[cfg(any(test, feature = "source-leverage"))]
    if state.leverage_pending {
        apply_leverage(store, state);
    }
    // A snapshot has already reset the account, so one failing section must not cost
    // the others, ORDERS above all: the first error still refuses the frame (TEAL-290).
    let mut first_error = None;
    let mut failed = Vec::new();
    for section in &frame.sections {
        let result = (|| -> Result<(), IngestError> {
            match section.kind {
                section::MARKETS => {}
                section::TICKERS => tickers(store, &mut *state, frame, section)?,
                section::TICKER_DELTAS => ticker_deltas(store, state, frame, section)?,
                section::TICKER_OBSERVATIONS => {
                    if section.revision != 0 || !section.payload.len().is_multiple_of(32) {
                        return Err(IngestError("invalid ticker observation section"));
                    }
                    // Validate the whole observation batch before changing any reference.
                    for apply in [false, true] {
                        let mut cursor = Cursor::new(section.payload);
                        while cursor.at < section.payload.len() {
                            let row = cursor.f64()?;
                            let times = [cursor.f64()?, cursor.f64()?, cursor.f64()?];
                            if row.fract() != 0.
                                || !(0.0..state.source_tickers.len() as f64).contains(&row)
                                || times.iter().any(|v| {
                                    !(v.is_finite() && *v >= 0. || *v == f64::NEG_INFINITY)
                                })
                            {
                                return Err(IngestError("invalid ticker observation"));
                            }
                            if store
                                .tickers()
                                .get(row as usize)
                                .map(|ticker| &ticker.symbol)
                                != state.source_tickers.get(row as usize)
                            {
                                return Err(IngestError("ticker observation identity mismatch"));
                            }
                            if apply {
                                store.import_observation_times(row as u32, times);
                            }
                        }
                    }
                }
                section::TICKER_REFERENCES => {
                    ticker_references(store, state.frame_written_at, frame, section)?
                }
                section::ORDERS => {
                    orders(store, state, frame, section)?;
                    applied.orders = true;
                }
                section::POSITIONS => {
                    if let Err(error) = positions(store, state, frame, section) {
                        state.positions_decoded = false;
                        store.invalidate_positions();
                        return Err(error);
                    }
                    applied.positions = true;
                    state.positions_decoded = true;
                }
                section::BALANCE => balance(store, state, frame, section)?,
                section::SETTINGS => {
                    settings(store, state, frame, section)?;
                    applied.settings = true;
                }
                section::STATUS => {
                    status(store, state, frame, section)?;
                    applied.status = true;
                }
                section::ORDERS_STALE_SYMBOLS => {
                    // Anything unreadable leaves the whole account stale, as STATUS said.
                    if let Some(symbols) = orders_stale_symbols(frame, section)
                        && store.loaded().orders_stale
                    {
                        store.set_orders_stale_symbols(symbols);
                    }
                }
                section::POSITIONS_COMPLETE_EXCEPT => {
                    // Anything unreadable leaves the list plainly incomplete, as STATUS said.
                    if let Some(names) = positions_complete_except(frame, section) {
                        store.set_positions_except(names);
                    }
                }
                section::VENUE_STATE => {
                    applied.venue_state = Some(venue_state(section)?.to_vec());
                }
                section::CAPABILITIES => {
                    applied.read_covers = Cursor::new(section.payload)
                        .u32()
                        .ok()
                        .map(|flags| flags & 1 << crate::Capabilities::ORDER_READ_COVERS_BIT != 0);
                }
                section::ORDERS_READ => applied.orders_read = orders_read(frame, section),
                // Books, candles, fills and the rest are the data source's display
                // data: the UI takes them from the source, a writer never reads them.
                _ => {}
            }
            Ok(())
        })();
        if let Err(error) = result {
            first_error.get_or_insert(error);
            failed.push(section.kind);
        }
    }
    let proof_allowed = state.positions_decoded
        && (!applied.positions || applied.status)
        && !failed.contains(&section::STATUS);
    if let Some(error) = first_error {
        // A STATUS past the failure may have called the failed table loaded.
        store.set_loaded(|bits| {
            bits.orders &= !failed.contains(&section::ORDERS);
            bits.positions &= !failed.contains(&section::POSITIONS);
            bits.positions_complete &= bits.positions && proof_allowed;
            bits.balance &= !failed.contains(&section::BALANCE);
        });
        if !proof_allowed {
            store.invalidate_positions();
        }
        return Err(error);
    }
    // A snapshot's STATUS cannot prove a table the same frame did not carry, and a
    // table that arrives without its STATUS cannot keep the previous table's proof.
    if !proof_allowed {
        store.invalidate_positions();
    }
    Ok(applied)
}

/// `ORDERS_READ` revision 1 (`Store::write_orders_read`). `None` for anything
/// else: a source bug must not stall the page's frames, and absent lifts nothing.
fn orders_read(frame: &Frame<'_>, section: &Section<'_>) -> Option<ReadCovers> {
    if section.revision != 1 {
        return None;
    }
    let mut cursor = Cursor::new(section.payload);
    let count = cursor.u32().ok()? as usize;
    if count > section.payload.len() / 12 {
        return None;
    }
    cursor.align8();
    let account = match cursor.f64().ok()? {
        sent if sent.is_nan() => None,
        sent if sent.is_finite() => Some(sent),
        _ => return None,
    };
    let mut symbols = Vec::with_capacity(count);
    for _ in 0..count {
        let symbol = frame.strings.required(cursor.u32().ok()?).ok()?;
        symbols.push((symbol.to_owned(), 0.0));
    }
    cursor.align8();
    for (symbol, sent) in &mut symbols {
        *sent = cursor.f64().ok().filter(|sent| sent.is_finite())?;
        if symbol.is_empty() {
            return None;
        }
    }
    (cursor.at == section.payload.len()).then_some(ReadCovers {
        from_reads: true,
        account,
        symbols,
    })
}

/// `POSITIONS_COMPLETE_EXCEPT` (`Store::write`): what the STATUS before it calls incomplete.
fn positions_complete_except(frame: &Frame<'_>, section: &Section<'_>) -> Option<Vec<Box<str>>> {
    let mut cursor = Cursor::new(section.payload);
    let count = cursor.u32().ok()? as usize;
    if section.revision != 0
        || count == 0
        || count > crate::store::MAX_POSITIONS_EXCEPT
        || count > section.payload.len() / 4
    {
        return None;
    }
    (0..count)
        .map(|_| {
            let name = frame.strings.required(cursor.u32().ok()?).ok()?;
            (!name.is_empty()).then(|| name.into())
        })
        .collect()
}

/// `ORDERS_STALE_SYMBOLS` (`Store::write`): the symbols the STATUS before it calls stale.
fn orders_stale_symbols(frame: &Frame<'_>, section: &Section<'_>) -> Option<Vec<Box<str>>> {
    let mut cursor = Cursor::new(section.payload);
    let count = cursor.u32().ok()? as usize;
    if section.revision != 0 || count == 0 || count > section.payload.len() / 4 {
        return None;
    }
    (0..count)
        .map(|_| {
            let symbol = frame.strings.required(cursor.u32().ok()?).ok()?;
            (!symbol.is_empty()).then(|| symbol.into())
        })
        .collect()
}

/// `VENUE_STATE`: a u32 length, then the venue's own encoding.
fn venue_state<'a>(section: &Section<'a>) -> Result<&'a [u8], IngestError> {
    let mut cursor = Cursor::new(section.payload);
    let length = cursor.u32()? as usize;
    cursor.bytes(length)
}

// Section decoders. Owners: MARKETS, TICKERS (+deltas), STATUS m26ps4;
// BALANCE (+coins), SETTINGS tbz5hr; ORDERS, POSITIONS, VENUE_STATE fe7lgm.
// Each mirrors its writer in `Store::write` and is round-trip tested there.

/// `MARKETS` (`Store::write_markets`): the source's table, which later sections
/// index. This engine keeps its own market rows from its public instrument read.
fn markets(
    state: &mut IngestState,
    frame: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    if section.revision > 1 {
        return Err(IngestError("unknown MARKETS revision"));
    }
    let mut cursor = Cursor::new(section.payload);
    let count = cursor.u32()? as usize;
    let (mut symbols, mut ids) = (Vec::with_capacity(count), Vec::with_capacity(count));
    for _ in 0..count {
        let [id, symbol, _base, _quote] =
            [cursor.u32()?, cursor.u32()?, cursor.u32()?, cursor.u32()?];
        ids.push(frame.strings.required(id)?.to_owned());
        symbols.push(frame.strings.required(symbol)?.to_owned());
    }
    // Flags, then ten f64 columns (and revision 1's pretty-symbol refs).
    cursor.bytes(4 * count)?;
    cursor.align8();
    let columns = cursor.at;
    cursor.bytes(8 * 10 * count)?;
    if section.revision >= 1 {
        cursor.bytes(4 * count)?;
    }
    state.source_markets = symbols;
    state.source_market_ids = ids;
    #[cfg(any(test, feature = "source-leverage"))]
    source_leverage(state, section.payload, columns, count)?;
    #[cfg(not(any(test, feature = "source-leverage")))]
    let _ = columns;
    Ok(())
}

/// Keep the source's leverage limits (MARKETS columns four and five).
#[cfg(any(test, feature = "source-leverage"))]
fn source_leverage(
    state: &mut IngestState,
    payload: &[u8],
    columns: usize,
    count: usize,
) -> Result<(), IngestError> {
    let mut cursor = Cursor::new(payload);
    cursor.at = columns + 8 * 4 * count;
    let mut column = || {
        (0..count)
            .map(|_| cursor.f64())
            .collect::<Result<Vec<_>, _>>()
    };
    let (min, max) = (column()?, column()?);
    state.source_leverage = min
        .into_iter()
        .zip(max)
        .map(|(min, max)| MinMax { min, max })
        .collect();
    state.leverage_pending = true;
    Ok(())
}

/// Give this engine's markets the source's leverage limits, once its own
/// instrument read has loaded them; until then each frame tries again.
#[cfg(any(test, feature = "source-leverage"))]
fn apply_leverage(store: &mut Store, state: &mut IngestState) {
    if !store.loaded().markets {
        return;
    }
    let limits: std::collections::HashMap<&str, MinMax> = state
        .source_markets
        .iter()
        .map(String::as_str)
        .zip(state.source_leverage.iter().copied())
        .collect();
    let changed = store.markets().iter().any(|market| {
        limits
            .get(market.symbol.as_str())
            .is_some_and(|limit| *limit != market.limits.leverage)
    });
    if changed {
        store.update_markets(|market| {
            if let Some(limit) = limits.get(market.symbol.as_str()) {
                market.limits.leverage = *limit;
            }
        });
    }
    state.leverage_pending = false;
}

/// A ticker's numeric fields in `store::TICKER_FIELDS` order; midpoint `NaN` is absent.
fn set_ticker_field(ticker: &mut Ticker, field: usize, value: f64) {
    match field {
        0 => ticker.bid = value,
        1 => ticker.ask = value,
        2 => ticker.last = value,
        3 => ticker.mark = value,
        4 => ticker.index = value,
        5 => ticker.percentage = value,
        6 => ticker.open_interest = value,
        7 => ticker.funding_rate = value,
        8 => ticker.funding_time = value,
        9 => ticker.volume = value,
        10 => ticker.quote_volume = value,
        _ => ticker.mid_price = (!value.is_nan()).then_some(value),
    }
}

/// `TICKERS` (`Store::write_tickers`): the source's full ticker table. Rows name
/// a source market, or carry their own symbol and id in the identity tail.
fn tickers(
    store: &mut Store,
    state: &mut IngestState,
    frame: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    if section.revision > 1 {
        return Err(IngestError("unknown TICKERS revision"));
    }
    let mut cursor = Cursor::new(section.payload);
    let count = cursor.u32()? as usize;
    let markets = (0..count)
        .map(|_| cursor.u32())
        .collect::<Result<Vec<_>, _>>()?;
    cursor.align8();
    let columns = if section.revision >= 1 {
        TICKER_COLUMNS
    } else {
        11
    };
    let mut rows = vec![Ticker::default(); count];
    for column in 0..columns {
        for row in &mut rows {
            set_ticker_field(row, column, cursor.f64()?);
        }
    }
    // The identity tail is present exactly when its 8 bytes per row follow.
    let tail = count > 0 && section.payload.len() - cursor.at >= 8 * count;
    if tail {
        for row in &mut rows {
            row.symbol = frame.strings.required(cursor.u32()?)?.to_owned();
        }
        for row in &mut rows {
            row.id = frame.strings.required(cursor.u32()?)?.to_owned();
        }
    } else {
        for (row, &market) in rows.iter_mut().zip(&markets) {
            row.symbol = state.symbol(market)?.to_owned();
            row.id = state
                .source_market_ids
                .get(market as usize)
                .ok_or(IngestError("market index outside the source's table"))?
                .clone();
        }
    }
    state.source_tickers = rows.iter().map(|row| row.symbol.clone()).collect();
    store.set_tickers(rows);
    #[cfg(feature = "command-ticker-interest")]
    for row in 0..count {
        store.date_source_ticker(row);
    }
    Ok(())
}

/// `TICKER_REFERENCES`: every row is checked before any price is dated.
fn ticker_references(
    store: &mut Store,
    written_at: Option<f64>,
    frame: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    if section.revision != 0 || !section.payload.len().is_multiple_of(32) {
        return Err(IngestError("invalid ticker reference section"));
    }
    // The ages count from the write, so time spent on the way here makes a price older too.
    let written_at = written_at.map_or(store.clock(), |at| at.min(store.clock()));
    for apply in [false, true] {
        let mut cursor = Cursor::new(section.payload);
        while cursor.at < section.payload.len() {
            let symbol = frame.strings.required(cursor.u32()?)?;
            cursor.u32()?;
            let ages = [cursor.f64()?, cursor.f64()?, cursor.f64()?];
            if ages.iter().any(|age| age.is_infinite() || *age < 0.0) {
                return Err(IngestError("invalid ticker reference age"));
            }
            if apply {
                store.see_references_again(symbol, ages.map(|age| written_at - age));
            }
        }
    }
    Ok(())
}

/// `TICKER_DELTAS`: per changed ticker, its source row, a field mask and the
/// masked values in field order.
fn ticker_deltas(
    store: &mut Store,
    state: &IngestState,
    _: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    let mut cursor = Cursor::new(section.payload);
    while cursor.at < section.payload.len() {
        let (row, mask) = (cursor.f64()?, cursor.f64()?);
        let whole = |value: f64, limit: f64| value.fract() == 0.0 && (0.0..limit).contains(&value);
        if !whole(row, u32::MAX as f64) || !whole(mask, (1u32 << TICKER_COLUMNS) as f64) {
            return Err(IngestError("ticker delta row or mask is malformed"));
        }
        let (row, mask) = (row as usize, mask as u16);
        let mut values = [None; TICKER_COLUMNS];
        for (field, value) in values.iter_mut().enumerate() {
            if mask & (1 << field) != 0 {
                *value = Some(cursor.f64()?);
            }
        }
        // By row, not symbol: a duplicate symbol must not redirect an earlier row.
        let symbol = state
            .source_tickers
            .get(row)
            .ok_or(IngestError("ticker row outside the source's table"))?;
        if store.tickers().get(row).map(|ticker| &ticker.symbol) != Some(symbol) {
            return Err(IngestError(
                "ticker row no longer matches the source's table",
            ));
        }
        store.update_ticker_at(row as u32, |ticker| {
            for (field, value) in values.iter().enumerate() {
                if let Some(value) = value {
                    set_ticker_field(ticker, field, *value);
                }
            }
        });
        #[cfg(feature = "command-ticker-interest")]
        store.date_source_ticker(row);
    }
    Ok(())
}

/// The `index`th variant of a fieldless enum in declaration order, as
/// `variant as u32` wrote it; `None` for an out-of-range wire value.
fn nth<T: Copy>(variants: &[T], index: u32) -> Result<T, IngestError> {
    variants
        .get(index as usize)
        .copied()
        .ok_or(IngestError("enum value out of range"))
}

/// `nth` for an optional enum written as `variant + 1`, zero when absent.
fn optional<T: Copy>(variants: &[T], value: u32) -> Result<Option<T>, IngestError> {
    match value {
        0 => Ok(None),
        value => nth(variants, value - 1).map(Some),
    }
}

/// A column of `count` f64s, `None` where the writer stored NaN for absent.
fn present(value: f64) -> Option<f64> {
    (!value.is_nan()).then_some(value)
}

/// `ORDERS` (revision 1, `Store::write_orders`): replaces the order list.
fn orders(
    store: &mut Store,
    _: &IngestState,
    frame: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    use crate::model::{
        Order, OrderExtra, OrderSide, OrderStatus, OrderType, RejectReason, StopTriggerType,
        TimeInForce,
    };
    use OrderStatus as S;
    use OrderType as K;
    const STATUS: [S; 6] = [
        S::Open,
        S::Closed,
        S::Canceled,
        S::Creating,
        S::Updating,
        S::Canceling,
    ];
    const KIND: [K; 6] = [
        K::Market,
        K::Limit,
        K::Conditional,
        K::StopLoss,
        K::TakeProfit,
        K::TrailingStopLoss,
    ];
    const SIDE: [OrderSide; 2] = [OrderSide::Buy, OrderSide::Sell];
    const TIF: [TimeInForce; 4] = [
        TimeInForce::GoodTillCancel,
        TimeInForce::ImmediateOrCancel,
        TimeInForce::FillOrKill,
        TimeInForce::PostOnly,
    ];
    const TRIGGER: [StopTriggerType; 3] = [
        StopTriggerType::MarkPrice,
        StopTriggerType::LastPrice,
        StopTriggerType::IndexPrice,
    ];
    const REJECT: [RejectReason; 3] = [
        RejectReason::PostOnly,
        RejectReason::InsufficientBalance,
        RejectReason::ReduceOnly,
    ];
    if section.revision != 1 {
        return Err(IngestError("unsupported ORDERS revision"));
    }
    let strings = &frame.strings;
    let mut c = Cursor::new(section.payload);
    let count = c.u32()? as usize;
    let mut refs = Vec::with_capacity(count);
    for _ in 0..count {
        refs.push((c.u32()?, c.u32()?, c.u32()?));
    }
    for _ in 0..count {
        c.u32()?; // market index: rows carry their own symbol string
    }
    let mut enums = Vec::with_capacity(count);
    for _ in 0..count {
        enums.push(c.u32()?);
    }
    c.align8();
    let mut columns = [(); 11].map(|_| Vec::with_capacity(count));
    for column in &mut columns {
        for _ in 0..count {
            column.push(c.f64()?);
        }
    }
    use crate::model::order_trigger_word as word;
    let mut extra_triggers = Vec::with_capacity(count);
    for _ in 0..count {
        extra_triggers.push(c.u32()?);
    }
    let mut orders = Vec::with_capacity(count);
    for i in 0..count {
        let symbol = strings.required(c.u32()?)?.to_owned();
        let (id, client_order_id, parent_id) = refs[i];
        let packed = enums[i];
        let flags = (packed >> 16) & 0xff;
        let tif_trigger = packed >> 24;
        let column = |n: usize| columns[n][i];
        let tp_sl = extra_triggers[i];
        let extra = OrderExtra {
            stop_scope: word::stop_scope(tp_sl),
            take_profit_known: false,
            stop_loss_known: false,
            tp_trigger_type: optional(&TRIGGER, (tp_sl >> word::TP_SHIFT) & word::TRIGGER_MASK)?,
            sl_trigger_type: optional(&TRIGGER, (tp_sl >> word::SL_SHIFT) & word::TRIGGER_MASK)?,
            remaining_native: present(column(7)),
            filled_in_placement_units: present(column(8)),
            remaining_notional: present(column(9)),
            conditional_order_price: present(column(10)),
            reject_reason: optional(&REJECT, flags >> 4)?,
            native_algo: tp_sl & word::NATIVE_ALGO != 0,
            stop_loss_absent: tp_sl & word::STOP_LOSS_ABSENT != 0,
            position_side: word::position_side(tp_sl),
            taken: tp_sl & word::TAKEN != 0,
        };
        orders.push(Order {
            id: strings.required(id)?.to_owned(),
            parent_id: strings.get(parent_id)?.map(str::to_owned),
            status: nth(&STATUS, packed & 0xff)?,
            symbol,
            kind: nth(&KIND, (packed >> 8) & 0xff)?,
            side: nth(&SIDE, flags & 1)?,
            price: column(0),
            amount: column(1),
            filled: column(2),
            remaining: column(3),
            reduce_only: flags & 2 != 0,
            close: (flags & 8 != 0).then_some(flags & 4 != 0),
            client_order_id: strings.get(client_order_id)?.map(str::to_owned),
            time_in_force: optional(&TIF, tif_trigger & 0xf)?,
            last_update: column(4),
            trigger_type: optional(&TRIGGER, tif_trigger >> 4)?,
            take_profit: present(column(5)),
            stop_loss: present(column(6)),
            extra: (extra != OrderExtra::default()).then_some(extra),
        });
    }
    // Rows alone do not end a gap: the producer says so in the STATUS it sends with it.
    store.set_orders_part(orders, None);
    Ok(())
}

/// `POSITIONS` (revision 2, `Store::write_positions`): replaces the positions.
fn positions(
    store: &mut Store,
    _: &IngestState,
    frame: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    use crate::model::{MarginType, Position, PositionMode, PositionSide};
    const SIDE: [PositionSide; 2] = [PositionSide::Long, PositionSide::Short];
    const MARGIN: [MarginType; 2] = [MarginType::Isolated, MarginType::Cross];
    const MODE: [PositionMode; 2] = [PositionMode::Hedged, PositionMode::Oneway];
    if section.revision != 2 {
        return Err(IngestError("unsupported POSITIONS revision"));
    }
    let strings = &frame.strings;
    let mut c = Cursor::new(section.payload);
    let count = c.u32()? as usize;
    for _ in 0..count {
        c.u32()?; // market index: rows carry their own symbol string
    }
    let mut enums = Vec::with_capacity(count);
    for _ in 0..count {
        enums.push(c.u32()?);
    }
    c.align8();
    let mut columns = [(); 11].map(|_| Vec::with_capacity(count));
    for column in &mut columns {
        for _ in 0..count {
            column.push(c.f64()?);
        }
    }
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        ids.push(strings.required(c.u32()?)?.to_owned());
    }
    let mut positions = Vec::with_capacity(count);
    let mut native_extras = Vec::with_capacity(count);
    for (i, id) in ids.into_iter().enumerate() {
        let packed = enums[i];
        let column = |n: usize| columns[n][i];
        // Match wire.mjs exactly. Raw sizing columns 0/1/5 remain unfiltered;
        // NaN is the optional/null sentinel, but infinities are never display data.
        let finite = |n: usize, name| {
            if column(n).is_finite() {
                Ok(column(n))
            } else {
                Err(IngestError(name))
            }
        };
        let optional_number = |n: usize, name| {
            if column(n).is_nan() {
                Ok(None)
            } else {
                finite(n, name).map(Some)
            }
        };
        let leverage = finite(2, "invalid Position leverage")?;
        let unrealized_pnl = finite(3, "invalid Position unrealizedPnl")?;
        let liquidation_price = column(6);
        if !liquidation_price.is_nan()
            && (!liquidation_price.is_finite() || liquidation_price <= 0.)
        {
            return Err(IngestError("invalid Position liquidationPrice"));
        }
        let realized_pnl = optional_number(4, "invalid Position realizedPnl")?;
        let margin_size = optional_number(7, "invalid Position marginSize")?;
        let last_update = optional_number(8, "invalid Position lastUpdate")?;
        // Presence, not the payload sentinel, decides absence. Match the JS
        // decoder: ignore absent payloads, refuse every non-finite present one.
        let native = |n: usize, bit: u32| {
            if packed & (1_u32 << bit) == 0_u32 {
                Ok(None)
            } else if column(n).is_finite() {
                Ok(Some(column(n)))
            } else {
                Err(IngestError(if n == 9 {
                    "invalid Position contractsNative"
                } else {
                    "invalid Position unrealizedPnlNative"
                }))
            }
        };
        native_extras.push([native(9, 24)?, native(10, 25)?]);
        positions.push(Position {
            id,
            symbol: strings.required(c.u32()?)?.to_owned(),
            side: nth(&SIDE, packed & 0xff)?,
            entry_price: column(0),
            notional: column(1),
            leverage,
            margin_type: optional(&MARGIN, (packed >> 8) & 0xff)?,
            position_mode: optional(&MODE, (packed >> 16) & 0xff)?,
            unrealized_pnl,
            realized_pnl,
            contracts: column(5),
            liquidation_price,
            margin_size,
            last_update,
        });
    }
    store.set_frame_positions(positions, native_extras);
    Ok(())
}

/// The aggregate, then the collateral tail, then the per-currency tail (whose
/// flag bit 0 says the source has no collateral). An absent tail keeps the
/// store's own, as the writer omits a tail the source never supplied.
fn balance(
    store: &mut Store,
    _: &IngestState,
    frame: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    let mut cursor = Cursor::new(section.payload);
    let aggregate = |cursor: &mut Cursor<'_>| -> Result<Balance, IngestError> {
        Ok(Balance {
            used: cursor.f64()?,
            free: cursor.f64()?,
            total: cursor.f64()?,
            upnl: cursor.f64()?,
        })
    };
    let balance = aggregate(&mut cursor)?;
    store.set_balance(balance);
    if cursor.at >= section.payload.len() {
        return Ok(());
    }
    let count = cursor.u32()? as usize;
    let bases = (0..count)
        .map(|_| frame.strings.required(cursor.u32()?))
        .collect::<Result<Vec<_>, _>>()?;
    cursor.align8();
    let amounts = (0..count)
        .map(|_| cursor.f64())
        .collect::<Result<Vec<_>, _>>()?;
    let notionals = (0..count)
        .map(|_| cursor.f64())
        .collect::<Result<Vec<_>, _>>()?;
    let coins = bases
        .into_iter()
        .zip(amounts.into_iter().zip(notionals))
        .map(|(base, (amount, notional))| CoinBalance {
            base: base.to_owned(),
            amount,
            notional,
        })
        .collect();
    if cursor.at >= section.payload.len() {
        store.set_coin_balances(coins);
        return Ok(());
    }
    let count = cursor.u32()? as usize;
    let flags = cursor.u32()?;
    let names = (0..count)
        .map(|_| frame.strings.required(cursor.u32()?))
        .collect::<Result<Vec<_>, _>>()?;
    cursor.align8();
    let mut columns = [const { Vec::new() }; 4];
    for column in &mut columns {
        *column = (0..count)
            .map(|_| cursor.f64())
            .collect::<Result<Vec<_>, _>>()?;
    }
    let [totals, free, used, upnl] = columns;
    let currencies = (0..count)
        .map(|i| CurrencyBalance {
            currency: names[i].to_owned(),
            balance: Balance {
                total: totals[i],
                free: free[i],
                used: used[i],
                upnl: upnl[i],
            },
        })
        .collect();
    if flags & 1 == 0 {
        store.set_coin_balances(coins);
    } else {
        store.clear_coin_balances();
    }
    store.set_currency_balances(currencies);
    Ok(())
}

/// Rows of market ref and margin type, then scalar, buy and sell leverage
/// columns, then (revision one) symbol refs. Every row keys by symbol, so a
/// setting for a market the source has not listed survives. A side leverage
/// equal to the scalar was written for an unset side and decodes as unset.
fn settings(
    store: &mut Store,
    state: &IngestState,
    frame: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    if section.revision > 1 {
        return Err(IngestError("unknown SETTINGS revision"));
    }
    let mut cursor = Cursor::new(section.payload);
    let count = cursor.u32()? as usize;
    let markets = (0..count)
        .map(|_| cursor.u32())
        .collect::<Result<Vec<_>, _>>()?;
    let margins = (0..count)
        .map(|_| cursor.u32())
        .collect::<Result<Vec<_>, _>>()?;
    cursor.align8();
    let mut column = || {
        (0..count)
            .map(|_| cursor.f64())
            .collect::<Result<Vec<_>, _>>()
    };
    let (leverage, buy, sell) = (column()?, column()?, column()?);
    let symbols = if section.revision >= 1 {
        (0..count)
            .map(|_| frame.strings.required(cursor.u32()?))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        markets
            .iter()
            .map(|market| state.symbol(*market))
            .collect::<Result<Vec<_>, _>>()?
    };
    let side = |value: f64, scalar: f64| (value.to_bits() != scalar.to_bits()).then_some(value);
    store.replace_settings((0..count).map(|i| {
        (
            symbols[i],
            MarketSetting {
                leverage: leverage[i],
                margin_type: match margins[i] {
                    1 => Some(MarginType::Isolated),
                    2 => Some(MarginType::Cross),
                    _ => None,
                },
                buy_leverage: side(buy[i], leverage[i]),
                sell_leverage: side(sell[i], leverage[i]),
            },
        )
    }));
    Ok(())
}

/// `STATUS`: the source's loaded bits, hedged flag and latency. This engine's
/// own instrument read owns its markets bit; the source's account bits rule.
fn status(
    store: &mut Store,
    _: &IngestState,
    _: &Frame<'_>,
    section: &Section<'_>,
) -> Result<(), IngestError> {
    use crate::wire::{loaded_flag, status_flag};
    let mut cursor = Cursor::new(section.payload);
    let (loaded, flags, latency) = (cursor.u32()?, cursor.u32()?, cursor.f64()?);
    let has = |flag: u32| loaded & flag != 0;
    // The section after this one names the symbols again when it is not the whole account.
    store.set_orders_stale_symbols(Vec::new());
    // The section after this one names the missing symbols again.
    store.set_positions_except(Vec::new());
    store.set_loaded(|bits| {
        bits.balance = has(loaded_flag::BALANCE);
        bits.orders = has(loaded_flag::ORDERS);
        bits.orders_stale = bits.orders && has(loaded_flag::ORDERS_STALE);
        bits.tickers = has(loaded_flag::TICKERS);
        bits.positions = has(loaded_flag::POSITIONS);
        bits.positions_complete = bits.positions && has(loaded_flag::POSITIONS_COMPLETE);
        bits.positions_stale = bits.positions && has(loaded_flag::POSITIONS_STALE);
    });
    store.set_hedged(flags & status_flag::HEDGED != 0);
    store.set_latency_sample(
        (flags & status_flag::LATENCY_MEASURED != 0 || latency > 0.0).then_some(latency),
    );
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::wire::FrameWriter;

    /// Encode `source`'s full account snapshot with the real writer and ingest
    /// it into a fresh store: the round trip every section decoder is tested by.
    pub(crate) fn round_trip(source: &Store) -> (Store, Applied) {
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        source.write(&source.account_snapshot(), &mut writer);
        let frame = writer.finish();
        let mut store = Store::default();
        let mut state = IngestState::default();
        let applied = apply(&mut store, &mut state, &parse(&frame).unwrap(), true).unwrap();
        (store, applied)
    }

    /// TEAL-290: a snapshot resets the account first, so a section that fails before
    /// ORDERS must not leave the page engine with no orders while its UI shows them.
    #[test]
    fn a_snapshot_keeps_its_orders_when_an_earlier_section_fails() {
        use crate::model::{Order, OrderSide, OrderStatus, OrderType};
        let mut source = Store::default();
        source.set_markets(vec![market("BTCUSDT")]);
        source.set_orders(vec![Order {
            id: "resting".into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            price: 90.0,
            amount: 1.0,
            filled: 0.0,
            remaining: 1.0,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 1.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }]);
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin(section::TICKER_OBSERVATIONS);
        writer.u32(1);
        writer.end();
        source.write(&source.account_snapshot(), &mut writer);
        let frame = writer.finish();
        let mut store = Store::default();
        let refused = apply(
            &mut store,
            &mut IngestState::default(),
            &parse(&frame).unwrap(),
            true,
        );
        assert!(
            refused.is_err(),
            "the malformed section still refuses the frame"
        );
        assert_eq!(store.orders(), source.orders());
        assert!(store.loaded().orders);
    }

    /// Claude on #4068 at c6890edb: a refused snapshot unloads the account, and the
    /// raw completeness bit the algos read must not outlive the positions table.
    #[test]
    fn a_refused_snapshot_clears_positions_completeness() {
        let mut store = Store::default();
        store.set_positions(vec![]);
        store.reconcile_positions(true);
        assert!(store.loaded().positions_complete);
        unload_account(&mut store);
        let loaded = store.loaded();
        assert!(!loaded.positions && !loaded.positions_complete);
    }

    #[test]
    fn a_failed_account_section_is_not_reported_loaded() {
        let mut source = Store::default();
        source.set_markets(vec![market("BTCUSDT")]);
        source.set_loaded(|bits| {
            bits.orders = true;
            bits.positions = true;
            bits.balance = true;
        });
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        source.write(&source.account_snapshot(), &mut writer);
        for kind in [section::ORDERS, section::POSITIONS, section::BALANCE] {
            writer.begin(kind);
            writer.u32(1);
            writer.end();
        }
        let frame = writer.finish();
        let mut store = Store::default();
        let parsed = parse(&frame).unwrap();
        assert!(apply(&mut store, &mut IngestState::default(), &parsed, true).is_err());
        let loaded = store.loaded();
        assert!(!loaded.orders && !loaded.positions && !loaded.balance);
    }

    #[test]
    fn a_snapshot_status_cannot_prove_a_positions_table_it_did_not_carry() {
        let status = |snapshot: bool, store: &mut Store| {
            let mut writer = FrameWriter::new(Vec::new(), 0.0);
            writer.begin(section::STATUS);
            writer.u32(
                crate::wire::loaded_flag::POSITIONS | crate::wire::loaded_flag::POSITIONS_COMPLETE,
            );
            writer.u32(0);
            writer.f64(0.0);
            writer.end();
            let frame = writer.finish();
            apply(
                store,
                &mut IngestState::default(),
                &parse(&frame).unwrap(),
                snapshot,
            )
            .unwrap();
        };
        let mut store = Store::default();
        status(true, &mut store);
        assert!(store.loaded().positions && !store.positions_complete());
        status(false, &mut store);
        assert!(
            !store.positions_complete(),
            "a delta STATUS cannot invent a decoded position table"
        );
    }

    #[test]
    fn positions_completeness_round_trips_and_tables_cannot_create_proof() {
        let mut source = Store::default();
        source.set_positions(vec![]);
        assert!(!round_trip(&source).0.positions_complete());
        source.reconcile_positions(true);
        let mut target = Store::default();
        let mut state = IngestState::default();
        ingest(&mut source, &mut state, &mut target, true);
        assert!(target.positions_complete());
        source.upsert_position(native_position());
        ingest(&mut source, &mut state, &mut target, false);
        assert!(
            target.positions_complete(),
            "a valid table carries existing source proof"
        );
        source.invalidate_positions();
        ingest(&mut source, &mut state, &mut target, false);
        assert!(!target.positions_complete());
    }

    /// TEAL-1258: the missing symbols travel beside the flag; without them nothing is proven.
    #[test]
    fn the_symbols_a_position_list_misses_round_trip_and_an_older_source_proves_nothing() {
        fn names(store: &Store) -> Vec<&str> {
            let except = store.positions_complete_except().iter();
            except.map(|name| &**name).collect()
        }
        let missing =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        let (mut source, mut target) = (Store::default(), Store::default());
        let mut state = IngestState::default();
        source.set_markets(vec![market("BTCUSDT")]);
        target.set_markets(vec![market("BTCUSDT")]);
        source.set_positions(vec![]);
        source.reconcile_positions_except(true, &missing(&["NEW-PERP"]));
        ingest(&mut source, &mut state, &mut target, true);
        assert_eq!(names(&target), ["NEW-PERP"]);
        assert!(target.positions_complete_for("BTCUSDT") && !target.positions_complete());
        source.upsert_position(native_position());
        ingest(&mut source, &mut state, &mut target, false);
        assert!(target.positions().len() == 1 && target.positions_complete_for("BTCUSDT"));
        // A second name moves no loaded bit, and is sent all the same.
        source.reconcile_positions_except(true, &missing(&["NEW-PERP", "OLD-PERP"]));
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(names(&target), ["NEW-PERP", "OLD-PERP"]);
        source.invalidate_positions();
        ingest(&mut source, &mut state, &mut target, false);
        assert!(names(&target).is_empty() && !target.positions_complete_for("BTCUSDT"));
        source.reconcile_positions(true);
        ingest(&mut source, &mut state, &mut target, false);
        assert!(target.positions_complete() && names(&target).is_empty());

        // A STATUS alone, as an older source sends, or beside names that cannot be read or are too many.
        let many = |count: u32| {
            let refs = std::iter::repeat_n(0, count as usize);
            Some(std::iter::once(count).chain(refs).collect())
        };
        let cases = [None, Some(vec![0]), Some(vec![2, 0]), many(65), many(64)];
        for refs in cases {
            let proves = refs.as_ref().is_some_and(|refs| refs[0] == 64);
            source.reconcile_positions_except(true, &missing(&["NEW-PERP"]));
            ingest(&mut source, &mut state, &mut target, false);
            assert!(target.positions_complete_for("BTCUSDT"), "control");
            source.invalidate_positions();
            let mut writer = FrameWriter::new(Vec::new(), 0.0);
            writer.begin(section::STATUS);
            writer.u32s([crate::wire::loaded_flag::POSITIONS, 0]);
            writer.f64(0.0);
            writer.end();
            if let Some(refs) = refs {
                assert_eq!(writer.string("NEW-PERP"), 0);
                writer.begin(section::POSITIONS_COMPLETE_EXCEPT);
                writer.u32s(refs);
                writer.end();
            }
            let frame = writer.finish();
            apply(&mut target, &mut state, &parse(&frame).unwrap(), false).unwrap();
            assert_eq!(target.positions_complete_for("BTCUSDT"), proves);
        }
    }

    /// `frameStore.test.ts` replays the same frames, so both readers prove the same.
    #[test]
    fn recorded_frames_prove_what_the_page_reads_from_them() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Step {
            step: String,
            frame: Vec<u8>,
            snapshot: bool,
            positions_complete: bool,
            positions_complete_except: Vec<Box<str>>,
        }
        let steps: Vec<Step> =
            serde_json::from_str(include_str!("../tests/fixtures/position-proof-frames.json"))
                .unwrap();
        assert!(!steps.is_empty());
        let (mut store, mut state) = (Store::default(), IngestState::default());
        for step in steps {
            let frame = parse(&step.frame).unwrap();
            apply(&mut store, &mut state, &frame, step.snapshot).unwrap();
            assert_eq!(
                store.positions_complete(),
                step.positions_complete,
                "{}",
                step.step
            );
            assert_eq!(
                store.positions_complete_except(),
                step.positions_complete_except,
                "{}",
                step.step
            );
        }
    }

    /// TEAL-933: rows that change during a gap travel without proof that the list is whole again.
    #[test]
    fn stale_orders_round_trip_and_rows_alone_do_not_clear_them() {
        let (mut source, mut target) = (Store::default(), Store::default());
        let mut state = IngestState::default();
        source.mark_orders_stale(0.);
        assert!(!source.loaded().orders_stale, "nothing to be stale");
        source.set_orders(Vec::new());
        ingest(&mut source, &mut state, &mut target, true);
        assert!(target.loaded().orders && !target.loaded().orders_stale);
        source.mark_orders_stale(0.);
        ingest(&mut source, &mut state, &mut target, false);
        assert!(target.loaded().orders && target.loaded().orders_stale);
        source.upsert_order(crate::model::Order {
            id: "gap".into(),
            parent_id: None,
            status: crate::model::OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind: crate::model::OrderType::Limit,
            side: crate::model::OrderSide::Buy,
            price: 90.0,
            amount: 1.0,
            filled: 0.0,
            remaining: 1.0,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 1.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        });
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(target.orders().len(), 1);
        assert!(target.loaded().orders_stale);
        assert!(round_trip(&source).0.loaded().orders_stale);
        source.set_orders(Vec::new());
        ingest(&mut source, &mut state, &mut target, false);
        assert!(target.loaded().orders && !target.loaded().orders_stale);
    }

    /// TEAL-992: the symbols travel beside the flag; without them it is the whole account's.
    #[test]
    fn stale_symbols_round_trip_and_an_older_source_stales_the_account() {
        let symbols = |store: &Store| -> Vec<String> {
            let held = store.orders_stale_symbols().iter();
            held.map(|symbol| symbol.to_string()).collect()
        };
        let (mut source, mut target) = (Store::default(), Store::default());
        let mut state = IngestState::default();
        source.set_orders(Vec::new());
        ingest(&mut source, &mut state, &mut target, true);
        source.mark_orders_stale_on("BTCUSDT");
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(symbols(&target), ["BTCUSDT"]);
        assert!(target.loaded().orders_stale && !target.orders_stale_everywhere());
        // A second symbol moves no loaded bit, and is sent all the same.
        source.mark_orders_stale_on("ETHUSDT");
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(symbols(&target), ["BTCUSDT", "ETHUSDT"]);
        assert_eq!(symbols(&round_trip(&source).0), ["BTCUSDT", "ETHUSDT"]);

        source.mark_orders_stale(1.);
        ingest(&mut source, &mut state, &mut target, false);
        assert!(target.orders_stale_everywhere(), "the account's own gap");
        source.set_orders(Vec::new());
        ingest(&mut source, &mut state, &mut target, false);
        assert!(!target.loaded().orders_stale);

        // A STATUS alone, as an older source sends, or beside symbols that cannot be read.
        for refs in [None, Some(vec![0]), Some(vec![2, 0])] {
            source.set_orders(Vec::new());
            source.mark_orders_stale_on("BTCUSDT");
            ingest(&mut source, &mut state, &mut target, false);
            assert!(!target.orders_stale_everywhere(), "control");
            let mut writer = FrameWriter::new(Vec::new(), 0.0);
            writer.begin(section::STATUS);
            let flags = crate::wire::loaded_flag::ORDERS | crate::wire::loaded_flag::ORDERS_STALE;
            writer.u32s([flags, 0]);
            writer.f64(0.0);
            writer.end();
            if let Some(refs) = refs {
                writer.begin(section::ORDERS_STALE_SYMBOLS);
                writer.u32s(refs);
                writer.end();
            }
            let frame = writer.finish();
            apply(&mut target, &mut state, &parse(&frame).unwrap(), false).unwrap();
            assert!(target.orders_stale_everywhere());
        }
    }

    /// TEAL-1099: the source alone says when its positions are listed again.
    #[test]
    fn stale_positions_round_trip_and_rows_alone_do_not_clear_them() {
        let (mut source, mut target) = (Store::default(), Store::default());
        let mut state = IngestState::default();
        source.set_positions(Vec::new());
        source.reconcile_positions(true);
        ingest(&mut source, &mut state, &mut target, true);
        assert!(target.positions_complete() && !target.loaded().positions_stale);
        source.mark_positions_stale(1.);
        ingest(&mut source, &mut state, &mut target, false);
        assert!(target.loaded().positions && target.loaded().positions_stale);
        assert!(!target.loaded().orders_stale);
        target.set_frame_positions(Vec::new(), Vec::new());
        assert!(target.loaded().positions_stale);
        assert!(round_trip(&source).0.loaded().positions_stale);
        source.set_positions(Vec::new());
        source.reconcile_positions(true);
        ingest(&mut source, &mut state, &mut target, false);
        assert!(target.positions_complete() && !target.loaded().positions_stale);
    }

    /// Copy of `frame` keeping only `kinds` and its string table, as a split route sends it.
    fn only(frame: &[u8], kinds: &[u16]) -> Vec<u8> {
        let mut out = frame[..16].to_vec();
        let mut count = 0u16;
        let mut at = 16;
        while at < frame.len() {
            let kind = u16::from_le_bytes([frame[at], frame[at + 1]]);
            let length = u32::from_le_bytes(frame[at + 4..at + 8].try_into().unwrap()) as usize;
            if kind == section::STRINGS || kinds.contains(&kind) {
                out.extend_from_slice(&frame[at..at + 8 + length]);
                count += 1;
            }
            at += 8 + length;
        }
        out[6..8].copy_from_slice(&count.to_le_bytes());
        out
    }

    /// Codex on #4068 at 435edbcd: a replacement table never inherits the previous
    /// population's proof. Only the STATUS beside it keeps or grants completeness.
    #[test]
    fn a_positions_table_without_its_status_cannot_inherit_proof() {
        let mut source = Store::default();
        source.set_positions(vec![]);
        source.reconcile_positions(true);
        let pending = source.take_pending();
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        source.write(&pending, &mut writer);
        let snapshot = writer.finish();
        let proven = || {
            let mut target = Store::default();
            let mut state = IngestState::default();
            apply(&mut target, &mut state, &parse(&snapshot).unwrap(), true).unwrap();
            assert!(target.positions_complete());
            (target, state)
        };
        source.upsert_position(native_position());
        // A valid upsert leaves completeness unchanged; STATUS is still written.
        let pending = source.take_pending();
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        source.write(&pending, &mut writer);
        let frame = writer.finish();
        let kinds: Vec<u16> = crate::wire::sections(&frame)
            .map(|(kind, _)| kind)
            .collect();
        assert!(
            kinds.contains(&section::POSITIONS) && kinds.contains(&section::STATUS),
            "the source writes STATUS beside every positions table: {kinds:?}"
        );
        let (mut whole, mut state) = proven();
        apply(&mut whole, &mut state, &parse(&frame).unwrap(), false).unwrap();
        assert!(
            whole.positions_complete() && whole.positions().len() == 1,
            "a healthy table-only update keeps proof"
        );
        let (mut target, mut state) = proven();
        let table = only(&frame, &[section::POSITIONS]);
        for (with_table, failed_kind) in [
            (true, section::BALANCE),
            (true, section::STATUS),
            (false, section::STATUS),
        ] {
            let partial = only(
                &frame,
                if with_table {
                    &[section::POSITIONS]
                } else {
                    &[]
                },
            );
            let mut parsed = parse(&partial).unwrap();
            parsed.sections.push(Section {
                kind: failed_kind,
                revision: 0,
                payload: &[],
            });
            let (mut target, mut state) = proven();
            assert!(apply(&mut target, &mut state, &parsed, false).is_err());
            assert!(
                !target.positions_complete(),
                "a refused STATUS or unpaired table cannot keep proof"
            );
        }
        apply(&mut target, &mut state, &parse(&table).unwrap(), false).unwrap();
        assert_eq!(target.positions().len(), 1);
        assert!(
            !target.positions_complete(),
            "a table without its STATUS cannot keep the previous table's proof"
        );
        let status = only(&frame, &[section::STATUS]);
        apply(&mut target, &mut state, &parse(&status).unwrap(), false).unwrap();
        assert!(target.positions_complete(), "its STATUS restores proof");
    }

    #[test]
    fn a_frame_parses_into_sections_and_its_string_table() {
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin(section::VENUE_STATE);
        writer.u32(3);
        let mut payload = b"abc".to_vec();
        payload.resize(4, 0);
        writer.u32(u32::from_le_bytes(payload.try_into().unwrap()));
        writer.end();
        let reference = writer.string("BTCUSDT");
        let frame = writer.finish();
        let parsed = parse(&frame).unwrap();
        assert_eq!(parsed.strings.required(reference).unwrap(), "BTCUSDT");
        assert_eq!(parsed.strings.get(NONE).unwrap(), None);
        let mut store = Store::default();
        let applied = apply(&mut store, &mut IngestState::default(), &parsed, false).unwrap();
        assert_eq!(applied.venue_state.as_deref(), Some(&b"abc"[..]));
        assert!(parse(&frame[..12]).is_err());
    }

    /// Read covers (docs/plans/RUST_FRAME_FED_READ_COVER.md §4.2): ingest
    /// before step 2 takes the orders beside an ORDERS_READ section and
    /// ignores the section, so a page that predates covers is unchanged.
    #[test]
    fn an_orders_read_section_parses_beside_its_orders() {
        use crate::order_read_cover::{OrderReadMark, OrderReadScope};
        let mut source = Store::default();
        let read = OrderReadMark {
            seq: source.order_read_sequence(),
            sent: 7.,
            epoch: 0,
        };
        let order = crate::model::Order {
            id: "a".into(),
            parent_id: None,
            status: crate::model::OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind: crate::model::OrderType::Limit,
            side: crate::model::OrderSide::Buy,
            price: 10.,
            amount: 1.,
            filled: 0.,
            remaining: 1.,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        };
        source.commit_orders_read(
            read,
            OrderReadScope::Account {
                key: "all",
                account: &["all"],
            },
            |_| true,
            vec![order],
            &[],
        );
        assert_eq!(sections_of(&source, section::ORDERS_READ).len(), 1);
        let (store, applied) = round_trip(&source);
        assert!(applied.orders);
        let ids: Vec<&str> = store.orders().iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["a"]);
        assert_eq!(
            applied.orders_read,
            Some(ReadCovers {
                from_reads: true,
                account: Some(7.),
                symbols: vec![]
            })
        );
    }

    /// One frame of an `ORDERS_READ` payload the test writes by hand.
    fn orders_read_frame(revision: u16, write: impl FnOnce(&mut FrameWriter<'_>)) -> Vec<u8> {
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin_revision(section::ORDERS_READ, revision);
        write(&mut writer);
        writer.end();
        writer.finish()
    }

    fn read_covers_of(frame: &[u8]) -> Option<ReadCovers> {
        let mut store = Store::default();
        let mut state = IngestState::default();
        apply(&mut store, &mut state, &parse(frame).unwrap(), false)
            .expect("a bad ORDERS_READ is never an ingest error")
            .orders_read
    }

    #[test]
    fn symbol_covers_parse_and_a_symbol_takes_the_newer_of_its_own_and_the_accounts() {
        let frame = orders_read_frame(1, |w| {
            w.u32(2);
            w.pad();
            w.f64(5.);
            let refs = [w.string("BTCUSDT"), w.string("ETHUSDT")];
            w.u32s(refs);
            w.pad();
            w.f64s([9., 3.]);
        });
        let covers = read_covers_of(&frame).unwrap();
        assert_eq!(covers.cover("BTCUSDT"), Some(9.));
        assert_eq!(covers.cover("ETHUSDT"), Some(5.));
        assert_eq!(covers.cover("SOLUSDT"), Some(5.));
        assert_eq!(
            covers.cover(""),
            Some(5.),
            "every symbol: the account alone"
        );
    }

    #[test]
    fn a_malformed_or_other_revision_orders_read_reads_as_absent() {
        let valid = |w: &mut FrameWriter<'_>| {
            w.u32(0);
            w.pad();
            w.f64(5.);
        };
        assert!(read_covers_of(&orders_read_frame(1, valid)).is_some());
        assert_eq!(read_covers_of(&orders_read_frame(0, valid)), None);
        assert_eq!(read_covers_of(&orders_read_frame(2, valid)), None);
        // A count the section cannot hold.
        let frame = orders_read_frame(1, |w| {
            w.u32(1_000);
            w.pad();
            w.f64(5.);
        });
        assert_eq!(read_covers_of(&frame), None);
        // A cover that is not a time.
        let frame = orders_read_frame(1, |w| {
            w.u32(0);
            w.pad();
            w.f64(f64::INFINITY);
        });
        assert_eq!(read_covers_of(&frame), None);
        let frame = orders_read_frame(1, |w| {
            w.u32(1);
            w.pad();
            w.f64(f64::NAN);
            let refs = [w.string("BTCUSDT")];
            w.u32s(refs);
            w.pad();
            w.f64s([f64::NAN]);
        });
        assert_eq!(read_covers_of(&frame), None);
        // A symbol reference outside the string table.
        let frame = orders_read_frame(1, |w| {
            w.u32(1);
            w.pad();
            w.f64(5.);
            w.u32s([77]);
            w.pad();
            w.f64s([6.]);
        });
        assert_eq!(read_covers_of(&frame), None);
        // Truncated.
        let frame = orders_read_frame(1, |w| w.u32(0));
        assert_eq!(read_covers_of(&frame), None);
    }

    #[test]
    fn the_read_covers_bit_comes_only_from_a_capabilities_record() {
        let bit = |record: crate::Capabilities| {
            let mut writer = FrameWriter::new(Vec::new(), 0.0);
            record.write(&mut writer);
            let frame = writer.finish();
            let mut store = Store::default();
            let mut state = IngestState::default();
            apply(&mut store, &mut state, &parse(&frame).unwrap(), true)
                .unwrap()
                .read_covers
        };
        let on = crate::Capabilities {
            order_read_covers: true,
            ..crate::Capabilities::BASE
        };
        assert_eq!(bit(on), Some(true));
        assert_eq!(bit(crate::Capabilities::BASE), Some(false));
        let (_, applied) = round_trip(&Store::default());
        assert_eq!(applied.read_covers, None, "no record, no answer");
    }

    use crate::model::{Balance, CoinBalance, CurrencyBalance, MarginType};
    use crate::store::MarketSetting;

    fn sections_of(store: &Store, kind: u16) -> Vec<Vec<u8>> {
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        store.write(&store.account_snapshot(), &mut writer);
        let frame = writer.finish();
        crate::wire::sections(&frame)
            .filter(|(k, _)| *k == kind)
            .map(|(_, payload)| payload.to_vec())
            .collect()
    }

    fn funded() -> Store {
        let mut store = Store::default();
        store.set_balance(Balance {
            used: 1.5,
            free: 8.5,
            total: 10.,
            upnl: -0.25,
        });
        store
    }

    #[test]
    fn balance_alone_round_trips() {
        let source = funded();
        let (store, _) = round_trip(&source);
        assert_eq!(store.balance(), source.balance());
        assert!(store.loaded().balance);
        assert_eq!(store.coin_balances(), None);
        assert_eq!(store.currency_balances(), None);
        assert_eq!(
            sections_of(&store, section::BALANCE),
            sections_of(&source, section::BALANCE)
        );
    }

    #[test]
    fn balance_round_trips_with_collateral_and_currency_tails() {
        let mut source = funded();
        source.set_coin_balances(vec![
            CoinBalance {
                base: "BTC".into(),
                amount: 0.5,
                notional: 50_000.,
            },
            CoinBalance {
                base: "USDT".into(),
                amount: 120.,
                notional: 120.,
            },
        ]);
        let (store, _) = round_trip(&source);
        assert_eq!(store.coin_balances(), source.coin_balances());
        assert_eq!(store.currency_balances(), None);
        source.set_currency_balances(vec![CurrencyBalance {
            currency: "ETH".into(),
            balance: Balance {
                total: 2.,
                free: 1.25,
                used: 0.75,
                upnl: 0.,
            },
        }]);
        let (store, _) = round_trip(&source);
        assert_eq!(store.coin_balances(), source.coin_balances());
        assert_eq!(store.currency_balances(), source.currency_balances());
        assert_eq!(
            sections_of(&store, section::BALANCE),
            sections_of(&source, section::BALANCE)
        );
    }

    #[test]
    fn currencies_without_collateral_leave_coins_unset() {
        let mut source = funded();
        source.set_currency_balances(vec![]);
        let (store, _) = round_trip(&source);
        assert_eq!(store.coin_balances(), None);
        assert_eq!(store.currency_balances(), Some(&[][..]));
        assert_eq!(
            sections_of(&store, section::BALANCE),
            sections_of(&source, section::BALANCE)
        );
    }

    #[test]
    fn a_balance_delta_without_tails_keeps_the_ingested_holdings() {
        let mut source = funded();
        source.set_coin_balances(vec![CoinBalance {
            base: "BTC".into(),
            amount: 1.,
            notional: 100.,
        }]);
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        source.write(&source.account_snapshot(), &mut writer);
        let snapshot = writer.finish();
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin(section::BALANCE);
        writer.f64s([2., 3., 5., 0.]);
        writer.end();
        let delta = writer.finish();
        let (mut store, mut state) = (Store::default(), IngestState::default());
        apply(&mut store, &mut state, &parse(&snapshot).unwrap(), true).unwrap();
        apply(&mut store, &mut state, &parse(&delta).unwrap(), false).unwrap();
        assert_eq!(store.balance().total, 5.);
        assert_eq!(store.coin_balances(), source.coin_balances());
    }

    #[test]
    fn settings_round_trip_by_symbol_including_unlisted_markets() {
        let mut source = Store::default();
        source.set_markets(vec![market("A"), market("B")]);
        source.update_setting("B", |s| {
            s.leverage = 20.;
            s.margin_type = Some(MarginType::Isolated);
        });
        source.update_setting("A", |s| {
            s.leverage = 5.;
            s.margin_type = Some(MarginType::Cross);
            s.buy_leverage = Some(3.);
            s.sell_leverage = Some(7.);
        });
        // A setting reported before its market was listed keeps its symbol.
        source.update_setting("Z", |s| s.leverage = 2.);
        let (store, _) = round_trip(&source);
        for symbol in ["A", "B", "Z"] {
            assert_eq!(store.setting(symbol), source.setting(symbol), "{symbol}");
        }
        let mut relisted = Store::default();
        relisted.set_markets(source.markets().to_vec());
        relisted.replace_settings(["A", "B", "Z"].map(|s| (s, store.setting(s).unwrap())));
        assert_eq!(
            sections_of(&relisted, section::SETTINGS),
            sections_of(&source, section::SETTINGS)
        );
    }

    #[test]
    fn revision_zero_settings_map_through_the_source_market_table() {
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin(section::SETTINGS);
        writer.u32(1);
        writer.u32(1);
        writer.u32(MarginType::Cross as u32 + 1);
        writer.pad();
        writer.f64s([10., 10., 4.]);
        writer.end();
        let frame = writer.finish();
        let mut state = IngestState {
            source_markets: vec!["A".into(), "B".into()],
            ..IngestState::default()
        };
        let mut store = Store::default();
        apply(&mut store, &mut state, &parse(&frame).unwrap(), false).unwrap();
        assert_eq!(
            store.setting("B"),
            Some(MarketSetting {
                leverage: 10.,
                margin_type: Some(MarginType::Cross),
                buy_leverage: None,
                sell_leverage: Some(4.),
            })
        );
        state.source_markets.clear();
        assert!(apply(&mut store, &mut state, &parse(&frame).unwrap(), false).is_err());
    }

    #[test]
    fn a_truncated_balance_is_refused() {
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin(section::BALANCE);
        writer.f64s([1., 2.]);
        writer.end();
        let frame = writer.finish();
        let mut store = Store::default();
        assert!(
            apply(
                &mut store,
                &mut IngestState::default(),
                &parse(&frame).unwrap(),
                false
            )
            .is_err()
        );
    }

    pub(crate) fn market(symbol: &str) -> crate::model::Market {
        use crate::model::{Limits, Market, MinMax, Precision};
        Market {
            id: format!("native-{symbol}"),
            symbol: symbol.into(),
            pretty_symbol: (symbol == "ETHUSDT").then(|| "ETH-PERP".into()),
            base: symbol.trim_end_matches("USDT").into(),
            quote: "USDT".into(),
            active: true,
            precision: Precision {
                amount: 0.001,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax {
                    min: 0.001,
                    max: 100.,
                },
                leverage: MinMax { min: 1., max: 100. },
                price: None,
            },
            contract_size: Some(1.),
            is_expiring: None,
            is_inverse: None,
            is_spot: None,
            is_perpetual: Some(true),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }
    }

    /// The source's next frame (everything changed since its last), ingested.
    pub(crate) fn ingest(
        source: &mut Store,
        state: &mut IngestState,
        store: &mut Store,
        snapshot: bool,
    ) -> Applied {
        let pending = source.take_pending();
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        source.write(&pending, &mut writer);
        let frame = writer.finish();
        apply(store, state, &parse(&frame).unwrap(), snapshot).unwrap()
    }

    #[test]
    fn markets_fill_the_source_table_in_its_order_with_pretty_symbols() {
        let mut source = Store::default();
        source.set_markets(vec![market("BTCUSDT"), market("ETHUSDT")]);
        let mut state = IngestState::default();
        ingest(&mut source, &mut state, &mut Store::default(), true);
        assert_eq!(state.source_markets, ["BTCUSDT", "ETHUSDT"]);
        assert_eq!(
            state.source_market_ids,
            ["native-BTCUSDT", "native-ETHUSDT"]
        );
        assert_eq!(state.symbol(1).unwrap(), "ETHUSDT");
        assert!(state.symbol(2).is_err());

        // A truncated section refuses rather than half-filling the table.
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin(section::MARKETS);
        writer.u32(1);
        writer.end();
        let frame = writer.finish();
        let refused = apply(
            &mut Store::default(),
            &mut state,
            &parse(&frame).unwrap(),
            false,
        );
        assert!(refused.is_err());
        assert_eq!(state.source_markets, ["BTCUSDT", "ETHUSDT"]);
    }

    fn ticker(symbol: &str, last: f64, mid: Option<f64>) -> Ticker {
        Ticker {
            id: format!("native-{symbol}"),
            symbol: symbol.into(),
            bid: last - 1.,
            ask: last + 1.,
            last,
            mark: last + 0.5,
            index: last - 0.5,
            mid_price: mid,
            percentage: 1.5,
            open_interest: 7.,
            funding_rate: 0.0001,
            funding_time: 1_700_000_000_000.,
            volume: 10.,
            quote_volume: last * 10.,
        }
    }

    #[test]
    fn tickers_round_trip_with_and_without_midpoints_and_identity_tails() {
        for mid in [None, Some(100.25)] {
            let mut source = Store::default();
            source.set_markets(vec![market("BTCUSDT"), market("ETHUSDT")]);
            let rows = vec![ticker("ETHUSDT", 10., None), ticker("BTCUSDT", 100., mid)];
            source.set_tickers(rows.clone());
            let (mut state, mut store) = (IngestState::default(), Store::default());
            ingest(&mut source, &mut state, &mut store, true);
            assert_eq!(store.tickers(), rows.as_slice());
            assert!(store.loaded().tickers);
            assert_eq!(state.source_tickers, ["ETHUSDT", "BTCUSDT"]);
        }
        // A delisted symbol (no market row) keeps its identity through the tail.
        let mut source = Store::default();
        source.set_markets(vec![market("BTCUSDT")]);
        let rows = vec![ticker("OLDUSDT", 1., None)];
        source.set_tickers(rows.clone());
        let mut store = Store::default();
        ingest(&mut source, &mut IngestState::default(), &mut store, true);
        assert_eq!(store.tickers(), rows.as_slice());
    }

    fn stop(id: &str) -> crate::model::Order {
        use crate::model::{Order, OrderSide, OrderStatus, OrderType};
        Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind: OrderType::StopLoss,
            side: OrderSide::Sell,
            price: 90.,
            amount: 1.,
            filled: 0.,
            remaining: 1.,
            reduce_only: true,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }
    }

    /// A data source and a consumer that hold BTCUSDT and ETHUSDT, seeded at 1 000 ms. The
    /// source has an order on BTCUSDT only.
    fn priced_pair() -> (Store, IngestState, Store) {
        let (mut source, mut state, mut store) =
            (Store::default(), IngestState::default(), Store::default());
        source.set_clock(1_000.);
        store.set_clock(1_000.);
        source.set_markets(vec![market("BTCUSDT"), market("ETHUSDT")]);
        source.set_tickers(vec![
            ticker("BTCUSDT", 100., None),
            ticker("ETHUSDT", 10., None),
        ]);
        source.set_orders(vec![stop("stop")]);
        ingest(&mut source, &mut state, &mut store, true);
        (source, state, store)
    }

    /// The source's next frame at `now`, ingested there, and the sections it carried.
    fn flush(source: &mut Store, state: &mut IngestState, store: &mut Store, now: f64) -> Vec<u16> {
        source.set_clock(now);
        store.set_clock(now);
        let pending = source.take_pending();
        let mut writer = FrameWriter::new(Vec::new(), now);
        source.write(&pending, &mut writer);
        let frame = writer.finish();
        let frame = parse(&frame).unwrap();
        apply(store, state, &frame, false).unwrap();
        frame.sections.iter().map(|section| section.kind).collect()
    }

    fn mark_at(store: &Store, symbol: &str, now: f64) -> Option<f64> {
        let mark = crate::model::StopTriggerType::MarkPrice;
        crate::protective_amend::fresh_reference(store, symbol, mark, now)
    }

    const LAST_MARK_INDEX: u16 = (1 << 2) | (1 << 3) | (1 << 4);

    #[test]
    fn an_unchanged_price_the_venue_keeps_sending_stays_fresh_for_the_consumer() {
        let (mut source, mut state, mut store) = priced_pair();
        for now in [4_000., 7_000., 10_000.] {
            source.set_clock(now);
            for symbol in ["BTCUSDT", "ETHUSDT"] {
                source.observe_ticker_fields(symbol, LAST_MARK_INDEX);
            }
            let sections = flush(&mut source, &mut state, &mut store, now);
            assert_eq!(sections, [section::TICKER_REFERENCES], "nothing else moves");
            assert_eq!(mark_at(&store, "BTCUSDT", now + 2_900.), Some(100.5));
        }
        assert!(
            mark_at(&store, "ETHUSDT", 10_000.).is_none(),
            "no order or position asks for it"
        );
    }

    #[test]
    fn a_stopped_stream_turns_stale_whatever_else_the_source_sends() {
        let (mut source, mut state, mut store) = priced_pair();
        source.set_clock(4_000.);
        source.observe_ticker_fields("BTCUSDT", LAST_MARK_INDEX);
        flush(&mut source, &mut state, &mut store, 4_000.);
        // The stream is dead from here; the account keeps sending frames.
        for now in [4_000., 5_500., 8_900.] {
            source.set_orders(vec![stop(&now.to_string())]);
            flush(&mut source, &mut state, &mut store, now);
        }
        assert_eq!(mark_at(&store, "BTCUSDT", 9_000.), Some(100.5));
        assert!(mark_at(&store, "BTCUSDT", 9_001.).is_none());
    }

    #[test]
    fn a_late_frame_says_how_old_its_price_is() {
        let (mut source, mut state, mut store) = priced_pair();
        source.set_clock(4_000.);
        source.observe_ticker_fields("BTCUSDT", LAST_MARK_INDEX);
        flush(&mut source, &mut state, &mut store, 8_000.);
        assert_eq!(mark_at(&store, "BTCUSDT", 9_000.), Some(100.5));
        assert!(mark_at(&store, "BTCUSDT", 9_001.).is_none());
    }

    #[test]
    fn a_frame_delayed_on_the_way_does_not_make_its_price_look_newer() {
        // The receiver's clock is ahead of the stamp by the 3 s the frame was under way.
        for (written_at, stale_after) in [
            (Some(4_000.), 9_000.),
            (Some(8_000.), 12_000.),
            (None, 12_000.),
        ] {
            let (mut source, mut state, mut store) = priced_pair();
            source.set_clock(4_000.);
            source.observe_ticker_fields("BTCUSDT", LAST_MARK_INDEX);
            state.frame_written_at = written_at;
            let pending = source.take_pending();
            let mut writer = FrameWriter::new(Vec::new(), 4_000.);
            source.write(&pending, &mut writer);
            let frame = writer.finish();
            store.set_clock(7_000.);
            apply(&mut store, &mut state, &parse(&frame).unwrap(), false).unwrap();
            assert_eq!(mark_at(&store, "BTCUSDT", stale_after), Some(100.5));
            assert!(mark_at(&store, "BTCUSDT", stale_after + 1.).is_none());
        }
    }

    #[test]
    fn unchanged_prices_add_at_most_one_frame_a_second_and_never_repeat_a_change() {
        let (mut source, mut state, mut store) = priced_pair();
        let sections = flush(&mut source, &mut state, &mut store, 3_000.);
        assert!(
            sections.is_empty(),
            "the consumer already has the seed's prices"
        );
        let mut frames = 0;
        for tick in 0..100 {
            let now = 4_000. + f64::from(tick) * 100.;
            source.set_clock(now);
            source.observe_ticker_fields("BTCUSDT", LAST_MARK_INDEX);
            frames += flush(&mut source, &mut state, &mut store, now).len();
            assert_eq!(mark_at(&store, "BTCUSDT", now), Some(100.5));
        }
        assert_eq!(frames, 10, "ten seconds of a price sent ten times a second");
        source.set_clock(20_000.);
        source.update_ticker("BTCUSDT", |t| {
            t.last = 101.;
            t.mark = 101.5;
            t.index = 100.5;
        });
        assert_eq!(
            flush(&mut source, &mut state, &mut store, 20_000.),
            [section::TICKER_DELTAS],
            "a change already dates its price"
        );
        assert_eq!(mark_at(&store, "BTCUSDT", 20_000.), Some(101.5));
        assert!(flush(&mut source, &mut state, &mut store, 22_000.).is_empty());
    }

    #[test]
    fn a_repeated_price_outlives_a_replaced_ticker_table() {
        let (mut source, mut state, mut store) = priced_pair();
        source.set_clock(4_000.);
        source.observe_ticker_fields("BTCUSDT", LAST_MARK_INDEX);
        let mut rows = source.tickers().to_vec();
        rows.reverse();
        source.set_tickers(rows);
        flush(&mut source, &mut state, &mut store, 4_000.);
        assert_eq!(mark_at(&store, "BTCUSDT", 9_000.), Some(100.5));
    }

    #[test]
    fn a_malformed_reference_age_refuses_the_frame_and_dates_nothing() {
        let (_, mut state, mut store) = priced_pair();
        store.set_clock(9_000.);
        for age in [f64::INFINITY, -1.] {
            let mut writer = FrameWriter::new(Vec::new(), 9_000.);
            writer.begin(section::TICKER_REFERENCES);
            for ages in [[0.; 3], [0., age, 0.]] {
                let symbol = writer.string("BTCUSDT");
                writer.u32(symbol);
                writer.u32(0);
                writer.f64s(ages);
            }
            writer.end();
            let frame = writer.finish();
            assert!(apply(&mut store, &mut state, &parse(&frame).unwrap(), false).is_err());
            assert!(mark_at(&store, "BTCUSDT", 9_000.).is_none());
        }
    }

    #[test]
    fn ticker_deltas_apply_only_the_masked_fields_by_source_row() {
        let mut source = Store::default();
        source.set_markets(vec![market("BTCUSDT"), market("ETHUSDT")]);
        source.set_tickers(vec![
            ticker("BTCUSDT", 100., None),
            ticker("ETHUSDT", 10., Some(10.)),
        ]);
        let (mut state, mut store) = (IngestState::default(), Store::default());
        ingest(&mut source, &mut state, &mut store, true);

        source.update_ticker("ETHUSDT", |t| {
            t.last = 11.;
            t.mid_price = None;
        });
        source.update_ticker("BTCUSDT", |t| t.funding_rate = -0.0002);
        ingest(&mut source, &mut state, &mut store, false);
        assert_eq!(store.tickers(), source.tickers());
        assert_eq!(store.ticker("ETHUSDT").unwrap().mid_price, None);
        assert_eq!(store.ticker("ETHUSDT").unwrap().bid, 9.);

        // A row the source never listed, a fractional or NaN row, and a mask bit
        // past the columns all refuse rather than desynchronizing the section.
        for entry in [
            [5., 4., 1.],
            [0.5, 4., 1.],
            [f64::NAN, 4., 1.],
            [0., 4096., 1.],
        ] {
            let mut writer = FrameWriter::new(Vec::new(), 0.0);
            writer.begin(section::TICKER_DELTAS);
            writer.f64s(entry);
            writer.end();
            let frame = writer.finish();
            assert!(apply(&mut store, &mut state, &parse(&frame).unwrap(), false).is_err());
        }
        // An unknown TICKERS or MARKETS revision refuses.
        for kind in [section::TICKERS, section::MARKETS] {
            let mut writer = FrameWriter::new(Vec::new(), 0.0);
            writer.begin_revision(kind, 2);
            writer.u32(0);
            writer.end();
            let frame = writer.finish();
            assert!(apply(&mut store, &mut state, &parse(&frame).unwrap(), false).is_err());
        }
    }

    #[test]
    fn orders_and_positions_round_trip_every_field() {
        use crate::model::*;
        let order = |id: &str, status, kind, side, close, tif, trigger, extra| Order {
            id: id.into(),
            parent_id: Some("parent".into()),
            status,
            symbol: "BTCUSDT".into(),
            kind,
            side,
            price: 100.5,
            amount: 2.0,
            filled: 0.5,
            remaining: 1.5,
            reduce_only: true,
            close,
            client_order_id: Some(format!("c-{id}")),
            time_in_force: tif,
            last_update: 1_700_000_000_000.0,
            trigger_type: trigger,
            take_profit: Some(110.0),
            stop_loss: None,
            extra,
        };
        let mut source = Store::default();
        source.set_orders(vec![
            order(
                "a",
                OrderStatus::Canceling,
                OrderType::TrailingStopLoss,
                OrderSide::Sell,
                Some(false),
                Some(TimeInForce::PostOnly),
                Some(StopTriggerType::IndexPrice),
                Some(OrderExtra {
                    tp_trigger_type: Some(StopTriggerType::LastPrice),
                    sl_trigger_type: Some(StopTriggerType::MarkPrice),
                    remaining_native: Some(3.0),
                    filled_in_placement_units: None,
                    remaining_notional: Some(150.0),
                    conditional_order_price: Some(99.0),
                    reject_reason: Some(RejectReason::ReduceOnly),
                    ..OrderExtra::default()
                }),
            ),
            Order {
                parent_id: None,
                client_order_id: None,
                take_profit: None,
                ..order(
                    "b",
                    OrderStatus::Open,
                    OrderType::Limit,
                    OrderSide::Buy,
                    None,
                    None,
                    None,
                    None,
                )
            },
        ]);
        source.set_positions(vec![Position {
            id: "BTCUSDT-long".into(),
            symbol: "BTCUSDT".into(),
            side: PositionSide::Short,
            entry_price: 101.0,
            notional: 202.0,
            leverage: 5.0,
            margin_type: Some(MarginType::Cross),
            position_mode: Some(PositionMode::Hedged),
            unrealized_pnl: -1.25,
            realized_pnl: None,
            contracts: 2.0,
            liquidation_price: 80.0,
            margin_size: Some(40.0),
            last_update: None,
        }]);
        let (store, applied) = round_trip(&source);
        assert!(applied.orders && applied.positions);
        assert_eq!(store.orders(), source.orders());
        assert_eq!(store.positions(), source.positions());
    }

    fn native_position() -> crate::model::Position {
        use crate::model::{Position, PositionSide};
        Position {
            id: "native-position".into(),
            symbol: "BTCUSDT".into(),
            side: PositionSide::Long,
            entry_price: 100.,
            notional: 30.,
            leverage: 2.,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: -1.25,
            realized_pnl: None,
            contracts: 0.3,
            liquidation_price: 80.,
            margin_size: None,
            last_update: None,
        }
    }

    fn position_native_columns(store: &Store) -> Vec<(u32, [Option<f64>; 2])> {
        let payload = sections_of(store, section::POSITIONS).remove(0);
        let mut c = Cursor::new(&payload);
        let count = c.u32().unwrap() as usize;
        for _ in 0..count {
            c.u32().unwrap();
        }
        let enums: Vec<_> = (0..count).map(|_| c.u32().unwrap()).collect();
        c.align8();
        for _ in 0..count * 9 {
            c.f64().unwrap();
        }
        let sizes: Vec<_> = (0..count).map(|_| c.f64().unwrap()).collect();
        (0..count)
            .map(|i| {
                let pnl = c.f64().unwrap();
                (
                    enums[i] >> 24,
                    [
                        (!sizes[i].is_nan()).then_some(sizes[i]),
                        (!pnl.is_nan()).then_some(pnl),
                    ],
                )
            })
            .collect()
    }

    #[test]
    fn position_frame_native_metadata_survives_missing_and_stale_target_markets() {
        use crate::QuantityUnits;
        for units in [
            QuantityUnits::Base,
            QuantityUnits::NativePlacement,
            QuantityUnits::InverseNative,
            QuantityUnits::InverseContractSized,
        ] {
            let mut source = Store::default();
            let mut source_market = market("BTCUSDT");
            source_market.contract_size = Some(0.1);
            source_market.is_inverse = Some(matches!(
                units,
                QuantityUnits::InverseNative | QuantityUnits::InverseContractSized
            ));
            source.set_quantity_units(units);
            source.set_markets(vec![source_market]);
            source.set_positions(vec![native_position()]);
            let expected = position_native_columns(&source);
            for target_size in [None, Some(0.1), Some(0.01)] {
                let mut target = Store::default();
                target.set_quantity_units(QuantityUnits::InverseNative);
                if let Some(size) = target_size {
                    let mut m = market("BTCUSDT");
                    m.contract_size = Some(size);
                    m.is_inverse = Some(true);
                    target.set_markets(vec![m]);
                }
                let mut writer = FrameWriter::new(Vec::new(), 0.0);
                source.write(&source.account_snapshot(), &mut writer);
                let bytes = writer.finish();
                apply(
                    &mut target,
                    &mut IngestState::default(),
                    &parse(&bytes).unwrap(),
                    true,
                )
                .unwrap();
                assert_eq!(
                    position_native_columns(&target),
                    expected,
                    "units={units:?}, target size={target_size:?}"
                );
            }
        }
    }

    #[test]
    fn frame_positions_keep_their_place_and_their_own_native_values() {
        let row = |id: &str, contracts: f64| crate::model::Position {
            id: id.into(),
            contracts,
            ..native_position()
        };
        let mut target = Store::default();
        let mut state = IngestState::default();
        for (rows, snapshot, expected) in [
            (vec![row("A", 1.), row("B", 2.)], true, vec!["A", "B"]),
            (vec![row("B", 3.), row("A", 4.)], false, vec!["A", "B"]),
            // Another server, or a restarted one, may list the same rows in another order.
            (
                vec![row("C", 5.), row("B", 6.), row("A", 7.)],
                true,
                vec!["A", "B", "C"],
            ),
        ] {
            let mut source = Store::default();
            source.set_markets(vec![market("BTCUSDT")]);
            source.set_positions(rows);
            let mut writer = FrameWriter::new(Vec::new(), 0.0);
            source.write(&source.account_snapshot(), &mut writer);
            let bytes = writer.finish();
            apply(&mut target, &mut state, &parse(&bytes).unwrap(), snapshot).unwrap();
            let placed: Vec<_> = target.positions().iter().map(|p| p.id.as_str()).collect();
            assert_eq!(placed, expected);
            let sent = position_native_columns(&source);
            for (at, native) in position_native_columns(&target).iter().enumerate() {
                let from = source.positions().iter().position(|p| p.id == placed[at]);
                assert_eq!(*native, sent[from.unwrap()]);
            }
        }
    }

    /// AGT-391: public `unrealizedPnl` is quote-valued on every market. A coin
    /// PnL is valued at mark and kept as the native column.
    fn inverse_pnl_store(units: crate::QuantityUnits, inverse: bool, notional: f64) -> Store {
        let mut store = Store::default();
        let mut m = market("BTCUSD");
        m.is_inverse = Some(inverse);
        m.contract_size = Some(1.);
        store.set_quantity_units(units);
        store.set_markets(vec![m]);
        store.set_tickers(vec![crate::model::Ticker {
            id: "BTCUSD".into(),
            symbol: "BTCUSD".into(),
            mark: 4_000.,
            last: 4_000.,
            ..Default::default()
        }]);
        let mut position = native_position();
        position.symbol = "BTCUSD".into();
        position.notional = notional;
        position.contracts = 0.5;
        position.unrealized_pnl = 0.25;
        store.set_positions(vec![position]);
        store
    }

    #[test]
    fn frame_fed_receiver_with_the_catalogue_republishes_without_converting_again() {
        let source = inverse_pnl_store(crate::QuantityUnits::Base, true, 1_000.);
        let (mut target, _) = round_trip(&source);
        // A real frame-fed page engine holds the catalogue and tickers too.
        target.set_markets(source.markets().to_vec());
        target.set_quantity_units(crate::QuantityUnits::Base);
        let mut tickers = source.tickers().to_vec();
        tickers[0].mark = 9_000.;
        target.set_tickers(tickers);
        assert_eq!(target.public_unrealized_pnl(0), Some(1_000.));
        let (again, _) = round_trip(&target);
        assert_eq!(again.positions()[0].unrealized_pnl, 1_000.);
    }

    #[test]
    fn review_a_frame_fed_receiver_with_its_market_publishes_imported_pnl_once() {
        let source = inverse_pnl_store(crate::QuantityUnits::Base, true, 1_000.);
        let (mut target, _) = round_trip(&source);
        if target.markets().is_empty() {
            target.set_markets(source.markets().to_vec());
        }
        assert_eq!(target.markets()[0].is_inverse, Some(true));
        assert_eq!(target.positions()[0].unrealized_pnl, 1_000.);
        assert_eq!(target.public_unrealized_pnl(0), Some(1_000.));
        assert_eq!(target.public_positions()[0].unrealized_pnl, 1_000.);
    }

    #[test]
    fn review_a_inverse_loss_keeps_its_sign() {
        let mut source = inverse_pnl_store(crate::QuantityUnits::Base, true, 1_000.);
        source.update_positions(|p| p.unrealized_pnl = -0.25);
        assert_eq!(source.public_unrealized_pnl(0), Some(-1_000.));
    }

    #[test]
    fn inverse_coin_pnl_is_published_in_quote_with_the_coin_as_native() {
        use crate::QuantityUnits;
        for units in [
            QuantityUnits::Base,
            QuantityUnits::InverseNative,
            QuantityUnits::InverseContractSized,
        ] {
            let source = inverse_pnl_store(units, true, 1_000.);
            // 0.25 BTC at the 4000 mark, despite the older 2000 sizing price.
            assert_eq!(source.public_unrealized_pnl(0), Some(1_000.), "{units:?}");
            assert_eq!(
                source.public_positions()[0].unrealized_pnl,
                1_000.,
                "{units:?}"
            );
            assert_eq!(source.positions()[0].unrealized_pnl, 0.25, "{units:?}");
            assert_eq!(
                position_native_columns(&source)[0].1[1],
                Some(0.25),
                "{units:?}"
            );
            let (target, _) = round_trip(&source);
            assert_eq!(target.positions()[0].unrealized_pnl, 1_000., "{units:?}");
            // A frame-fed receiver republishes the imported value, never converting twice.
            let (again, _) = round_trip(&target);
            assert_eq!(again.positions()[0].unrealized_pnl, 1_000., "{units:?}");
            assert_eq!(
                position_native_columns(&again)[0].1[1],
                Some(0.25),
                "{units:?}"
            );
        }
    }

    #[test]
    fn mark_deltas_republish_inverse_coin_pnl_at_the_new_price() {
        use crate::QuantityUnits;
        let mut source = inverse_pnl_store(QuantityUnits::Base, true, 1_000.);
        let (mut state, mut target) = (IngestState::default(), Store::default());
        ingest(&mut source, &mut state, &mut target, true);
        assert_eq!(target.positions()[0].unrealized_pnl, 1_000.);

        source.update_ticker("BTCUSD", |t| t.last = 6_000.);
        assert!(!ingest(&mut source, &mut state, &mut target, false).positions);

        source.update_ticker("BTCUSD", |t| t.mark = 6_000.);
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(target.positions()[0].unrealized_pnl, 1_500.);

        let mut tickers = source.tickers().to_vec();
        tickers[0].mark = f64::NAN;
        source.set_tickers(tickers);
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(target.positions()[0].unrealized_pnl, 500.);

        let mut quote = inverse_pnl_store(QuantityUnits::ContractCount, true, 1_000.);
        let (mut state, mut target) = (IngestState::default(), Store::default());
        ingest(&mut quote, &mut state, &mut target, true);
        quote.update_ticker("BTCUSD", |t| t.mark = 6_000.);
        assert!(!ingest(&mut quote, &mut state, &mut target, false).positions);
    }

    #[test]
    fn inverse_coin_pnl_without_a_sizing_price_uses_the_mark() {
        let source = inverse_pnl_store(crate::QuantityUnits::Base, true, f64::NAN);
        assert_eq!(source.public_unrealized_pnl(0), Some(1_000.));
    }

    #[test]
    fn inverse_coin_pnl_uses_only_a_finite_positive_mark_before_the_sizing_price() {
        for mark in [0., -1., f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut source = inverse_pnl_store(crate::QuantityUnits::Base, true, 1_000.);
            let mut tickers = source.tickers().to_vec();
            tickers[0].mark = mark;
            tickers[0].last = 9_000.;
            source.set_tickers(tickers);
            assert_eq!(source.public_unrealized_pnl(0), Some(500.), "{mark}");
        }
        let mut source = inverse_pnl_store(crate::QuantityUnits::Base, true, 1_000.);
        source.set_tickers(vec![]);
        assert_eq!(source.public_unrealized_pnl(0), Some(500.));
    }

    #[test]
    fn quote_pnl_is_published_unchanged() {
        use crate::QuantityUnits;
        // Linear rows, and OKX's contract counts, already hold quote PnL.
        for (units, inverse) in [
            (QuantityUnits::Base, false),
            (QuantityUnits::NativePlacement, false),
            (QuantityUnits::ContractCount, true),
            (QuantityUnits::InverseContractSized, false),
        ] {
            let source = inverse_pnl_store(units, inverse, 1_000.);
            assert_eq!(source.public_unrealized_pnl(0), Some(0.25), "{units:?}");
            let (target, _) = round_trip(&source);
            assert_eq!(target.positions()[0].unrealized_pnl, 0.25, "{units:?}");
        }
    }

    fn explicit_position_frame(native: [f64; 2], presence: u32) -> Vec<u8> {
        explicit_position_columns(
            [
                100.,
                30.,
                2.,
                -1.25,
                f64::NAN,
                0.3,
                80.,
                f64::NAN,
                f64::NAN,
                native[0],
                native[1],
            ],
            presence,
        )
    }

    fn explicit_position_columns(columns: [f64; 11], presence: u32) -> Vec<u8> {
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        let id = writer.string("incoming");
        let symbol = writer.string("BTCUSDT");
        writer.begin_revision(section::POSITIONS, 2);
        writer.u32(1);
        writer.u32(u32::MAX);
        writer.u32(1 | presence << 24);
        writer.pad();
        writer.f64s(columns);
        writer.u32(id);
        writer.u32(symbol);
        writer.end();
        writer.finish()
    }

    #[test]
    fn position_frame_numeric_matrix_matches_js_decoder() {
        // Same table as wire.test.mjs, including raw sizing, null/absence,
        // signed zero, and both native presence states. One bad row must not commit.
        let values = [1., 0., -0., -1., f64::NAN, f64::INFINITY, f64::NEG_INFINITY];
        let raw = [true; 7];
        let finite = [true, true, true, true, false, false, false];
        let optional = [true, true, true, true, true, false, false];
        let liquidation = [true, false, false, false, true, false, false];
        let fields = [
            ("entryPrice", raw),
            ("notional", raw),
            ("leverage", finite),
            ("unrealizedPnl", finite),
            ("realizedPnl", optional),
            ("contracts", raw),
            ("liquidationPrice", liquidation),
            ("marginSize", optional),
            ("lastUpdate", optional),
            ("contractsNative", finite),
            ("unrealizedPnlNative", finite),
        ];
        let mut mismatches = Vec::new();
        for presence in [0, 3] {
            for (column, (name, allowed)) in fields.iter().enumerate() {
                for (case, value) in values.into_iter().enumerate() {
                    let mut columns = [1.; 11];
                    columns[column] = value;
                    let bytes = explicit_position_columns(columns, presence);
                    let mut target = Store::default();
                    target.set_positions(vec![native_position()]);
                    let before = target.positions().to_vec();
                    let result = apply(
                        &mut target,
                        &mut IngestState::default(),
                        &parse(&bytes).unwrap(),
                        false,
                    );
                    let accepted = allowed[case] || (column >= 9 && presence == 0);
                    if result.is_ok() != accepted {
                        mismatches.push(format!("{name}={value}, presence={presence}: {result:?}"));
                    }
                    match result {
                        Err(error) if !accepted => {
                            assert_eq!(error.0, format!("invalid Position {name}"));
                            assert_eq!(target.positions(), before, "{name}={value}");
                        }
                        Ok(_) if accepted => {
                            assert_eq!(target.positions()[0].id, "incoming");
                            if column >= 9 {
                                let native = position_native_columns(&target)[0].1;
                                assert_eq!(native[column - 9], (presence == 3).then_some(value));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "{} mismatches: {mismatches:#?}",
            mismatches.len()
        );
    }

    #[test]
    fn position_metadata_updates_preserve_native_values_and_sibling_alignment() {
        use crate::QuantityUnits;
        let mut source = Store::default();
        source.set_quantity_units(QuantityUnits::NativePlacement);
        let mut source_market = market("BTCUSDT");
        source_market.contract_size = Some(0.1);
        source.set_markets(vec![source_market]);
        let first = native_position();
        let mut sibling = first.clone();
        sibling.id = "sibling".into();
        sibling.contracts = 0.6;
        source.set_positions(vec![first, sibling]);
        let expected = position_native_columns(&source);
        assert_eq!(expected, vec![(1, [Some(3.), None]), (1, [Some(6.), None])]);
        for target_size in [None, Some(0.1), Some(0.01)] {
            for operation in ["update", "upsert"] {
                let mut target = Store::default();
                target.set_quantity_units(QuantityUnits::NativePlacement);
                if let Some(size) = target_size {
                    let mut m = market("BTCUSDT");
                    m.contract_size = Some(size);
                    target.set_markets(vec![m]);
                }
                let mut writer = FrameWriter::new(Vec::new(), 0.);
                source.write(&source.account_snapshot(), &mut writer);
                let bytes = writer.finish();
                apply(
                    &mut target,
                    &mut IngestState::default(),
                    &parse(&bytes).unwrap(),
                    true,
                )
                .unwrap();
                if operation == "update" {
                    target.update_positions(|p| {
                        if p.id == "native-position" {
                            p.leverage = 20.;
                        }
                    });
                } else {
                    let mut row = target.positions()[0].clone();
                    row.leverage = 20.;
                    target.upsert_position(row);
                }
                assert_eq!(target.positions()[0].leverage, 20.);
                assert_eq!(
                    position_native_columns(&target),
                    expected,
                    "{operation}, target size={target_size:?}"
                );
                target.update_positions(|p| {
                    if p.id == "native-position" {
                        p.contracts = 0.;
                        p.notional = 0.;
                    }
                });
                assert_eq!(target.positions()[0].id, "sibling");
                assert_eq!(position_native_columns(&target), expected[1..]);
            }
        }
    }

    #[test]
    fn position_native_size_and_pnl_are_invalidated_independently() {
        for operation in ["update", "upsert"] {
            for field in ["size", "pnl", "symbol"] {
                let mut target = Store::default();
                target.set_quantity_units(crate::QuantityUnits::NativePlacement);
                target.set_markets(vec![market("BTCUSDT"), market("ETHUSDT")]);
                let bytes = explicit_position_frame([99., -99.], 3);
                apply(
                    &mut target,
                    &mut IngestState::default(),
                    &parse(&bytes).unwrap(),
                    false,
                )
                .unwrap();
                let update = |p: &mut crate::model::Position| match field {
                    "size" => p.contracts = 0.7,
                    "pnl" => p.unrealized_pnl = 42.,
                    "symbol" => p.symbol = "ETHUSDT".into(),
                    _ => unreachable!(),
                };
                if operation == "update" {
                    target.update_positions(update);
                } else {
                    let mut row = target.positions()[0].clone();
                    update(&mut row);
                    target.upsert_position(row);
                }
                let expected = match field {
                    "size" => (3, [Some(0.7), Some(-99.)]),
                    "pnl" => (1, [Some(99.), None]),
                    "symbol" => (1, [Some(0.3), None]),
                    _ => unreachable!(),
                };
                assert_eq!(
                    position_native_columns(&target),
                    vec![expected],
                    "{operation}, {field}"
                );
            }
        }
    }

    #[test]
    fn position_frame_refuses_each_present_nonfinite_native_column_before_replacing_rows() {
        for column in 0..2 {
            for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let mut target = Store::default();
                target.set_positions(vec![native_position()]);
                let before = target.positions().to_vec();
                let mut values = [3., -1.25];
                values[column] = invalid;
                let bytes = explicit_position_frame(values, 3);
                assert!(
                    apply(
                        &mut target,
                        &mut IngestState::default(),
                        &parse(&bytes).unwrap(),
                        false
                    )
                    .is_err(),
                    "column={column}, invalid={invalid}"
                );
                assert_eq!(target.positions(), before);
                // Just like JS, an unset presence bit makes even a non-finite payload absent.
                let bytes = explicit_position_frame(values, 3 & !(1 << column));
                apply(
                    &mut target,
                    &mut IngestState::default(),
                    &parse(&bytes).unwrap(),
                    false,
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn position_frame_presence_is_authoritative_and_native_updates_clear_it() {
        let mut target = Store::default();
        target.set_quantity_units(crate::QuantityUnits::NativePlacement);
        target.set_markets(vec![market("BTCUSDT")]);
        for presence in 0..4 {
            // Zero and negative finite values are valid, and must not trigger fallback.
            let bytes = explicit_position_frame([0., -2.5], presence);
            apply(
                &mut target,
                &mut IngestState::default(),
                &parse(&bytes).unwrap(),
                false,
            )
            .unwrap();
            assert_eq!(
                position_native_columns(&target),
                vec![(
                    presence,
                    [
                        (presence & 1 != 0).then_some(0.),
                        (presence & 2 != 0).then_some(-2.5)
                    ]
                )]
            );
        }
        // Replacements, in-place updates, removals, reset and reinsertion must
        // retire imported metadata and keep row alignment intact.
        for operation in ["replace", "upsert", "update", "remove", "reset"] {
            let bytes = explicit_position_frame([99., -99.], 3);
            apply(
                &mut target,
                &mut IngestState::default(),
                &parse(&bytes).unwrap(),
                false,
            )
            .unwrap();
            let mut row = target.positions()[0].clone();
            row.contracts = 0.7;
            match operation {
                "replace" => target.set_positions(vec![row]),
                "upsert" => target.upsert_position(row),
                "update" => target.update_positions(|p| p.contracts = 0.7),
                "remove" => {
                    target.upsert_position(crate::model::Position {
                        contracts: 0.,
                        notional: 0.,
                        ..row.clone()
                    });
                    target.upsert_position(row);
                }
                "reset" => {
                    target.reset_account();
                    target.upsert_position(row);
                }
                _ => unreachable!(),
            }
            assert_eq!(
                position_native_columns(&target),
                if matches!(operation, "update" | "upsert") {
                    vec![(3, [Some(0.7), Some(-99.)])]
                } else {
                    vec![(1, [Some(0.7), None])]
                },
                "{operation}"
            );
        }
    }

    /// ORDERS' trigger word: bit 16 carries `native_algo` both ways, a word without it
    /// is exactly the pre-flag encoding, and a decoder that masks bits 0-15 (every older
    /// build, Rust or JS) reads the same triggers whether or not it is set.
    #[test]
    fn the_native_algo_bit_round_trips_and_older_decoders_mask_it_away() {
        use crate::model::order_trigger_word::{self as word, encode};
        use crate::model::{Order, OrderExtra, OrderSide, OrderStatus, OrderType, StopTriggerType};
        let extra = |native_algo| OrderExtra {
            tp_trigger_type: Some(StopTriggerType::LastPrice),
            sl_trigger_type: Some(StopTriggerType::IndexPrice),
            native_algo,
            ..OrderExtra::default()
        };
        let plain = encode(&extra(false));
        let flagged = encode(&extra(true));
        // The pre-flag formula: each trigger + 1, sl shifted by 8; nothing above bit 15.
        let tp = StopTriggerType::LastPrice as u32 + 1;
        let sl = StopTriggerType::IndexPrice as u32 + 1;
        assert_eq!(plain, tp | (sl << 8));
        assert_eq!(flagged, plain | (1 << 16));
        // An older decoder's masks.
        for w in [plain, flagged] {
            assert_eq!((w & 0xff, (w >> 8) & 0xff), (tp, sl));
        }
        // This decoder on an older producer's word: no flag.
        assert_eq!(plain & word::NATIVE_ALGO, 0);
        let order = |id: &str, native_algo| Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSD_PERP".into(),
            kind: OrderType::StopLoss,
            side: OrderSide::Sell,
            price: 90.0,
            amount: 7.0,
            filled: 0.0,
            remaining: 7.0,
            reduce_only: true,
            close: Some(false),
            client_order_id: None,
            time_in_force: None,
            last_update: 1.0,
            trigger_type: Some(StopTriggerType::MarkPrice),
            take_profit: None,
            stop_loss: None,
            extra: Some(OrderExtra {
                remaining_native: Some(7.0),
                ..extra(native_algo)
            }),
        };
        let mut source = Store::default();
        source.set_orders(vec![order("algo", true), order("legacy", false)]);
        let (store, applied) = round_trip(&source);
        assert!(applied.orders);
        assert_eq!(store.orders(), source.orders());
        let flag = |id: &str| store.order(id).unwrap().extra.as_ref().unwrap().native_algo;
        assert!(flag("algo"));
        assert!(!flag("legacy"));
    }

    /// Bit 22 says the venue has taken the order. An older producer's word never says it, and
    /// an older reader's masks do not see it.
    #[test]
    fn a_taken_order_round_trips_and_an_older_word_does_not_claim_it() {
        use crate::model::{OrderExtra, PositionSide, order_trigger_word as word};
        let extra = |taken| OrderExtra {
            native_algo: true,
            position_side: Some(PositionSide::Short),
            taken,
            ..OrderExtra::default()
        };
        let (older, newer) = (word::encode(&extra(false)), word::encode(&extra(true)));
        assert_eq!(older >> 22, 0);
        assert_eq!(newer, older | (1 << 22));
        assert_eq!(word::position_side(newer), Some(PositionSide::Short));
        let row = |id: &str, taken| {
            let mut order = crate::model::CancelOrderRef {
                id: id.into(),
                symbol: "BTCUSDT".into(),
            }
            .limit_stand_in();
            order.extra = Some(extra(taken));
            order
        };
        let mut source = Store::default();
        source.set_orders(vec![row("taken", true), row("undecided", false)]);
        let (store, _) = round_trip(&source);
        assert_eq!(store.orders(), source.orders());
    }

    #[test]
    fn stop_scope_round_trips_without_changing_legacy_triggers() {
        use crate::model::{OrderExtra, StopScope, order_trigger_word as word};
        for scope in [None, Some(StopScope::Position), Some(StopScope::Standalone)] {
            let mut source = Store::default();
            let mut order = crate::model::CancelOrderRef {
                id: "scope".into(),
                symbol: "BTCUSDT".into(),
            }
            .limit_stand_in();
            order.extra = Some(OrderExtra {
                stop_scope: scope,
                native_algo: true,
                ..OrderExtra::default()
            });
            source.set_orders(vec![order]);
            let (store, _) = round_trip(&source);
            assert_eq!(store.orders(), source.orders());
            let encoded = word::encode(source.orders()[0].extra.as_ref().unwrap());
            assert_eq!(word::stop_scope(encoded), scope);
            assert_eq!(encoded & 0xffff, 0);
        }
        assert_eq!(word::stop_scope(3 << word::STOP_SCOPE_SHIFT), None);
    }

    /// TEAL-963: bit 19 carries a venue's "no stop-loss" both ways, and a priced stop-loss
    /// outranks it, so no reader sees both.
    #[test]
    fn stop_loss_absence_round_trips_and_yields_to_a_stop_price() {
        use crate::model::{OrderExtra, OrderStatus, OrderType, order_trigger_word as word};
        let row = |id: &str, stop_loss| {
            let mut order = crate::model::CancelOrderRef {
                id: id.into(),
                symbol: "BTCUSDT".into(),
            }
            .limit_stand_in();
            order.stop_loss = stop_loss;
            order.extra = Some(OrderExtra {
                stop_loss_absent: true,
                ..OrderExtra::default()
            });
            order
        };
        let mut leg = row("legged__stop_loss", None);
        (leg.parent_id, leg.kind, leg.extra) = (Some("legged".into()), OrderType::StopLoss, None);
        let mut gone = row("cleared__stop_loss", None);
        (gone.parent_id, gone.kind, gone.extra) =
            (Some("cleared".into()), OrderType::StopLoss, None);
        gone.status = OrderStatus::Canceled;
        let mut source = Store::default();
        source.set_orders(vec![
            row("bare", None),
            row("priced", Some(90.0)),
            row("legged", None),
            leg,
            row("cleared", None),
            gone,
        ]);
        let (store, _) = round_trip(&source);
        let absent = |id: &str| {
            let extra = store.order(id).unwrap().extra.as_ref();
            extra.is_some_and(|extra| extra.stop_loss_absent)
        };
        assert!(absent("bare"));
        assert!(!absent("priced"));
        // a working leg is a stop until a census removes it; a cancelled one is not
        assert!(!absent("legged"));
        assert!(absent("cleared"));
        assert_eq!(store.order("priced").unwrap().stop_loss, Some(90.0));
        let encoded = word::encode(source.orders()[0].extra.as_ref().unwrap());
        assert_eq!(encoded, word::STOP_LOSS_ABSENT);
        assert_eq!(word::stop_scope(encoded), None);
    }

    /// TEAL-487: bits 20-21 carry the hedge leg. A build that predates them masks every field it
    /// reads, so it decodes the same row; a word from such a build has them clear and reads as unknown.
    #[test]
    fn position_side_round_trips_and_either_build_reads_the_others_word() {
        use crate::model::{
            OrderExtra, PositionSide, StopScope, StopTriggerType, order_trigger_word as word,
        };
        let extra = |position_side| OrderExtra {
            stop_scope: Some(StopScope::Standalone),
            tp_trigger_type: Some(StopTriggerType::LastPrice),
            sl_trigger_type: Some(StopTriggerType::IndexPrice),
            native_algo: true,
            stop_loss_absent: true,
            position_side,
            ..OrderExtra::default()
        };
        // The word a build without the field writes: bits 0-19 only.
        let older = word::encode(&extra(None));
        assert_eq!(older >> 20, 0);
        assert_eq!(word::position_side(older), None);
        for (side, bits) in [(PositionSide::Long, 1), (PositionSide::Short, 2)] {
            let newer = word::encode(&extra(Some(side)));
            assert_eq!(newer, older | (bits << 20));
            // Every mask such a build applies.
            let older_reader = |w: u32| {
                (
                    w & 0xff,
                    (w >> 8) & 0xff,
                    w & (1 << 16) != 0,
                    (w >> 17) & 3,
                    w & (1 << 19) != 0,
                )
            };
            assert_eq!(older_reader(newer), older_reader(older));
            assert_eq!(word::position_side(newer), Some(side));
        }
        assert_eq!(word::position_side(3 << word::POSITION_SIDE_SHIFT), None);
        let row = |id: &str, extra| {
            let mut order = crate::model::CancelOrderRef {
                id: id.into(),
                symbol: "BTCUSDT".into(),
            }
            .limit_stand_in();
            order.extra = extra;
            order
        };
        let leg = |side| {
            Some(OrderExtra {
                position_side: Some(side),
                ..OrderExtra::default()
            })
        };
        let mut source = Store::default();
        source.set_orders(vec![
            row("long", leg(PositionSide::Long)),
            row("short", leg(PositionSide::Short)),
            row("oneway", None),
        ]);
        let (store, _) = round_trip(&source);
        assert_eq!(store.orders(), source.orders());
    }

    #[test]
    fn deltas_follow_the_source_row_even_when_a_symbol_repeats() {
        let mut source = Store::default();
        source.set_markets(vec![market("BTCUSDT")]);
        source.set_tickers(vec![
            ticker("BTCUSDT", 100., None),
            ticker("BTCUSDT", 200., None),
        ]);
        let (mut state, mut store) = (IngestState::default(), Store::default());
        ingest(&mut source, &mut state, &mut store, true);
        source.update_ticker_at(0, |t| t.last = 101.);
        ingest(&mut source, &mut state, &mut store, false);
        assert_eq!(store.tickers()[0].last, 101.);
        assert_eq!(store.tickers()[1].last, 200.);
    }

    #[test]
    fn latency_presence_survives_frame_fed_ingest() {
        let mut source = Store::default();
        let mut target = Store::default();
        let mut state = IngestState::default();
        target.set_latency(9.0);
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        source.write(&source.account_snapshot(), &mut writer);
        let frame = writer.finish();
        apply(&mut target, &mut state, &parse(&frame).unwrap(), true).unwrap();
        assert_eq!(target.latency(), None);
        source.set_latency(0.0);
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(target.latency(), Some(0.0));
        source.set_latency(25.0);
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(target.latency(), Some(25.0));
        source.set_latency_sample(None);
        ingest(&mut source, &mut state, &mut target, false);
        assert_eq!(target.latency(), None);
    }

    #[test]
    fn status_carries_account_loaded_bits_hedged_and_latency_but_not_markets() {
        let mut source = Store::default();
        source.set_hedged(true);
        source.set_latency(42.5);
        source.set_loaded(|bits| {
            bits.balance = true;
            bits.positions = true;
            bits.markets = true;
        });
        let mut store = Store::default();
        ingest(&mut source, &mut IngestState::default(), &mut store, true);
        assert!(store.hedged());
        assert_eq!(store.latency(), Some(42.5));
        let loaded = store.loaded();
        assert!(loaded.balance && loaded.positions);
        assert!(!loaded.orders && !loaded.tickers && !loaded.markets);

        // A later status turns bits off again, and a truncated one refuses.
        source.set_hedged(false);
        source.set_loaded(|bits| bits.balance = false);
        ingest(&mut source, &mut IngestState::default(), &mut store, false);
        assert!(!store.hedged() && !store.loaded().balance && store.loaded().positions);
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin(section::STATUS);
        writer.u32(1);
        writer.end();
        let frame = writer.finish();
        assert!(
            apply(
                &mut store,
                &mut IngestState::default(),
                &parse(&frame).unwrap(),
                false
            )
            .is_err()
        );
    }

    #[test]
    fn source_leverage_limits_reach_this_engines_markets_once_they_load() {
        let mut source = Store::default();
        let mut bracketed = market("BTCUSDT");
        bracketed.limits.leverage = MinMax { min: 1., max: 125. };
        source.set_markets(vec![bracketed, market("ETHUSDT")]);
        // This engine's own public read knows no brackets.
        let public = |symbol| {
            let mut market = market(symbol);
            market.limits.leverage = MinMax { min: 1., max: 1. };
            market
        };
        let (mut store, mut state) = (Store::default(), IngestState::default());
        ingest(&mut source, &mut state, &mut store, true);
        assert!(store.markets().is_empty());

        store.set_markets(vec![
            public("ETHUSDT"),
            public("BTCUSDT"),
            public("SOLUSDT"),
        ]);
        source.set_balance(Balance::default());
        ingest(&mut source, &mut state, &mut store, false);
        let leverage = |symbol| store.market(symbol).unwrap().limits.leverage;
        assert_eq!(leverage("BTCUSDT"), MinMax { min: 1., max: 125. });
        assert_eq!(leverage("ETHUSDT"), MinMax { min: 1., max: 100. });
        // A market the source does not list keeps its own limits.
        assert_eq!(leverage("SOLUSDT"), MinMax { min: 1., max: 1. });
    }

    #[test]
    fn a_source_without_collateral_clears_the_ingested_coins() {
        let mut source = funded();
        source.set_coin_balances(vec![CoinBalance {
            base: "BTC".into(),
            amount: 1.,
            notional: 100.,
        }]);
        source.set_currency_balances(vec![]);
        let (mut store, mut state) = (Store::default(), IngestState::default());
        ingest(&mut source, &mut state, &mut store, true);
        assert!(store.coin_balances().is_some());
        // A source without collateral writes the currency tail with flag bit 0.
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin(section::BALANCE);
        writer.f64s([2., 3., 5., 0.]);
        writer.u32(0);
        writer.pad();
        writer.u32(0);
        writer.u32(1);
        writer.end();
        let frame = writer.finish();
        apply(&mut store, &mut state, &parse(&frame).unwrap(), false).unwrap();
        assert_eq!(store.coin_balances(), None);
        assert_eq!(store.currency_balances(), Some(&[][..]));
    }

    #[test]
    fn an_unknown_settings_revision_is_refused() {
        let mut writer = FrameWriter::new(Vec::new(), 0.0);
        writer.begin_revision(section::SETTINGS, 2);
        writer.u32(0);
        writer.end();
        let frame = writer.finish();
        let mut store = Store::default();
        assert!(
            apply(
                &mut store,
                &mut IngestState::default(),
                &parse(&frame).unwrap(),
                false
            )
            .is_err()
        );
    }

    #[test]
    fn an_empty_snapshot_round_trips() {
        let (_, applied) = round_trip(&Store::default());
        assert!(applied.venue_state.is_none());
    }
}
